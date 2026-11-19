use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::present::presenter::FRAMES_IN_FLIGHT;
use ash::vk;
use flux_ecs::Commands;
use flux_ecs::Single;
use log::debug;
use std::ops::Deref;

#[derive(flux_ecs::Component)]
pub struct CommandPools {
    pub graphics: vk::CommandPool,
}

pub fn create_command_pools(
    device: Single<&RenderDevice>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    debug!("Creating command pools");

    let info = vk::CommandPoolCreateInfo::default()
        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
        .queue_family_index(device.graphics.family);

    let graphics_pool = unsafe { device.create_command_pool(&info, None)? };
    device
        .debug_utils
        .set_name(graphics_pool, "graphics command pool");

    commands.insert_singleton(CommandPools {
        graphics: graphics_pool,
    });

    Ok(())
}

pub fn destroy_command_pools(
    device: Single<&RenderDevice>,
    command_pools: Single<&CommandPools>,
    mut commands: Commands,
) {
    debug!("Destroying command pools");

    unsafe {
        device.destroy_command_pool(command_pools.graphics, None);
    }

    commands.remove_singleton::<CommandPools>();
}

/// The frame command buffers, indexed by frame slot. Freed with their pool.
#[derive(flux_ecs::Component)]
pub struct CommandBuffers {
    pub command_buffers: Vec<vk::CommandBuffer>,
}

impl Deref for CommandBuffers {
    type Target = Vec<vk::CommandBuffer>;

    fn deref(&self) -> &Self::Target {
        &self.command_buffers
    }
}

/// Allocates one command buffer per frame slot. A slot's buffer is
/// re-recorded only after that slot's fence wait, so it is never reset
/// while the GPU still executes it; swapchain rebuilds leave them alone.
pub fn create_command_buffers(
    device: Single<&RenderDevice>,
    command_pools: Single<&CommandPools>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    debug!("Creating command buffers");

    let allocate_info = vk::CommandBufferAllocateInfo::default()
        .command_pool(command_pools.graphics)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(u32::try_from(FRAMES_IN_FLIGHT).expect("a handful of frame slots"));

    let command_buffers = unsafe { device.allocate_command_buffers(&allocate_info)? };
    for (slot, buffer) in command_buffers.iter().enumerate() {
        device
            .debug_utils
            .set_name(*buffer, &format!("frame command buffer {slot}"));
    }
    commands.insert_singleton(CommandBuffers { command_buffers });

    Ok(())
}
