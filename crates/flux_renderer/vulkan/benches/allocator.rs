//! Allocator benchmarks: the TLSF core on its own, then the dedicated,
//! pooled, and `gpu-allocator` strategies against one headless device. Every
//! strategy serves the same deterministic request sequence.

use std::collections::VecDeque;
use std::hint::black_box;
use std::time::Duration;

use criterion::{
    BenchmarkGroup, Criterion, criterion_group, criterion_main, measurement::WallTime,
};
use flux_renderer_api::settings::{AppInfo, RendererSettings};
use flux_renderer_vulkan::ash::vk;
use flux_renderer_vulkan::{
    AllocRequest, Allocation, DEFAULT_BLOCK_SIZE, DedicatedAllocator, GpuAllocator, MemoryUsage,
    PooledAllocator, RenderDevice, ResourceLayout, Tlsf, TlsfAllocation,
};
use gpu_allocator::MemoryLocation;
use gpu_allocator::vulkan::{
    AllocationCreateDesc, AllocationScheme, Allocator, AllocatorCreateDesc,
};

const SEED: u64 = 0x5eed_f1ce;
const ALIGNMENT: u64 = 256;
/// Allocations made, then all freed, per burst iteration.
const BURST: usize = 256;
/// Frames simulated per mixed-lifetime iteration.
const FRAMES: usize = 60;
/// Allocations that live through a whole mixed-lifetime iteration.
const LONG_LIVED: usize = 64;
/// Transient allocations per frame, freed two frames later.
const PER_FRAME: usize = 16;

/// Deterministic request sizes (xorshift64), whole KiB from 1 KiB up.
struct Sizes(u64);

impl Sizes {
    const fn next(&mut self, max_kib: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % max_kib + 1) * 1024
    }
}

/// One allocation strategy under test.
trait Strategy {
    type Handle;
    fn alloc(&mut self, size: u64) -> Self::Handle;
    fn free(&mut self, handle: Self::Handle);
}

impl Strategy for Tlsf {
    type Handle = TlsfAllocation;

    fn alloc(&mut self, size: u64) -> TlsfAllocation {
        Self::alloc(self, size, ALIGNMENT).expect("the bench capacity fits every scenario")
    }

    fn free(&mut self, handle: TlsfAllocation) {
        Self::free(self, handle);
    }
}

/// One of the renderer's own allocators, asked for raw device memory.
struct Ours<A>(A);

impl<A: GpuAllocator> Strategy for Ours<A> {
    type Handle = Allocation;

    fn alloc(&mut self, size: u64) -> Allocation {
        self.0
            .alloc(&AllocRequest {
                size,
                alignment: ALIGNMENT,
                memory_type_bits: u32::MAX,
                usage: MemoryUsage::GpuOnly,
                layout: ResourceLayout::Linear,
            })
            .expect("device memory")
    }

    fn free(&mut self, handle: Allocation) {
        // SAFETY: no resource is bound to bench memory, so the GPU never
        // uses it.
        unsafe { self.0.free(handle) };
    }
}

impl Strategy for Allocator {
    type Handle = gpu_allocator::vulkan::Allocation;

    fn alloc(&mut self, size: u64) -> Self::Handle {
        self.allocate(&AllocationCreateDesc {
            name: "bench",
            requirements: vk::MemoryRequirements {
                size,
                alignment: ALIGNMENT,
                memory_type_bits: u32::MAX,
            },
            location: MemoryLocation::GpuOnly,
            linear: true,
            allocation_scheme: AllocationScheme::GpuAllocatorManaged,
        })
        .expect("device memory")
    }

    fn free(&mut self, handle: Self::Handle) {
        Self::free(self, handle).expect("gpu-allocator free");
    }
}

/// Allocates a burst of small requests, then frees them all.
fn burst<S: Strategy>(strategy: &mut S) {
    let mut sizes = Sizes(SEED);
    let handles: Vec<_> = (0..BURST).map(|_| strategy.alloc(sizes.next(64))).collect();
    for handle in handles {
        strategy.free(black_box(handle));
    }
}

/// Engine-shaped traffic: long-lived resources up to 1 MiB, plus per-frame
/// transients freed once the frame two frames back has finished.
fn mixed<S: Strategy>(strategy: &mut S) {
    let mut sizes = Sizes(SEED);
    let long_lived: Vec<_> = (0..LONG_LIVED)
        .map(|_| strategy.alloc(sizes.next(1024)))
        .collect();

    let mut in_flight: VecDeque<Vec<S::Handle>> = VecDeque::new();
    for _ in 0..FRAMES {
        in_flight.push_back(
            (0..PER_FRAME)
                .map(|_| strategy.alloc(sizes.next(64)))
                .collect(),
        );
        if in_flight.len() > 2 {
            for handle in in_flight.pop_front().into_iter().flatten() {
                strategy.free(black_box(handle));
            }
        }
    }

    for handle in in_flight.into_iter().flatten().chain(long_lived) {
        strategy.free(black_box(handle));
    }
}

fn run_strategy<S: Strategy>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    mut strategy: S,
) {
    group.bench_function(format!("{name}/burst"), |b| b.iter(|| burst(&mut strategy)));
    group.bench_function(format!("{name}/mixed"), |b| b.iter(|| mixed(&mut strategy)));
}

fn allocators(c: &mut Criterion) {
    let mut group = c.benchmark_group("allocator");
    group
        .sample_size(20)
        .measurement_time(Duration::from_secs(5));

    run_strategy(&mut group, "tlsf", Tlsf::new(256 * 1024 * 1024));

    let app = AppInfo {
        name: "flux allocator bench".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    run_strategy(
        &mut group,
        "dedicated",
        Ours(DedicatedAllocator::new(&device)),
    );
    run_strategy(
        &mut group,
        "pooled",
        Ours(PooledAllocator::new(&device, DEFAULT_BLOCK_SIZE)),
    );
    let reference = Allocator::new(&AllocatorCreateDesc {
        instance: (*instance).clone(),
        device: device.raw_clone(),
        physical_device: device.physical,
        debug_settings: gpu_allocator::AllocatorDebugSettings::default(),
        // Ours allocates every block address-capable; so must the reference.
        buffer_device_address: true,
        allocation_sizes: gpu_allocator::AllocationSizes::default(),
    })
    .expect("gpu-allocator");
    run_strategy(&mut group, "gpu-allocator", reference);

    group.finish();
}

criterion_group!(benches, allocators);
criterion_main!(benches);
