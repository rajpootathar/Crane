//! Top-level driver: owns the `vte::Parser`, the [`SyncBuffer`],
//! and the byte-by-byte parse loop.
//!
//! The linefeed routing in [`crate::term`] is the primary fix for
//! the TUI scrollback bug. Sync buffering here is belt-and-braces:
//! when a TUI wraps a redraw in `?2026h ... ?2026l`, we stash the
//! bytes and replay them as one batch at the end. Any safety cap
//! trip (150 ms / 2 MiB) force-flushes so the screen can't get
//! stuck.

use crate::handler::{Handler, ProcessorInput};
use crate::perform::{Bridge, OscWatcher};
use crate::sync::{SyncBuffer, SyncPushOutcome};
use vte::Parser as VteRawParser;
use vte::ansi::Processor as VteProcessor;

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

pub struct Processor {
    parser: VteProcessor,
    /// Secondary low-level parser run in lockstep with `parser`. Its
    /// sole job is to surface OSC 9 / OSC 777 to the Handler — vte's
    /// `ansi::Handler` trait has no callback for those, and we don't
    /// want to fork/reimplement the high-level parser just to add one
    /// dispatch arm. Cost: re-running the byte-level state machine
    /// once more per chunk. Negligible vs. PTY I/O.
    osc_parser: VteRawParser,
    sync: SyncBuffer,
}

impl Default for Processor {
    fn default() -> Self {
        Self::new()
    }
}

impl Processor {
    pub fn new() -> Self {
        Self {
            parser: VteProcessor::new(),
            osc_parser: VteRawParser::new(),
            sync: SyncBuffer::default(),
        }
    }

    pub fn sync_active(&self) -> bool {
        self.sync.is_active()
    }

    /// Feed bytes through the parser into the handler.
    ///
    /// Sync handling: bytes that arrive while a `?2026h` block is
    /// active accumulate in [`SyncBuffer`] without touching the
    /// parser. We watch the tail for `?2026h` (extends timeout) or
    /// `?2026l` (replay + deactivate). If a safety cap trips, we
    /// force-flush and the parser sees the partial buffer.
    pub fn parse_bytes<H>(&mut self, handler: &mut H, bytes: &[u8])
    where
        H: Handler,
    {
        let mut i = 0;
        while i < bytes.len() {
            if self.sync.is_active() {
                let outcome = self.sync.push(bytes[i]);
                i += 1;
                match outcome {
                    SyncPushOutcome::Buffered => {
                        if self.tail_matches(SYNC_BEGIN) {
                            self.trim_tail(SYNC_BEGIN.len());
                            self.sync.activate();
                        } else if self.tail_matches(SYNC_END) {
                            self.trim_tail(SYNC_END.len());
                            self.flush_sync(handler);
                        }
                    }
                    SyncPushOutcome::SizeCapTripped | SyncPushOutcome::TimeCapTripped => {
                        self.flush_sync(handler);
                    }
                    SyncPushOutcome::NotActive => unreachable!("guarded by is_active()"),
                }
                continue;
            }

            // Sync inactive — scan ahead for either an in-stream
            // `?2026h` or end-of-buffer, then push the run through
            // the parser in one batch (cheap path) and flip into
            // sync mode if needed.
            let stretch_end = match find_subsequence(&bytes[i..], SYNC_BEGIN) {
                Some(off) => i + off,
                None => bytes.len(),
            };
            if stretch_end > i {
                self.feed_parser(handler, &bytes[i..stretch_end]);
            }
            if stretch_end < bytes.len() {
                // Skip past `?2026h` and enter sync mode. Don't feed
                // it to the parser; we own this state machine now.
                self.sync.activate();
                i = stretch_end + SYNC_BEGIN.len();
            } else {
                i = stretch_end;
            }
        }

        handler.on_finish_byte_processing(&ProcessorInput {
            bytes,
            is_sync_frame: false,
        });
    }

    fn feed_parser<H>(&mut self, handler: &mut H, chunk: &[u8])
    where
        H: Handler,
    {
        // OSC watcher runs first so a `Handler::osc_notification` call
        // arrives before any grid mutations from the same chunk. Order
        // doesn't matter for correctness (the two parsers are
        // independent state machines), but it makes traces easier to
        // read: notification first, then "we drew the row that mentions
        // it" second.
        {
            let mut osc = OscWatcher { inner: handler };
            self.osc_parser.advance(&mut osc, chunk);
        }
        let mut bridge = Bridge { inner: handler };
        self.parser.advance(&mut bridge, chunk);
    }

    /// Replay buffered bytes through the parser as a single sync
    /// frame, then mark the boundary so the renderer can elide
    /// per-byte repaints during the flush.
    ///
    /// `set_sync_frame(true)` is called on the handler around the
    /// replay so it can suppress scrollback eviction for rows that
    /// fall off the top during the redraw — those rows are
    /// intermediate state of an atomic frame, not real history.
    /// Without this guard, every Ink-style redraw whose last LF
    /// lands at screen bottom pushes one duplicate row into
    /// scrollback (the "duplicate splash" artifact).
    fn flush_sync<H>(&mut self, handler: &mut H)
    where
        H: Handler,
    {
        let buffered = match self.sync.deactivate() {
            Some(b) => b,
            None => return,
        };
        handler.set_sync_frame(true);
        self.feed_parser(handler, &buffered);
        handler.set_sync_frame(false);
        handler.on_finish_byte_processing(&ProcessorInput {
            bytes: &buffered,
            is_sync_frame: true,
        });
    }

    /// True when the last `n` bytes of the sync buffer equal
    /// `needle`. Used to spot `?2026h/l` markers without re-
    /// scanning the whole buffer per byte.
    fn tail_matches(&self, needle: &[u8]) -> bool {
        if let SyncBuffer::Active { buffer, .. } = &self.sync {
            buffer.len() >= needle.len()
                && &buffer[buffer.len() - needle.len()..] == needle
        } else {
            false
        }
    }

    fn trim_tail(&mut self, n: usize) {
        if let SyncBuffer::Active { buffer, .. } = &mut self.sync {
            let new_len = buffer.len().saturating_sub(n);
            buffer.truncate(new_len);
        }
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Term;

    /// A `?2026h ... ?2026l` block wrapped around a TUI redraw
    /// (cursor-up + LFs) buffers the bytes and replays them as
    /// one frame. Net scrollback growth: zero.
    #[test]
    fn sync_block_replays_without_scrollback_growth() {
        let mut term = Term::new(10, 20);
        let mut proc_ = Processor::new();
        // Pre-fill the screen so the cursor sits on row 9 (last
        // visible row) at the start of the redraw.
        for _ in 0..9 {
            proc_.parse_bytes(&mut term, b"hello\r\n");
        }
        // Now the redraw block: enter sync, cursor up 5, write
        // five rows stepping back down via LF, exit sync.
        let before = term.scrollback.len();
        let redraw = b"\x1b[?2026h\x1b[5Aredraw1\nredraw2\nredraw3\nredraw4\nredraw5\x1b[?2026l";
        proc_.parse_bytes(&mut term, redraw);
        // The five LFs landed mid-region (cursor was at row 4
        // after the up-5), so no scrollback eviction.
        assert_eq!(term.scrollback.len(), before);
    }

    /// THE actual bug we're fixing: an Ink-style redraw block whose
    /// last LF lands the cursor at the screen bottom row. In a
    /// terminal without sync-frame suppression (alacritty 0.25 OR
    /// the pre-fix crane_term), this pushes the top row into
    /// scrollback for every redraw — that's the duplicate-prompt
    /// artifact in CLAUDE.md.
    #[test]
    fn sync_block_landing_at_screen_bottom_does_not_evict() {
        let mut term = Term::new(5, 10);
        let mut proc_ = Processor::new();
        // Fill the screen first.
        proc_.parse_bytes(&mut term, b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        let before = term.scrollback.len();

        // Now wrap a redraw in ?2026: cursor up 5 to the top, then
        // emit 5 lines of content with LFs between. The last LF
        // lands the cursor at the bottom row — exactly the case
        // that triggers scrollback eviction.
        let redraw = b"\x1b[?2026h\x1b[5A\
            R0\nR1\nR2\nR3\nR4\
            \x1b[?2026l";
        proc_.parse_bytes(&mut term, redraw);

        assert_eq!(
            term.scrollback.len(),
            before,
            "sync replay must not promote rows into scrollback"
        );
    }

    /// Plain ASCII text fed through the parser preserves every
    /// character including spaces and punctuation. Regression
    /// guard for a render-side bug where spaces appeared dropped.
    #[test]
    fn parser_preserves_ascii_input_byte_for_byte() {
        let mut t = Term::new(3, 80);
        let mut p = Processor::new();
        let input = b"  feat(terminal): replace alacritty_terminal with crane_term";
        p.parse_bytes(&mut t, input);
        let row = &t.grid.rows[0];
        let s: String = row.cells.iter().take(input.len()).map(|c| c.ch).collect();
        assert_eq!(s.as_bytes(), input);
    }

    /// Plain non-sync streaming input still scrolls normally
    /// when the cursor reaches the bottom.
    #[test]
    fn streaming_input_scrolls_normally() {
        let mut term = Term::new(5, 10);
        let mut proc_ = Processor::new();
        for _ in 0..10 {
            proc_.parse_bytes(&mut term, b"abc\r\n");
        }
        // 10 LFs from rows 0..4, only the ones at the scroll
        // bottom evict — exactly 6 (10 LFs - 4 to reach bottom).
        assert!(term.scrollback.len() >= 5);
    }

    /// Sync state survives across split parse calls — half the
    /// block in one call, half in the next.
    #[test]
    fn sync_state_persists_across_parse_calls() {
        let mut term = Term::new(5, 20);
        let mut proc_ = Processor::new();
        proc_.parse_bytes(&mut term, b"\x1b[?2026hpartial");
        assert!(proc_.sync_active());
        proc_.parse_bytes(&mut term, b" more\x1b[?2026l");
        assert!(!proc_.sync_active());
    }

    /// Ink (and other React-for-CLI frameworks) wraps each render
    /// pass in `?2026h ... ?2026l`. If a static log line (`✔ Built`
    /// style) was emitted in a *previous* frame and then scrolls
    /// off the top because the dynamic UI in the *current* frame
    /// grew, that row must end up in scrollback — losing it makes
    /// committed messages silently vanish from the user's view.
    ///
    /// Pre-gen-tagging, the in-sync eviction was unconditionally
    /// dropped (to defeat the duplicate-splash artifact), so this
    /// test would have failed. With the per-row sync-gen tag, the
    /// evicted row's gen (from the pre-sync frame) differs from
    /// the live sync gen, so it survives.
    #[test]
    fn ink_pre_sync_row_scrolling_off_inside_sync_reaches_scrollback() {
        let mut term = Term::new(5, 10);
        let mut proc_ = Processor::new();
        // Fill the screen with five lines from outside any sync
        // block. Cursor lands at end of "L4" on row 4 (bottom).
        proc_.parse_bytes(&mut term, b"L0\r\nL1\r\nL2\r\nL3\r\nL4");
        assert_eq!(term.scrollback.len(), 0, "baseline: no scrollback yet");

        // Now an Ink-style render: open sync, emit a single new
        // line which forces the topmost row ("L0", written before
        // the sync) to scroll off, then close sync.
        proc_.parse_bytes(
            &mut term,
            b"\x1b[?2026h\r\nNEW\x1b[?2026l",
        );

        assert_eq!(
            term.scrollback.len(),
            1,
            "the pre-sync row that scrolled off must be in scrollback, \
             not dropped on the floor"
        );
        let evicted_row = term.scrollback.iter().next().expect("one row");
        let evicted: String = evicted_row
            .cells
            .iter()
            .take(2)
            .map(|c| c.ch)
            .collect();
        assert_eq!(evicted, "L0", "the scrolled row should be L0");
    }

    /// Sanity check that the gen-tagging didn't accidentally
    /// regress the splash-dup fix: a redraw that overwrites the
    /// same visible rows inside a sync block must still NOT push
    /// duplicate rows into scrollback. This is the original
    /// `sync_block_landing_at_screen_bottom_does_not_evict` test
    /// pattern restated with explicit pre-sync content.
    #[test]
    fn sync_block_overwriting_existing_rows_still_does_not_pollute_scrollback() {
        let mut term = Term::new(5, 10);
        let mut proc_ = Processor::new();
        proc_.parse_bytes(&mut term, b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        let before = term.scrollback.len();

        // Cursor-up to top, then redraw five new lines. Each LF
        // mutates a row that was visible before the sync — so its
        // gen flips to current, and the eviction at the last LF
        // is dropped (intermediate redraw state, not pre-sync
        // history).
        proc_.parse_bytes(
            &mut term,
            b"\x1b[?2026h\x1b[5A\
              R0\nR1\nR2\nR3\nR4\
              \x1b[?2026l",
        );

        assert_eq!(
            term.scrollback.len(),
            before,
            "redraw of existing rows must not duplicate them into scrollback"
        );
    }

    /// Text of every scrollback row, trailing blanks trimmed per row.
    fn scrollback_text(term: &Term) -> Vec<String> {
        term.scrollback
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| c.ch)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// THE history-loss bug: a TUI that emits MORE THAN ONE SCREENFUL inside a
    /// single `?2026h … ?2026l` block (Ink flushing a tall frame, or Claude Code
    /// printing a long message) must keep every line that scrolls away.
    ///
    /// Before the `born_in_gen` / `pre_frame_occupied` row tags, the eviction
    /// gate saw only "this row was written during the current sync frame" and
    /// dropped ALL of it: 200 lines in one frame produced ZERO scrollback rows.
    /// That is what emptied the user's history — in the live pane and in the
    /// persisted session snapshot alike.
    #[test]
    fn a_tall_frame_inside_one_sync_block_keeps_every_scrolled_line() {
        let mut term = Term::new(10, 80);
        let mut proc_ = Processor::new();

        proc_.parse_bytes(&mut term, b"\x1b[?2026h");
        for i in 0..200 {
            proc_.parse_bytes(&mut term, format!("line {i}\r\n").as_bytes());
        }
        proc_.parse_bytes(&mut term, b"\x1b[?2026l");

        let sb = scrollback_text(&term);
        assert_eq!(
            sb.len(),
            191,
            "every line that scrolled off the 10-row screen must be in scrollback"
        );
        assert_eq!(sb.first().map(String::as_str), Some("line 0"), "from the very first line");
        assert_eq!(sb.last().map(String::as_str), Some("line 190"));
    }

    /// The same content emitted WITHOUT sync framing is the baseline the case
    /// above must match exactly — synchronized output is a presentation hint,
    /// never a licence to discard history.
    #[test]
    fn sync_framing_does_not_change_how_much_history_survives() {
        let run = |sync: bool| {
            let mut term = Term::new(10, 80);
            let mut proc_ = Processor::new();
            if sync {
                proc_.parse_bytes(&mut term, b"\x1b[?2026h");
            }
            for i in 0..200 {
                proc_.parse_bytes(&mut term, format!("line {i}\r\n").as_bytes());
            }
            if sync {
                proc_.parse_bytes(&mut term, b"\x1b[?2026l");
            }
            scrollback_text(&term)
        };
        assert_eq!(run(true), run(false), "sync-framed output must scroll back identically");
    }

    /// A frame that ERASES the previous frame's rows and repaints them (the
    /// real Ink update: cursor-up, `ESC[J`, rewrite) must still not push copies
    /// of still-visible rows into scrollback. Guards the duplicate-splash fix
    /// against the new "was this row empty at frame start?" clause: the rows
    /// here were OCCUPIED before the erase, so the erase must not launder them
    /// into looking new.
    #[test]
    fn an_erase_then_repaint_frame_still_does_not_pollute_scrollback() {
        let mut term = Term::new(5, 10);
        let mut proc_ = Processor::new();
        proc_.parse_bytes(&mut term, b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        let before = term.scrollback.len();

        proc_.parse_bytes(
            &mut term,
            b"\x1b[?2026h\x1b[5A\x1b[J\
              R0\r\nR1\r\nR2\r\nR3\r\nR4\
              \x1b[?2026l",
        );

        assert_eq!(
            term.scrollback.len(),
            before,
            "erase-then-repaint of visible rows must not reach scrollback"
        );
    }

    /// A frame that repaints its UI region AND appends new output keeps ALL of
    /// the appended lines — including the first few, which land in rows that
    /// were occupied at frame start and therefore look like repaint surface
    /// until the frame proves otherwise by out-producing the screen.
    #[test]
    fn a_frame_that_repaints_and_then_appends_keeps_the_appended_tail() {
        let mut term = Term::new(5, 20);
        let mut proc_ = Processor::new();
        proc_.parse_bytes(&mut term, b"u0\r\nu1\r\nu2\r\nu3\r\nu4");

        proc_.parse_bytes(&mut term, b"\x1b[?2026h\x1b[5A\x1b[JUI\r\n");
        for i in 0..20 {
            proc_.parse_bytes(&mut term, format!("msg {i}\r\n").as_bytes());
        }
        proc_.parse_bytes(&mut term, b"\x1b[?2026l");

        let sb = scrollback_text(&term);
        for i in 0..16 {
            let want = format!("msg {i}");
            assert!(
                sb.contains(&want),
                "appended line {want:?} must be in scrollback, got {sb:?}"
            );
        }
        assert!(
            !sb.iter().any(|r| r == "u0"),
            "the repainted UI row must NOT reach scrollback, got {sb:?}"
        );
    }

    /// A frame that ERASES the viewport and then emits MORE than a screenful
    /// is producing output, not repainting: no terminal can repaint more rows
    /// than it has. Everything it scrolled away belongs in history, byte for
    /// byte with the same bytes sent outside a sync frame.
    ///
    /// This is the shape an Ink TUI makes when it prints a long message: erase
    /// the frame region, then write a transcript taller than the window. The
    /// provenance clauses alone call the first screenful "repaint surface" —
    /// those rows WERE occupied at frame start — so the frame's own row count
    /// is what settles it, and that is only knowable once the frame is done.
    #[test]
    fn a_frame_that_out_produces_the_screen_keeps_every_scrolled_line() {
        let run = |sync: bool| {
            let mut term = Term::new(10, 20);
            let mut proc_ = Processor::new();
            for i in 0..10 {
                proc_.parse_bytes(&mut term, format!("P{i}\r\n").as_bytes());
            }
            if sync {
                proc_.parse_bytes(&mut term, b"\x1b[?2026h");
            }
            proc_.parse_bytes(&mut term, b"\x1b[1;1H\x1b[J");
            for i in 0..20 {
                proc_.parse_bytes(&mut term, format!("N{i}\r\n").as_bytes());
            }
            if sync {
                proc_.parse_bytes(&mut term, b"\x1b[?2026l");
            }
            scrollback_text(&term)
        };
        let control = run(false);
        let synced = run(true);
        assert_eq!(
            synced, control,
            "a sync-framed producer must scroll back exactly like the unframed one"
        );
        assert!(
            synced.contains(&"N0".to_string()),
            "the first produced line must survive, got {synced:?}"
        );
    }

    /// Ordering guard for the deferred commit: rows that pre-date the frame and
    /// scroll off inside it must still land in scrollback BEFORE the rows the
    /// frame itself produced.
    #[test]
    fn deferred_commit_preserves_eviction_order() {
        let mut term = Term::new(4, 20);
        let mut proc_ = Processor::new();
        proc_.parse_bytes(&mut term, b"OLD0\r\nOLD1\r\nOLD2\r\nOLD3\r\n");

        proc_.parse_bytes(&mut term, b"\x1b[?2026h");
        for i in 0..10 {
            proc_.parse_bytes(&mut term, format!("NEW{i}\r\n").as_bytes());
        }
        proc_.parse_bytes(&mut term, b"\x1b[?2026l");

        let sb = scrollback_text(&term);
        let pos = |needle: &str| sb.iter().position(|r| r == needle);
        assert!(pos("OLD0") < pos("NEW0"), "history must stay in order, got {sb:?}");
        assert!(pos("NEW0") < pos("NEW5"), "produced rows must stay in order, got {sb:?}");
    }
}
