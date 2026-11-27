//! Compiles shaders into a *catalog*: a generated Rust module of typed
//! `ShaderSource` statics, so naming a shader that does not exist fails to
//! compile. Called from a build script, by the engine for its own shaders
//! and by any crate that brings its own.
//!
//! ```no_run
//! // build.rs
//! fn main() -> Result<(), flux_shader_build::Error> {
//!     flux_shader_build::ShaderCatalog::new()
//!         .glsl_dir("shaders")
//!         .build()
//! }
//! ```
//!
//! ```ignore
//! // src/lib.rs: `shaders::tonemap::FRAGMENT`, `shaders::rust::bloom::COMPUTE`
//! pub mod shaders {
//!     include!(concat!(env!("OUT_DIR"), "/shaders.rs"));
//! }
//! ```
//!
//! **GLSL**: every `<name>.vert`, `.frag` and `.comp` file in a directory
//! becomes `shaders::<name>::VERTEX` (and so on), entry point `main`.
//! `.glsl` files are only included. `#include "file.glsl"` resolves next to
//! the including file; `#include <flux/bindless.glsl>` declares the engine's
//! bindless table at the bindings the engine builds it with.
//!
//! **Rust** (feature `rust`): a rust-gpu shader crate whose entry points are
//! named after their stage inside a module named after the shader
//! (`bloom::compute`) becomes `shaders::rust::bloom::COMPUTE`.
//!
//! Shaders are identified by their static's address, never by name, so
//! catalogs from different crates may reuse names freely.

mod catalog;
mod glsl;
#[cfg(feature = "rust")]
mod rust;
// SPIR-V is parsed only for Rust shaders, whose stage is read from the module.
#[cfg(any(feature = "rust", test))]
mod spirv;

use std::fmt;
use std::path::{Path, PathBuf};

/// Why a catalog could not be built; printed as-is when a build script
/// returns it.
pub struct Error(String);

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self(message)
    }
}

/// The shaders one catalog holds, and where its generated code finds the
/// engine.
#[derive(Debug, Clone)]
pub struct ShaderCatalog {
    glsl_dirs: Vec<PathBuf>,
    #[cfg(feature = "rust")]
    rust_crates: Vec<PathBuf>,
    engine_path: String,
}

impl Default for ShaderCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl ShaderCatalog {
    /// An empty catalog whose code refers to the engine as
    /// `::flux_renderer_vulkan`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            glsl_dirs: Vec::new(),
            #[cfg(feature = "rust")]
            rust_crates: Vec::new(),
            engine_path: "::flux_renderer_vulkan".to_owned(),
        }
    }

    /// Adds every GLSL shader in `dir`, relative to the build script's crate.
    #[must_use]
    pub fn glsl_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.glsl_dirs.push(dir.into());
        self
    }

    /// Adds every entry point of the rust-gpu shader crate at `dir`, relative
    /// to the build script's crate. The crate must be outside the building
    /// workspace (its own `[workspace]`), as rust-gpu builds it on its own
    /// toolchain.
    #[cfg(feature = "rust")]
    #[must_use]
    pub fn rust_crate(mut self, dir: impl Into<PathBuf>) -> Self {
        self.rust_crates.push(dir.into());
        self
    }

    /// The path the generated code reaches `ShaderSource` and `ShaderStage`
    /// through: `::flux_renderer_vulkan` by default, `crate` inside the
    /// engine, or wherever a crate re-exports them.
    #[must_use]
    pub fn engine_path(mut self, path: impl Into<String>) -> Self {
        self.engine_path = path.into();
        self
    }

    /// Compiles every shader and writes the catalog to
    /// `$OUT_DIR/shaders.rs`. Build scripts only.
    ///
    /// # Errors
    ///
    /// Fails when a shader does not compile, a name is not a Rust identifier
    /// or is used twice for one stage, or `OUT_DIR` is not set.
    pub fn build(self) -> Result<(), Error> {
        let out_dir = std::env::var_os("OUT_DIR")
            .ok_or_else(|| "OUT_DIR is not set: call build() from a build script".to_owned())?;
        self.write_to(&Path::new(&out_dir).join("shaders.rs"))
    }

    /// Compiles every shader and writes the catalog to `path`.
    ///
    /// # Errors
    ///
    /// As [`Self::build`], or when `path` cannot be written.
    pub fn write_to(self, path: &Path) -> Result<(), Error> {
        let mut glsl = Vec::new();
        for dir in &self.glsl_dirs {
            glsl.extend(glsl::compile_dir(dir)?);
        }

        #[cfg(feature = "rust")]
        let rust = if self.rust_crates.is_empty() {
            None
        } else {
            let mut rust = Vec::new();
            for dir in &self.rust_crates {
                rust.extend(rust::compile_crate(dir)?);
            }
            Some(rust)
        };
        #[cfg(not(feature = "rust"))]
        let rust: Option<Vec<catalog::CompiledShader>> = None;

        let source = catalog::generate(&self.engine_path, &glsl, rust.as_deref())?;
        std::fs::write(path, source)
            .map_err(|e| format!("cannot write {}: {e}", path.display()).into())
    }
}
