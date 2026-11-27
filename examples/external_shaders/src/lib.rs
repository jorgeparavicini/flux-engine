//! How a crate outside the engine (a game) brings its own shaders.
//!
//! - `build.rs` builds a catalog with `flux_shader_build`: GLSL files from
//!   `shaders/`, Rust shaders from the rust-gpu crate in `rust/` (a
//!   workspace of its own, excluded from the engine's).
//! - [`shaders`] includes it: `shaders::forward::VERTEX`,
//!   `shaders::rust::tint::FRAGMENT`, used in a `GraphicsPipelineDesc` like
//!   the engine's own.
//! - Shaders fit the engine's one pipeline layout: the bindless table from
//!   `#include <flux/bindless.glsl>`, push constants of at most
//!   `flux_shader_types::PUSH_CONSTANT_BYTES`, types shared with the GPU from
//!   `flux_shader_types` or a crate of the same kind.
//!
//! Names are free: this crate's `forward` is not the engine's `forward`.

/// This crate's shader catalog.
pub mod shaders {
    include!(concat!(env!("OUT_DIR"), "/shaders.rs"));
}

/// The `tint` shader's push constants: a pushed color, as the engine's
/// `solid_color` takes it.
pub use flux_shader_types::SolidColorPush as TintPush;
