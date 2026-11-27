#version 460
#include "common.glsl"

// Named like the engine's forward shader on purpose: catalogs never alias.

layout(location = 0) out vec2 outUv;

void main() {
    outUv = fullscreen_uv(gl_VertexIndex);
    gl_Position = vec4(outUv * 2.0 - 1.0, 0.0, 1.0);
}
