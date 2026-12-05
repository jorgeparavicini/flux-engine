use crate::device::instance::{create_instance, destroy_instance};
use crate::device::logical::{create_render_device, destroy_render_device};
use crate::memory::gpu_memory::{create_gpu_memory, destroy_gpu_memory};
use crate::present::presenter::{create_presenter, destroy_presenter, rebuild_presenter};
use crate::present::surface::create_surface;
use crate::render::commands::{
    create_command_buffers, create_command_pools, destroy_command_pools,
};
use crate::render::forward::{
    FrameData, create_frame_data, create_global_descriptors, create_pipelines,
    destroy_global_descriptors, destroy_pipelines, prepare_forward_pass,
};
use crate::render::frame::{
    PresentationOutdated, clear_presentation_outdated, presentation_outdated, presentation_rebuilt,
    render, wait_device_idle,
};
use crate::render::mesh::{MeshComponent, VulkanMesh, upload_meshes};
use crate::resource::depth::{DepthBuffer, create_depth_buffer};
use crate::resource::upload::{StagingRing, Uploader, create_upload_path};
use flux_ecs::{Commands, Entity, Query, Schedule, World};
use flux_renderer_api::mesh::{Mesh, Vertex};
use glam::Vec3;
use log::debug;

/// Inserts the renderer's initial state: the demo mesh and the presentation
/// flag.
pub fn setup(world: &mut World) {
    let mesh = Mesh {
        vertices: vec![
            Vertex {
                position: Vec3::new(0.0, -0.5, 0.0),
                color: Vec3::new(1.0, 0.0, 0.0),
            },
            Vertex {
                position: Vec3::new(0.5, 0.5, 0.0),
                color: Vec3::new(0.0, 1.0, 0.0),
            },
            Vertex {
                position: Vec3::new(-0.5, 0.5, 0.0),
                color: Vec3::new(0.0, 0.0, 1.0),
            },
        ],
        indices: Some(vec![0, 2, 1]),
    };
    world.spawn((MeshComponent(mesh),));
    world.insert_singleton(PresentationOutdated(false));
}

/// Creates every Vulkan resource, in dependency order.
pub fn startup_schedule() -> Schedule {
    let mut schedule = Schedule::new();
    schedule.add(create_instance);
    schedule.add(create_surface);
    schedule.add(create_render_device);
    schedule.add(create_gpu_memory);
    schedule.add(create_upload_path);
    schedule.add(create_presenter);
    schedule.add(create_depth_buffer);
    schedule.add(create_global_descriptors);
    schedule.add(create_pipelines);
    #[cfg(feature = "hot-reload")]
    schedule.add(crate::pipeline::hot_reload::create_shader_reloader);
    schedule.add(prepare_forward_pass);
    schedule.add(create_command_pools);
    schedule.add(create_command_buffers);
    schedule.add(create_frame_data);
    schedule.add(upload_meshes);
    schedule
}

/// Renders one frame.
///
/// When the presentation is out of date, the presenter is rebuilt and, once
/// that succeeds, what depends on its extent or formats follows in the same
/// pass: the depth buffer, and the forward pass's pipeline lookup, which
/// finds the existing pipeline unless a format changed.
pub fn render_schedule() -> Schedule {
    let mut schedule = Schedule::new();
    // Before recording: a reload replaces pipelines between frames.
    #[cfg(feature = "hot-reload")]
    schedule.add(crate::pipeline::hot_reload::reload_shaders);
    schedule.add(render);
    schedule
        .add(rebuild_presenter)
        .run_if(presentation_outdated);
    schedule
        .add(create_depth_buffer)
        .run_if(presentation_rebuilt);
    schedule
        .add(prepare_forward_pass)
        .run_if(presentation_rebuilt);
    schedule
        .add(clear_presentation_outdated)
        .run_if(presentation_rebuilt);
    schedule
}

/// Tears every Vulkan resource down, in reverse dependency order.
pub fn shutdown_schedule() -> Schedule {
    let mut schedule = Schedule::new();
    schedule.add(wait_device_idle);
    schedule.add(destroy_command_pools);
    schedule.add(destroy_pipelines);
    schedule.add(destroy_global_descriptors);
    schedule.add(release_gpu_resources);
    schedule.add(destroy_presenter);
    schedule.add(destroy_gpu_memory);
    schedule.add(destroy_render_device);
    schedule.add(destroy_instance);
    schedule
}

/// Drops every owner of GPU memory so their retirements reach the memory
/// hub's final drain.
fn release_gpu_resources(meshes: Query<(Entity, &VulkanMesh)>, mut commands: Commands) {
    debug!("Releasing GPU resources");
    meshes.for_each(|(entity, _)| commands.remove::<VulkanMesh>(entity));
    commands.remove_singleton::<FrameData>();
    commands.remove_singleton::<DepthBuffer>();
    commands.remove_singleton::<StagingRing>();
    commands.remove_singleton::<Uploader>();
}
