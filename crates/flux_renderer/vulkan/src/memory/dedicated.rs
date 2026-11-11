//! The baseline allocation strategy: one `vk::DeviceMemory` per request.
//! Trivially correct, measurably wasteful, and the permanent fallback for
//! allocations that suballocation cannot serve.

use std::ptr::NonNull;

use ash::vk;
use log::{debug, warn};

use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::memory::allocator::{
    AllocRequest, Allocation, AllocationSource, GpuAllocator, memory_type_for,
};

/// Allocates one device-memory object per request.
///
/// Host-visible allocations are mapped once, persistently. Every allocation must come back through
/// [`GpuAllocator::free`]; dropping the allocator with live allocations
/// leaks them and logs how many.
pub struct DedicatedAllocator {
    device: ash::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    allocations: u32,
    /// Bytes held by live allocations.
    bytes: u64,
}

impl DedicatedAllocator {
    #[must_use]
    pub fn new(device: &RenderDevice) -> Self {
        Self {
            device: device.raw_clone(),
            memory_properties: device.capabilities.memory,
            allocations: 0,
            bytes: 0,
        }
    }
}

/// Allocates `size` bytes of `memory_type`, persistently mapped whole when
/// that type is host-visible. Freeing the memory also unmaps it.
///
/// Every allocation (dedicated and pooled blocks alike) may back a buffer
/// that shaders reach by device address, so all of it is allocated with the
/// `DEVICE_ADDRESS` flag; the device floor guarantees the feature.
pub fn allocate_device_memory(
    device: &ash::Device,
    properties: &vk::PhysicalDeviceMemoryProperties,
    memory_type: u32,
    size: u64,
) -> Result<(vk::DeviceMemory, Option<NonNull<u8>>), RendererError> {
    let mut allocation_flags =
        vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
    let memory_info = vk::MemoryAllocateInfo::default()
        .allocation_size(size)
        .memory_type_index(memory_type)
        .push_next(&mut allocation_flags);
    let memory = unsafe { device.allocate_memory(&memory_info, None)? };

    let host_visible = properties.memory_types[memory_type as usize]
        .property_flags
        .contains(vk::MemoryPropertyFlags::HOST_VISIBLE);
    if !host_visible {
        return Ok((memory, None));
    }

    match unsafe { device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
        Ok(ptr) => Ok((memory, NonNull::new(ptr.cast::<u8>()))),
        Err(e) => {
            // A half-built allocation must not outlive its error.
            unsafe { device.free_memory(memory, None) };
            Err(e.into())
        }
    }
}

impl GpuAllocator for DedicatedAllocator {
    fn alloc(&mut self, request: &AllocRequest) -> Result<Allocation, RendererError> {
        let memory_type = memory_type_for(&self.memory_properties, request)?;
        let (memory, mapped) = allocate_device_memory(
            &self.device,
            &self.memory_properties,
            memory_type,
            request.size,
        )?;

        self.allocations += 1;
        self.bytes += request.size;
        debug!(
            "Allocated {} bytes of memory type {memory_type} for {:?} ({} live)",
            request.size, request.usage, self.allocations
        );

        Ok(Allocation {
            memory,
            offset: 0,
            size: request.size,
            mapped,
            source: AllocationSource::Dedicated,
        })
    }

    unsafe fn free(&mut self, allocation: Allocation) {
        if allocation.mapped.is_some() {
            unsafe {
                self.device.unmap_memory(allocation.memory);
            }
        }

        unsafe {
            self.device.free_memory(allocation.memory, None);
        }

        self.allocations -= 1;
        self.bytes -= allocation.size;
    }
}

impl DedicatedAllocator {
    /// Allocations handed out and not yet freed.
    #[must_use]
    pub const fn live(&self) -> u32 {
        self.allocations
    }

    /// Bytes held by live allocations.
    #[must_use]
    pub const fn live_bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for DedicatedAllocator {
    fn drop(&mut self) {
        if self.allocations > 0 {
            warn!(
                "DedicatedAllocator dropped with {} live allocations; their device memory is leaked",
                self.allocations
            );
        }
    }
}
