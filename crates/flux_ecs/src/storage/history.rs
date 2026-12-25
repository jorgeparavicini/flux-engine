//! When the values of a column, a sparse set or a marker changed.

use crate::tick::{AtomicTick, RowTicks, Run, Stamp, Tick, Ticks, TicksRef};
use std::ops::Range;

/// Rows that share a pair of change ticks.
pub const BLOCK_ROWS: usize = 256;

/// The change ticks of rows: by block, by row, or both.
///
/// Entering a row is part of filling it, and until then it has no ticks.
pub struct History {
    /// One entry per started block: the newest ticks of its rows.
    blocks: Option<Vec<Ticks>>,
    rows: Option<RowTicks>,
}

impl History {
    pub fn new(by_block: bool, by_row: bool) -> Self {
        debug_assert!(by_block || by_row, "it knows nothing");
        Self {
            blocks: by_block.then(Vec::new),
            rows: by_row.then(RowTicks::default),
        }
    }

    #[inline]
    pub fn changes(&self) -> Changes<'_> {
        Changes {
            blocks: self.blocks.as_deref().unwrap_or_default(),
            rows: self.rows.as_ref(),
        }
    }

    /// Records that something added at `now`, the world's latest tick, occupies
    /// `row`, which is the last.
    #[inline]
    pub fn enter_new(&mut self, row: usize, now: Tick) {
        if let Some(blocks) = &mut self.blocks {
            if row.is_multiple_of(BLOCK_ROWS) {
                blocks.push(Ticks::added_at(now));
            } else {
                blocks[row / BLOCK_ROWS] = Ticks::added_at(now);
            }
        }
        if let Some(rows) = &mut self.rows {
            rows.push(Ticks::added_at(now).by_ref());
        }
    }

    /// [`enter_new`](Self::enter_new) for several rows, the last ones.
    pub fn enter_all_new(&mut self, rows: Range<usize>, now: Tick) {
        if rows.is_empty() {
            return;
        }
        if let Some(blocks) = &mut self.blocks {
            // The first may share its block with older rows, whose newest ticks
            // are now these.
            blocks.truncate(rows.start / BLOCK_ROWS);
            blocks.resize_with(rows.end.div_ceil(BLOCK_ROWS), || Ticks::added_at(now));
        }
        if let Some(ticks) = &mut self.rows {
            ticks.extend_to(rows.end, now);
        }
    }

    /// Records that something with `ticks` now occupies `row`. With ticks by
    /// row, that is the last.
    #[inline]
    pub fn enter(&mut self, row: usize, ticks: TicksRef<'_>) {
        if let Some(blocks) = &mut self.blocks {
            let block = row / BLOCK_ROWS;
            if block >= blocks.len() {
                blocks.resize_with(block + 1, Ticks::default);
            }
            blocks[block].merge(ticks);
        }
        if let Some(rows) = &mut self.rows {
            debug_assert_eq!(rows.added.len(), row, "rows are entered in order");
            rows.push(ticks);
        }
    }

    /// Forgets `row` and has the last row, `last`, take its place, whose
    /// history must not be lost with its block.
    #[inline]
    pub fn swap_remove(&mut self, row: usize, last: usize) {
        if let Some(blocks) = &mut self.blocks {
            let (to, from) = (row / BLOCK_ROWS, last / BLOCK_ROWS);
            if to != from {
                let (head, tail) = blocks.split_at_mut(from);
                let rows = self.rows.as_ref();
                head[to].merge(rows.map_or_else(|| tail[0].by_ref(), |rows| rows.get(last)));
            }
            if last.is_multiple_of(BLOCK_ROWS) {
                blocks.truncate(from);
            }
        }
        if let Some(rows) = &mut self.rows {
            rows.swap_remove(row);
        }
    }

    /// Gives back what is not needed for `rows` rows.
    pub fn shrink_to(&mut self, rows: usize) {
        if let Some(blocks) = &mut self.blocks {
            blocks.truncate(rows.div_ceil(BLOCK_ROWS));
            blocks.shrink_to_fit();
        }
        if let Some(rows) = &mut self.rows {
            rows.shrink_to_fit();
        }
    }
}

/// A [`History`] to look up, and to record writes in.
#[derive(Copy, Clone, Default)]
pub struct Changes<'w> {
    /// Empty where neighbours have nothing in common, as in sparse sets.
    pub blocks: &'w [Ticks],
    /// The ticks of every row, if they are kept.
    pub rows: Option<&'w RowTicks>,
}

impl<'w> Changes<'w> {
    /// The most precise ticks known for `row`: its own, or its block's.
    #[inline]
    pub fn ticks(self, row: usize) -> TicksRef<'w> {
        self.rows.map_or_else(
            || self.blocks[row / BLOCK_ROWS].by_ref(),
            |rows| rows.get(row),
        )
    }

    /// Where a write to `row` is recorded.
    #[inline]
    pub fn stamp(self, row: usize, run: Run) -> Stamp<'w> {
        Stamp {
            own: self.ticks(row),
            block: self.rows.and_then(|_| self.block(row)),
            run,
        }
    }

    /// Records that `row` was written at `tick`.
    #[inline]
    pub fn write(self, row: usize, tick: Tick) {
        if let Some(block) = self.block(row) {
            block.raise(tick);
        }
        if let Some(rows) = self.rows {
            rows.changed[row].set(tick);
        }
    }

    /// Records in its block that `row` may be written at `tick`. Its neighbours
    /// may be written by others at the same time.
    #[inline]
    pub fn touch_row(self, row: usize, tick: Tick) {
        self.blocks[row / BLOCK_ROWS].changed.raise(tick);
    }

    /// Records in their blocks that `rows`, of which there are some, may be
    /// written at `tick`, while nobody else writes to any row of those blocks.
    #[inline]
    pub fn touch_span(self, rows: Range<usize>, tick: Tick) {
        debug_assert!(!rows.is_empty(), "nothing is not written");
        for block in &self.blocks[rows.start / BLOCK_ROWS..rows.end.div_ceil(BLOCK_ROWS)] {
            block.changed.set(tick);
        }
    }

    #[inline]
    fn block(self, row: usize) -> Option<&'w AtomicTick> {
        Some(&self.blocks.get(row / BLOCK_ROWS)?.changed)
    }
}

/// Where a value is, and what is known about its changes.
pub struct Place<'w> {
    /// Dangling for types without data.
    pub value: *mut u8,
    pub row: usize,
    pub changes: Changes<'w>,
}
