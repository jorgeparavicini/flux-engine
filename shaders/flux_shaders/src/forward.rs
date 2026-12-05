//! The forward pass's fragment stage: the vertex color, interpolated, made
//! opaque. The Rust twin of `forward.frag`; the forward vertex stage stays
//! GLSL until rust-gpu reads buffer device addresses.

use spirv_std::glam::{Vec3, Vec4};
use spirv_std::spirv;

/// Writes the interpolated `color` (location 0, from the vertex stage) with
/// full alpha.
#[spirv(fragment)]
pub fn fragment(color: Vec3, out_color: &mut Vec4) {
    *out_color = color.extend(1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interpolated_color_is_written_opaque() {
        let mut out_color = Vec4::NAN;
        fragment(Vec3::new(0.25, 0.5, 0.75), &mut out_color);
        assert_eq!(out_color, Vec4::new(0.25, 0.5, 0.75, 1.0));
    }
}
