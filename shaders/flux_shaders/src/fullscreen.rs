//! One triangle covering the whole target, from no vertex data: draw three
//! vertices. The Rust twin of `fullscreen.vert`.

use spirv_std::glam::{IVec2, Vec2, Vec4};
use spirv_std::spirv;

/// Vertex `vertex_index` (0, 1 or 2) of the fullscreen triangle.
///
/// UVs (0, 0), (2, 0) and (0, 2) put the corners at (-1, -1), (3, -1) and
/// (-1, 3), enclosing clip space. The UV goes to the fragment stage; the
/// visible part spans UV 0 to 1.
#[spirv(vertex)]
pub fn vertex(
    #[spirv(vertex_index)] vertex_index: i32,
    out_uv: &mut Vec2,
    #[spirv(position)] position: &mut Vec4,
) {
    // Exact: both components are 0 or 2.
    let uv = IVec2::new((vertex_index << 1) & 2, vertex_index & 2).as_vec2();
    *out_uv = uv;
    *position = (uv * 2.0 - 1.0).extend(0.0).extend(1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vertex stage's outputs for `vertex_index`.
    fn run(vertex_index: i32) -> (Vec2, Vec4) {
        let (mut uv, mut position) = (Vec2::NAN, Vec4::NAN);
        vertex(vertex_index, &mut uv, &mut position);
        (uv, position)
    }

    #[test]
    fn the_vertices_enclose_clip_space() {
        let corners = [0, 1, 2].map(|index| run(index).1);
        assert_eq!(
            corners,
            [
                Vec4::new(-1.0, -1.0, 0.0, 1.0),
                Vec4::new(3.0, -1.0, 0.0, 1.0),
                Vec4::new(-1.0, 3.0, 0.0, 1.0),
            ]
        );
    }

    #[test]
    fn the_uvs_span_the_target_where_it_is_visible() {
        let uvs = [0, 1, 2].map(|index| run(index).0);
        assert_eq!(
            uvs,
            [
                Vec2::new(0.0, 0.0),
                Vec2::new(2.0, 0.0),
                Vec2::new(0.0, 2.0)
            ]
        );
    }
}
