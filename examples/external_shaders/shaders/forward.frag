#version 460
#include <flux/bindless.glsl>

// Samples one texture of the engine's bindless table.

layout(push_constant) uniform Push {
    uint texture_index;
    uint sampler_index;
} push;

layout(location = 0) in vec2 inUv;
layout(location = 0) out vec4 outColor;

void main() {
    outColor = texture(
        sampler2D(flux_textures[push.texture_index], flux_samplers[push.sampler_index]),
        inUv
    );
}
