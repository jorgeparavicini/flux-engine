//! The renderer's allocator: device memory in large blocks, suballocated by
//! TLSF, one pool per memory type and resource layout. Requests of half a
//! block or more get dedicated memory instead, since a block could hold at
//! most one of them anyway.

use std::fmt;
use std::ptr::NonNull;

use ash::vk;
use log::{debug, warn};

use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::memory::allocator::{
    AllocRequest, Allocation, AllocationSource, GpuAllocator, ResourceLayout, memory_type_for,
};
use crate::memory::dedicated::{DedicatedAllocator, allocate_device_memory};
use crate::memory::pool::{Pool, PoolStats};

/// Bytes per pooled device-memory block.
pub const DEFAULT_BLOCK_SIZE: u64 = 64 * 1024 * 1024;

/// A snapshot of the allocator, from [`PooledAllocator::stats`]. Its
/// `Display` is a multi-line report for logs.
#[derive(Debug, Clone)]
pub struct AllocatorStats {
    /// Every pool currently holding at least one block.
    pub pools: Vec<PoolReport>,
    pub dedicated_allocations: u32,
    pub dedicated_bytes: u64,
}

/// One pool's share of an [`AllocatorStats`].
#[derive(Debug, Clone, Copy)]
pub struct PoolReport {
    pub memory_type: u32,
    pub layout: ResourceLayout,
    pub stats: PoolStats,
}

impl AllocatorStats {
    /// Usage summed over every pool.
    #[must_use]
    pub fn pooled(&self) -> PoolStats {
        self.pools
            .iter()
            .map(|pool| pool.stats)
            .fold(PoolStats::default(), PoolStats::merge)
    }
}

impl fmt::Display for AllocatorStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pooled = self.pooled();
        write!(
            f,
            "GPU memory: {} ({}) holding {} ({} used); {} dedicated ({})",
            Count(pooled.blocks, "block"),
            Bytes(pooled.capacity),
            Count(pooled.allocations, "allocation"),
            Bytes(pooled.used),
            self.dedicated_allocations,
            Bytes(self.dedicated_bytes),
        )?;
        for pool in &self.pools {
            let stats = pool.stats;
            write!(
                f,
                "\n  memory type {} {:?}: {}, {}, {} used, {} largest free, {}% fragmented",
                pool.memory_type,
                pool.layout,
                Count(stats.blocks, "block"),
                Count(stats.allocations, "allocation"),
                Bytes(stats.used),
                Bytes(stats.largest_free),
                stats.fragmentation_percent(),
            )?;
        }
        Ok(())
    }
}

/// A count with its noun, pluralized.
struct Count(usize, &'static str);

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(count, noun) = *self;
        let plural = if count == 1 { "" } else { "s" };
        write!(f, "{count} {noun}{plural}")
    }
}

/// A byte count printed in the largest whole binary unit.
struct Bytes(u64);

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            bytes if bytes >= 1 << 20 => write!(f, "{} MiB", bytes >> 20),
            bytes if bytes >= 1 << 10 => write!(f, "{} KiB", bytes >> 10),
            bytes => write!(f, "{bytes} B"),
        }
    }
}

/// The device memory behind one pool block, mapped whole when host-visible.
pub struct BlockMemory {
    memory: vk::DeviceMemory,
    mapped: Option<NonNull<u8>>,
}

// SAFETY: the mapping belongs to the block's device memory, which this value
// owns; it is only dereferenced through allocations handed out under
// exclusive access to the allocator.
unsafe impl Send for BlockMemory {}
// SAFETY: a shared block hands out nothing; suballocating from it, which is
// what reads the pointer, takes exclusive access to the allocator.
unsafe impl Sync for BlockMemory {}

/// Suballocates large device-memory blocks; falls back to one dedicated
/// allocation per request for anything of half a block or more. Every
/// allocation must come back through [`GpuAllocator::free`].
pub struct PooledAllocator {
    device: ash::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    block_size: u64,
    /// One per memory type and layout, indexed by [`pool_index`].
    pools: Vec<Pool<BlockMemory>>,
    dedicated: DedicatedAllocator,
    /// Pooled ranges handed out and not yet freed.
    live: usize,
}

impl PooledAllocator {
    /// An allocator with one empty pool per memory type and layout; blocks
    /// of `block_size` are allocated on first use.
    #[must_use]
    pub fn new(device: &RenderDevice, block_size: u64) -> Self {
        let pools = (0..vk::MAX_MEMORY_TYPES * 2)
            .map(|_| Pool::new(block_size))
            .collect();

        Self {
            device: device.raw_clone(),
            memory_properties: device.capabilities.memory,
            block_size,
            pools,
            dedicated: DedicatedAllocator::new(device),
            live: 0,
        }
    }

    /// Allocations handed out and not yet freed, pooled and dedicated.
    #[must_use]
    pub const fn live(&self) -> usize {
        self.live + self.dedicated.live() as usize
    }

    /// `vk::DeviceMemory` objects currently held: pool blocks plus live
    /// dedicated allocations.
    #[must_use]
    pub fn device_memory_count(&self) -> usize {
        self.pools.iter().map(Pool::block_count).sum::<usize>() + self.dedicated.live() as usize
    }

    /// Usage of every pool with blocks, plus the dedicated allocations.
    #[must_use]
    pub fn stats(&self) -> AllocatorStats {
        let pools = self
            .pools
            .iter()
            .enumerate()
            .filter(|(_, pool)| pool.block_count() > 0)
            .map(|(index, pool)| {
                let (memory_type, layout) = pool_key(index);
                PoolReport {
                    memory_type,
                    layout,
                    stats: pool.stats(),
                }
            })
            .collect();

        AllocatorStats {
            pools,
            dedicated_allocations: self.dedicated.live(),
            dedicated_bytes: self.dedicated.live_bytes(),
        }
    }

    /// Allocates one block of `memory_type`, mapped whole when that type is
    /// host-visible.
    fn allocate_block(&self, memory_type: u32) -> Result<BlockMemory, RendererError> {
        let (memory, mapped) = allocate_device_memory(
            &self.device,
            &self.memory_properties,
            memory_type,
            self.block_size,
        )?;
        debug!(
            "Allocated a {} MiB block of memory type {memory_type}",
            self.block_size >> 20
        );
        Ok(BlockMemory { memory, mapped })
    }
}

impl GpuAllocator for PooledAllocator {
    /// Serves the request from its pool, growing the pool by a block when
    /// every block is full. Requests of half a block or more, and requests
    /// whose heap cannot fit another whole block, get dedicated memory.
    fn alloc(&mut self, request: &AllocRequest) -> Result<Allocation, RendererError> {
        if request.size >= self.block_size / 2 {
            return self.dedicated.alloc(request);
        }

        let memory_type = memory_type_for(&self.memory_properties, request)?;
        let pool_id = pool_index(memory_type, request.layout);

        let pool_allocation =
            if let Some(allocation) = self.pools[pool_id].alloc(request.size, request.alignment) {
                allocation
            } else {
                let block = match self.allocate_block(memory_type) {
                    Ok(block) => block,
                    // Small heaps (BAR memory is often 256 MiB) can fail a
                    // whole block while still fitting this one request.
                    Err(RendererError::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)) => {
                        warn!(
                            "Memory type {memory_type} cannot fit another block; \
                             falling back to a dedicated allocation of {} bytes",
                            request.size
                        );
                        return self.dedicated.alloc(request);
                    }
                    Err(e) => return Err(e),
                };
                self.pools[pool_id].add_block(block);
                self.pools[pool_id]
                    .alloc(request.size, request.alignment)
                    .expect("a fresh block fits any request under half a block")
            };

        let block = self.pools[pool_id].backing(pool_allocation.block);
        let offset = pool_allocation.range.offset;
        let mapped_offset =
            usize::try_from(offset).expect("a mapped block lies within the address space");
        let allocation = Allocation {
            memory: block.memory,
            offset,
            size: pool_allocation.range.size,
            mapped: block
                .mapped
                // SAFETY: the range lies inside the block, so the offset
                // stays within the block's mapping.
                .map(|base| unsafe { base.add(mapped_offset) }),
            source: AllocationSource::Pooled {
                pool: pool_id,
                allocation: pool_allocation,
            },
        };

        self.live += 1;
        Ok(allocation)
    }

    /// Routes the allocation back to where it came from. A pool block left
    /// empty beyond the one kept as a cushion has its memory freed, which
    /// also unmaps it.
    unsafe fn free(&mut self, allocation: Allocation) {
        match allocation.source {
            AllocationSource::Dedicated => unsafe { self.dedicated.free(allocation) },
            AllocationSource::Pooled {
                pool,
                allocation: pool_allocation,
            } => {
                self.live -= 1;
                if let Some(block) = self.pools[pool].free(pool_allocation) {
                    unsafe { self.device.free_memory(block.memory, None) };
                    debug!("Released an empty block of pool {pool}");
                }
            }
        }
    }
}

impl Drop for PooledAllocator {
    fn drop(&mut self) {
        if self.live > 0 {
            warn!(
                "PooledAllocator dropped with {} live pooled allocations; their blocks are freed anyway",
                self.live
            );
        }
        for pool in &mut self.pools {
            for block in pool.drain() {
                unsafe { self.device.free_memory(block.memory, None) };
            }
        }
    }
}

/// The pool serving `memory_type` for resources of `layout`: two per memory
/// type, linear then optimal.
fn pool_index(memory_type: u32, layout: ResourceLayout) -> usize {
    memory_type as usize * 2 + usize::from(layout != ResourceLayout::Linear)
}

/// The memory type and layout pool `index` serves; the inverse of
/// [`pool_index`].
fn pool_key(index: usize) -> (u32, ResourceLayout) {
    let memory_type = u32::try_from(index / 2).expect("pool indices come from 32 memory types");
    let layout = if index.is_multiple_of(2) {
        ResourceLayout::Linear
    } else {
        ResourceLayout::Optimal
    };
    (memory_type, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_memory_type_and_layout_gets_its_own_pool() {
        let mut seen = std::collections::HashSet::new();
        for memory_type in 0..vk::MAX_MEMORY_TYPES {
            let memory_type = u32::try_from(memory_type).expect("32 memory types fit u32");
            for layout in [ResourceLayout::Linear, ResourceLayout::Optimal] {
                let index = pool_index(memory_type, layout);
                assert!(
                    index < vk::MAX_MEMORY_TYPES * 2,
                    "index {index} has no pool"
                );
                assert!(seen.insert(index), "index {index} is shared");
                assert_eq!(
                    pool_key(index),
                    (memory_type, layout),
                    "pool_key inverts pool_index"
                );
            }
        }
    }
}
