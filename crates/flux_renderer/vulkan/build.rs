use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::{env, fs};

/// One shader compiled by this build, as the catalog generator needs it.
struct CompiledShader {
    /// The file stem, shared by a module's stages (`forward`).
    name: String,
    /// The `ShaderStage` variant name (`Vertex`, `Fragment`, `Compute`).
    stage: &'static str,
    /// The compiled SPIR-V module: the sequence of 32-bit words the format
    /// is defined in, as Vulkan consumes it.
    spirv: Vec<u32>,
}

/// Why the build failed; printed as-is when `main` returns it.
struct BuildError(String);

impl fmt::Debug for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for BuildError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

fn main() -> Result<(), BuildError> {
    println!("cargo:rerun-if-changed=shaders");

    let out_dir = PathBuf::from(env::var("OUT_DIR").map_err(|e| format!("OUT_DIR: {e}"))?);
    let compiler =
        shaderc::Compiler::new().map_err(|e| format!("failed to initialize shaderc: {e}"))?;
    let mut options = shaderc::CompileOptions::new()
        .map_err(|e| format!("failed to create shaderc options: {e}"))?;
    // The renderer's floor: Vulkan 1.3, so shaders may use what it guarantees
    // (buffer device addresses, non-uniform descriptor indexing).
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_3 as u32,
    );
    let mut shaders: Vec<CompiledShader> = Vec::new();

    let entries = fs::read_dir("shaders").map_err(|e| format!("shaders/: {e}"))?;
    for entry in entries {
        let path = entry
            .map_err(|e| format!("unreadable entry in shaders/: {e}"))?
            .path();
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{}: file name is not UTF-8", path.display()))?;
        // Hidden files are tooling noise (`.DS_Store` on macOS), not shaders.
        if file_name.starts_with('.') {
            continue;
        }

        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{}: file stem is not UTF-8", path.display()))?;

        let (kind, stage) = match path.extension().and_then(|e| e.to_str()) {
            Some("vert") => (shaderc::ShaderKind::Vertex, "Vertex"),
            Some("frag") => (shaderc::ShaderKind::Fragment, "Fragment"),
            Some("comp") => (shaderc::ShaderKind::Compute, "Compute"),
            _ => {
                return Err(format!(
                    "{}: not a shader (expected .vert, .frag, or .comp)",
                    path.display()
                )
                .into());
            }
        };
        println!("cargo:rerun-if-changed={}", path.display());

        let source = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        // shaderc's message already names the file and line.
        let artifact = compiler
            .compile_into_spirv(&source, kind, file_name, "main", Some(&options))
            .map_err(|e| e.to_string())?;

        shaders.push(CompiledShader {
            stage,
            name: stem.to_owned(),
            spirv: artifact.as_binary().to_vec(),
        });
    }

    write_catalog(&out_dir, &shaders)
}

/// SPIR-V words per line of generated source.
const WORDS_PER_LINE: usize = 8;

/// Writes `shaders.rs`, the module `pipeline::shader::shaders` includes:
/// one `pub mod <name>` per file stem holding one `ShaderSource` static per
/// stage (`forward::VERTEX`), then `ALL` listing every static.
fn write_catalog(out_dir: &Path, compiled: &[CompiledShader]) -> Result<(), BuildError> {
    if let Some(shader) = compiled.iter().find(|shader| !is_identifier(&shader.name)) {
        return Err(format!(
            "shaders/{}.*: the file stem must be a Rust identifier \
             (ASCII letters, digits and `_`, not starting with a digit)",
            shader.name
        )
        .into());
    }

    // Directory order is unspecified; sorting keeps the output stable.
    let mut sorted: Vec<&CompiledShader> = compiled.iter().collect();
    sorted.sort_unstable_by_key(|shader| (shader.name.as_str(), shader.stage));

    let catalog = generate_catalog(&sorted).map_err(|e| format!("generating shaders.rs: {e}"))?;
    fs::write(out_dir.join("shaders.rs"), catalog)
        .map_err(|e| format!("failed to write shaders.rs: {e}").into())
}

/// The catalog source for `sorted`, whose stages of one name are adjacent.
fn generate_catalog(sorted: &[&CompiledShader]) -> Result<String, fmt::Error> {
    const SOURCE: &str = "crate::pipeline::shader::ShaderSource";
    const STAGE: &str = "crate::pipeline::shader::ShaderStage";

    let mut out = String::new();
    let mut statics = Vec::with_capacity(sorted.len());

    for (index, shader) in sorted.iter().enumerate() {
        let opens_module = index == 0 || sorted[index - 1].name != shader.name;
        if opens_module {
            writeln!(out, "pub mod {} {{", shader.name)?;
        }

        let constant = shader.stage.to_ascii_uppercase();
        writeln!(out, "    pub static {constant}: {SOURCE} = {SOURCE} {{")?;
        writeln!(out, "        name: {:?},", shader.name)?;
        writeln!(out, "        stage: {STAGE}::{},", shader.stage)?;
        writeln!(out, "        entry_point: c\"main\",")?;
        writeln!(out, "        spirv: &[")?;
        for line in shader.spirv.chunks(WORDS_PER_LINE) {
            write!(out, "           ")?;
            for word in line {
                // Digit separators keep clippy's `unreadable_literal` quiet.
                write!(out, " 0x{:04x}_{:04x},", word >> 16, word & 0xffff)?;
            }
            writeln!(out)?;
        }
        writeln!(out, "        ],")?;
        writeln!(out, "    }};")?;
        statics.push(format!("{}::{constant}", shader.name));

        let closes_module = sorted
            .get(index + 1)
            .is_none_or(|next| next.name != shader.name);
        if closes_module {
            writeln!(out, "}}")?;
        }
    }

    writeln!(out, "pub static ALL: &[&{SOURCE}] = &[")?;
    for path in &statics {
        writeln!(out, "    &{path},")?;
    }
    writeln!(out, "];")?;
    Ok(out)
}

/// Whether `name` can be used as a module name as written.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
