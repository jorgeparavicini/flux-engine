//! Pipelines as data. A [`GraphicsPipelineDesc`] holds the little state that
//! stays baked into a pipeline: its shaders, topology and attachment formats,
//! and per-target blending. Everything else is [`DynamicState`], set when
//! the pipeline is bound, so a resize or a cull-mode change never builds a
//! new pipeline.

use ash::vk;

use crate::pipeline::shader::ShaderSource;

/// The states every pipeline leaves dynamic. All of them are core in Vulkan
/// 1.3, so every device supports them without a gate. Binding must set each
/// of them, from [`DynamicState`].
pub const DYNAMIC_STATES: [vk::DynamicState; 7] = [
    vk::DynamicState::VIEWPORT_WITH_COUNT,
    vk::DynamicState::SCISSOR_WITH_COUNT,
    vk::DynamicState::CULL_MODE,
    vk::DynamicState::FRONT_FACE,
    vk::DynamicState::DEPTH_TEST_ENABLE,
    vk::DynamicState::DEPTH_WRITE_ENABLE,
    vk::DynamicState::DEPTH_COMPARE_OP,
];

/// Everything that identifies a graphics pipeline. Two equal descriptions
/// share one pipeline.
///
/// Vertices are pulled by the vertex shader from device-address buffers, so
/// there is no vertex input state. Topology stays baked in: most devices
/// only switch topology dynamically within a class (triangles, lines,
/// points), so a line pipeline is simply another description.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphicsPipelineDesc {
    /// Names the pipeline in captures and validation messages.
    pub name: &'static str,
    pub vertex: &'static ShaderSource,
    /// `None` for depth-only passes.
    pub fragment: Option<&'static ShaderSource>,
    pub topology: vk::PrimitiveTopology,
    /// One entry per color attachment, in attachment order.
    pub color_targets: Vec<ColorTarget>,
    /// The depth (or depth-stencil) attachment format, if the pass has one.
    pub depth_format: Option<vk::Format>,
}

/// One color attachment: its format and how fragments blend into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorTarget {
    pub format: vk::Format,
    /// `None` writes fragments as they are.
    pub blend: Option<Blend>,
}

/// How a fragment combines with what the attachment already holds, per
/// channel group: `result = src * src_factor <op> dst * dst_factor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blend {
    pub color: BlendComponent,
    pub alpha: BlendComponent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlendComponent {
    pub src: vk::BlendFactor,
    pub dst: vk::BlendFactor,
    pub op: vk::BlendOp,
}

impl Blend {
    /// Classic transparency for straight (non-premultiplied) alpha.
    pub const ALPHA: Self = Self {
        color: BlendComponent {
            src: vk::BlendFactor::SRC_ALPHA,
            dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            op: vk::BlendOp::ADD,
        },
        alpha: BlendComponent {
            src: vk::BlendFactor::ONE,
            dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            op: vk::BlendOp::ADD,
        },
    };

    /// Transparency for colors already multiplied by their alpha.
    pub const PREMULTIPLIED: Self = Self {
        color: BlendComponent {
            src: vk::BlendFactor::ONE,
            dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            op: vk::BlendOp::ADD,
        },
        alpha: BlendComponent {
            src: vk::BlendFactor::ONE,
            dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            op: vk::BlendOp::ADD,
        },
    };

    /// Light accumulation: fragments add onto the target.
    pub const ADDITIVE: Self = Self {
        color: BlendComponent {
            src: vk::BlendFactor::ONE,
            dst: vk::BlendFactor::ONE,
            op: vk::BlendOp::ADD,
        },
        alpha: BlendComponent {
            src: vk::BlendFactor::ONE,
            dst: vk::BlendFactor::ONE,
            op: vk::BlendOp::ADD,
        },
    };
}

impl ColorTarget {
    /// The Vulkan blend state for this target. Every channel is written.
    pub fn attachment_state(&self) -> vk::PipelineColorBlendAttachmentState {
        let state = vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA);

        self.blend.map_or(state, |blend| {
            state
                .blend_enable(true)
                .src_color_blend_factor(blend.color.src)
                .dst_color_blend_factor(blend.color.dst)
                .color_blend_op(blend.color.op)
                .src_alpha_blend_factor(blend.alpha.src)
                .dst_alpha_blend_factor(blend.alpha.dst)
                .alpha_blend_op(blend.alpha.op)
        })
    }

    /// The blend equation for `vkCmdSetColorBlendEquationEXT`, the
    /// shader-object counterpart of [`Self::attachment_state`]'s factors and
    /// operations. An unblended target's equation is ignored but must still
    /// be valid, so it is the identity: source times one, plus destination
    /// times zero.
    pub fn blend_equation(&self) -> vk::ColorBlendEquationEXT {
        self.blend.map_or_else(
            || {
                vk::ColorBlendEquationEXT::default()
                    .src_color_blend_factor(vk::BlendFactor::ONE)
                    .dst_color_blend_factor(vk::BlendFactor::ZERO)
                    .color_blend_op(vk::BlendOp::ADD)
                    .src_alpha_blend_factor(vk::BlendFactor::ONE)
                    .dst_alpha_blend_factor(vk::BlendFactor::ZERO)
                    .alpha_blend_op(vk::BlendOp::ADD)
            },
            |blend| {
                vk::ColorBlendEquationEXT::default()
                    .src_color_blend_factor(blend.color.src)
                    .dst_color_blend_factor(blend.color.dst)
                    .color_blend_op(blend.color.op)
                    .src_alpha_blend_factor(blend.alpha.src)
                    .dst_alpha_blend_factor(blend.alpha.dst)
                    .alpha_blend_op(blend.alpha.op)
            },
        )
    }
}

/// Whether `format` carries a stencil aspect, so dynamic rendering must
/// declare it as the stencil attachment format too.
#[must_use]
pub const fn has_stencil(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::D16_UNORM_S8_UINT
            | vk::Format::D24_UNORM_S8_UINT
            | vk::Format::D32_SFLOAT_S8_UINT
            | vk::Format::S8_UINT
    )
}

/// Depth testing for a draw: fragments pass when `compare` holds against
/// the stored depth, and `write` decides whether they update it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthState {
    pub write: bool,
    pub compare: vk::CompareOp,
}

impl DepthState {
    /// Opaque geometry: nearer fragments win and record their depth.
    pub const OPAQUE: Self = Self {
        write: true,
        compare: vk::CompareOp::LESS,
    };
}

/// The state set when a pipeline is bound rather than baked into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicState {
    /// The render target's size; the viewport and scissor cover all of it.
    pub extent: vk::Extent2D,
    pub cull_mode: vk::CullModeFlags,
    pub front_face: vk::FrontFace,
    /// `None` disables depth testing (and with it depth writes).
    pub depth: Option<DepthState>,
}

impl DynamicState {
    /// Back-face culling with counter-clockwise front faces and no depth
    /// test, covering a target of `extent`.
    #[must_use]
    pub const fn new(extent: vk::Extent2D) -> Self {
        Self {
            extent,
            cull_mode: vk::CullModeFlags::BACK,
            front_face: vk::FrontFace::COUNTER_CLOCKWISE,
            depth: None,
        }
    }

    /// The viewport covering the whole target, depth range 0 to 1.
    pub fn viewport(&self) -> vk::Viewport {
        vk::Viewport::default()
            .x(0.0)
            .y(0.0)
            .width(dimension(self.extent.width))
            .height(dimension(self.extent.height))
            .min_depth(0.0)
            .max_depth(1.0)
    }

    /// The scissor covering the whole target.
    pub fn scissor(&self) -> vk::Rect2D {
        vk::Rect2D::default().extent(self.extent)
    }

    /// Records every state in [`DYNAMIC_STATES`] from `self`. Both backends
    /// call this on bind; the shader-object backend then sets the rest.
    pub fn set(&self, device: &ash::Device, cmd: vk::CommandBuffer) {
        unsafe {
            device.cmd_set_viewport_with_count(cmd, &[self.viewport()]);
            device.cmd_set_scissor_with_count(cmd, &[self.scissor()]);
            device.cmd_set_cull_mode(cmd, self.cull_mode);
            device.cmd_set_front_face(cmd, self.front_face);

            // All three depth states are dynamic, so all three are set on
            // every bind, even with depth testing off.
            if let Some(depth) = self.depth {
                device.cmd_set_depth_test_enable(cmd, true);
                device.cmd_set_depth_write_enable(cmd, depth.write);
                device.cmd_set_depth_compare_op(cmd, depth.compare);
            } else {
                device.cmd_set_depth_test_enable(cmd, false);
                device.cmd_set_depth_write_enable(cmd, false);
                device.cmd_set_depth_compare_op(cmd, vk::CompareOp::ALWAYS);
            }
        }
    }
}

/// An image dimension as the `f32` viewports take. Exact: Vulkan image
/// dimensions fit 16 bits on every device, and `f32` holds every `u16`.
///
/// # Panics
///
/// Panics when `size` exceeds `u16::MAX`, which no Vulkan device allows for
/// a render target.
#[must_use]
pub fn dimension(size: u32) -> f32 {
    f32::from(u16::try_from(size).expect("render target dimensions fit 16 bits"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::shader::shaders;
    use std::collections::HashSet;

    fn desc() -> GraphicsPipelineDesc {
        GraphicsPipelineDesc {
            name: "test",
            vertex: &shaders::fullscreen::VERTEX,
            fragment: Some(&shaders::solid_color::FRAGMENT),
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            color_targets: vec![ColorTarget {
                format: vk::Format::R8G8B8A8_UNORM,
                blend: None,
            }],
            depth_format: None,
        }
    }

    // ── identity: equal descriptions share one pipeline ────────────────────

    #[test]
    fn equal_descriptions_hash_alike() {
        let mut seen = HashSet::new();
        assert!(seen.insert(desc()));
        assert!(!seen.insert(desc()), "an equal description is a duplicate");
    }

    #[test]
    fn any_baked_difference_is_a_different_pipeline() {
        let base = desc();

        let mut blended = desc();
        blended.color_targets[0].blend = Some(Blend::ALPHA);
        let mut depth_only = desc();
        depth_only.fragment = None;
        let mut lines = desc();
        lines.topology = vk::PrimitiveTopology::LINE_LIST;
        let mut with_depth = desc();
        with_depth.depth_format = Some(vk::Format::D32_SFLOAT);

        for other in [blended, depth_only, lines, with_depth] {
            assert_ne!(base, other);
        }
    }

    // ── attachment_state: blend setup to Vulkan ────────────────────────────

    #[test]
    fn unblended_targets_write_every_channel_as_is() {
        let state = desc().color_targets[0].attachment_state();
        assert_eq!(state.blend_enable, vk::FALSE);
        assert_eq!(state.color_write_mask, vk::ColorComponentFlags::RGBA);
    }

    #[test]
    fn an_unblended_target_has_the_identity_equation() {
        let equation = desc().color_targets[0].blend_equation();
        assert_eq!(equation.src_color_blend_factor, vk::BlendFactor::ONE);
        assert_eq!(equation.dst_color_blend_factor, vk::BlendFactor::ZERO);
        assert_eq!(equation.color_blend_op, vk::BlendOp::ADD);
        assert_eq!(equation.src_alpha_blend_factor, vk::BlendFactor::ONE);
        assert_eq!(equation.dst_alpha_blend_factor, vk::BlendFactor::ZERO);
        assert_eq!(equation.alpha_blend_op, vk::BlendOp::ADD);
    }

    #[test]
    fn the_blend_equation_matches_the_attachment_state() {
        // Distinct values in every field, so a swapped field cannot pass.
        let target = ColorTarget {
            format: vk::Format::R8G8B8A8_UNORM,
            blend: Some(Blend {
                color: BlendComponent {
                    src: vk::BlendFactor::SRC_ALPHA,
                    dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
                    op: vk::BlendOp::SUBTRACT,
                },
                alpha: BlendComponent {
                    src: vk::BlendFactor::DST_ALPHA,
                    dst: vk::BlendFactor::ZERO,
                    op: vk::BlendOp::MAX,
                },
            }),
        };
        let equation = target.blend_equation();
        let state = target.attachment_state();
        assert_eq!(
            equation.src_color_blend_factor,
            state.src_color_blend_factor
        );
        assert_eq!(
            equation.dst_color_blend_factor,
            state.dst_color_blend_factor
        );
        assert_eq!(equation.color_blend_op, state.color_blend_op);
        assert_eq!(
            equation.src_alpha_blend_factor,
            state.src_alpha_blend_factor
        );
        assert_eq!(
            equation.dst_alpha_blend_factor,
            state.dst_alpha_blend_factor
        );
        assert_eq!(equation.alpha_blend_op, state.alpha_blend_op);
        assert_eq!(equation.color_blend_op, vk::BlendOp::SUBTRACT);
        assert_eq!(equation.src_alpha_blend_factor, vk::BlendFactor::DST_ALPHA);
    }

    #[test]
    fn blended_targets_carry_both_components() {
        // Every field differs, so a value copied into the wrong field shows.
        let target = ColorTarget {
            format: vk::Format::R8G8B8A8_UNORM,
            blend: Some(Blend {
                color: BlendComponent {
                    src: vk::BlendFactor::SRC_ALPHA,
                    dst: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
                    op: vk::BlendOp::ADD,
                },
                alpha: BlendComponent {
                    src: vk::BlendFactor::ONE,
                    dst: vk::BlendFactor::ZERO,
                    op: vk::BlendOp::MAX,
                },
            }),
        };
        let state = target.attachment_state();
        assert_eq!(state.blend_enable, vk::TRUE);
        assert_eq!(state.color_write_mask, vk::ColorComponentFlags::RGBA);
        assert_eq!(state.src_color_blend_factor, vk::BlendFactor::SRC_ALPHA);
        assert_eq!(
            state.dst_color_blend_factor,
            vk::BlendFactor::ONE_MINUS_SRC_ALPHA
        );
        assert_eq!(state.color_blend_op, vk::BlendOp::ADD);
        assert_eq!(state.src_alpha_blend_factor, vk::BlendFactor::ONE);
        assert_eq!(state.dst_alpha_blend_factor, vk::BlendFactor::ZERO);
        assert_eq!(state.alpha_blend_op, vk::BlendOp::MAX);
    }

    // ── has_stencil ─────────────────────────────────────────────────────────

    #[test]
    fn stencil_formats_are_recognized() {
        for format in [
            vk::Format::D16_UNORM_S8_UINT,
            vk::Format::D24_UNORM_S8_UINT,
            vk::Format::D32_SFLOAT_S8_UINT,
            vk::Format::S8_UINT,
        ] {
            assert!(has_stencil(format), "{format:?} has stencil");
        }
        for format in [
            vk::Format::D16_UNORM,
            vk::Format::D32_SFLOAT,
            vk::Format::R8G8B8A8_UNORM,
        ] {
            assert!(!has_stencil(format), "{format:?} has no stencil");
        }
    }

    // ── dynamic state ───────────────────────────────────────────────────────

    #[test]
    fn viewport_and_scissor_cover_the_whole_target() {
        let state = DynamicState::new(vk::Extent2D {
            width: 1600,
            height: 1200,
        });

        let viewport = state.viewport();
        assert_eq!((viewport.x, viewport.y), (0.0, 0.0));
        assert_eq!((viewport.width, viewport.height), (1600.0, 1200.0));
        assert_eq!((viewport.min_depth, viewport.max_depth), (0.0, 1.0));

        let scissor = state.scissor();
        assert_eq!(scissor.offset, vk::Offset2D::default());
        assert_eq!(scissor.extent, state.extent);
    }

    #[test]
    fn viewport_and_scissor_are_set_with_count() {
        // The plain variants would make the count baked state.
        assert!(DYNAMIC_STATES.contains(&vk::DynamicState::VIEWPORT_WITH_COUNT));
        assert!(DYNAMIC_STATES.contains(&vk::DynamicState::SCISSOR_WITH_COUNT));
        assert!(!DYNAMIC_STATES.contains(&vk::DynamicState::VIEWPORT));
        assert!(!DYNAMIC_STATES.contains(&vk::DynamicState::SCISSOR));
    }

    #[test]
    fn dimensions_convert_exactly() {
        assert_eq!(dimension(0), 0.0);
        assert_eq!(dimension(16_384), 16_384.0);
        assert_eq!(dimension(u32::from(u16::MAX)), 65_535.0);
    }
}
