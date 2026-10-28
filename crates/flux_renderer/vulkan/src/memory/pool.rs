//! One memory pool's bookkeeping: fixed-size blocks, each suballocated by its
//! own [`Tlsf`]. Generic over what backs a block, so it runs without Vulkan.

use crate::memory::tlsf::{Tlsf, TlsfAllocation};

/// A range handed out by [`Pool::alloc`]: which block, and where inside it.
#[derive(Debug)]
pub struct PoolAllocation {
    pub block: usize,
    pub range: TlsfAllocation,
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
