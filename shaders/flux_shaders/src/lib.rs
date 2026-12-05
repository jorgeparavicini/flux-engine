//! The engine's Rust shaders.
//!
//! One module per shader, with one entry point per stage, named after the
//! stage: `fullscreen::vertex`. The engine's build compiles each entry point
//! to its own SPIR-V module and lists it in the shader catalog as
//! `shaders::rust::fullscreen::VERTEX`, beside the GLSL shaders.
//!
//! Types the engine also sees (push constants, buffer contents) come from
//! `flux_shader_types`, never from here, so both sides agree on their layout
//! by construction.

#![no_std]

pub mod forward;
pub mod fullscreen;
pub mod solid_color;
