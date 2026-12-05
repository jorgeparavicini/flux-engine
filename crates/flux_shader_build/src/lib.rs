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
//! bindless table at the bindings the engine builds it with, and
//! `#include <flux/types.glsl>` the plain-data types of `flux_shader_types`
//! (`Vertex`, `ViewData`), checked against their Rust layouts.
//!
//! **Rust** (feature `rust`): a rust-gpu shader crate whose entry points are
//! named after their stage inside a module named after the shader
//! (`bloom::compute`) becomes `shaders::rust::bloom::COMPUTE`.
//!
//! Shaders are identified by their static's address, never by name, so
//! catalogs from different crates may reuse names freely.
//!
//! **Hot reload**: [`ShaderCatalog::build`] also gives the catalog a reload
//! directory (see [`reload`]) and names it in the generated code
//! (`RELOAD_DIR`, `RELOAD_FILES`), for `flux_shader_watch` to write into and
//! the engine to read from.

mod catalog;
mod glsl;
pub mod reload;
#[cfg(feature = "rust")]
mod rust;
// SPIR-V is parsed only for Rust shaders, whose stage is read from the module.
#[cfg(any(feature = "rust", test))]
mod spirv;
pub mod types;

use std::fmt;
use std::path::{Path, PathBuf};

/// Why a catalog could not be built; printed as-is when a build script
/// returns it.
#[derive(PartialEq, Eq)]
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
    /// Whether compiling runs in a build script, which reports what it
    /// reads to cargo.
    build_script: bool,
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
            build_script: false,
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

    /// A catalog compiling what `manifest` lists, for recompiling outside a
    /// build script (`flux_shader_watch`).
    ///
    /// # Errors
    ///
    /// When the manifest lists Rust crates and the `rust` feature is off.
    pub fn from_manifest(manifest: &reload::Manifest) -> Result<Self, Error> {
        let mut catalog = Self::new();
        catalog.glsl_dirs.clone_from(&manifest.glsl_dirs);
        #[cfg(feature = "rust")]
        catalog.rust_crates.clone_from(&manifest.rust_crates);
        #[cfg(not(feature = "rust"))]
        if !manifest.rust_crates.is_empty() {
            return Err(
                "the manifest lists Rust shader crates; enable the `rust` feature"
                    .to_owned()
                    .into(),
            );
        }
        Ok(catalog)
    }

    /// Compiles every shader and writes the catalog to
    /// `$OUT_DIR/shaders.rs`, its manifest to the crate's reload directory.
    /// Build scripts only.
    ///
    /// # Errors
    ///
    /// Fails when a shader does not compile, a name is not a Rust identifier
    /// or is used twice for one stage, a directory does not exist, or
    /// `OUT_DIR` is not set.
    pub fn build(mut self) -> Result<(), Error> {
        let out_dir = std::env::var_os("OUT_DIR")
            .ok_or_else(|| "OUT_DIR is not set: call build() from a build script".to_owned())?;
        let out_dir = PathBuf::from(out_dir);
        let package =
            std::env::var("CARGO_PKG_NAME").map_err(|e| format!("CARGO_PKG_NAME: {e}"))?;
        self.build_script = true;

        // The watcher runs from elsewhere: every path absolute.
        self.glsl_dirs = absolute(&self.glsl_dirs)?;
        #[cfg(feature = "rust")]
        {
            self.rust_crates = absolute(&self.rust_crates)?;
        }

        let reload_dir = reload::reload_dir(&out_dir, &package);
        if let Some(dir) = &reload_dir {
            self.write_manifest(dir, package)?;
        }
        let (glsl, rust) = self.compile_shaders()?;
        let source = catalog::generate(
            &self.engine_path,
            &glsl,
            rust.as_deref(),
            reload_dir.as_deref(),
        )?;
        write_file(&out_dir.join("shaders.rs"), source.as_bytes())
    }

    /// Compiles every shader and writes the catalog to `path`, without a
    /// reload directory.
    ///
    /// # Errors
    ///
    /// As [`Self::build`], or when `path` cannot be written.
    pub fn write_to(self, path: &Path) -> Result<(), Error> {
        let (glsl, rust) = self.compile_shaders()?;
        let source = catalog::generate(&self.engine_path, &glsl, rust.as_deref(), None)?;
        write_file(path, source.as_bytes())
    }

    /// Compiles every shader into the modules hot reload publishes, named as
    /// the generated catalog's `RELOAD_FILES` names them.
    ///
    /// # Errors
    ///
    /// When a shader does not compile.
    pub fn compile(&self) -> Result<Vec<reload::Module>, Error> {
        let (glsl, rust) = self.compile_shaders()?;
        let rust = rust.unwrap_or_default();
        Ok(glsl
            .into_iter()
            .map(|shader| (String::new(), shader))
            .chain(rust.into_iter().map(|shader| ("rust::".to_owned(), shader)))
            .map(|(prefix, shader)| reload::Module {
                file: reload::module_file(&format!("{prefix}{}", shader.name), shader.stage),
                spirv: shader.spirv,
            })
            .collect())
    }

    /// The GLSL shaders, and the Rust ones when there are Rust crates.
    fn compile_shaders(
        &self,
    ) -> Result<
        (
            Vec<catalog::CompiledShader>,
            Option<Vec<catalog::CompiledShader>>,
        ),
        Error,
    > {
        let mut glsl = Vec::new();
        for dir in &self.glsl_dirs {
            glsl.extend(glsl::compile_dir(dir, self.build_script)?);
        }

        #[cfg(feature = "rust")]
        let rust = if self.rust_crates.is_empty() {
            None
        } else {
            let mut rust = Vec::new();
            for dir in &self.rust_crates {
                rust.extend(rust::compile_crate(dir, self.build_script)?);
            }
            Some(rust)
        };
        #[cfg(not(feature = "rust"))]
        let rust = None;

        Ok((glsl, rust))
    }

    /// Writes the manifest of this catalog, belonging to `package`, into the
    /// reload directory `dir`.
    fn write_manifest(&self, dir: &Path, package: String) -> Result<(), Error> {
        let manifest = reload::Manifest {
            catalog: package,
            glsl_dirs: self.glsl_dirs.clone(),
            #[cfg(feature = "rust")]
            rust_crates: self.rust_crates.clone(),
            #[cfg(not(feature = "rust"))]
            rust_crates: Vec::new(),
            shared: shared_types_dir().into_iter().collect(),
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write_file(
            &dir.join(reload::MANIFEST_FILE),
            manifest.to_text().as_bytes(),
        )
    }
}

/// `paths`, absolute (relative ones resolve against the current directory:
/// the build script's crate).
fn absolute(paths: &[PathBuf]) -> Result<Vec<PathBuf>, Error> {
    paths
        .iter()
        .map(|path| {
            path.canonicalize()
                .map_err(|e| format!("{}: {e}", path.display()).into())
        })
        .collect()
}

/// `flux_shader_types`, which the engine and every Rust shader crate share:
/// a sibling of this crate in the engine's repository.
fn shared_types_dir() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../flux_shader_types")
        .canonicalize()
        .ok()
}

/// Writes `bytes` to `path`, naming the path in the error.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()).into())
}
