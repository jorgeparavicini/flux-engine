//! GLSL through shaderc, with the engine's built-in includes.

use std::fs;
use std::path::Path;

use flux_shader_types::{GLOBAL_SET, PUSH_CONSTANT_BYTES, SAMPLER_BINDING, TEXTURE_BINDING};

use crate::Error;
use crate::catalog::CompiledShader;
use crate::types::{TYPES_INCLUDE, types_glsl};

/// The built-in include declaring the engine's bindless table, at the set
/// and bindings the engine builds it with.
pub const BINDLESS_INCLUDE: &str = "flux/bindless.glsl";

/// The source of [`BINDLESS_INCLUDE`].
fn bindless_glsl() -> String {
    format!(
        "\
// The engine's global bindless table. Index with `nonuniformEXT(i)` where
// the index varies within a draw.
#extension GL_EXT_nonuniform_qualifier : require

layout(set = {GLOBAL_SET}, binding = {TEXTURE_BINDING}) uniform texture2D flux_textures[];
layout(set = {GLOBAL_SET}, binding = {SAMPLER_BINDING}) uniform sampler flux_samplers[];

// Push-constant blocks must fit in this many bytes.
#define FLUX_PUSH_CONSTANT_BYTES {PUSH_CONSTANT_BYTES}
"
    )
}

/// Every `.vert`, `.frag` and `.comp` file in `dir`, compiled for the
/// engine's floor (Vulkan 1.3). `.glsl` files are includes, compiled only
/// where included; hidden files are skipped; anything else is an error.
/// In a `build_script`, every file read is reported to cargo, so editing it
/// reruns the script.
pub fn compile_dir(dir: &Path, build_script: bool) -> Result<Vec<CompiledShader>, Error> {
    if build_script {
        println!("cargo:rerun-if-changed={}", dir.display());
    }

    let compiler =
        shaderc::Compiler::new().map_err(|e| format!("failed to initialize shaderc: {e}"))?;
    let mut options = shaderc::CompileOptions::new()
        .map_err(|e| format!("failed to create shaderc options: {e}"))?;
    // The engine's floor: Vulkan 1.3, so shaders may use what it guarantees
    // (buffer device addresses, non-uniform descriptor indexing).
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_3 as u32,
    );
    options.set_include_callback(move |requested, kind, requesting, depth| {
        resolve_include(requested, kind, requesting, depth, build_script)
    });

    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut shaders = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("unreadable entry in {}: {e}", dir.display()))?
            .path();
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{}: file name is not UTF-8", path.display()))?;
        // Hidden files are tooling noise (`.DS_Store` on macOS), not shaders.
        if file_name.starts_with('.') {
            continue;
        }

        let (kind, stage) = match path.extension().and_then(|e| e.to_str()) {
            Some("vert") => (shaderc::ShaderKind::Vertex, "Vertex"),
            Some("frag") => (shaderc::ShaderKind::Fragment, "Fragment"),
            Some("comp") => (shaderc::ShaderKind::Compute, "Compute"),
            Some("glsl") => continue,
            _ => {
                return Err(format!(
                    "{}: not a shader (expected .vert, .frag, .comp, or .glsl for includes)",
                    path.display()
                )
                .into());
            }
        };
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{}: file stem is not UTF-8", path.display()))?;

        let source = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        // The full path names the file in errors and anchors relative
        // includes; shaderc's message already carries the line.
        let artifact = compiler
            .compile_into_spirv(
                &source,
                kind,
                &path.display().to_string(),
                "main",
                Some(&options),
            )
            .map_err(|e| e.to_string())?;

        shaders.push(CompiledShader {
            name: name.to_owned(),
            stage,
            entry_point: "main".to_owned(),
            spirv: artifact.as_binary().to_vec(),
        });
    }
    Ok(shaders)
}

/// Resolves `#include "file"` next to the including file, and
/// `#include <flux/...>` to the built-in includes: the bindless table and
/// the shared types.
fn resolve_include(
    requested: &str,
    kind: shaderc::IncludeType,
    requesting: &str,
    _depth: usize,
    build_script: bool,
) -> shaderc::IncludeCallbackResult {
    match kind {
        shaderc::IncludeType::Standard if requested == BINDLESS_INCLUDE => {
            Ok(shaderc::ResolvedInclude {
                resolved_name: format!("<{BINDLESS_INCLUDE}>"),
                content: bindless_glsl(),
            })
        }
        shaderc::IncludeType::Standard if requested == TYPES_INCLUDE => {
            Ok(shaderc::ResolvedInclude {
                resolved_name: format!("<{TYPES_INCLUDE}>"),
                content: types_glsl().map_err(|e| e.to_string())?,
            })
        }
        shaderc::IncludeType::Standard => Err(format!(
            "unknown include <{requested}>; the built-in ones are <{BINDLESS_INCLUDE}> and \
             <{TYPES_INCLUDE}>, and files of your own are included with quotes"
        )),
        shaderc::IncludeType::Relative => {
            let path = Path::new(requesting)
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(requested);
            let content =
                fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if build_script {
                println!("cargo:rerun-if-changed={}", path.display());
            }
            Ok(shaderc::ResolvedInclude {
                resolved_name: path.display().to_string(),
                content,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A fresh directory of its own under the system temp directory, filled
    /// with `files`, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn with(name: &str, files: &[(&str, &str)]) -> Self {
            let path = std::env::temp_dir()
                .join(format!("flux-shader-build-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            for (file, content) in files {
                fs::write(path.join(file), content).expect("write");
            }
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const VERTEX: &str = "#version 460\nvoid main() { gl_Position = vec4(0); }\n";

    #[test]
    fn each_shader_file_becomes_one_stage_and_includes_are_skipped() {
        let dir = TempDir::with(
            "stages",
            &[
                ("blit.vert", VERTEX),
                (
                    "blit.frag",
                    "#version 460\nlayout(location = 0) out vec4 c;\nvoid main() { c = vec4(1); }\n",
                ),
                ("common.glsl", "this is not compiled on its own"),
                (".DS_Store", "tooling noise"),
            ],
        );
        let mut shaders = compile_dir(&dir.0, false).expect("compiles");
        shaders.sort_by_key(|shader| shader.stage);

        assert_eq!(shaders.len(), 2);
        assert_eq!(
            (shaders[0].name.as_str(), shaders[0].stage),
            ("blit", "Fragment")
        );
        assert_eq!(
            (shaders[1].name.as_str(), shaders[1].stage),
            ("blit", "Vertex")
        );
        assert!(shaders.iter().all(|shader| shader.entry_point == "main"));
    }

    #[test]
    fn files_include_their_neighbours() {
        let dir = TempDir::with(
            "relative",
            &[
                (
                    "common.glsl",
                    "vec4 origin() { return vec4(0, 0, 0, 1); }\n",
                ),
                (
                    "point.vert",
                    "#version 460\n#include \"common.glsl\"\nvoid main() { gl_Position = origin(); }\n",
                ),
            ],
        );
        assert_eq!(compile_dir(&dir.0, false).expect("compiles").len(), 1);
    }

    #[test]
    fn the_bindless_include_declares_the_engine_table() {
        let dir = TempDir::with(
            "bindless",
            &[(
                "textured.frag",
                "#version 460\n#include <flux/bindless.glsl>\n\
                 layout(push_constant) uniform Push { uint texture; uint sampler_; } push;\n\
                 layout(location = 0) in vec2 uv;\nlayout(location = 0) out vec4 c;\n\
                 void main() {\n\
                     c = texture(sampler2D(flux_textures[push.texture], flux_samplers[push.sampler_]), uv);\n\
                 }\n",
            )],
        );
        assert_eq!(compile_dir(&dir.0, false).expect("compiles").len(), 1);
        let include = bindless_glsl();
        assert!(include.contains(&format!(
            "layout(set = {GLOBAL_SET}, binding = {TEXTURE_BINDING}) uniform texture2D flux_textures[];"
        )));
        assert!(include.contains(&format!(
            "layout(set = {GLOBAL_SET}, binding = {SAMPLER_BINDING}) uniform sampler flux_samplers[];"
        )));
    }

    #[test]
    fn the_types_include_declares_the_shared_types() {
        let dir = TempDir::with(
            "types",
            &[(
                "pulled.vert",
                "#version 460
                 #extension GL_EXT_buffer_reference : require
                 #extension GL_EXT_scalar_block_layout : require
                 #include <flux/types.glsl>
                 layout(buffer_reference, scalar) readonly buffer Vertices { Vertex data[]; };
                 layout(buffer_reference, scalar) readonly buffer View { ViewData data; };
                 layout(push_constant, scalar) uniform Push { Vertices vertices; View view; } push;
                 void main() {
                     Vertex v = push.vertices.data[gl_VertexIndex];
                     gl_Position = push.view.data.view_projection * vec4(v.position, 1.0);
                 }
",
            )],
        );
        assert_eq!(compile_dir(&dir.0, false).expect("compiles").len(), 1);
    }

    #[test]
    fn an_unknown_builtin_include_is_an_error_naming_the_known_ones() {
        let dir = TempDir::with(
            "unknown",
            &[(
                "bad.vert",
                "#version 460\n#include <flux/nope.glsl>\nvoid main() {}\n",
            )],
        );
        let error = compile_dir(&dir.0, false).expect_err("unknown include");
        assert!(format!("{error}").contains("flux/bindless.glsl"), "{error}");
        assert!(format!("{error}").contains("flux/types.glsl"), "{error}");
    }

    #[test]
    fn a_file_that_is_no_shader_is_an_error() {
        let dir = TempDir::with("stray", &[("notes.txt", "")]);
        assert!(compile_dir(&dir.0, false).is_err());
    }
}
