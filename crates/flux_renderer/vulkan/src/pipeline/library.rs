//! The code behind each shader. A [`ShaderSource`] is a shader's identity;
//! its code starts as the SPIR-V the build compiled in and can be replaced
//! while the renderer runs (hot reload). Everything that creates GPU
//! objects from a shader reads its code here, never from the static.

use std::collections::HashMap;

use thiserror::Error;

use flux_spirv::{ExecutionModel, Module};

use crate::pipeline::shader::{ShaderSource, ShaderStage};

/// Why new code was refused for a shader. The shader keeps its code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodeRejection {
    #[error("not a readable SPIR-V module: {0}")]
    NotSpirv(flux_spirv::Error),
    #[error("the module has no entry point named {name:?}")]
    MissingEntryPoint { name: String },
    #[error("the entry point {name:?} runs as {found:?}, not in the {expected:?} stage")]
    WrongStage {
        name: String,
        expected: ShaderStage,
        found: ExecutionModel,
    },
}

/// The current code of every shader: the compiled-in SPIR-V, unless
/// replaced.
#[derive(Debug, Default)]
pub struct ShaderLibrary {
    replaced: HashMap<&'static ShaderSource, Vec<u32>>,
}

impl ShaderLibrary {
    /// A library where every shader has its compiled-in code.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `shader`'s current code.
    #[must_use]
    pub fn code(&self, shader: &'static ShaderSource) -> &[u32] {
        self.replaced
            .get(shader)
            .map_or(shader.spirv, Vec::as_slice)
    }

    /// Whether `shader` runs code other than what was compiled in.
    #[must_use]
    pub fn is_replaced(&self, shader: &'static ShaderSource) -> bool {
        self.replaced.contains_key(shader)
    }

    /// Makes `spirv` `shader`'s code, if it can stand in for it: a SPIR-V
    /// module with an entry point of `shader`'s name, in `shader`'s stage.
    /// Pipelines already built keep their code until rebuilt.
    ///
    /// Implementation checklist:
    /// - `flux_spirv::Module::new(&spirv)` and its `entry_points()`; an
    ///   error is [`CodeRejection::NotSpirv`]
    /// - find the one named `shader.entry_point` (compare bytes:
    ///   `name.as_bytes()` with `CStr::to_bytes`), else
    ///   [`CodeRejection::MissingEntryPoint`]
    /// - its model must be `shader.stage.execution_model()`, else
    ///   [`CodeRejection::WrongStage`]
    /// - store `spirv` in `replaced`
    ///
    /// # Errors
    ///
    /// Refuses code that could not stand in for `shader`; it keeps its
    /// current code.
    pub fn replace(
        &mut self,
        shader: &'static ShaderSource,
        spirv: Vec<u32>,
    ) -> Result<(), CodeRejection> {
        let module = Module::new(&spirv).map_err(CodeRejection::NotSpirv)?;
        let entry_points = module.entry_points().map_err(CodeRejection::NotSpirv)?;
        let shader_entry = shader.entry_point.to_bytes();
        // The entry point's name, which the errors are about (not the
        // shader's catalog name).
        let entry_name = || String::from_utf8_lossy(shader_entry).into_owned();
        let entry_point = entry_points
            .iter()
            .find(|entry| entry.name.as_bytes() == shader_entry)
            .ok_or_else(|| CodeRejection::MissingEntryPoint { name: entry_name() })?;

        if entry_point.model != shader.stage.execution_model() {
            return Err(CodeRejection::WrongStage {
                name: entry_name(),
                expected: shader.stage,
                found: entry_point.model,
            });
        }

        self.replaced.insert(shader, spirv);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::shader::shaders;

    #[test]
    fn every_shader_starts_with_its_compiled_in_code() {
        let library = ShaderLibrary::new();
        let shader = &shaders::solid_color::FRAGMENT;
        assert_eq!(library.code(shader), shader.spirv);
        assert!(!library.is_replaced(shader));
    }

    #[test]
    fn every_catalog_shader_names_its_entry_point_in_its_stage() {
        // Real modules, GLSL and (with the feature) Rust: what the parser
        // must read for hot reload to accept a shader's own code.
        for shader in ShaderSource::all() {
            let module = flux_spirv::Module::new(shader.spirv).expect("a module");
            let entry_points = module.entry_points().expect("entry points");
            assert!(
                entry_points.iter().any(|entry_point| {
                    entry_point.name.as_bytes() == shader.entry_point.to_bytes()
                        && entry_point.model == shader.stage.execution_model()
                }),
                "{} {:?}: {entry_points:?}",
                shader.name,
                shader.stage
            );
        }
    }

    #[test]
    fn a_shader_takes_back_its_own_code() {
        let mut library = ShaderLibrary::new();
        for shader in ShaderSource::all() {
            assert_eq!(
                library.replace(shader, shader.spirv.to_vec()),
                Ok(()),
                "{} {:?}",
                shader.name,
                shader.stage
            );
        }
    }

    #[test]
    fn code_for_the_same_stage_and_entry_point_replaces_a_shader() {
        let mut library = ShaderLibrary::new();
        let shader = &shaders::solid_color::FRAGMENT;
        // Another GLSL fragment shader: entry point `main`, fragment stage.
        let code = shaders::forward::FRAGMENT.spirv.to_vec();

        assert_eq!(library.replace(shader, code.clone()), Ok(()));
        assert_eq!(library.code(shader), code);
        assert!(library.is_replaced(shader));
        assert_eq!(
            library.code(&shaders::forward::FRAGMENT),
            shaders::forward::FRAGMENT.spirv,
            "only the replaced shader changes"
        );
    }

    #[test]
    fn code_for_another_stage_is_refused() {
        let mut library = ShaderLibrary::new();
        let shader = &shaders::solid_color::FRAGMENT;
        assert_eq!(
            library.replace(shader, shaders::fullscreen::VERTEX.spirv.to_vec()),
            Err(CodeRejection::WrongStage {
                name: "main".to_owned(),
                expected: ShaderStage::Fragment,
                found: ExecutionModel::Vertex,
            })
        );
        assert_eq!(
            library.code(shader),
            shader.spirv,
            "the shader keeps its code"
        );
    }

    #[cfg(feature = "rust-shaders")]
    #[test]
    fn code_without_the_entry_point_is_refused() {
        let mut library = ShaderLibrary::new();
        // The Rust twin's entry point is `solid_color::fragment`, not `main`.
        let shader = &shaders::rust::solid_color::FRAGMENT;
        assert_eq!(
            library.replace(shader, shaders::solid_color::FRAGMENT.spirv.to_vec()),
            Err(CodeRejection::MissingEntryPoint {
                name: "solid_color::fragment".to_owned()
            })
        );
        assert!(!library.is_replaced(shader));
    }

    #[test]
    fn garbage_is_refused() {
        let mut library = ShaderLibrary::new();
        assert_eq!(
            library.replace(&shaders::solid_color::FRAGMENT, vec![1, 2, 3]),
            Err(CodeRejection::NotSpirv(flux_spirv::Error::TooShort {
                words: 3
            }))
        );
    }
}
