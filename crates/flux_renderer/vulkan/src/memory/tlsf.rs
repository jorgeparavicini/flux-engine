//! Two-level segregated fit (TLSF) over one contiguous range of offsets: the
//! suballocation core. It hands out offset ranges inside a block of a given
//! capacity and knows nothing about Vulkan; the GPU allocator maps each
//! instance onto one `vk::DeviceMemory` block.
//!
//! Free blocks are filed into size classes: the first level is the size's
//! highest set bit, the second level splits each power-of-two range into
//! [`SL_COUNT`] equal classes. Two bitmaps record which classes hold free
//! blocks, so finding a fitting class is a couple of bit scans: O(1),
//! independent of how many blocks exist.

/// Second-level classes per first level, as a power of two.
pub const SL_LOG2: u32 = 5;
/// Second-level classes per first level.
pub const SL_COUNT: usize = 1 << SL_LOG2;
/// First-level classes: one per bit of a `u64` size.
pub const FL_COUNT: usize = 64;

/// The size class a free block of `size` bytes is filed under, rounding
/// down: `(first level, second level)`.
///
/// Sizes below [`SL_COUNT`] each get an exact class at first level 0. Larger
/// sizes file under their highest set bit, with the `SL_LOG2` bits right
/// below it as the second level.
///
/// # Panics
///
/// Panics when `size` is zero; no class holds empty blocks.
#[must_use]
pub fn mapping(size: u64) -> (usize, usize) {
    assert!(size > 0, "no size class holds empty blocks");
    if size < SL_COUNT as u64 {
        return (0, class_index(size));
    }

    let fl = size.ilog2();
    let sl = (size ^ (1 << fl)) >> (fl - SL_LOG2);
    (fl as usize, class_index(sl))
}

/// The first size class whose every block can hold `size` bytes: rounds
/// up to the next class start, which can carry into the next first level.
///
/// # Panics
///
/// Panics when `size` is zero.
#[must_use]
pub fn mapping_search(size: u64) -> (usize, usize) {
    assert!(size > 0, "no size class holds empty blocks");
    if size < SL_COUNT as u64 {
        return (0, class_index(size));
    }

    let class_width = 1 << (size.ilog2() - SL_LOG2);
    mapping(size + class_width - 1)
}

/// A second-level index, always below [`SL_COUNT`], as an array index.
fn class_index(value: u64) -> usize {
    usize::try_from(value).expect("second-level indices are below SL_COUNT")
}

/// The smallest size filed under class `(fl, sl)`: the inverse of
/// [`mapping`] at class boundaries.
#[cfg(test)]
const fn class_start(fl: usize, sl: usize) -> u64 {
    if fl == 0 {
        return sl as u64;
    }

    (1 << fl) | ((sl as u64) << (fl - SL_LOG2 as usize))
}

/// A live range handed out by [`Tlsf::alloc`]. Not `Clone`: returning it
/// through [`Tlsf::free`] consumes it, so a range cannot be freed twice.
#[derive(Debug, PartialEq, Eq)]
pub struct TlsfAllocation {
    /// Start of the range, aligned as requested.
    pub offset: u64,
    /// Exactly the requested size.
    pub size: u64,
    block: BlockId,
}

/// Index of a block's record inside the allocator, for O(1) free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockId(u32);

/// A snapshot of how the capacity is split up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsfStats {
    pub capacity: u64,
    pub used: u64,
    pub free: u64,
    /// Size of the largest single free block: the biggest request that can
    /// still be served (before alignment).
    pub largest_free: u64,
    pub free_blocks: usize,
    pub allocations: usize,
}

/// One contiguous range of offsets, free or handed out.
#[derive(Debug, Clone, Copy)]
struct Block {
    offset: u64,
    size: u64,
    is_free: bool,
    /// The blocks directly before and after this one in offset order.
    prev_phys: Option<BlockId>,
    next_phys: Option<BlockId>,
    /// Neighbors within this block's free list; `None` while in use.
    prev_free: Option<BlockId>,
    next_free: Option<BlockId>,
}

/// TLSF over `capacity` bytes of offsets.
///
/// Every block, free or used, is a record in one arena, chained to its
/// physical neighbors in offset order so freeing can coalesce in O(1).
/// Free blocks are additionally threaded through one doubly linked list per
/// size class.
pub struct Tlsf {
    capacity: u64,
    /// The block at offset 0, where every walk of the physical chain starts.
    first: BlockId,
    blocks: Vec<Block>,
    /// Records of blocks merged away, reused before the arena grows.
    unused: Vec<BlockId>,
    /// Bit `fl` is set while any class in first level `fl` has a free block.
    fl_bitmap: u64,
    /// Bit `sl` of entry `fl` is set while class `(fl, sl)` has a free block.
    sl_bitmaps: [u32; FL_COUNT],
    free_heads: [[Option<BlockId>; SL_COUNT]; FL_COUNT],
}

impl Tlsf {
    /// One free block spanning the whole capacity.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is zero.
    #[must_use]
    pub fn new(capacity: u64) -> Self {
        assert!(capacity > 0, "a TLSF allocator needs a non-empty range");
        let mut tlsf = Self {
            capacity,
            first: BlockId(0),
            blocks: Vec::new(),
            unused: Vec::new(),
            fl_bitmap: 0,
            sl_bitmaps: [0; FL_COUNT],
            free_heads: [[None; SL_COUNT]; FL_COUNT],
        };

        let id = tlsf.new_record(Block {
            offset: 0,
            size: capacity,
            is_free: false,
            prev_phys: None,
            next_phys: None,
            prev_free: None,
            next_free: None,
        });
        tlsf.insert_free(id);
        tlsf.first = id;
        tlsf
    }

    /// Hands out `size` bytes at an offset aligned to `alignment`, or `None`
    /// when no free block's class guarantees a fit.
    ///
    /// Good-fit, not best-fit: it searches the class that guarantees a fit,
    /// so it can fail while a block in the request's own, partially fitting
    /// class would have worked. That is the price of O(1) search.
    ///
    /// Searching for `size + alignment - 1` guarantees the found block can
    /// absorb the alignment padding; padding and the unused tail split off
    /// as free blocks of their own. Neither needs coalescing: the found
    /// block was free, so its physical neighbors are in use.
    ///
    /// # Panics
    ///
    /// Panics when `size` is zero or `alignment` is not a power of two.
    pub fn alloc(&mut self, size: u64, alignment: u64) -> Option<TlsfAllocation> {
        assert!(size > 0, "cannot allocate zero bytes");
        assert!(
            alignment.is_power_of_two(),
            "alignment {alignment} is not a power of two"
        );

        let search_size = size.checked_add(alignment - 1)?;
        if search_size > self.capacity {
            return None;
        }
        let (fl, sl) = mapping_search(search_size);
        let (fl, sl) = self.find_free_class(fl, sl)?;

        let id = self.free_heads[fl][sl].expect("bitmap bit set for an empty class");
        self.remove_free(id);

        let block = self.blocks[id.0 as usize];
        let aligned = block.offset.next_multiple_of(alignment);

        let allocation = if aligned > block.offset {
            let allocation = self.split(id, aligned);
            self.insert_free(id);
            allocation
        } else {
            id
        };

        if aligned + size < block.offset + block.size {
            let tail = self.split(allocation, aligned + size);
            self.insert_free(tail);
        }

        Some(TlsfAllocation {
            offset: aligned,
            size,
            block: allocation,
        })
    }

    /// Returns a range, merging it with free physical neighbors so free
    /// space never stays split along an old boundary.
    ///
    /// # Panics
    ///
    /// Panics when `allocation` was not handed out by this allocator.
    pub fn free(&mut self, allocation: TlsfAllocation) {
        let mut id = allocation.block;
        let block = self.blocks[id.0 as usize];
        assert!(
            !block.is_free && block.offset == allocation.offset,
            "{allocation:?} does not belong to this allocator"
        );

        if let Some(next) = block.next_phys
            && self.blocks[next.0 as usize].is_free
        {
            self.remove_free(next);
            self.absorb_next(id);
        }

        // Merging into the previous block keeps the lower record alive, so
        // `first` always stays valid.
        if let Some(prev) = block.prev_phys
            && self.blocks[prev.0 as usize].is_free
        {
            self.remove_free(prev);
            self.absorb_next(prev);
            id = prev;
        }

        self.insert_free(id);
    }

    /// Current usage, computed on demand.
    #[must_use]
    pub fn stats(&self) -> TlsfStats {
        let mut allocations = 0;
        let mut used = 0;
        let mut free = 0;
        let mut largest_free = 0;
        let mut free_blocks = 0;

        let mut current = Some(self.first);
        while let Some(id) = current {
            let block = self.blocks[id.0 as usize];

            if block.is_free {
                free += block.size;
                free_blocks += 1;
                largest_free = largest_free.max(block.size);
            } else {
                used += block.size;
                allocations += 1;
            }
            current = block.next_phys;
        }

        TlsfStats {
            capacity: self.capacity,
            allocations,
            used,
            free,
            largest_free,
            free_blocks,
        }
    }

    /// Walks every internal structure and panics on the first broken
    /// invariant: the physical chain tiles the capacity with no gaps or
    /// overlaps, no two free blocks are physical neighbors, every free block
    /// sits in exactly the list [`mapping`] names, and a bitmap bit is set
    /// exactly when its list is non-empty.
    #[cfg(test)]
    pub(crate) fn assert_consistent(&self) {
        // The walks below are bounded by the record count, so a cycle in the
        // links fails loudly instead of hanging the test.
        let record_limit = self.blocks.len();

        let mut expected_offset = 0;
        let mut previous: Option<(BlockId, Block)> = None;
        let mut chain_blocks = 0;
        let mut free_blocks = 0;

        let mut current = Some(self.first);
        while let Some(id) = current {
            chain_blocks += 1;
            assert!(
                chain_blocks <= record_limit,
                "the physical chain loops back on itself at {id:?}"
            );

            let block = self.blocks[id.0 as usize];
            assert!(block.size > 0, "{id:?} is empty");
            assert_eq!(
                block.offset, expected_offset,
                "gap or overlap before {id:?}"
            );
            assert_eq!(
                block.prev_phys,
                previous.map(|(previous_id, _)| previous_id),
                "{id:?} links back to the wrong physical neighbor"
            );
            if let Some((previous_id, previous_block)) = previous {
                assert!(
                    !(block.is_free && previous_block.is_free),
                    "free neighbors {previous_id:?} and {id:?} were not coalesced"
                );
            }

            if block.is_free {
                free_blocks += 1;
            }
            expected_offset += block.size;
            previous = Some((id, block));
            current = block.next_phys;
        }

        assert_eq!(
            expected_offset, self.capacity,
            "the chain does not end at the capacity"
        );
        assert_eq!(
            chain_blocks + self.unused.len(),
            self.blocks.len(),
            "block records leaked: neither in the chain nor recycled"
        );

        let mut listed_free = 0;
        for fl in 0..FL_COUNT {
            for sl in 0..SL_COUNT {
                let head = self.free_heads[fl][sl];
                let bit_set = self.sl_bitmaps[fl] & (1 << sl) != 0;
                assert_eq!(
                    bit_set,
                    head.is_some(),
                    "second-level bit for class ({fl}, {sl}) disagrees with its list"
                );

                let mut previous_free = None;
                let mut current = head;
                while let Some(id) = current {
                    listed_free += 1;
                    assert!(
                        listed_free <= record_limit,
                        "free list ({fl}, {sl}) loops back on itself at {id:?}"
                    );

                    let block = self.blocks[id.0 as usize];
                    assert!(block.is_free, "{id:?} is in a free list but marked used");
                    assert_eq!(
                        mapping(block.size),
                        (fl, sl),
                        "{id:?} of size {} is filed under the wrong class",
                        block.size
                    );
                    assert_eq!(
                        block.prev_free, previous_free,
                        "{id:?} links back to the wrong free-list neighbor"
                    );

                    previous_free = Some(id);
                    current = block.next_free;
                }
            }

            let level_bit_set = self.fl_bitmap & (1 << fl) != 0;
            assert_eq!(
                level_bit_set,
                self.sl_bitmaps[fl] != 0,
                "first-level bit for level {fl} disagrees with its classes"
            );
        }

        assert_eq!(
            listed_free, free_blocks,
            "free blocks in the chain and in the free lists differ"
        );
    }

    /// The first non-empty class at or after `(fl, sl)`: the rest of level
    /// `fl` from `sl` up, else the lowest class of the next non-empty level.
    fn find_free_class(&self, fl: usize, sl: usize) -> Option<(usize, usize)> {
        if let Some(sl) = next_bit_set(u64::from(self.sl_bitmaps[fl]), sl) {
            return Some((fl, sl));
        }

        let fl = next_bit_set(self.fl_bitmap, fl + 1)?;
        Some((fl, self.sl_bitmaps[fl].trailing_zeros() as usize))
    }

    /// Stores `block`, reusing a recycled record when one is available.
    fn new_record(&mut self, block: Block) -> BlockId {
        if let Some(id) = self.unused.pop() {
            self.blocks[id.0 as usize] = block;
            return id;
        }

        let id = BlockId(u32::try_from(self.blocks.len()).expect("more than u32::MAX blocks"));
        self.blocks.push(block);
        id
    }

    /// Marks `id` free and files it at the head of its size class's list.
    fn insert_free(&mut self, id: BlockId) {
        let block = &mut self.blocks[id.0 as usize];
        let (fl, sl) = mapping(block.size);
        let old_head = self.free_heads[fl][sl];

        block.next_free = old_head;
        block.prev_free = None;
        block.is_free = true;

        if let Some(old_head) = old_head {
            self.blocks[old_head.0 as usize].prev_free = Some(id);
        }

        self.free_heads[fl][sl] = Some(id);
        self.fl_bitmap |= 1 << fl;
        self.sl_bitmaps[fl] |= 1 << sl;
    }

    /// Unlinks `id` from its size class's list and marks it used. Must run
    /// before the block's size changes, since the size names the list.
    fn remove_free(&mut self, id: BlockId) {
        let block = self.blocks[id.0 as usize];
        let (fl, sl) = mapping(block.size);

        if let Some(prev_free) = block.prev_free {
            self.blocks[prev_free.0 as usize].next_free = block.next_free;
        } else {
            self.free_heads[fl][sl] = block.next_free;
        }

        if let Some(next_free) = block.next_free {
            self.blocks[next_free.0 as usize].prev_free = block.prev_free;
        }

        if self.free_heads[fl][sl].is_none() {
            self.sl_bitmaps[fl] &= !(1 << sl);
            if self.sl_bitmaps[fl] == 0 {
                self.fl_bitmap &= !(1 << fl);
            }
        }

        let block = &mut self.blocks[id.0 as usize];
        block.next_free = None;
        block.prev_free = None;
        block.is_free = false;
    }

    /// Merges `id`'s next physical neighbor into it and recycles the
    /// neighbor's record; the inverse of [`Self::split`]. Neither block may
    /// be in a free list, since `id`'s size changes.
    fn absorb_next(&mut self, id: BlockId) {
        let next_id = self.blocks[id.0 as usize]
            .next_phys
            .expect("absorb_next needs a next neighbor");
        let next = self.blocks[next_id.0 as usize];

        let block = &mut self.blocks[id.0 as usize];
        block.size += next.size;
        block.next_phys = next.next_phys;

        if let Some(after) = next.next_phys {
            self.blocks[after.0 as usize].prev_phys = Some(id);
        }
        self.unused.push(next_id);
    }

    /// Cuts `id` in two at offset `at`: `id` keeps the front, and the
    /// returned new block holds the back, linked in right after it. Neither
    /// half is filed; the block must not be in a free list, since its size
    /// changes.
    fn split(&mut self, id: BlockId, at: u64) -> BlockId {
        let block = self.blocks[id.0 as usize];
        let end = block.offset + block.size;
        assert!(
            block.offset < at && at < end,
            "split at {at} outside {id:?}'s interior {}..{end}",
            block.offset
        );

        let back = self.new_record(Block {
            offset: at,
            size: end - at,
            is_free: false,
            prev_phys: Some(id),
            next_phys: block.next_phys,
            prev_free: None,
            next_free: None,
        });

        if let Some(next) = block.next_phys {
            self.blocks[next.0 as usize].prev_phys = Some(back);
        }

        let front = &mut self.blocks[id.0 as usize];
        front.size = at - block.offset;
        front.next_phys = Some(back);

        back
    }
}

#[inline]
/// The index of the lowest set bit of `bits` at or above `from`.
const fn next_bit_set(bits: u64, from: usize) -> Option<usize> {
    if from >= u64::BITS as usize {
        return None;
    }
    let masked = bits & (u64::MAX << from);
    if masked == 0 {
        None
    } else {
        Some(masked.trailing_zeros() as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn mapping_files_sizes_by_highest_bit_then_the_next_bits() {
        assert_eq!(mapping(1), (0, 1), "sizes below SL_COUNT live at level 0");
        assert_eq!(mapping(31), (0, 31), "one exact class per small size");
        assert_eq!(mapping(32), (5, 0));
        assert_eq!(mapping(33), (5, 1));
        assert_eq!(mapping(63), (5, 31));
        assert_eq!(mapping(64), (6, 0));
        assert_eq!(mapping(65), (6, 0), "classes at level 6 are 2 bytes wide");
        assert_eq!(mapping(66), (6, 1));
        assert_eq!(mapping((1 << 20) + (1 << 15)), (20, 1));
        assert_eq!(mapping(u64::MAX), (63, 31));
    }

    #[test]
    fn mapping_search_rounds_up_to_a_class_that_always_fits() {
        assert_eq!(mapping_search(64), (6, 0), "a class start is exact");
        assert_eq!(mapping_search(65), (6, 1), "rounds past the partial class");
        assert_eq!(
            mapping_search(127),
            (7, 0),
            "rounding can carry into the next first level"
        );
        assert_eq!(mapping_search(5), (0, 5), "small classes are exact");
        assert_eq!(
            mapping_search(31),
            (0, 31),
            "the last small class needs no rounding"
        );
    }

    #[test]
    fn class_start_inverts_both_mappings() {
        for size in (1..=100_000).chain([1 << 30, (1 << 40) + 12_345]) {
            let (fl, sl) = mapping(size);
            assert!(
                class_start(fl, sl) <= size,
                "{size} filed under a class starting above it"
            );
            let (fl, sl) = mapping_search(size);
            assert!(
                class_start(fl, sl) >= size,
                "search for {size} found a class that may not fit it"
            );
        }
    }

    #[test]
    fn a_new_allocator_is_one_free_block() {
        let tlsf = Tlsf::new(4096);
        tlsf.assert_consistent();
        assert_eq!(
            tlsf.stats(),
            TlsfStats {
                capacity: 4096,
                used: 0,
                free: 4096,
                largest_free: 4096,
                free_blocks: 1,
                allocations: 0,
            }
        );
    }

    #[test]
    fn exhaustion_returns_none() {
        let mut tlsf = Tlsf::new(1024);
        assert_eq!(tlsf.alloc(1025, 1), None, "larger than the capacity");
        let all = tlsf.alloc(1024, 1).expect("exactly the capacity fits");
        assert_eq!(all.offset, 0);
        assert_eq!(tlsf.alloc(1, 1), None, "nothing left");
        tlsf.assert_consistent();
    }

    #[test]
    fn alignment_padding_becomes_reusable_free_space() {
        let mut tlsf = Tlsf::new(4096);
        let byte = tlsf.alloc(1, 1).expect("one byte");
        assert_eq!(byte.offset, 0);

        let aligned = tlsf.alloc(256, 256).expect("aligned block");
        assert_eq!(aligned.offset, 256, "skips to the next 256-byte boundary");

        let small = tlsf.alloc(100, 1).expect("fits in the padding");
        assert_eq!(small.offset, 1, "served from the 255-byte padding gap");

        tlsf.assert_consistent();
        assert_eq!(tlsf.stats().used, 1 + 256 + 100);
    }

    #[test]
    fn freeing_coalesces_with_both_neighbors() {
        let mut tlsf = Tlsf::new(3072);
        let a = tlsf.alloc(1024, 1).expect("a");
        let b = tlsf.alloc(1024, 1).expect("b");
        let c = tlsf.alloc(1024, 1).expect("c");
        assert_eq!(tlsf.stats().free_blocks, 0);

        tlsf.free(a);
        tlsf.free(c);
        tlsf.assert_consistent();
        let stats = tlsf.stats();
        assert_eq!((stats.free_blocks, stats.largest_free), (2, 1024));

        tlsf.free(b);
        tlsf.assert_consistent();
        let stats = tlsf.stats();
        assert_eq!(
            (stats.free_blocks, stats.largest_free, stats.used),
            (1, 3072, 0),
            "the middle free merges all three"
        );
    }

    #[test]
    fn freed_space_is_reused() {
        let mut tlsf = Tlsf::new(4096);
        let first = tlsf.alloc(256, 1).expect("first");
        tlsf.free(first);
        let second = tlsf.alloc(256, 1).expect("second");
        assert_eq!(second.offset, 0);
    }

    #[test]
    fn checkerboard_fragmentation_blocks_large_requests_until_healed() {
        const CHUNK: u64 = 1024;
        let mut tlsf = Tlsf::new(64 * CHUNK);
        let chunks: Vec<_> = (0..64)
            .map(|i| tlsf.alloc(CHUNK, 1).unwrap_or_else(|| panic!("chunk {i}")))
            .collect();

        let (even, odd): (Vec<_>, Vec<_>) = chunks
            .into_iter()
            .enumerate()
            .partition(|(i, _)| i % 2 == 0);
        for (_, chunk) in even {
            tlsf.free(chunk);
        }
        tlsf.assert_consistent();
        let stats = tlsf.stats();
        assert_eq!(stats.free, 32 * CHUNK);
        assert_eq!(
            (stats.free_blocks, stats.largest_free),
            (32, CHUNK),
            "half the space free, none of it contiguous"
        );
        assert_eq!(tlsf.alloc(2 * CHUNK, 1), None);

        for (_, chunk) in odd {
            tlsf.free(chunk);
        }
        tlsf.assert_consistent();
        let stats = tlsf.stats();
        assert_eq!((stats.free_blocks, stats.largest_free), (1, 64 * CHUNK));
    }

    #[test]
    #[should_panic(expected = "power of two")]
    fn alignment_must_be_a_power_of_two() {
        let mut tlsf = Tlsf::new(4096);
        let _ = tlsf.alloc(16, 3);
    }

    const CAPACITY: u64 = 64 * 1024;

    #[derive(Debug, Clone)]
    enum Op {
        Alloc { size: u64, align_log2: u32 },
        Free(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (1..=4096_u64, 0..=8_u32).prop_map(|(size, align_log2)| Op::Alloc { size, align_log2 }),
            any::<usize>().prop_map(Op::Free),
        ]
    }

    proptest! {
        #[test]
        fn random_sequences_keep_every_invariant(ops in prop::collection::vec(op(), 1..200)) {
            let mut tlsf = Tlsf::new(CAPACITY);
            let mut live: Vec<TlsfAllocation> = Vec::new();

            for op in ops {
                match op {
                    Op::Alloc { size, align_log2 } => {
                        let alignment = 1 << align_log2;
                        if let Some(allocation) = tlsf.alloc(size, alignment) {
                            prop_assert_eq!(allocation.offset % alignment, 0);
                            prop_assert_eq!(allocation.size, size);
                            prop_assert!(allocation.offset + allocation.size <= CAPACITY);
                            live.push(allocation);
                        }
                    }
                    Op::Free(index) => {
                        if !live.is_empty() {
                            let allocation = live.swap_remove(index % live.len());
                            tlsf.free(allocation);
                        }
                    }
                }

                tlsf.assert_consistent();

                let mut spans: Vec<_> = live
                    .iter()
                    .map(|allocation| (allocation.offset, allocation.offset + allocation.size))
                    .collect();
                spans.sort_unstable();
                for pair in spans.windows(2) {
                    prop_assert!(pair[0].1 <= pair[1].0, "live ranges overlap: {:?}", pair);
                }

                let stats = tlsf.stats();
                prop_assert_eq!(stats.used, live.iter().map(|allocation| allocation.size).sum::<u64>());
                prop_assert_eq!(stats.used + stats.free, CAPACITY);
                prop_assert_eq!(stats.allocations, live.len());
            }

            for allocation in live {
                tlsf.free(allocation);
            }
            let stats = tlsf.stats();
            prop_assert_eq!((stats.free_blocks, stats.largest_free), (1, CAPACITY));
        }
    }
}
