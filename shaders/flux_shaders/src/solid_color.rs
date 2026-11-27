//! Fills every covered pixel with one color from the push constants. The
//! Rust twin of `solid_color.frag`.

use flux_shader_types::SolidColorPush;
use spirv_std::glam::Vec4;
use spirv_std::spirv;

/// Writes the pushed color.
#[spirv(fragment)]
pub fn fragment(#[spirv(push_constant)] push: &SolidColorPush, out_color: &mut Vec4) {
    *out_color = push.color;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pixel_gets_the_pushed_color() {
        let push = SolidColorPush {
            color: Vec4::new(0.2, 0.4, 0.6, 1.0),
        };
        let mut out_color = Vec4::NAN;
        fragment(&push, &mut out_color);
        assert_eq!(out_color, push.color);
    }
}
