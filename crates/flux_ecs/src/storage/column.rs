//! One component's values for the rows of a table, type-erased.

use super::history::{History, Place};
use crate::component::{ComponentInfo, Home};
use std::alloc::{Layout, handle_alloc_error};
use std::ptr::NonNull;

/// A growable array of values of one erased type, with their change ticks.
///
/// The owning table tracks how many rows are initialised and how many fit;
/// every method takes a row the caller knows to be within capacity.
pub struct Column {
    data: NonNull<u8>,
    item: Layout,
    drop: Option<unsafe fn(*mut u8, usize)>,
    pub history: History,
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
            // Neighbours in a sparse set have nothing in common.
            history: History::new(info.home != Home::Set, info.track_rows),
        }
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

    /// The value at `row`, along with its changes.
    ///
    /// # Safety
    ///
    /// As for [`ptr`](Self::ptr).
    #[inline]
    pub unsafe fn place(&self, row: usize) -> Place<'_> {
        Place {
            // SAFETY: passed on from the caller.
            value: unsafe { self.ptr(row) },
            row,
            changes: self.history.changes(),
        }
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
        self.history.swap_remove(row, last);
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
        let ticks = source.history.changes().ticks(source_row);
        self.history.enter(row, ticks);
    }
}
