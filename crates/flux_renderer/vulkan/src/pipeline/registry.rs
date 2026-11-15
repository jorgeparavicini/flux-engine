//! Turns descriptions into bindable pipelines. Each distinct
//! [`GraphicsPipelineDesc`] is built once and then addressed by a
//! [`PipelineId`]; binding applies the [`DynamicState`] that the
//! description leaves open.
//!
//! This is the pipeline backend. A shader-object backend can sit behind the
//! same `get_or_create` and `bind` without callers changing.

use std::collections::HashMap;

use ash::vk;

use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::pipeline::desc::{
    ColorTarget, DYNAMIC_STATES, DynamicState, GraphicsPipelineDesc, has_stencil,
};
use crate::pipeline::shader::ShaderModule;

/// A pipeline built by a [`GraphicsPipelines`]: cheap to copy and store,
/// valid for the registry that returned it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PipelineId(u32);

/// Every graphics pipeline the renderer has built, deduplicated by
/// description. All of them use one pipeline layout, the shared bindless
/// layout.
///
/// Lives as long as the device and is destroyed at shutdown after the
/// device idles, so `Drop` destroys immediately.
#[derive(flux_ecs::Component)]
pub struct GraphicsPipelines {
    device: ash::Device,
    layout: vk::PipelineLayout,
    ids: HashMap<GraphicsPipelineDesc, PipelineId>,
    /// Indexed by `PipelineId`.
    pipelines: Vec<vk::Pipeline>,
}

impl GraphicsPipelines {
    /// An empty registry whose pipelines all use `layout`, the shared
    /// layout from `GlobalDescriptors::pipeline_layout`.
    #[must_use]
    pub fn new(device: &RenderDevice, layout: vk::PipelineLayout) -> Self {
        Self {
            device: device.raw_clone(),
            layout,
            ids: HashMap::new(),
            pipelines: Vec::new(),
        }
    }

    /// The pipeline for `desc`, built on first request and shared by every
    /// equal description after.
    ///
    /// # Errors
    ///
    /// Fails when a shader module or the pipeline cannot be created.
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

        // The modules must outlive pipeline creation; they drop on return.
        let vertex = ShaderModule::new(device, desc.vertex)?;
        let fragment = desc
            .fragment
            .map(|source| ShaderModule::new(device, source))
            .transpose()?;
        let stages: Vec<_> = std::iter::once(&vertex)
            .chain(fragment.as_ref())
            .map(|shader| {
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(shader.source().stage.flags())
                    .module(shader.raw())
                    .name(shader.source().entry_point)
            })
            .collect();

        // Vertices are pulled by the shader, so nothing is declared here.
        let vertex_input_state = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly_state = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(desc.topology)
            .primitive_restart_enable(false);
        // Counts stay 0: viewports and scissors are set with count at bind.
        let viewport_state = vk::PipelineViewportStateCreateInfo::default();
        // Cull mode and front face are dynamic.
        let rasterization_state = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .line_width(1.0);
        let multisample_state = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        // Every depth state in use is dynamic.
        let depth_stencil_state = vk::PipelineDepthStencilStateCreateInfo::default();
        let blend_attachments: Vec<_> = desc
            .color_targets
            .iter()
            .map(ColorTarget::attachment_state)
            .collect();
        let color_blend_state =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&DYNAMIC_STATES);

        let color_formats: Vec<_> = desc
            .color_targets
            .iter()
            .map(|target| target.format)
            .collect();
        let depth_format = desc.depth_format.unwrap_or(vk::Format::UNDEFINED);
        let stencil_format = if has_stencil(depth_format) {
            depth_format
        } else {
            vk::Format::UNDEFINED
        };
        let mut rendering_info = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&color_formats)
            .depth_attachment_format(depth_format)
            .stencil_attachment_format(stencil_format);

        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input_state)
            .input_assembly_state(&input_assembly_state)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterization_state)
            .multisample_state(&multisample_state)
            .depth_stencil_state(&depth_stencil_state)
            .color_blend_state(&color_blend_state)
            .dynamic_state(&dynamic_state)
            .layout(self.layout)
            .push_next(&mut rendering_info);

        // One create info, so the failure carries no partial pipelines.
        let pipeline =
            unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
                .map_err(|(_, result)| result)?[0];
        device.debug_utils.set_name(pipeline, desc.name);

        let id = PipelineId(
            u32::try_from(self.pipelines.len()).expect("fewer than 2^32 distinct pipelines"),
        );
        self.pipelines.push(pipeline);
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
        let pipeline = self.pipelines[id.0 as usize];
        unsafe {
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            self.device
                .cmd_set_viewport_with_count(cmd, &[state.viewport()]);
            self.device
                .cmd_set_scissor_with_count(cmd, &[state.scissor()]);
            self.device.cmd_set_cull_mode(cmd, state.cull_mode);
            self.device.cmd_set_front_face(cmd, state.front_face);

            // All three depth states are dynamic, so all three are set on
            // every bind, even with depth testing off.
            if let Some(depth) = state.depth {
                self.device.cmd_set_depth_test_enable(cmd, true);
                self.device.cmd_set_depth_write_enable(cmd, depth.write);
                self.device.cmd_set_depth_compare_op(cmd, depth.compare);
            } else {
                self.device.cmd_set_depth_test_enable(cmd, false);
                self.device.cmd_set_depth_write_enable(cmd, false);
                self.device
                    .cmd_set_depth_compare_op(cmd, vk::CompareOp::ALWAYS);
            }
        }
    }

    /// Distinct pipelines built so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.pipelines.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pipelines.is_empty()
    }
}

impl Drop for GraphicsPipelines {
    /// The layout belongs to `GlobalDescriptors`, not to this registry.
    fn drop(&mut self) {
        for &pipeline in &self.pipelines {
            unsafe { self.device.destroy_pipeline(pipeline, None) };
        }
    }
}
