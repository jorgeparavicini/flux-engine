// Shared by this crate's shaders: included by its neighbours.

// The fullscreen triangle's UV for `vertex_index`: (0, 0), (2, 0), (0, 2).
vec2 fullscreen_uv(int vertex_index) {
    return vec2((vertex_index << 1) & 2, vertex_index & 2);
}
