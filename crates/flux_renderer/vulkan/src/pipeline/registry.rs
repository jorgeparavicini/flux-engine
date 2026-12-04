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
//!
//! The pipeline backend builds through a [`PipelineCache`] that persists
//! across runs. Shader objects have no cache yet.
//!
//! Shader code comes from the registry's [`ShaderLibrary`]. Replacing a
//! shader's code ([`GraphicsPipelines::reload`]) rebuilds every pipeline
//! built from it in place: ids stay valid, and the replaced objects are
//! retired until no frame in flight uses them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use ash::vk;
use log::{info, warn};

use crate::binding::global::GlobalDescriptors;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::pipeline::baked;
use crate::pipeline::cache::PipelineCache;
use crate::pipeline::desc::{DynamicState, GraphicsPipelineDesc};
use crate::pipeline::library::{CodeRejection, ShaderLibrary};
use crate::pipeline::shader::ShaderSource;
use crate::pipeline::shader_object::ShaderObjects;
use crate::resource::retire::{Retired, Retirer};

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
        /// Boxed: it carries the device's function table, as the other
        /// variant's loader does.
        cache: Box<PipelineCache>,
        pipelines: Vec<vk::Pipeline>,
    },
    ShaderObjects {
        /// Boxed: the function table is far larger than the other variant.
        loader: Box<ash::ext::shader_object::Device>,
        set_layouts: [vk::DescriptorSetLayout; 1],
        shaders: Vec<ShaderObjects>,
    },
}

impl Built {
    /// Builds `desc` from `library` and appends it: the next `PipelineId`.
    fn push(
        &mut self,
        device: &RenderDevice,
        library: &ShaderLibrary,
        desc: &GraphicsPipelineDesc,
    ) -> Result<(), RendererError> {
        match self {
            Self::Pipelines {
                layout,
                cache,
                pipelines,
            } => pipelines.push(baked::create_pipeline(
                device,
                *layout,
                cache.raw(),
                library,
                desc,
            )?),
            Self::ShaderObjects {
                loader,
                set_layouts,
                shaders,
            } => shaders.push(ShaderObjects::new(
                device,
                loader,
                set_layouts,
                library,
                desc,
            )?),
        }
        Ok(())
    }

    /// Builds `desc` from `library` into slot `index`, handing the object it
    /// replaces to `retirer`. On failure the slot keeps its old object.
    fn rebuild(
        &mut self,
        device: &RenderDevice,
        library: &ShaderLibrary,
        index: usize,
        desc: &GraphicsPipelineDesc,
        retirer: &Retirer,
    ) -> Result<(), RendererError> {
        match self {
            Self::Pipelines {
                layout,
                cache,
                pipelines,
            } => {
                let new = baked::create_pipeline(device, *layout, cache.raw(), library, desc)?;
                let old = std::mem::replace(&mut pipelines[index], new);
                retirer.retire(Retired::Pipeline(old));
            }
            Self::ShaderObjects {
                loader,
                set_layouts,
                shaders,
            } => {
                let new = ShaderObjects::new(device, loader, set_layouts, library, desc)?;
                std::mem::replace(&mut shaders[index], new).retire(retirer);
            }
        }
        Ok(())
    }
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
    /// Each pipeline's description, indexed by `PipelineId`, to rebuild it.
    descs: Vec<GraphicsPipelineDesc>,
    library: ShaderLibrary,
    built: Built,
}

/// What a [`GraphicsPipelines::reload`] did.
#[derive(Debug, Default)]
pub struct ReloadReport {
    /// Pipelines rebuilt from the new code.
    pub rebuilt: Vec<PipelineId>,
    /// Pipelines whose rebuild failed; each keeps running its old code.
    pub failed: Vec<(PipelineId, RendererError)>,
}

impl GraphicsPipelines {
    /// An empty registry on `backend`, over the shared layout of
    /// `descriptors`. The pipeline backend's cache loads from and saves to
    /// `cache_path`, or lives in memory with `None`; shader objects ignore it.
    ///
    /// # Errors
    ///
    /// Fails when the pipeline backend's cache cannot be created.
    ///
    /// # Panics
    ///
    /// Panics when `backend` is [`PipelineBackend::ShaderObjects`] and the
    /// device's `shader_object` gate is closed.
    pub fn new(
        device: &RenderDevice,
        descriptors: &GlobalDescriptors,
        backend: PipelineBackend,
        cache_path: Option<PathBuf>,
    ) -> Result<Self, RendererError> {
        let built = match backend {
            PipelineBackend::Pipelines => Built::Pipelines {
                layout: descriptors.pipeline_layout(),
                cache: Box::new(PipelineCache::new(device, cache_path)?),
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
        Ok(Self {
            device: device.raw_clone(),
            ids: HashMap::new(),
            descs: Vec::new(),
            library: ShaderLibrary::new(),
            built,
        })
    }

    /// The backend this registry builds with.
    #[must_use]
    pub const fn backend(&self) -> PipelineBackend {
        match self.built {
            Built::Pipelines { .. } => PipelineBackend::Pipelines,
            Built::ShaderObjects { .. } => PipelineBackend::ShaderObjects,
        }
    }

    /// The pipeline backend's cache; `None` on shader objects.
    #[must_use]
    pub const fn cache(&self) -> Option<&PipelineCache> {
        match &self.built {
            Built::Pipelines { cache, .. } => Some(cache),
            Built::ShaderObjects { .. } => None,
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
        let started = Instant::now();
        self.built.push(device, &self.library, desc)?;
        info!(
            "Built {} in {:.2?} on {:?}",
            desc.name,
            started.elapsed(),
            self.backend()
        );
        self.ids.insert(desc.clone(), id);
        self.descs.push(desc.clone());
        Ok(id)
    }

    /// The shader code pipelines are built from.
    #[must_use]
    pub const fn library(&self) -> &ShaderLibrary {
        &self.library
    }

    /// Every pipeline built from `shader`, in either stage.
    #[must_use]
    pub fn users(&self, shader: &'static ShaderSource) -> Vec<PipelineId> {
        self.descs
            .iter()
            .zip(0..)
            .filter(|(desc, _)| desc.vertex == shader || desc.fragment == Some(shader))
            .map(|(_, index)| PipelineId(index))
            .collect()
    }

    /// Makes `spirv` `shader`'s code and rebuilds every pipeline built from
    /// it, in place: their ids stay valid and the next bind uses the new
    /// code. A pipeline whose rebuild fails keeps its old code. Replaced
    /// objects go to `retirer`, since frames in flight may still use them.
    /// Call between frames, never while recording.
    ///
    /// # Errors
    ///
    /// Refuses code that could not stand in for `shader` (see
    /// [`ShaderLibrary::replace`]); nothing changes then.
    pub fn reload(
        &mut self,
        device: &RenderDevice,
        retirer: &Retirer,
        shader: &'static ShaderSource,
        spirv: Vec<u32>,
    ) -> Result<ReloadReport, CodeRejection> {
        self.library.replace(shader, spirv)?;

        let mut report = ReloadReport::default();
        for id in self.users(shader) {
            let index = id.0 as usize;
            let desc = &self.descs[index];
            match self
                .built
                .rebuild(device, &self.library, index, desc, retirer)
            {
                Ok(()) => report.rebuilt.push(id),
                Err(error) => {
                    warn!("Keeping the old {}: its rebuild failed: {error}", desc.name);
                    report.failed.push((id, error));
                }
            }
        }
        info!(
            "Reloaded {} {:?}: {} pipeline(s) rebuilt, {} failed",
            shader.name,
            shader.stage,
            report.rebuilt.len(),
            report.failed.len()
        );
        Ok(report)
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
    /// The layout belongs to `GlobalDescriptors`, not to this registry. The
    /// cache drops after the pipelines, saving what they compiled.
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
