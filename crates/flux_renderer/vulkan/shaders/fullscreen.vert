#version 460

// One triangle covering the whole target, from `gl_VertexIndex` alone: draw
// three vertices with no vertex buffer. Vertices land at (-1,-1), (3,-1) and
// (-1,3) in clip space; the rasterizer clips the excess.

layout(location = 0) out vec2 outUv;

void main() {
    vec2 uv = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    outUv = uv;
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}
