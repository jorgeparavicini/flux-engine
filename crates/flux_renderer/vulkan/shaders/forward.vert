#version 460
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_scalar_block_layout : require

// Pulls its vertex by `gl_VertexIndex` from a buffer named by device address
// in the push constants; the pipeline declares no vertex input. For indexed
// draws `gl_VertexIndex` is the index buffer's value.

// `Vertex` and `ViewData`, as `flux_shader_types` defines them.
#include <flux/types.glsl>

layout(buffer_reference, scalar, buffer_reference_align = 4) readonly buffer VertexBuffer {
    Vertex data[];
};

// Written once per frame slot.
layout(buffer_reference, scalar, buffer_reference_align = 16) readonly buffer View {
    ViewData data;
};

// Mirrors `ForwardPush`: the two addresses, as the buffers they name.
layout(push_constant, scalar) uniform Push {
    VertexBuffer vertices;
    View view;
} push;

layout(location = 0) out vec3 outColor;

void main() {
    Vertex vertex = push.vertices.data[gl_VertexIndex];
    gl_Position = push.view.data.view_projection * vec4(vertex.position, 1.0);
    outColor = vertex.color;
}
