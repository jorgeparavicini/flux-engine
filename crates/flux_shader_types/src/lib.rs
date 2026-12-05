//! Types shared by the engine and its Rust shaders: push constants, and the
//! buffers shaders read. Both sides compile these exact definitions, so a
//! layout they disagree on cannot be written.
//!
//! Every type is `#[repr(C)]`, and its size is asserted at compile time on
//! both targets: a field added, removed or reordered breaks the build of the
//! engine and of the shaders alike, not a frame at runtime. On the CPU each
//! type is also `bytemuck::Pod`, so the engine can upload it as bytes.

#![no_std]

use glam::{Mat4, Vec3, Vec4};

// ── The binding interface ──────────────────────────────────────────────────
//
// Every pipeline, the engine's and a game's, shares one layout: the global
// bindless table in one descriptor set, and one push-constant block visible
// to every stage. A shader that declares anything else does not fit it.

/// The descriptor set of the global bindless table.
pub const GLOBAL_SET: u32 = 0;
/// The binding of the table's sampled-image array (`texture2D[]`).
pub const TEXTURE_BINDING: u32 = 0;
/// The binding of the table's sampler array (`sampler[]`).
pub const SAMPLER_BINDING: u32 = 1;
/// The bytes of the push-constant block: 128, what Vulkan guarantees on
/// every device. Per-draw data that does not fit is read through a buffer
/// device address instead.
pub const PUSH_CONSTANT_BYTES: u32 = 128;

/// Fails the build when `T` does not fit the push-constant block. Use it next
/// to every push-constant type: `const _: () = assert_push_constants::<T>();`.
///
/// # Panics
///
/// When `T` is larger than [`PUSH_CONSTANT_BYTES`] or not a whole number of
/// 4-byte words. Evaluated in a constant, the panic is a compile error.
pub const fn assert_push_constants<T>() {
    assert!(
        size_of::<T>() <= PUSH_CONSTANT_BYTES as usize,
        "the type exceeds the 128-byte push-constant block"
    );
    assert!(
        size_of::<T>().is_multiple_of(4),
        "push constants are written in 4-byte words"
    );
}

/// The `solid_color` fragment shader's push constants.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(target_arch = "spirv"), derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct SolidColorPush {
    /// Written to every covered pixel, in the target's format.
    pub color: Vec4,
}

const _: () = assert!(size_of::<SolidColorPush>() == 16);
const _: () = assert_push_constants::<SolidColorPush>();

// ── The forward pass ───────────────────────────────────────────────────────
//
// The forward shaders read `Vertex` and `ViewData` through buffer device
// addresses, laid out with GLSL's `scalar` block layout: no padding beyond
// each field's own size. `<flux/types.glsl>` declares both for GLSL, checked
// against these definitions when shaders compile.

/// One mesh vertex, as the forward pass pulls it by `gl_VertexIndex`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(target_arch = "spirv"), derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct Vertex {
    /// Object space.
    pub position: Vec3,
    /// Linear RGB, interpolated across the triangle.
    pub color: Vec3,
}

const _: () = assert!(size_of::<Vertex>() == 24);

/// What every draw of a frame shares, written once per frame slot.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(target_arch = "spirv"), derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct ViewData {
    /// World space to clip space.
    pub view_projection: Mat4,
}

const _: () = assert!(size_of::<ViewData>() == 64);

/// The forward shader's push constants: where this draw's data lives.
///
/// GLSL declares the two addresses as buffer references of its own types,
/// so this block is mirrored by hand in `forward.vert`; its size is what
/// both sides check.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_arch = "spirv"), derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct ForwardPush {
    /// Device address of the mesh's [`Vertex`] array.
    pub vertices: u64,
    /// Device address of this frame slot's [`ViewData`].
    pub view: u64,
}

const _: () = assert!(size_of::<ForwardPush>() == 16);
const _: () = assert_push_constants::<ForwardPush>();
