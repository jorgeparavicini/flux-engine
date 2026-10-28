//! One memory pool's bookkeeping: fixed-size blocks, each suballocated by its
//! own [`Tlsf`]. Generic over what backs a block, so it runs without Vulkan.

use crate::memory::tlsf::{Tlsf, TlsfAllocation, TlsfStats};

/// A range handed out by [`Pool::alloc`]: which block, and where inside it.
#[derive(Debug)]
pub struct PoolAllocation {
    pub block: usize,
    pub range: TlsfAllocation,
}

/// Usage summed over one or more blocks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub blocks: usize,
    pub capacity: u64,
    pub used: u64,
    pub free: u64,
    /// The largest single free range: the biggest request (before
    /// alignment) that can be served without adding a block.
    pub largest_free: u64,
    pub allocations: usize,
}

impl PoolStats {
    /// How much of the free space lies outside the largest free range, in
    /// percent: 0 while all free space is one run, approaching 100 as it
    /// scatters into fragments too small to serve large requests.
    #[must_use]
    pub const fn fragmentation_percent(&self) -> u64 {
        match self.largest_free.saturating_mul(100).checked_div(self.free) {
            Some(largest_share) => 100 - largest_share,
            None => 0,
        }
    }

    /// Both summaries combined, as for totals across blocks or pools.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            blocks: self.blocks + other.blocks,
            capacity: self.capacity + other.capacity,
            used: self.used + other.used,
            free: self.free + other.free,
            largest_free: self.largest_free.max(other.largest_free),
            allocations: self.allocations + other.allocations,
        }
    }
}

impl From<TlsfStats> for PoolStats {
    fn from(stats: TlsfStats) -> Self {
        Self {
            blocks: 1,
            capacity: stats.capacity,
            used: stats.used,
            free: stats.free,
            largest_free: stats.largest_free,
            allocations: stats.allocations,
        }
    }
}

/// Fixed-size blocks served first-fit in block order. Released blocks leave
/// their slot empty, so the indices of live blocks never shift.
pub struct Pool<B> {
    block_size: u64,
    blocks: Vec<Option<PoolBlock<B>>>,
}

struct PoolBlock<B> {
    tlsf: Tlsf,
    /// Ranges handed out from this block and not yet freed.
    live: usize,
    backing: B,
}

impl<B> Pool<B> {
    #[must_use]
    pub const fn new(block_size: u64) -> Self {
        Self {
            block_size,
            blocks: Vec::new(),
        }
    }

    /// Serves `size` bytes from the first block that has room, or `None`
    /// when every block is too full and the caller should add one.
    pub fn alloc(&mut self, size: u64, alignment: u64) -> Option<PoolAllocation> {
        self.blocks
            .iter_mut()
            .enumerate()
            .find_map(|(index, slot)| {
                let block = slot.as_mut()?;
                let range = block.tlsf.alloc(size, alignment)?;
                block.live += 1;
                Some(PoolAllocation {
                    block: index,
                    range,
                })
            })
    }

    /// Adds an empty block backed by `backing` and returns its index,
    /// reusing a released slot before growing.
    pub fn add_block(&mut self, backing: B) -> usize {
        let block = Some(PoolBlock {
            tlsf: Tlsf::new(self.block_size),
            live: 0,
            backing,
        });

        if let Some(index) = self.blocks.iter().position(Option::is_none) {
            self.blocks[index] = block;
            index
        } else {
            self.blocks.push(block);
            self.blocks.len() - 1
        }
    }

    /// What backs block `block`.
    ///
    /// # Panics
    ///
    /// Panics when `block` is not a live block.
    #[must_use]
    pub fn backing(&self, block: usize) -> &B {
        &self.blocks[block]
            .as_ref()
            .unwrap_or_else(|| panic!("block {block} was released"))
            .backing
    }

    /// Returns a range. When that empties its block while another empty
    /// block is already kept, the block is released and its backing
    /// returned for the caller to destroy. One empty block stays as a
    /// cushion, so a pool hovering at a block boundary does not allocate
    /// and free device memory every frame.
    ///
    /// # Panics
    ///
    /// Panics when the allocation's block was already released.
    pub fn free(&mut self, allocation: PoolAllocation) -> Option<B> {
        let index = allocation.block;
        let block = self.blocks[index]
            .as_mut()
            .unwrap_or_else(|| panic!("freeing into released block {index}"));
        block.tlsf.free(allocation.range);
        block.live -= 1;
        if block.live > 0 {
            return None;
        }

        let another_empty = self.blocks.iter().enumerate().any(|(other, slot)| {
            other != index && slot.as_ref().is_some_and(|block| block.live == 0)
        });
        if !another_empty {
            return None;
        }

        self.blocks[index].take().map(|block| block.backing)
    }

    /// Usage across every live block, computed on demand.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        self.blocks
            .iter()
            .flatten()
            .map(|block| PoolStats::from(block.tlsf.stats()))
            .fold(PoolStats::default(), PoolStats::merge)
    }

    /// Live blocks.
    #[must_use]
    pub fn block_count(&self) -> usize {
        self.blocks.iter().filter(|slot| slot.is_some()).count()
    }

    /// Releases every block and hands back their backings, for teardown.
    pub fn drain(&mut self) -> Vec<B> {
        self.blocks
            .iter_mut()
            .filter_map(|slot| slot.take().map(|block| block.backing))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 1024;

    #[test]
    fn an_empty_pool_asks_for_a_block() {
        let mut pool = Pool::<u32>::new(BLOCK);
        assert!(pool.alloc(64, 1).is_none());
        assert_eq!(pool.block_count(), 0);
    }

    #[test]
    fn blocks_fill_in_order() {
        let mut pool = Pool::new(BLOCK);
        assert_eq!(pool.add_block(10), 0);

        let first = pool.alloc(512, 1).expect("fits block 0");
        let second = pool.alloc(512, 1).expect("fills block 0");
        assert_eq!((first.block, second.block), (0, 0));
        assert!(pool.alloc(1, 1).is_none(), "block 0 is full");

        assert_eq!(pool.add_block(11), 1);
        let third = pool.alloc(256, 1).expect("fits block 1");
        assert_eq!(third.block, 1);
        assert_eq!(*pool.backing(1), 11);
    }

    #[test]
    fn the_only_empty_block_is_kept() {
        let mut pool = Pool::new(BLOCK);
        pool.add_block(10);
        let allocation = pool.alloc(64, 1).expect("fits");

        assert_eq!(
            pool.free(allocation),
            None,
            "the only empty block stays as a cushion"
        );
        assert_eq!(pool.block_count(), 1);
        assert_eq!(
            pool.alloc(64, 1).map(|allocation| allocation.block),
            Some(0),
            "served again without a new block"
        );
    }

    #[test]
    fn a_second_empty_block_is_released() {
        let mut pool = Pool::new(BLOCK);
        pool.add_block(10);
        pool.add_block(11);
        let first = pool.alloc(BLOCK, 1).expect("fills block 0");
        let second = pool.alloc(BLOCK, 1).expect("fills block 1");
        assert_eq!((first.block, second.block), (0, 1));

        assert_eq!(pool.free(first), None, "block 0 becomes the cushion");
        assert_eq!(
            pool.free(second),
            Some(11),
            "block 1 empties while block 0 already cushions"
        );
        assert_eq!(pool.block_count(), 1);
    }

    #[test]
    fn released_slots_are_reused() {
        let mut pool = Pool::new(BLOCK);
        pool.add_block(10);
        pool.add_block(11);
        let first = pool.alloc(BLOCK, 1).expect("fills block 0");
        let second = pool.alloc(BLOCK, 1).expect("fills block 1");
        pool.free(first);
        pool.free(second);

        assert_eq!(pool.add_block(12), 1, "slot 1 was released");
        assert_eq!(*pool.backing(1), 12);
    }

    #[test]
    fn stats_sum_blocks_and_measure_fragmentation() {
        let mut pool = Pool::new(BLOCK);
        assert_eq!(pool.stats(), PoolStats::default(), "an empty pool");

        pool.add_block(10);
        let mut quarters: Vec<_> = (0..4)
            .map(|_| pool.alloc(BLOCK / 4, 1).expect("a quarter fits"))
            .collect();
        let last = quarters.pop().expect("four quarters");
        let third = quarters.pop().expect("four quarters");
        let second = quarters.pop().expect("four quarters");
        let first = quarters.pop().expect("four quarters");

        pool.free(first);
        pool.free(third);
        let stats = pool.stats();
        assert_eq!(
            (stats.blocks, stats.used, stats.free, stats.allocations),
            (1, BLOCK / 2, BLOCK / 2, 2)
        );
        assert_eq!(stats.largest_free, BLOCK / 4);
        assert_eq!(
            stats.fragmentation_percent(),
            50,
            "half the free space is outside the largest run"
        );

        pool.free(second);
        let stats = pool.stats();
        assert_eq!(stats.largest_free, 3 * BLOCK / 4, "three quarters merged");
        assert_eq!(stats.fragmentation_percent(), 0);

        pool.add_block(11);
        let stats = pool.stats();
        assert_eq!((stats.blocks, stats.capacity), (2, 2 * BLOCK));
        assert_eq!(stats.largest_free, BLOCK, "the fresh block is all free");
        pool.free(last);
    }

    #[test]
    fn drain_returns_every_backing() {
        let mut pool = Pool::new(BLOCK);
        pool.add_block(10);
        pool.add_block(11);
        let _live = pool.alloc(64, 1).expect("fits");

        let mut backings = pool.drain();
        backings.sort_unstable();
        assert_eq!(backings, vec![10, 11]);
        assert_eq!(pool.block_count(), 0);
    }
}
