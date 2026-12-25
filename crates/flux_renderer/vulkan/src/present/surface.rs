use crate::device::instance::Instance;
use crate::error::RendererError;
use ash::vk;
use flux_ecs::{Commands, NonSend, Res};
use flux_renderer_api::surface::PresentTarget;
use log::info;
use std::ops::Deref;

#[derive(flux_ecs::Resource)]
pub struct VulkanSurface {
    pub surface: vk::SurfaceKHR,
}

impl Deref for VulkanSurface {
    type Target = vk::SurfaceKHR;

    fn deref(&self) -> &Self::Target {
        &self.surface
    }
}

pub fn create_surface(
    surface_provider_resource: NonSend<PresentTarget>,
    instance: Res<Instance>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    info!("Creating vulkan surface");
    let surface = unsafe {
        ash_window::create_surface(
            instance.entry(),
            &instance,
            surface_provider_resource.display_handle(),
            surface_provider_resource.window_handle(),
            None,
        )
    }?;

    commands.insert_resource(VulkanSurface { surface });

    Ok(())
}
