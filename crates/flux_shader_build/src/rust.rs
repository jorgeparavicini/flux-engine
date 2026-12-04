//! Rust shaders through rust-gpu.

use std::fs;
use std::path::Path;

use cargo_gpu_install::install::Install;
use cargo_gpu_install::spirv_builder::{ModuleResult, SpirvMetadata};

use crate::Error;
use crate::catalog::CompiledShader;
use crate::spirv;

/// The compile target: SPIR-V for the engine's floor API.
const TARGET: &str = "spirv-unknown-vulkan1.3";

/// Every entry point of the shader crate at `dir`, compiled by rust-gpu into
/// one SPIR-V module each. In a `build_script`, the crate's sources are
/// reported to cargo and the build speaks its protocol.
///
/// The first build on a machine installs rust-gpu's pinned nightly and
/// builds its codegen backend (minutes; cached per user afterwards).
pub fn compile_crate(dir: &Path, build_script: bool) -> Result<Vec<CompiledShader>, Error> {
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))?;

    let mut install = Install::from_shader_crate(dir.clone());
    // A build script cannot answer the install prompt.
    install.auto_install_rust_toolchain = true;
    let backend = install
        .run()
        .map_err(|e| format!("installing rust-gpu: {e:#}"))?;

    let mut builder = backend.to_spirv_builder(dir, TARGET);
    // In a build script: reruns it when the shader crate changes, and
    // reports through cargo's build-script protocol.
    builder.build_script.defaults = build_script;
    // One module per entry point, as the catalog holds them.
    builder.multimodule = true;
    // Variable names survive into captures (RenderDoc, Xcode).
    builder.spirv_metadata = SpirvMetadata::NameVariables;
    let result = builder
        .build()
        .map_err(|e| format!("compiling the Rust shaders: {e:#}"))?;

    let ModuleResult::MultiModule(modules) = result.module else {
        return Err("rust-gpu built one module; expected one per entry point"
            .to_owned()
            .into());
    };
    modules
        .into_iter()
        .map(|(entry_point, path)| {
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let module = spirv::words(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            let stage = spirv::stage(&module).map_err(|e| format!("{entry_point}: {e}"))?;
            let name = shader_name(&entry_point, stage)?;
            Ok(CompiledShader {
                name,
                stage,
                entry_point,
                spirv: module,
            })
        })
        .collect()
}

/// The shader an entry point belongs to: `bloom` for `bloom::compute`. The
/// function must be named after the stage it runs in.
fn shader_name(entry_point: &str, stage: &str) -> Result<String, Error> {
    let function = stage.to_ascii_lowercase();
    match entry_point.split_once("::") {
        // Split at the first `::`, so a nested path leaves `::` in `actual`.
        Some((name, actual)) if actual == function => Ok(name.to_owned()),
        _ => Err(format!(
            "{entry_point}: a {stage} entry point must be `<shader>::{function}`, \
             declared as `pub fn {function}` in a module named after the shader"
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_names_the_shader() {
        assert_eq!(
            shader_name("fullscreen::vertex", "Vertex").expect("valid"),
            "fullscreen"
        );
        assert_eq!(
            shader_name("bloom::compute", "Compute").expect("valid"),
            "bloom"
        );
    }

    #[test]
    fn the_function_must_be_named_after_its_stage() {
        assert!(shader_name("fullscreen::main", "Vertex").is_err());
        assert!(
            shader_name("fullscreen::fragment", "Vertex").is_err(),
            "named for another stage"
        );
    }

    #[test]
    fn entry_points_sit_exactly_one_module_deep() {
        assert!(shader_name("vertex", "Vertex").is_err(), "no module");
        assert!(
            shader_name("post::bloom::fragment", "Fragment").is_err(),
            "nested"
        );
    }
}
