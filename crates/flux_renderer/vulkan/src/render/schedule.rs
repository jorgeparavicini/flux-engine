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
use flux_ecs::{Commands, Entity, IntoSystems, Query, Schedule, World};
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
    world.insert_resource(PresentationOutdated(false));
}

/// Creates every Vulkan resource, in dependency order.
pub fn startup_schedule() -> Schedule {
    let device = (
        create_instance,
        create_surface,
        create_render_device,
        create_gpu_memory,
        create_upload_path,
    );
    let presentation = (create_presenter, create_depth_buffer);
    let pipelines = (create_global_descriptors, create_pipelines);
    #[cfg(feature = "hot-reload")]
    let pipelines = (
        pipelines.chain(),
        crate::pipeline::hot_reload::create_shader_reloader,
    );
    let frames = (
        prepare_forward_pass,
        create_command_pools,
        create_command_buffers,
        create_frame_data,
        upload_meshes,
    );

    let mut schedule = Schedule::new();
    schedule.add(
        (
            device.chain(),
            presentation.chain(),
            pipelines.chain(),
            frames.chain(),
        )
            .chain(),
    );
    schedule
}

/// Renders one frame.
///
/// When the presentation is out of date, the presenter is rebuilt and, once
/// that succeeds, what depends on its extent or formats follows in the same
/// pass: the depth buffer, and the forward pass's pipeline lookup, which
/// finds the existing pipeline unless a format changed.
pub fn render_schedule() -> Schedule {
    let rebuild_dependents = (
        create_depth_buffer,
        prepare_forward_pass,
        clear_presentation_outdated,
    );

    let mut schedule = Schedule::new();
    // Before recording: a reload replaces pipelines between frames.
    #[cfg(feature = "hot-reload")]
    schedule.add(crate::pipeline::hot_reload::reload_shaders.before(render));
    schedule.add(
        (
            render,
            rebuild_presenter.run_if(presentation_outdated),
            rebuild_dependents.chain().run_if(presentation_rebuilt),
        )
            .chain(),
    );
    schedule
}

/// Tears every Vulkan resource down, in reverse dependency order.
pub fn shutdown_schedule() -> Schedule {
    let mut schedule = Schedule::new();
    schedule.add(
        (
            wait_device_idle,
            destroy_command_pools,
            destroy_pipelines,
            destroy_global_descriptors,
            release_gpu_resources,
            destroy_presenter,
            destroy_gpu_memory,
            destroy_render_device,
            destroy_instance,
        )
            .chain(),
    );
    schedule
}

/// Drops every owner of GPU memory so their retirements reach the memory
/// hub's final drain.
fn release_gpu_resources(meshes: Query<(Entity, &VulkanMesh)>, mut commands: Commands) {
    debug!("Releasing GPU resources");
    for (entity, _) in &meshes {
        commands.entity(entity).remove::<VulkanMesh>();
    }
    commands.remove_resource::<FrameData>();
    commands.remove_resource::<DepthBuffer>();
    commands.remove_resource::<StagingRing>();
    commands.remove_resource::<Uploader>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_order_that_matters_is_stated() {
        for mut schedule in [startup_schedule(), render_schedule(), shutdown_schedule()] {
            let implicit = schedule.implicit_order(&mut World::new());
            assert!(implicit.is_empty(), "{implicit:?}");
        }
    }
}
