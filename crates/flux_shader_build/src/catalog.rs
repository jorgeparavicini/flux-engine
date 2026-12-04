//! The generated catalog: one module per shader, one static per stage, and
//! `ALL`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use crate::Error;
use crate::reload::module_file;

/// One compiled shader, as the catalog lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledShader {
    /// Shared by the shader's stages: the GLSL file stem (`forward`) or the
    /// Rust module (`fullscreen`).
    pub name: String,
    /// The `ShaderStage` variant name (`Vertex`, `Fragment`, `Compute`).
    pub stage: &'static str,
    /// `main` for GLSL, the function's path for Rust (`fullscreen::vertex`).
    pub entry_point: String,
    /// The SPIR-V module, as 32-bit words.
    pub spirv: Vec<u32>,
}

/// SPIR-V words per line of generated source.
const WORDS_PER_LINE: usize = 8;

/// The catalog source: `glsl` shaders at the top level, `rust` ones inside
/// `pub mod rust` (absent without Rust shaders), then `ALL`, and the hot
/// reload names: `RELOAD_DIR` (`reload_dir`, if any) and `RELOAD_FILES`
/// (each shader's module file in it). Generated code reaches `ShaderSource`
/// and `ShaderStage` through `engine`.
pub fn generate(
    engine: &str,
    glsl: &[CompiledShader],
    rust: Option<&[CompiledShader]>,
    reload_dir: Option<&Path>,
) -> Result<String, Error> {
    check_names(glsl, "GLSL")?;
    if let Some(rust) = rust {
        check_names(rust, "Rust")?;
    }

    let mut out = String::new();
    let mut statics = modules(&mut out, engine, &sorted(glsl), "");
    if let Some(rust) = rust {
        out.push_str("pub mod rust {\n");
        statics.extend(modules(&mut out, engine, &sorted(rust), "rust::"));
        out.push_str("}\n");
    }

    let _ = writeln!(out, "pub static ALL: &[&{engine}::ShaderSource] = &[");
    for (path, _) in &statics {
        let _ = writeln!(out, "    &{path},");
    }
    out.push_str("];\n");

    // Debug formatting escapes the path into a valid string literal
    // (backslashes on Windows included).
    let dir = reload_dir.map_or_else(
        || "None".to_owned(),
        |dir| format!("Some({:?})", dir.display().to_string()),
    );
    let _ = writeln!(out, "pub const RELOAD_DIR: Option<&str> = {dir};");
    let _ = writeln!(
        out,
        "pub static RELOAD_FILES: &[(&{engine}::ShaderSource, &str)] = &["
    );
    for (path, file) in &statics {
        let _ = writeln!(out, "    (&{path}, {file:?}),");
    }
    out.push_str("];\n");
    Ok(out)
}

/// Every name in `shaders` is a Rust identifier, and no name has a stage
/// twice (two directories may not both hold `bloom.frag`).
fn check_names(shaders: &[CompiledShader], language: &str) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for shader in shaders {
        if !is_identifier(&shader.name) {
            return Err(format!(
                "{language} shader `{}`: the name must be a Rust identifier \
                 (ASCII letters, digits and `_`, not starting with a digit)",
                shader.name
            )
            .into());
        }
        if !seen.insert((shader.name.as_str(), shader.stage)) {
            return Err(format!(
                "{language} shader `{}` has two {} stages",
                shader.name, shader.stage
            )
            .into());
        }
    }
    Ok(())
}

/// `shaders` by name, then stage: input orders (directory listings, maps)
/// are not to be relied on, and the output must be stable.
fn sorted(shaders: &[CompiledShader]) -> Vec<&CompiledShader> {
    let mut sorted: Vec<&CompiledShader> = shaders.iter().collect();
    sorted.sort_unstable_by_key(|shader| (shader.name.as_str(), shader.stage));
    sorted
}

/// One module per name in `sorted`, one static per stage, written into
/// `out`. `prefix` is the path of the module they are written in. Returns
/// each static's path and its hot-reload module file.
fn modules(
    out: &mut String,
    engine: &str,
    sorted: &[&CompiledShader],
    prefix: &str,
) -> Vec<(String, String)> {
    let mut statics = Vec::with_capacity(sorted.len());
    for (index, shader) in sorted.iter().enumerate() {
        if index == 0 || sorted[index - 1].name != shader.name {
            let _ = writeln!(out, "pub mod {} {{", shader.name);
        }

        let constant = shader.stage.to_ascii_uppercase();
        let _ = writeln!(
            out,
            "    pub static {constant}: {engine}::ShaderSource = {engine}::ShaderSource {{"
        );
        let _ = writeln!(out, "        name: \"{prefix}{}\",", shader.name);
        let _ = writeln!(
            out,
            "        stage: {engine}::ShaderStage::{},",
            shader.stage
        );
        let _ = writeln!(out, "        entry_point: c{:?},", shader.entry_point);
        out.push_str("        spirv: &[\n");
        for line in shader.spirv.chunks(WORDS_PER_LINE) {
            out.push_str("           ");
            for word in line {
                // Digit separators keep clippy's `unreadable_literal` quiet.
                let _ = write!(out, " 0x{:04x}_{:04x},", word >> 16, word & 0xffff);
            }
            out.push('\n');
        }
        out.push_str("        ],\n    };\n");
        let name = format!("{prefix}{}", shader.name);
        statics.push((
            format!("{name}::{constant}"),
            module_file(&name, shader.stage),
        ));

        if sorted
            .get(index + 1)
            .is_none_or(|next| next.name != shader.name)
        {
            out.push_str("}\n");
        }
    }
    statics
}

/// Whether `name` can be used as a module name as written.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader(name: &str, stage: &'static str, entry_point: &str) -> CompiledShader {
        CompiledShader {
            name: name.to_owned(),
            stage,
            entry_point: entry_point.to_owned(),
            spirv: vec![crate::spirv::MAGIC, 0x0001_0600],
        }
    }

    #[test]
    fn glsl_shaders_get_one_module_with_a_static_per_stage() {
        let glsl = [
            shader("forward", "Vertex", "main"),
            shader("forward", "Fragment", "main"),
        ];
        let source = generate("crate", &glsl, None, None).expect("catalog");

        assert_eq!(source.matches("pub mod forward {").count(), 1);
        assert!(source.contains("pub static VERTEX: crate::ShaderSource"));
        assert!(source.contains("pub static FRAGMENT: crate::ShaderSource"));
        assert!(source.contains("stage: crate::ShaderStage::Fragment,"));
        assert!(source.contains("entry_point: c\"main\","));
        assert!(source.contains("0x0723_0203, 0x0001_0600,"));
        assert!(
            source.contains("    &forward::FRAGMENT,\n    &forward::VERTEX,\n"),
            "ALL lists every static, sorted: {source}"
        );
        assert!(
            !source.contains("pub mod rust"),
            "no Rust shaders, no module"
        );
    }

    #[test]
    fn rust_shaders_live_in_their_own_module_under_prefixed_names() {
        let glsl = [shader("fullscreen", "Vertex", "main")];
        let rust = [shader("fullscreen", "Vertex", "fullscreen::vertex")];
        let source = generate("::engine", &glsl, Some(&rust), None).expect("catalog");

        assert!(source.contains("pub mod rust {\npub mod fullscreen {"));
        assert!(source.contains("name: \"rust::fullscreen\","));
        assert!(source.contains("entry_point: c\"fullscreen::vertex\","));
        assert!(source.contains("pub static ALL: &[&::engine::ShaderSource]"));
        assert!(source.contains("    &rust::fullscreen::VERTEX,\n"));
    }

    #[test]
    fn the_output_is_independent_of_input_order() {
        let a = shader("a", "Vertex", "main");
        let b = shader("b", "Vertex", "main");
        assert_eq!(
            generate("crate", &[a.clone(), b.clone()], None, None).expect("catalog"),
            generate("crate", &[b, a], None, None).expect("catalog")
        );
    }

    #[test]
    fn names_must_be_identifiers() {
        let error = generate("crate", &[shader("2d-blit", "Vertex", "main")], None, None)
            .expect_err("not an identifier");
        assert!(format!("{error}").contains("`2d-blit`"));
    }

    #[test]
    fn a_name_may_have_each_stage_once() {
        let twice = [
            shader("bloom", "Fragment", "main"),
            shader("bloom", "Fragment", "main"),
        ];
        let error = generate("crate", &twice, None, None).expect_err("duplicate stage");
        assert!(format!("{error}").contains("two Fragment stages"));
    }

    #[test]
    fn every_shader_is_listed_with_its_reload_file() {
        let glsl = [shader("forward", "Fragment", "main")];
        let rust = [shader("fullscreen", "Vertex", "fullscreen::vertex")];
        let source = generate(
            "crate",
            &glsl,
            Some(&rust),
            Some(Path::new("/t/debug/flux-shaders/game")),
        )
        .expect("catalog");

        assert!(source.contains(
            "pub const RELOAD_DIR: Option<&str> = Some(\"/t/debug/flux-shaders/game\");"
        ));
        assert!(source.contains("    (&forward::FRAGMENT, \"forward.fragment.spv\"),\n"));
        assert!(
            source.contains("    (&rust::fullscreen::VERTEX, \"rust.fullscreen.vertex.spv\"),\n")
        );
    }

    #[test]
    fn without_a_reload_directory_the_catalog_says_so() {
        let source =
            generate("crate", &[shader("a", "Vertex", "main")], None, None).expect("catalog");
        assert!(source.contains("pub const RELOAD_DIR: Option<&str> = None;"));
    }

    #[test]
    fn glsl_and_rust_may_share_a_name() {
        let glsl = [shader("blit", "Vertex", "main")];
        let rust = [shader("blit", "Vertex", "blit::vertex")];
        assert!(generate("crate", &glsl, Some(&rust), None).is_ok());
    }
}
