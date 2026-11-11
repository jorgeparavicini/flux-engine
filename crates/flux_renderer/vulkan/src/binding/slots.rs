//! Index allocation for bindless tables: hands out `u32` slots below a fixed
//! capacity and reuses released ones once the GPU is done with them.
//! Vulkan-free; the caller supplies frame slots.

use crate::resource::retire::RetireBins;

/// Hands out slot indices in `0..capacity`, preferring released slots over
/// fresh ones so the live range stays compact.
#[derive(Debug)]
pub struct SlotAllocator {
    capacity: u32,
    /// The lowest index never handed out; everything below it is either
    /// live or in `free`.
    next: u32,
    /// Released indices, reused last-in first-out.
    free: Vec<u32>,
}

impl SlotAllocator {
    #[must_use]
    pub const fn new(capacity: u32) -> Self {
        Self {
            capacity,
            next: 0,
            free: Vec::new(),
        }
    }

    /// A slot no one else holds, or `None` when all `capacity` slots are
    /// live.
    pub fn allocate(&mut self) -> Option<u32> {
        self.free.pop().or_else(|| {
            let slot = self.next;
            (slot < self.capacity).then(|| {
                self.next += 1;
                slot
            })
        })
    }

    /// Returns `slot` for reuse. The caller guarantees nothing can still
    /// read it (on the GPU, that means its frames have finished).
    ///
    /// # Panics
    ///
    /// Panics when `slot` was never handed out; releasing it is a caller
    /// bug that would corrupt the allocator. Debug builds also catch a slot
    /// released twice.
    pub fn release(&mut self, slot: u32) {
        assert!(slot < self.next, "slot {slot} was never handed out");
        // Linear in the free list, so debug builds only.
        debug_assert!(!self.free.contains(&slot), "slot {slot} released twice");
        self.free.push(slot);
    }

    /// Slots currently handed out.
    #[must_use]
    pub fn live(&self) -> u32 {
        let free =
            u32::try_from(self.free.len()).expect("the free list holds fewer than capacity slots");
        self.next - free
    }

    #[must_use]
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }
}

/// A [`SlotAllocator`] whose releases wait for the GPU: a retired slot is
/// reused only after the frame slot that retired it comes round again, so
/// frames still in flight never see a slot change under them.
#[derive(Debug)]
pub struct DeferredSlots {
    slots: SlotAllocator,
    retired: RetireBins<u32>,
}

impl DeferredSlots {
    #[must_use]
    pub fn new(capacity: u32, frames_in_flight: usize) -> Self {
        Self {
            slots: SlotAllocator::new(capacity),
            retired: RetireBins::new(frames_in_flight),
        }
    }

    /// See [`SlotAllocator::allocate`].
    pub fn allocate(&mut self) -> Option<u32> {
        self.slots.allocate()
    }

    /// Parks `slot` until the GPU provably finished every frame that could
    /// read it.
    pub fn retire(&mut self, slot: u32) {
        self.retired.retire(slot);
    }

    /// Called once per frame after `frame_slot`'s fence wait: releases the
    /// slots that wait proved unreachable.
    pub fn advance(&mut self, frame_slot: usize) {
        for slot in self.retired.advance(frame_slot) {
            self.slots.release(slot);
        }
    }

    /// Slots handed out and not yet released, including retired ones still
    /// waiting on the GPU.
    #[must_use]
    pub fn live(&self) -> u32 {
        self.slots.live()
    }

    #[must_use]
    pub const fn capacity(&self) -> u32 {
        self.slots.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_slots_are_handed_out_in_order() {
        let mut slots = SlotAllocator::new(4);
        assert_eq!(
            [slots.allocate(), slots.allocate(), slots.allocate()],
            [Some(0), Some(1), Some(2)]
        );
        assert_eq!(slots.live(), 3);
    }

    #[test]
    fn a_full_table_hands_out_nothing() {
        let mut slots = SlotAllocator::new(2);
        slots.allocate();
        slots.allocate();
        assert_eq!(slots.allocate(), None);
        assert_eq!(slots.live(), 2, "a failed allocation changes nothing");
    }

    #[test]
    fn released_slots_are_reused_before_fresh_ones() {
        let mut slots = SlotAllocator::new(8);
        for _ in 0..4 {
            slots.allocate();
        }
        slots.release(1);
        slots.release(3);
        assert_eq!(slots.live(), 2);
        assert_eq!(slots.allocate(), Some(3), "last released, first reused");
        assert_eq!(slots.allocate(), Some(1));
        assert_eq!(slots.allocate(), Some(4), "then fresh slots again");
    }

    #[test]
    fn a_released_slot_makes_a_full_table_usable_again() {
        let mut slots = SlotAllocator::new(1);
        assert_eq!(slots.allocate(), Some(0));
        assert_eq!(slots.allocate(), None);
        slots.release(0);
        assert_eq!(slots.allocate(), Some(0));
    }

    #[test]
    fn a_zero_capacity_table_is_always_full() {
        let mut slots = SlotAllocator::new(0);
        assert_eq!(slots.allocate(), None);
        assert_eq!(slots.capacity(), 0);
    }

    #[test]
    #[should_panic(expected = "never handed out")]
    fn releasing_a_slot_never_handed_out_is_a_caller_bug() {
        let mut slots = SlotAllocator::new(4);
        slots.allocate();
        slots.release(2);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "released twice")]
    fn releasing_a_slot_twice_is_a_caller_bug() {
        let mut slots = SlotAllocator::new(4);
        slots.allocate();
        slots.release(0);
        slots.release(0);
    }

    // ── DeferredSlots: reuse waits for the GPU ──────────────────────────────

    const FRAMES: usize = 2;

    #[test]
    fn a_retired_slot_is_not_reused_before_a_full_rotation() {
        let mut slots = DeferredSlots::new(1, FRAMES);
        slots.advance(0);
        assert_eq!(slots.allocate(), Some(0));
        slots.retire(0);
        slots.advance(1);
        assert_eq!(slots.allocate(), None, "frame 1 may still read slot 0");
        slots.advance(0);
        assert_eq!(slots.allocate(), None, "slot 0 was binned to frame 1");
        slots.advance(1);
        assert_eq!(
            slots.allocate(),
            Some(0),
            "frame 1's fence wait proved slot 0 unreachable"
        );
    }

    #[test]
    fn retired_slots_count_as_live_until_released() {
        let mut slots = DeferredSlots::new(4, FRAMES);
        slots.allocate();
        slots.allocate();
        slots.retire(1);
        assert_eq!(slots.live(), 2);
        slots.advance(0);
        slots.advance(1);
        slots.advance(0);
        assert_eq!(slots.live(), 1);
    }
}
