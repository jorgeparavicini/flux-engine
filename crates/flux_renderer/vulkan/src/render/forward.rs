//! The forward pass: every mesh drawn in one pass into the swapchain image,
//! through the shared bindless layout and one described pipeline.
//!
//! Per draw, the shader receives two device addresses in push constants:
//! the mesh's vertices, which it pulls by `gl_VertexIndex`, and this frame
//! slot's [`ViewData`].

use ash::vk;
use bytemuck::{Pod, Zeroable};
use flux_ecs::{Commands, Single, SystemParam};
use glam::Mat4;
use log::{debug, info, warn};

use crate::binding::global::GlobalDescriptors;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::memory::allocator::MemoryUsage;
use crate::memory::gpu_memory::GpuMemory;
use crate::pipeline::cache;
use crate::pipeline::desc::{ColorTarget, GraphicsPipelineDesc};
use crate::pipeline::registry::{GraphicsPipelines, PipelineBackend, PipelineId};
use crate::pipeline::shader::shaders;
use crate::present::presenter::{FRAMES_IN_FLIGHT, Presenter};
use crate::resource::depth::DepthBuffer;
use crate::resource::gpu_buffer::GpuBuffer;
use crate::resource::upload::StagingRing;

/// The forward shader's push-constant block. Mirrors `Push` in
/// `forward.vert`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ForwardPush {
    /// The mesh's vertex buffer.
    pub vertices: vk::DeviceAddress,
    /// This frame slot's [`ViewData`].
    pub view: vk::DeviceAddress,
}

/// What every draw of a frame shares. Mirrors `View` in `forward.vert`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ViewData {
    /// World space to clip space.
    pub view_projection: Mat4,
}

/// The forward pipeline for `color_format` targets with a `depth_format`
/// depth attachment: the forward shaders, triangle lists, opaque color.
#[must_use]
pub fn forward_pipeline_desc(
    color_format: vk::Format,
    depth_format: vk::Format,
) -> GraphicsPipelineDesc {
    GraphicsPipelineDesc {
        name: "forward pipeline",
        vertex: &shaders::forward::VERTEX,
        fragment: Some(&shaders::forward::FRAGMENT),
        topology: vk::PrimitiveTopology::TRIANGLE_LIST,
        color_targets: vec![ColorTarget {
            format: color_format,
            blend: None,
        }],
        depth_format: Some(depth_format),
    }
}

/// The forward pass's pipeline, for the presenter's current formats.
#[derive(flux_ecs::Component)]
pub struct ForwardPass {
    pub pipeline: PipelineId,
}

/// Per-frame-slot GPU data, one buffer per slot.
///
/// The CPU writes slot N's buffer while the GPU may still read the others.
/// Keyed on frame slots, never on swapchain images, so a presenter rebuild
/// leaves it untouched.
#[derive(flux_ecs::Component)]
pub struct FrameData {
    /// One [`ViewData`] buffer per frame slot.
    views: Vec<GpuBuffer>,
}

impl FrameData {
    /// One host-visible view buffer per frame slot, rewritten every frame.
    ///
    /// # Errors
    ///
    /// Fails when a buffer cannot be created.
    pub fn new(device: &RenderDevice, memory: &mut GpuMemory) -> Result<Self, RendererError> {
        let views = (0..FRAMES_IN_FLIGHT)
            .map(|slot| {
                GpuBuffer::new(
                    device,
                    memory,
                    size_of::<ViewData>() as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER
                        | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
                    MemoryUsage::CpuToGpu,
                    &format!("view data {slot}"),
                )
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { views })
    }

    /// Writes `view` into `slot`'s buffer. Call only after `slot`'s fence
    /// wait, when the GPU is done with it.
    pub fn write_view(&mut self, slot: usize, view: &ViewData) {
        self.views[slot].write(0, bytemuck::bytes_of(view));
    }

    /// The device address of `slot`'s view buffer, for [`ForwardPush::view`].
    #[must_use]
    pub fn view_address(&self, slot: usize) -> vk::DeviceAddress {
        self.views[slot].address()
    }

    /// Reads `slot`'s view back from its mapping, for tests and debugging.
    #[must_use]
    pub fn view(&self, slot: usize) -> ViewData {
        bytemuck::pod_read_unaligned(&self.views[slot].read_all())
    }

    /// How many slots there are: [`FRAMES_IN_FLIGHT`], whatever the
    /// swapchain image count.
    #[must_use]
    pub const fn slots(&self) -> usize {
        self.views.len()
    }
}

/// Everything the forward pass records with, as one system parameter.
#[derive(SystemParam)]
pub struct ForwardResources<'w> {
    pub pipelines: Single<'w, &'w GraphicsPipelines>,
    pub pass: Single<'w, &'w ForwardPass>,
    pub descriptors: Single<'w, &'w mut GlobalDescriptors>,
    pub frame_data: Single<'w, &'w mut FrameData>,
    pub depth: Single<'w, &'w DepthBuffer>,
}

/// What a frame recycles once its slot's fence wait proves the GPU is done
/// with the slot.
#[derive(SystemParam)]
pub struct FrameRecycling<'w> {
    pub memory: Single<'w, &'w mut GpuMemory>,
    pub staging: Single<'w, &'w mut StagingRing>,
}

/// Creates the [`GlobalDescriptors`] singleton: the bindless table and the
/// shared pipeline layout.
pub fn create_global_descriptors(
    device: Single<&RenderDevice>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    debug!("Creating the global descriptor table");
    commands.insert_singleton(GlobalDescriptors::new(&device)?);
    Ok(())
}

/// Removes the [`GlobalDescriptors`] singleton; run after the device idles
/// and after the pipelines using its layout are gone.
pub fn destroy_global_descriptors(mut commands: Commands) {
    commands.remove_singleton::<GlobalDescriptors>();
}

/// Creates the empty [`GraphicsPipelines`] registry over the shared layout,
/// on the device's preferred backend, with its cache in the platform cache
/// directory.
pub fn create_pipelines(
    device: Single<&RenderDevice>,
    descriptors: Single<&GlobalDescriptors>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    let backend = PipelineBackend::preferred(&device);
    info!("Graphics pipeline backend: {backend:?}");
    let cache_path =
        cache::default_dir().map(|dir| dir.join(cache::file_name(&device.capabilities.identity)));
    if cache_path.is_none() {
        warn!("No platform cache directory; pipelines compile from scratch every run");
    }
    commands.insert_singleton(GraphicsPipelines::new(
        &device,
        &descriptors,
        backend,
        cache_path,
    )?);
    Ok(())
}

/// Removes the registry and the forward pass; run after the device idles.
pub fn destroy_pipelines(mut commands: Commands) {
    commands.remove_singleton::<ForwardPass>();
    commands.remove_singleton::<GraphicsPipelines>();
}

/// Inserts the [`ForwardPass`] for the presenter's color format and the
/// depth buffer's format. Runs at startup and after every presenter
/// rebuild; equal formats find the existing pipeline, so a resize builds
/// nothing.
pub fn prepare_forward_pass(
    device: Single<&RenderDevice>,
    presenter: Single<&Presenter>,
    depth: Single<&DepthBuffer>,
    mut pipelines: Single<&mut GraphicsPipelines>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    let desc = forward_pipeline_desc(presenter.format.format, depth.image.format);
    let pipeline = pipelines.get_or_create(&device, &desc)?;
    debug!(
        "Forward pass ready; {} pipeline(s) built so far",
        pipelines.len()
    );
    commands.insert_singleton(ForwardPass { pipeline });
    Ok(())
}

/// Creates the [`FrameData`] singleton.
pub fn create_frame_data(
    device: Single<&RenderDevice>,
    mut memory: Single<&mut GpuMemory>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    debug!("Creating per-frame data");
    commands.insert_singleton(FrameData::new(&device, &mut memory)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::global::PUSH_CONSTANT_BYTES;
    use crate::pipeline::shader::shaders;

    #[test]
    fn the_push_block_matches_the_shader_and_fits() {
        // Two 64-bit addresses, as `Push` in forward.vert declares.
        assert_eq!(size_of::<ForwardPush>(), 16);
        assert!(size_of::<ForwardPush>() <= PUSH_CONSTANT_BYTES as usize);
    }

    #[test]
    fn view_data_is_one_matrix() {
        assert_eq!(size_of::<ViewData>(), 64);
    }

    #[test]
    fn the_forward_pipeline_draws_opaque_triangles_with_depth() {
        let desc = forward_pipeline_desc(vk::Format::B8G8R8A8_SRGB, vk::Format::D32_SFLOAT);
        assert_eq!(desc.vertex, &shaders::forward::VERTEX);
        assert_eq!(desc.fragment, Some(&shaders::forward::FRAGMENT));
        assert_eq!(desc.topology, vk::PrimitiveTopology::TRIANGLE_LIST);
        assert_eq!(desc.color_targets.len(), 1);
        assert_eq!(desc.color_targets[0].format, vk::Format::B8G8R8A8_SRGB);
        assert_eq!(
            desc.color_targets[0].blend, None,
            "the forward pass is opaque"
        );
        assert_eq!(desc.depth_format, Some(vk::Format::D32_SFLOAT));
    }

    #[test]
    fn equal_formats_describe_the_same_pipeline() {
        // A resize keeps both formats, so the registry finds the pipeline.
        assert_eq!(
            forward_pipeline_desc(vk::Format::B8G8R8A8_SRGB, vk::Format::D32_SFLOAT),
            forward_pipeline_desc(vk::Format::B8G8R8A8_SRGB, vk::Format::D32_SFLOAT)
        );
        assert_ne!(
            forward_pipeline_desc(vk::Format::B8G8R8A8_SRGB, vk::Format::D32_SFLOAT),
            forward_pipeline_desc(vk::Format::R16G16B16A16_SFLOAT, vk::Format::D32_SFLOAT),
            "a new swapchain format needs its own pipeline"
        );
    }
}
