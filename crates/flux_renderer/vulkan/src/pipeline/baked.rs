//! The pipeline backend: each description becomes one `vk::Pipeline` with
//! everything not in [`DYNAMIC_STATES`] baked in. Works on every device.

use ash::vk;

use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::pipeline::desc::{ColorTarget, DYNAMIC_STATES, GraphicsPipelineDesc, has_stencil};
use crate::pipeline::library::ShaderLibrary;
use crate::pipeline::shader::ShaderModule;

/// Builds the pipeline for `desc` over `layout` from the shaders' code in
/// `library`, through `cache`: the driver reuses what the cache already
/// holds and adds what it compiles.
///
/// # Errors
///
/// Fails when a shader module or the pipeline cannot be created.
pub fn create_pipeline(
    device: &RenderDevice,
    layout: vk::PipelineLayout,
    cache: vk::PipelineCache,
    library: &ShaderLibrary,
    desc: &GraphicsPipelineDesc,
) -> Result<vk::Pipeline, RendererError> {
    // The modules must outlive pipeline creation; they drop on return.
    let vertex = ShaderModule::new(device, desc.vertex, library.code(desc.vertex))?;
    let fragment = desc
        .fragment
        .map(|source| ShaderModule::new(device, source, library.code(source)))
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
        .layout(layout)
        .push_next(&mut rendering_info);

    // One create info, so the failure carries no partial pipelines.
    let pipeline = unsafe { device.create_graphics_pipelines(cache, &[info], None) }
        .map_err(|(_, result)| result)?[0];
    device.debug_utils.set_name(pipeline, desc.name);
    Ok(pipeline)
}
