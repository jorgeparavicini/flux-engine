#version 460
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_scalar_block_layout : require

// Pulls its vertex by `gl_VertexIndex` from a buffer named by device address
// in the push constants; the pipeline declares no vertex input. For indexed
// draws `gl_VertexIndex` is the index buffer's value.

// Mirrors the CPU vertex (`CoolVertex`): six tightly packed floats.
struct Vertex {
    vec3 position;
    vec3 color;
};

layout(buffer_reference, scalar, buffer_reference_align = 4) readonly buffer VertexBuffer {
    Vertex data[];
};

// Mirrors `ViewData`: written once per frame slot.
layout(buffer_reference, scalar, buffer_reference_align = 16) readonly buffer View {
    mat4 view_projection;
};

// Mirrors `ForwardPush`.
layout(push_constant, scalar) uniform Push {
    VertexBuffer vertices;
    View view;
} push;

layout(location = 0) out vec3 outColor;

void main() {
    Vertex vertex = push.vertices.data[gl_VertexIndex];
    gl_Position = push.view.view_projection * vec4(vertex.position, 1.0);
    outColor = vertex.color;
}
