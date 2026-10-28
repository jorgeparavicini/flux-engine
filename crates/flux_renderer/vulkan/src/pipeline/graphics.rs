use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::present::presenter::Presenter;
use ash::vk;
use flux_ecs::Commands;
use flux_ecs::Single;
use std::io;
use std::ops::Deref;
// TODO: Error handling is just a placeholder, needs to be improved

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct Vertex {
    pos: [f32; 3],
    color: [f32; 3],
    tex_coords: [f32; 2],
}

#[derive(flux_ecs::Component)]
pub struct Pipeline {
    pub raw: vk::Pipeline,
    // TODO: Not sure if this belongs here
    pub descriptor_set_layout: vk::DescriptorSetLayout,
    pub layout: vk::PipelineLayout,
}

impl Deref for Pipeline {
    type Target = vk::Pipeline;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

pub fn create_pipeline(
    device: Single<&RenderDevice>,
    presenter: Single<&Presenter>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    let vertex_shader_module = create_shader_module(
        &device,
        &include_bytes!(concat!(env!("OUT_DIR"), "/shader.vert.spv"))[..],
    )?;
    let frag_shader_module = create_shader_module(
        &device,
        &include_bytes!(concat!(env!("OUT_DIR"), "/shader.frag.spv"))[..],
    )?;

    let vert_stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::VERTEX)
        .module(vertex_shader_module)
        .name(c"main");

    let frag_stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::FRAGMENT)
        .module(frag_shader_module)
        .name(c"main");

    let vertex_binding_descriptions = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(u32::try_from(size_of::<[f32; 6]>()).expect("a vertex stride fits u32"))
        .input_rate(vk::VertexInputRate::VERTEX)];

    let vertex_attribute_descriptions = [
        // Position attribute
        vk::VertexInputAttributeDescription::default()
            .binding(0)
            .location(0)
            .format(vk::Format::R32G32B32_SFLOAT)
            .offset(0),
        // Color attribute
        vk::VertexInputAttributeDescription::default()
            .binding(0)
            .location(1)
            .format(vk::Format::R32G32B32_SFLOAT)
            .offset(u32::try_from(size_of::<[f32; 3]>()).expect("a vertex field offset fits u32")),
    ];

    let vertex_input_info = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&vertex_binding_descriptions)
        .vertex_attribute_descriptions(&vertex_attribute_descriptions);

    let input_assembly_info = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST)
        .primitive_restart_enable(false);

    let viewport = vk::Viewport::default()
        .x(0.0)
        .y(0.0)
        .width(presenter.extent.width as f32)
        .height(presenter.extent.height as f32)
        .min_depth(0.0)
        .max_depth(1.0);

    let scissor = vk::Rect2D::default()
        .offset(vk::Offset2D::default())
        .extent(presenter.extent);

    let viewports = &[viewport];
    let scissors = &[scissor];
    let viewport_state_info = vk::PipelineViewportStateCreateInfo::default()
        .viewports(viewports)
        .scissors(scissors);

    let rasterization_state = vk::PipelineRasterizationStateCreateInfo::default()
        .depth_clamp_enable(false)
        .rasterizer_discard_enable(false)
        .polygon_mode(vk::PolygonMode::FILL)
        .line_width(1.0)
        .cull_mode(vk::CullModeFlags::BACK)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .depth_bias_enable(false);

    let multisample_state = vk::PipelineMultisampleStateCreateInfo::default()
        .sample_shading_enable(false)
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);

    let depth_stencil_state = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS)
        .depth_bounds_test_enable(false)
        .min_depth_bounds(0.0)
        .max_depth_bounds(1.0)
        .stencil_test_enable(false);

    let attachment = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ZERO)
        .alpha_blend_op(vk::BlendOp::ADD);

    let attachments = &[attachment];
    let color_blend_state = vk::PipelineColorBlendStateCreateInfo::default()
        .logic_op_enable(false)
        .logic_op(vk::LogicOp::COPY)
        .attachments(attachments)
        .blend_constants([0.0, 0.0, 0.0, 0.0]);

    let ubo_binding = vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::VERTEX);

    let sampler_binding = vk::DescriptorSetLayoutBinding::default()
        .binding(1)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT);

    let bindings = &[ubo_binding, sampler_binding];
    let descriptor_set_layout_create_info =
        vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings);

    let descriptor_set_layout =
        unsafe { device.create_descriptor_set_layout(&descriptor_set_layout_create_info, None) }?;

    let descriptor_set_layouts = &[descriptor_set_layout];
    let layout_create_info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(descriptor_set_layouts)
        .push_constant_ranges(&[]);

    let pipeline_layout = unsafe { device.create_pipeline_layout(&layout_create_info, None) }?;

    let stages = &[vert_stage, frag_stage];

    let color_attachment_formats = &[presenter.format.format];
    let mut rendering_info = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(color_attachment_formats)
        .depth_attachment_format(vk::Format::D32_SFLOAT_S8_UINT)
        .stencil_attachment_format(vk::Format::D32_SFLOAT_S8_UINT);

    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(stages)
        .vertex_input_state(&vertex_input_info)
        .input_assembly_state(&input_assembly_info)
        .viewport_state(&viewport_state_info)
        .rasterization_state(&rasterization_state)
        .multisample_state(&multisample_state)
        .depth_stencil_state(&depth_stencil_state)
        .color_blend_state(&color_blend_state)
        .layout(pipeline_layout)
        .push_next(&mut rendering_info);

    let pipelines =
        unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
            // TODO: This is just to get it to compile, needs proper error handling
            .map_err(|e| e.1)?;

    unsafe {
        device.destroy_shader_module(vertex_shader_module, None);
        device.destroy_shader_module(frag_shader_module, None);
    }

    device
        .debug_utils
        .set_name(pipelines[0], "forward pipeline");
    device
        .debug_utils
        .set_name(pipeline_layout, "forward pipeline layout");
    device
        .debug_utils
        .set_name(descriptor_set_layout, "forward descriptor set layout");

    let pipeline = Pipeline {
        raw: pipelines[0],
        descriptor_set_layout,
        layout: pipeline_layout,
    };

    commands.insert_singleton(pipeline);

    Ok(())
}

// TODO: Use Rust-GPU

fn create_shader_module(
    device: &RenderDevice,
    code: &[u8],
) -> Result<vk::ShaderModule, vk::Result> {
    let code = ash::util::read_spv(&mut io::Cursor::new(code))
        .map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;

    let create_info = vk::ShaderModuleCreateInfo::default().code(&code);
    unsafe { device.create_shader_module(&create_info, None) }
}
pub fn destroy_pipeline(
    device: Single<&RenderDevice>,
    pipeline: Single<&Pipeline>,
    mut commands: Commands,
) {
    unsafe {
        device.destroy_pipeline(pipeline.raw, None);
        device.destroy_descriptor_set_layout(pipeline.descriptor_set_layout, None);
        device.destroy_pipeline_layout(pipeline.layout, None);
    }

    commands.remove_singleton::<Pipeline>();
}
