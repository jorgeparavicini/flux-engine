//! Turns descriptions into bindable shaders. Each distinct
//! [`GraphicsPipelineDesc`] is built once and then addressed by a
//! [`PipelineId`]; binding applies the [`DynamicState`] that the
//! description leaves open.
//!
//! Two backends sit behind the same `get_or_create` and `bind`, chosen once
//! per registry: pipelines ([`baked`](crate::pipeline::baked)), which work
//! everywhere, and shader objects
//! ([`shader_object`](crate::pipeline::shader_object)) where the device
//! offers them. Callers never know which one ran.

use std::collections::HashMap;

use ash::vk;

use crate::binding::global::GlobalDescriptors;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::pipeline::baked;
use crate::pipeline::desc::{DynamicState, GraphicsPipelineDesc};
use crate::pipeline::shader_object::ShaderObjects;

/// A pipeline built by a [`GraphicsPipelines`]: cheap to copy and store,
/// valid for the registry that returned it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PipelineId(u32);

/// How a [`GraphicsPipelines`] turns descriptions into something bindable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineBackend {
    /// One `vk::Pipeline` per description. Works on every device.
    Pipelines,
    /// `VK_EXT_shader_object`: no pipelines, every state set at bind.
    /// Needs the `shader_object` gate open.
    ShaderObjects,
}

impl PipelineBackend {
    /// Shader objects where the device's `shader_object` gate is open,
    /// pipelines otherwise.
    #[must_use]
    pub const fn preferred(device: &RenderDevice) -> Self {
        if device.gates.shader_object {
            Self::ShaderObjects
        } else {
            Self::Pipelines
        }
    }
}

/// The backend's objects, indexed by `PipelineId`.
enum Built {
    Pipelines {
        layout: vk::PipelineLayout,
        pipelines: Vec<vk::Pipeline>,
    },
    ShaderObjects {
        /// Boxed: the function table is far larger than the other variant.
        loader: Box<ash::ext::shader_object::Device>,
        set_layouts: [vk::DescriptorSetLayout; 1],
        shaders: Vec<ShaderObjects>,
    },
}

/// Every graphics pipeline the renderer has built, deduplicated by
/// description. All of them use the shared bindless layout.
///
/// Lives as long as the device and is destroyed at shutdown after the
/// device idles, so `Drop` destroys immediately.
#[derive(flux_ecs::Component)]
pub struct GraphicsPipelines {
    device: ash::Device,
    ids: HashMap<GraphicsPipelineDesc, PipelineId>,
    built: Built,
}

impl GraphicsPipelines {
    /// An empty registry on `backend`, over the shared layout of
    /// `descriptors`.
    ///
    /// # Panics
    ///
    /// Panics when `backend` is [`PipelineBackend::ShaderObjects`] and the
    /// device's `shader_object` gate is closed.
    #[must_use]
    pub fn new(
        device: &RenderDevice,
        descriptors: &GlobalDescriptors,
        backend: PipelineBackend,
    ) -> Self {
        let built = match backend {
            PipelineBackend::Pipelines => Built::Pipelines {
                layout: descriptors.pipeline_layout(),
                pipelines: Vec::new(),
            },
            PipelineBackend::ShaderObjects => Built::ShaderObjects {
                loader: Box::new(
                    device
                        .shader_object
                        .clone()
                        .expect("the shader-object backend needs the shader_object gate open"),
                ),
                set_layouts: descriptors.set_layouts(),
                shaders: Vec::new(),
            },
        };
        Self {
            device: device.raw_clone(),
            ids: HashMap::new(),
            built,
        }
    }

    /// The backend this registry builds with.
    #[must_use]
    pub const fn backend(&self) -> PipelineBackend {
        match self.built {
            Built::Pipelines { .. } => PipelineBackend::Pipelines,
            Built::ShaderObjects { .. } => PipelineBackend::ShaderObjects,
        }
    }

    /// The pipeline for `desc`, built on first request and shared by every
    /// equal description after.
    ///
    /// # Errors
    ///
    /// Fails when the backend cannot build the description.
    ///
    /// # Panics
    ///
    /// Panics past `u32::MAX` distinct pipelines, far beyond what any
    /// renderer builds.
    pub fn get_or_create(
        &mut self,
        device: &RenderDevice,
        desc: &GraphicsPipelineDesc,
    ) -> Result<PipelineId, RendererError> {
        if let Some(&id) = self.ids.get(desc) {
            return Ok(id);
        }

        let id = PipelineId(u32::try_from(self.len()).expect("fewer than 2^32 distinct pipelines"));
        match &mut self.built {
            Built::Pipelines { layout, pipelines } => {
                pipelines.push(baked::create_pipeline(device, *layout, desc)?);
            }
            Built::ShaderObjects {
                loader,
                set_layouts,
                shaders,
            } => {
                shaders.push(ShaderObjects::new(device, loader, set_layouts, desc)?);
            }
        }
        self.ids.insert(desc.clone(), id);
        Ok(id)
    }

    /// Binds `id` and sets every dynamic state from `state`. Rebind after
    /// switching pipelines: dynamic state is not guaranteed to survive a
    /// pipeline change.
    ///
    /// # Panics
    ///
    /// Panics when `id` came from another registry.
    pub fn bind(&self, cmd: vk::CommandBuffer, id: PipelineId, state: &DynamicState) {
        let index = id.0 as usize;
        match &self.built {
            Built::Pipelines { pipelines, .. } => {
                unsafe {
                    self.device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipelines[index],
                    );
                }
                state.set(&self.device, cmd);
            }
            Built::ShaderObjects {
                loader, shaders, ..
            } => shaders[index].bind(&self.device, loader, cmd, state),
        }
    }

    /// Distinct pipelines built so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        match &self.built {
            Built::Pipelines { pipelines, .. } => pipelines.len(),
            Built::ShaderObjects { shaders, .. } => shaders.len(),
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for GraphicsPipelines {
    /// The layout belongs to `GlobalDescriptors`, not to this registry.
    fn drop(&mut self) {
        match &self.built {
            Built::Pipelines { pipelines, .. } => {
                for &pipeline in pipelines {
                    unsafe { self.device.destroy_pipeline(pipeline, None) };
                }
            }
            Built::ShaderObjects {
                loader, shaders, ..
            } => {
                for shader in shaders {
                    shader.destroy(loader);
                }
            }
        }
    }
}
