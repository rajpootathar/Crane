//! Row of cells with a dirty upper bound.
//!
//! `occ` is the largest column index the row has ever been touched
//! at, plus one. Cells from `occ..len` are guaranteed to equal the
//! template that the row was reset against, so dirty iteration and
//! redraw can stop at `occ` and skip the empty tail.

use crate::cell::Cell;

#[derive(Clone, Debug)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// Upper bound on touched columns. `cells[occ..]` is template-
    /// equal. Reset by [`Row::reset`].
    pub occ: usize,
    /// Last [`Term::current_sync_gen`] value this row was mutated
    /// under. Compared against the live gen in `scroll_up_one` to
    /// decide whether an evicted row is intermediate redraw state
    /// (drop) or genuine pre-sync history (keep in scrollback).
    /// Always 0 in tests / code paths that pre-date the gate; the
    /// inequality test still works because the live gen starts at 1.
    pub written_in_gen: u64,
    /// The [`Term::current_sync_gen`] under which this row ENTERED the grid by
    /// scrolling (see [`Row::reborn_at`]). A row that both entered and was
    /// written during the same `?2026` frame carries content the frame
    /// PRODUCED, not a repaint of something that was already on screen — so
    /// `scroll_up_one` must keep it when it scrolls off, or a TUI that emits
    /// more than one screenful inside one synchronized frame loses all of it.
    pub born_in_gen: u64,
    /// Whether this row held any content the first time the CURRENT sync frame
    /// touched it. A frame that writes into a row which was ALREADY OCCUPIED is
    /// repainting something the user can still see (drop it on eviction); a
    /// frame that writes into a row which was EMPTY is producing new output
    /// (keep it). Stamped on the first touch of each gen — see
    /// [`Row::note_first_touch`].
    pub pre_frame_occupied: bool,
}

impl Row {
    pub fn new(columns: usize, template: &Cell) -> Self {
        Self {
            cells: vec![template.clone(); columns],
            occ: 0,
            written_in_gen: 0,
            born_in_gen: 0,
            pre_frame_occupied: false,
        }
    }

    /// Reset every column to `template` and clear the dirty bound.
    /// Used when scrolling pulls a row back into view.
    pub fn reset(&mut self, template: &Cell) {
        for c in self.cells.iter_mut().take(self.occ) {
            *c = template.clone();
        }
        self.occ = 0;
    }

    /// Mark the row as dirty up to (and including) column `col`.
    /// Should be called by every code path that mutates a cell in
    /// place — keeps `occ` honest.
    pub fn mark_touched(&mut self, col: usize) {
        let bound = col.saturating_add(1).min(self.cells.len());
        if bound > self.occ {
            self.occ = bound;
        }
    }

    /// Convenience: [`mark_touched`] plus tag with the current
    /// sync gen. Use at every cell-write site in [`Term`] so
    /// `scroll_up_one` can distinguish pre-sync history rows from
    /// rows mutated by the current `?2026` block.
    pub fn touched_at(&mut self, col: usize, sync_gen: u64) {
        self.note_first_touch(sync_gen);
        self.mark_touched(col);
        self.written_in_gen = sync_gen;
    }

    /// Convenience: [`reset`] plus tag with the current sync gen.
    ///
    /// This is the IN-PLACE reset (an erase, or a row being cleared where it
    /// stands). It deliberately leaves `born_in_gen` alone: clearing a row does
    /// not make its position new, and treating an erase as a birth would let a
    /// TUI's erase-then-repaint cycle push copies of still-visible rows into
    /// scrollback — the duplicate-splash artifact.
    pub fn reset_at(&mut self, template: &Cell, sync_gen: u64) {
        self.note_first_touch(sync_gen);
        self.reset(template);
        self.written_in_gen = sync_gen;
    }

    /// Stamp [`pre_frame_occupied`] the first time a given sync gen touches
    /// this row, BEFORE the mutation lands (a reset would otherwise zero `occ`
    /// and make every erased row look like it had been empty all along).
    fn note_first_touch(&mut self, sync_gen: u64) {
        if self.written_in_gen != sync_gen {
            self.pre_frame_occupied = self.occ > 0;
        }
    }

    /// [`reset_at`] for a row that ENTERS the grid by scrolling — the blank row
    /// that appears at the bottom on scroll-up (or at the top on scroll-down).
    /// Stamps `born_in_gen` so that anything written into it during the same
    /// synchronized frame is recognised as newly PRODUCED content rather than a
    /// repaint of a row that was already on screen.
    pub fn reborn_at(&mut self, template: &Cell, sync_gen: u64) {
        self.reset_at(template, sync_gen);
        self.born_in_gen = sync_gen;
    }

    /// Resize the row to `cols` columns, padding with `template` on
    /// growth. Used when the terminal viewport resizes.
    pub fn resize(&mut self, cols: usize, template: &Cell) {
        if cols > self.cells.len() {
            self.cells.resize(cols, template.clone());
        } else if cols < self.cells.len() {
            self.cells.truncate(cols);
            if self.occ > cols {
                self.occ = cols;
            }
        }
    }
}
