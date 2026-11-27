//! This crate's Rust shaders.

#![no_std]

/// Fills every covered pixel with the pushed color.
pub mod tint {
    use flux_shader_types::SolidColorPush;
    use spirv_std::glam::Vec4;
    use spirv_std::spirv;

    /// Writes the pushed color.
    #[spirv(fragment)]
    pub fn fragment(#[spirv(push_constant)] push: &SolidColorPush, out_color: &mut Vec4) {
        *out_color = push.color;
    }
}
