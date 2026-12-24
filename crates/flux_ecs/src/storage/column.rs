//! One component's values for the rows of a table, type-erased.

use crate::component::{ComponentInfo, Home};
use crate::tick::{RowTicks, Run, Stamp, Tick, Ticks, TicksRef};
use std::alloc::{Layout, handle_alloc_error};
use std::ops::Range;
use std::ptr::NonNull;

/// Rows that share a pair of change ticks.
pub const BLOCK_ROWS: usize = 256;

/// A growable array of values of one erased type, with their change ticks.
///
/// The owning table tracks how many rows are initialised and how many fit;
/// every method takes a row the caller knows to be within capacity.
pub struct Column {
    data: NonNull<u8>,
    item: Layout,
    drop: Option<unsafe fn(*mut u8, usize)>,
    /// One entry per started block: the newest ticks of its rows.
    blocks: Vec<Ticks>,
    /// False in sparse sets, where neighbours have nothing in common and
    /// everyone goes by the ticks of rows.
    has_blocks: bool,
    /// One entry per row, for components that track rows.
    rows: Option<RowTicks>,
}

// SAFETY: the values are `Send + Sync`, which `Component` requires, and a
// shared column only gives out raw pointers to them.
unsafe impl Send for Column {}
// SAFETY: as above.
unsafe impl Sync for Column {}

impl Column {
    pub fn new(info: &ComponentInfo) -> Self {
        Self {
            data: info.layout.dangling_ptr(),
            item: info.layout,
            drop: info.drop,
            blocks: Vec::new(),
            has_blocks: info.home != Home::Set,
            rows: info.track_rows.then(RowTicks::default),
        }
    }

    /// A column of a type without data, which only has ticks.
    pub const fn without_values(layout: Layout) -> Self {
        assert!(layout.size() == 0, "there would be values");
        Self {
            data: layout.dangling_ptr(),
            item: layout,
            drop: None,
            blocks: Vec::new(),
            has_blocks: true,
            rows: None,
        }
    }

    pub const fn layout(&self) -> Layout {
        self.item
    }

    /// Records in the block of `row`, if necessary a new one, that something
    /// with `ticks` is there. Only for columns
    /// [`without_values`](Self::without_values).
    #[inline]
    pub fn note(&mut self, row: usize, ticks: TicksRef<'_>) {
        let block = row / BLOCK_ROWS;
        if block >= self.blocks.len() {
            self.blocks.resize_with(block + 1, Ticks::default);
        }
        self.blocks[block].merge(ticks);
    }

    /// Gives back the ticks of blocks that start at `row` or later, for columns
    /// [`without_values`](Self::without_values).
    pub fn forget_rows_from(&mut self, row: usize) {
        self.blocks.truncate(row.div_ceil(BLOCK_ROWS));
        self.shrink_ticks();
    }

    /// The memory that `rows` values take, or `None` if that is too much.
    pub fn layout_for(&self, rows: usize) -> Option<Layout> {
        self.item.repeat(rows).ok().map(|(layout, _)| layout)
    }

    /// Moves the values to a new allocation.
    ///
    /// # Safety
    ///
    /// `capacity` is the number of rows there was room for so far, of which
    /// `len` are initialised. `layout` is [`layout_for`](Self::layout_for) at
    /// least that many.
    pub unsafe fn resize(&mut self, capacity: usize, len: usize, layout: Layout) {
        // Not `realloc`: remapping the pages of a large column measured
        // slower than copying it.
        let data = if layout.size() == 0 {
            self.item.dangling_ptr()
        } else {
            // SAFETY: the size is not zero.
            let data = unsafe { std::alloc::alloc(layout) };
            NonNull::new(data).unwrap_or_else(|| handle_alloc_error(layout))
        };
        // SAFETY: both allocations have room for `len` values, and the old one
        // was made here for `capacity`.
        unsafe {
            data.copy_from_nonoverlapping(self.data, len * self.item.size());
            self.release(capacity);
        }
        self.data = data;
    }

    /// Gives back the room for ticks of rows there are not.
    pub fn shrink_ticks(&mut self) {
        self.blocks.shrink_to_fit();
        if let Some(rows) = &mut self.rows {
            rows.shrink_to_fit();
        }
    }

    /// Releases the memory without dropping any value.
    ///
    /// # Safety
    ///
    /// `capacity` is what the column was last [resized](Self::resize) for, and
    /// its data is not used again.
    pub unsafe fn release(&mut self, capacity: usize) {
        if self.item.size() != 0 && capacity != 0 {
            let layout = self.layout_for(capacity).expect("was allocated");
            // SAFETY: the block was allocated by `resize` with this layout.
            unsafe { std::alloc::dealloc(self.data.as_ptr(), layout) };
        }
    }

    /// The value at `row`, or where it will be.
    ///
    /// # Safety
    ///
    /// `row` is within capacity.
    #[inline]
    pub const unsafe fn ptr(&self, row: usize) -> *mut u8 {
        // SAFETY: the offset stays inside the block; for zero-sized values it
        // is 0.
        unsafe { self.data.as_ptr().add(row * self.item.size()) }
    }

    /// The first value.
    #[inline]
    pub const fn base(&self) -> NonNull<u8> {
        self.data
    }

    pub const fn needs_drop(&self) -> bool {
        self.drop.is_some()
    }

    /// Drops `count` values from `row` on.
    ///
    /// # Safety
    ///
    /// They are initialised and never used again.
    pub unsafe fn drop_values(&self, row: usize, count: usize) {
        if let Some(drop) = self.drop {
            // SAFETY: guaranteed by the caller; `drop` is this type's.
            unsafe { drop(self.ptr(row), count) };
        }
    }

    /// Fills `row` from the last row, `last`. If the type needs dropping, the
    /// value that was at `row` ends up at `last`; otherwise it is forgotten.
    ///
    /// # Safety
    ///
    /// Both rows are initialised, or logically moved out of and not dropped
    /// afterwards.
    #[inline]
    pub unsafe fn swap_with_last(&mut self, row: usize, last: usize) {
        self.pull_ticks(row, last);
        if row == last {
            return;
        }
        // SAFETY: two distinct rows within capacity.
        unsafe {
            let (hole, tail) = (self.ptr(row), self.ptr(last));
            if self.needs_drop() {
                std::ptr::swap_nonoverlapping(hole, tail, self.item.size());
            } else {
                std::ptr::copy_nonoverlapping(tail, hole, self.item.size());
            }
        }
    }

    /// Copies the value and ticks of `source`'s row into this column's `row`,
    /// which takes ownership.
    ///
    /// # Safety
    ///
    /// Both columns hold the same component; `source_row` is initialised and
    /// not dropped afterwards; `row` is within capacity and uninitialised.
    #[inline]
    pub unsafe fn move_from(&mut self, row: usize, source: &Self, source_row: usize) {
        // SAFETY: different tables' allocations, each within capacity.
        unsafe {
            std::ptr::copy_nonoverlapping(source.ptr(source_row), self.ptr(row), self.item.size());
        }
        self.enter(row, source.ticks(source_row));
    }

    /// Records that a value added at `now`, the world's latest tick, occupies
    /// `row`.
    #[inline]
    pub fn enter_new(&mut self, row: usize, now: Tick) {
        if self.has_blocks {
            if row.is_multiple_of(BLOCK_ROWS) {
                self.blocks.push(Ticks::added_at(now));
            } else {
                self.blocks[row / BLOCK_ROWS] = Ticks::added_at(now);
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
        // The first may share its block with older rows, whose newest ticks
        // are now these.
        self.blocks.truncate(rows.start / BLOCK_ROWS);
        let blocks = rows.end.div_ceil(BLOCK_ROWS);
        self.blocks.resize_with(blocks, || Ticks::added_at(now));
        if let Some(ticks) = &mut self.rows {
            ticks.extend_to(rows.end, now);
        }
    }

    /// Records that a value with `ticks` now occupies `row`.
    #[inline]
    fn enter(&mut self, row: usize, ticks: TicksRef<'_>) {
        let block = row / BLOCK_ROWS;
        if block == self.blocks.len() {
            self.blocks.push(Ticks::default());
        }
        self.blocks[block].merge(ticks);
        if let Some(rows) = &mut self.rows {
            debug_assert_eq!(rows.added.len(), row, "rows are entered in order");
            rows.push(ticks);
        }
    }

    /// Records that the value at `row` was written at `tick`.
    pub fn set_changed(&self, row: usize, tick: Tick) {
        if self.has_blocks {
            self.blocks[row / BLOCK_ROWS].changed.set(tick);
        }
        if let Some(rows) = &self.rows {
            rows.changed[row].set(tick);
        }
    }

    /// Records that any of `rows`, of which there are some, may be written at
    /// `tick`.
    #[inline]
    pub fn set_blocks_changed(&self, rows: Range<usize>, tick: Tick) {
        debug_assert!(!rows.is_empty(), "nothing is not written");
        if rows.len() == 1 {
            self.blocks[rows.start / BLOCK_ROWS].changed.set(tick);
            return;
        }
        for block in &self.blocks[rows.start / BLOCK_ROWS..rows.end.div_ceil(BLOCK_ROWS)] {
            block.changed.set(tick);
        }
    }

    /// The most precise ticks known for `row`: its own, or its block's.
    #[inline]
    pub fn ticks(&self, row: usize) -> TicksRef<'_> {
        self.rows.as_ref().map_or_else(
            || self.blocks[row / BLOCK_ROWS].by_ref(),
            |rows| rows.get(row),
        )
    }

    pub fn blocks(&self) -> &[Ticks] {
        &self.blocks
    }

    /// The ticks of every row, if they are tracked.
    pub const fn rows(&self) -> Option<&RowTicks> {
        self.rows.as_ref()
    }

    /// Where a write to `row` is recorded.
    #[inline]
    pub fn stamp(&self, row: usize, run: Run) -> Stamp<'_> {
        Stamp {
            own: self.ticks(row),
            block: (self.rows.is_some() && self.has_blocks)
                .then(|| &self.blocks[row / BLOCK_ROWS].changed),
            run,
        }
    }

    /// Tick side of [`swap_with_last`](Self::swap_with_last): the last row's
    /// history must not be lost with its block.
    #[inline]
    fn pull_ticks(&mut self, row: usize, last: usize) {
        let (to, from) = (row / BLOCK_ROWS, last / BLOCK_ROWS);
        if to != from && self.has_blocks {
            let (head, tail) = self.blocks.split_at_mut(from);
            let rows = self.rows.as_ref();
            head[to].merge(rows.map_or_else(|| tail[0].by_ref(), |rows| rows.get(last)));
        }
        if last.is_multiple_of(BLOCK_ROWS) {
            self.blocks.truncate(from);
        }
        if let Some(rows) = &mut self.rows {
            rows.swap_remove(row);
        }
    }
}
