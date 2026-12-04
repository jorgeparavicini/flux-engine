//! The little of SPIR-V a catalog needs: words from bytes, and which stage a
//! module's entry point runs in (read with `flux_spirv`).

pub use flux_spirv::MAGIC;

/// `bytes` as SPIR-V words, as rust-gpu writes them (little-endian).
pub fn words(bytes: &[u8]) -> Result<Vec<u32>, String> {
    let (words, rest) = bytes.as_chunks::<4>();
    let words: Vec<u32> = words.iter().copied().map(u32::from_le_bytes).collect();
    if !rest.is_empty() || words.first() != Some(&MAGIC) {
        return Err("not a SPIR-V module".to_owned());
    }
    Ok(words)
}

/// The `ShaderStage` variant of the single entry point in `module`.
pub fn stage(module: &[u32]) -> Result<&'static str, String> {
    use flux_spirv::ExecutionModel;

    let entry_points = flux_spirv::Module::new(module)
        .and_then(|module| module.entry_points())
        .map_err(|e| e.to_string())?;
    match entry_points.as_slice() {
        [entry_point] => match entry_point.model {
            ExecutionModel::Vertex => Ok("Vertex"),
            ExecutionModel::Fragment => Ok("Fragment"),
            ExecutionModel::GlCompute => Ok("Compute"),
            model => Err(format!("unsupported execution model {model:?}")),
        },
        other => Err(format!("expected one entry point, found {}", other.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str, kind: shaderc::ShaderKind) -> Vec<u32> {
        let compiler = shaderc::Compiler::new().expect("shaderc");
        compiler
            .compile_into_spirv(source, kind, "test", "main", None)
            .expect("compiles")
            .as_binary()
            .to_vec()
    }

    #[test]
    fn the_stage_is_read_from_the_entry_point() {
        let vertex = compile(
            "#version 460\nvoid main() { gl_Position = vec4(0); }",
            shaderc::ShaderKind::Vertex,
        );
        let fragment = compile(
            "#version 460\nlayout(location = 0) out vec4 c;\nvoid main() { c = vec4(1); }",
            shaderc::ShaderKind::Fragment,
        );
        let compute = compile(
            "#version 460\nlayout(local_size_x = 1) in;\nvoid main() {}",
            shaderc::ShaderKind::Compute,
        );
        assert_eq!(stage(&vertex), Ok("Vertex"));
        assert_eq!(stage(&fragment), Ok("Fragment"));
        assert_eq!(stage(&compute), Ok("Compute"));
    }

    #[test]
    fn a_module_without_an_entry_point_is_rejected() {
        let header_only = [MAGIC, 0x0001_0600, 0, 1, 0];
        assert!(stage(&header_only).is_err());
    }

    #[test]
    fn bytes_must_be_whole_words_starting_with_the_magic_number() {
        let module = MAGIC.to_le_bytes();
        assert_eq!(words(&module), Ok(vec![MAGIC]));
        assert!(words(&module[..3]).is_err(), "not whole words");
        assert!(words(&[0; 4]).is_err(), "no magic number");
        assert!(words(&[]).is_err(), "empty");
    }
}
