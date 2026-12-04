//! The shader-object backend (`VK_EXT_shader_object`): a description's
//! shaders are created on their own and bound directly, with no pipeline.
//! Nothing is baked, so binding sets every piece of state a pipeline would
//! have fixed at creation. Creation is cheap and never hitches mid-frame.
//!
//! Each stage is a `vk::ShaderEXT` built from the same SPIR-V and the same
//! descriptor set layouts and push-constant ranges as the shared pipeline
//! layout, so the bindless table and push constants work unchanged.

use ash::vk::{self, Handle};

use crate::binding::global::GlobalDescriptors;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::pipeline::desc::{ColorTarget, DynamicState, GraphicsPipelineDesc};
use crate::pipeline::library::ShaderLibrary;
use crate::pipeline::shader::ShaderSource;
use crate::resource::retire::{Retired, Retirer};

/// The graphics stages every bind sets. A stage the description lacks is
/// bound to a null shader, which unbinds whatever an earlier bind left
/// there. Tessellation, geometry and mesh stages are absent: their features
/// are not enabled, so they may not be named at all.
pub const BOUND_STAGES: [vk::ShaderStageFlags; 2] =
    [vk::ShaderStageFlags::VERTEX, vk::ShaderStageFlags::FRAGMENT];

/// One description's shaders, plus the state a pipeline would have baked
/// that binding must now set.
#[derive(Debug)]
pub struct ShaderObjects {
    vertex: vk::ShaderEXT,
    /// Null for a depth-only description.
    fragment: vk::ShaderEXT,
    topology: vk::PrimitiveTopology,
    color_targets: Vec<ColorTarget>,
}

/// The create infos for `desc`'s stages, vertex first, from their code in
/// `library`. Every shader gets the shared layout's `set_layouts` and
/// `push_constant_ranges`.
///
/// A vertex and fragment pair is linked, so the driver can optimize across
/// the two as it would for a pipeline; a lone vertex shader stays unlinked.
#[must_use]
pub fn create_infos<'a>(
    desc: &GraphicsPipelineDesc,
    library: &'a ShaderLibrary,
    set_layouts: &'a [vk::DescriptorSetLayout],
    push_constant_ranges: &'a [vk::PushConstantRange],
) -> Vec<vk::ShaderCreateInfoEXT<'a>> {
    let (flags, after_vertex) = if desc.fragment.is_some() {
        (
            vk::ShaderCreateFlagsEXT::LINK_STAGE,
            vk::ShaderStageFlags::FRAGMENT,
        )
    } else {
        (
            vk::ShaderCreateFlagsEXT::empty(),
            vk::ShaderStageFlags::empty(),
        )
    };
    let info = |source: &'static ShaderSource, next_stage| -> vk::ShaderCreateInfoEXT<'a> {
        vk::ShaderCreateInfoEXT::default()
            .flags(flags)
            .stage(source.stage.flags())
            .next_stage(next_stage)
            .code_type(vk::ShaderCodeTypeEXT::SPIRV)
            .code(bytemuck::cast_slice(library.code(source)))
            .name(source.entry_point)
            .set_layouts(set_layouts)
            .push_constant_ranges(push_constant_ranges)
    };

    std::iter::once(info(desc.vertex, after_vertex))
        .chain(
            desc.fragment
                .map(|fragment| info(fragment, vk::ShaderStageFlags::empty())),
        )
        .collect()
}

impl ShaderObjects {
    /// Creates `desc`'s shaders with the shared layout's `set_layouts` (the
    /// push-constant ranges are `GlobalDescriptors::push_constant_ranges`).
    /// Linked shaders are created together, in one call.
    ///
    /// # Errors
    ///
    /// Fails when the driver cannot create the shaders.
    pub fn new(
        device: &RenderDevice,
        loader: &ash::ext::shader_object::Device,
        set_layouts: &[vk::DescriptorSetLayout],
        library: &ShaderLibrary,
        desc: &GraphicsPipelineDesc,
    ) -> Result<Self, RendererError> {
        let push_constant_ranges = GlobalDescriptors::push_constant_ranges();
        let infos = create_infos(desc, library, set_layouts, &push_constant_ranges);
        // A failed call may still have created some of the shaders.
        let shaders =
            unsafe { loader.create_shaders(&infos, None) }.map_err(|(created, result)| {
                for shader in created.into_iter().filter(|shader| !shader.is_null()) {
                    unsafe { loader.destroy_shader(shader, None) };
                }
                result
            })?;

        let vertex = shaders[0];
        let fragment = shaders.get(1).copied().unwrap_or_default();

        device
            .debug_utils
            .set_name(vertex, &format!("{} vertex", desc.name));
        if !fragment.is_null() {
            device
                .debug_utils
                .set_name(fragment, &format!("{} fragment", desc.name));
        }

        Ok(Self {
            vertex,
            fragment,
            topology: desc.topology,
            color_targets: desc.color_targets.clone(),
        })
    }

    /// Binds the shaders and sets all graphics state: `state`, plus what a
    /// pipeline would have baked from the description, with the same values
    /// [`baked`](crate::pipeline::baked) bakes. State that needs a feature
    /// the renderer does not enable (depth clamp, alpha to one, logic op) is
    /// left unset, as setting it is invalid.
    pub fn bind(
        &self,
        device: &ash::Device,
        loader: &ash::ext::shader_object::Device,
        cmd: vk::CommandBuffer,
        state: &DynamicState,
    ) {
        unsafe {
            loader.cmd_bind_shaders(cmd, &BOUND_STAGES, &[self.vertex, self.fragment]);
        }
        state.set(device, cmd);
        unsafe {
            loader.cmd_set_vertex_input(cmd, &[], &[]);
            loader.cmd_set_primitive_topology(cmd, self.topology);
            loader.cmd_set_primitive_restart_enable(cmd, false);
            loader.cmd_set_rasterizer_discard_enable(cmd, false);
            loader.cmd_set_polygon_mode(cmd, vk::PolygonMode::FILL);
            device.cmd_set_line_width(cmd, 1.0);
            loader.cmd_set_depth_bias_enable(cmd, false);
            loader.cmd_set_rasterization_samples(cmd, vk::SampleCountFlags::TYPE_1);
            loader.cmd_set_sample_mask(cmd, vk::SampleCountFlags::TYPE_1, &[!0]);
            loader.cmd_set_alpha_to_coverage_enable(cmd, false);
            loader.cmd_set_stencil_test_enable(cmd, false);
            loader.cmd_set_depth_bounds_test_enable(cmd, false);
        }
        self.set_blend(loader, cmd);
    }

    /// Blend enable, equation and write mask for every color target. A
    /// depth-only description has none, and the commands reject an empty
    /// range, so it sets nothing.
    fn set_blend(&self, loader: &ash::ext::shader_object::Device, cmd: vk::CommandBuffer) {
        if self.color_targets.is_empty() {
            return;
        }
        let enables: Vec<vk::Bool32> = self
            .color_targets
            .iter()
            .map(|target| vk::Bool32::from(target.blend.is_some()))
            .collect();
        let equations: Vec<vk::ColorBlendEquationEXT> = self
            .color_targets
            .iter()
            .map(ColorTarget::blend_equation)
            .collect();
        let write_masks = vec![vk::ColorComponentFlags::RGBA; self.color_targets.len()];
        unsafe {
            loader.cmd_set_color_blend_enable(cmd, 0, &enables);
            loader.cmd_set_color_blend_equation(cmd, 0, &equations);
            loader.cmd_set_color_write_mask(cmd, 0, &write_masks);
        }
    }

    /// Hands the shaders to `retirer`, which destroys them once no frame in
    /// flight can bind them. For shaders replaced while rendering.
    pub fn retire(&self, retirer: &Retirer) {
        for shader in [self.vertex, self.fragment] {
            if shader != vk::ShaderEXT::null() {
                retirer.retire(Retired::Shader(shader));
            }
        }
    }

    /// Destroys the shaders. Only once the GPU is done with every command
    /// buffer that bound them.
    pub fn destroy(&self, loader: &ash::ext::shader_object::Device) {
        for shader in [self.vertex, self.fragment] {
            if shader != vk::ShaderEXT::null() {
                unsafe { loader.destroy_shader(shader, None) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::global::GlobalDescriptors;
    use crate::pipeline::shader::shaders;

    /// SPIR-V's magic number, the first word of every module.
    const SPIRV_MAGIC: u32 = 0x0723_0203;

    fn desc() -> GraphicsPipelineDesc {
        GraphicsPipelineDesc {
            name: "test",
            vertex: &shaders::forward::VERTEX,
            fragment: Some(&shaders::forward::FRAGMENT),
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            color_targets: vec![ColorTarget {
                format: vk::Format::R8G8B8A8_UNORM,
                blend: None,
            }],
            depth_format: Some(vk::Format::D32_SFLOAT),
        }
    }

    /// The `code` bytes of `info`, as SPIR-V words.
    fn words(info: &vk::ShaderCreateInfoEXT<'_>) -> Vec<u32> {
        let bytes = unsafe { std::slice::from_raw_parts(info.p_code.cast::<u8>(), info.code_size) };
        let (words, rest) = bytes.as_chunks::<4>();
        assert!(rest.is_empty(), "whole words");
        words.iter().copied().map(u32::from_ne_bytes).collect()
    }

    #[test]
    fn a_vertex_fragment_pair_is_linked_and_chained() {
        let set_layouts = [vk::DescriptorSetLayout::null()];
        let ranges = GlobalDescriptors::push_constant_ranges();
        let library = ShaderLibrary::new();
        let infos = create_infos(&desc(), &library, &set_layouts, &ranges);

        assert_eq!(infos.len(), 2);
        let (vertex, fragment) = (&infos[0], &infos[1]);
        assert_eq!(vertex.stage, vk::ShaderStageFlags::VERTEX);
        assert_eq!(vertex.next_stage, vk::ShaderStageFlags::FRAGMENT);
        assert_eq!(fragment.stage, vk::ShaderStageFlags::FRAGMENT);
        assert_eq!(fragment.next_stage, vk::ShaderStageFlags::empty());
        for info in &infos {
            assert_eq!(info.flags, vk::ShaderCreateFlagsEXT::LINK_STAGE);
        }
    }

    #[test]
    fn a_depth_only_description_creates_one_unlinked_shader() {
        let mut depth_only = desc();
        depth_only.fragment = None;
        let library = ShaderLibrary::new();
        let infos = create_infos(&depth_only, &library, &[], &[]);

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].stage, vk::ShaderStageFlags::VERTEX);
        assert_eq!(infos[0].next_stage, vk::ShaderStageFlags::empty());
        assert_eq!(
            infos[0].flags,
            vk::ShaderCreateFlagsEXT::empty(),
            "linking needs a second stage"
        );
    }

    #[test]
    fn every_shader_carries_its_spirv_and_entry_point() {
        let set_layouts = [vk::DescriptorSetLayout::null()];
        let ranges = GlobalDescriptors::push_constant_ranges();
        let library = ShaderLibrary::new();
        let infos = create_infos(&desc(), &library, &set_layouts, &ranges);

        for (info, source) in infos
            .iter()
            .zip([&shaders::forward::VERTEX, &shaders::forward::FRAGMENT])
        {
            assert_eq!(info.code_type, vk::ShaderCodeTypeEXT::SPIRV);
            assert_eq!(info.code_size, source.spirv.len() * 4, "code is in bytes");
            assert_eq!(words(info), source.spirv);
            assert_eq!(words(info)[0], SPIRV_MAGIC);
            assert_eq!(
                unsafe { std::ffi::CStr::from_ptr(info.p_name) },
                source.entry_point
            );
        }
    }

    #[test]
    fn every_shader_uses_the_shared_layout() {
        let set_layouts = [vk::DescriptorSetLayout::null()];
        let ranges = GlobalDescriptors::push_constant_ranges();
        let library = ShaderLibrary::new();
        let infos = create_infos(&desc(), &library, &set_layouts, &ranges);

        for info in &infos {
            assert_eq!(info.set_layout_count, 1);
            assert_eq!(info.p_set_layouts, set_layouts.as_ptr());
            assert_eq!(info.push_constant_range_count, 1);
            assert_eq!(info.p_push_constant_ranges, ranges.as_ptr());
        }
    }
}
