//! `<flux/types.glsl>`: GLSL declarations of the plain-data types in
//! `flux_shader_types`, checked against their Rust layouts.
//!
//! Rust shaders use those types directly. GLSL cannot, so each type is
//! described here once (its fields, in order, as GLSL types) together with
//! the offsets and size Rust gives it. Generating the include checks that
//! GLSL's `scalar` layout puts every field where Rust does: a Rust type
//! changed without its description here fails every shader build that
//! includes it, instead of rendering garbage.

use std::fmt::Write as _;
use std::mem::offset_of;

use flux_shader_types::{Vertex, ViewData};

use crate::Error;

/// The built-in include declaring the shared types.
pub const TYPES_INCLUDE: &str = "flux/types.glsl";

/// The GLSL types shared fields use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlslType {
    Float,
    Vec2,
    Vec3,
    Vec4,
    Mat4,
}

impl GlslType {
    /// The type's GLSL name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Float => "float",
            Self::Vec2 => "vec2",
            Self::Vec3 => "vec3",
            Self::Vec4 => "vec4",
            Self::Mat4 => "mat4",
        }
    }

    /// Its bytes under the `scalar` layout: its components, unpadded. Every
    /// one of these aligns to 4 bytes there, a float's alignment.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Float => 4,
            Self::Vec2 => 8,
            Self::Vec3 => 12,
            Self::Vec4 => 16,
            Self::Mat4 => 64,
        }
    }
}

/// One field of a [`SharedStruct`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedField {
    pub name: &'static str,
    pub ty: GlslType,
    /// Where Rust places it: `offset_of!`.
    pub offset: usize,
}

/// A `flux_shader_types` type as GLSL declares it, with its Rust layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedStruct {
    /// The same name in GLSL as in Rust.
    pub name: &'static str,
    /// Rust's `size_of`.
    pub size: usize,
    /// Every field, in declaration order.
    pub fields: &'static [SharedField],
}

impl SharedStruct {
    /// The GLSL declaration: the struct and its fields, one per line,
    /// indented four spaces.
    ///
    /// ```text
    /// struct Vertex {
    ///     vec3 position;
    ///     vec3 color;
    /// };
    /// ```
    #[must_use]
    pub fn declaration(&self) -> String {
        let mut declaration = format!("struct {} {{\n", self.name);
        for field in self.fields {
            let _ = writeln!(declaration, "    {} {};", field.ty.name(), field.name);
        }
        declaration.push_str("};\n");
        declaration
    }

    /// Checks that GLSL's `scalar` layout places every field where Rust
    /// does, and that both end at the same size.
    ///
    /// Under `scalar`, fields follow one another without gaps: every type
    /// here aligns to 4 bytes, and so does every offset they produce.
    ///
    /// # Errors
    ///
    /// The first place the two layouts disagree, naming it.
    pub fn check(&self) -> Result<(), String> {
        let mut glsl = 0;
        for field in self.fields {
            if glsl != field.offset {
                return Err(format!(
                    "{}.{}: GLSL places it at byte {glsl}, Rust at {}",
                    self.name, field.name, field.offset
                ));
            }
            glsl += field.ty.size();
        }
        if glsl != self.size {
            return Err(format!(
                "{}: GLSL's fields end at byte {glsl}, Rust's type is {} bytes",
                self.name, self.size
            ));
        }
        Ok(())
    }
}

/// A [`SharedField`] of `$ty`, with Rust's offset of `$field` in `$struct`.
macro_rules! field {
    ($struct:ty, $field:ident, $glsl:ident) => {
        SharedField {
            name: stringify!($field),
            ty: GlslType::$glsl,
            offset: offset_of!($struct, $field),
        }
    };
}

/// Every type `<flux/types.glsl>` declares, in declaration order.
pub static SHARED: &[SharedStruct] = &[
    SharedStruct {
        name: "Vertex",
        size: size_of::<Vertex>(),
        fields: &[field!(Vertex, position, Vec3), field!(Vertex, color, Vec3)],
    },
    SharedStruct {
        name: "ViewData",
        size: size_of::<ViewData>(),
        fields: &[field!(ViewData, view_projection, Mat4)],
    },
];

/// The source of [`TYPES_INCLUDE`], once every type checks out.
///
/// # Errors
///
/// When a description here no longer matches its Rust type.
pub fn types_glsl() -> Result<String, Error> {
    let mut source = String::from(
        "\
// The plain-data types of `flux_shader_types`. Read them through buffer
// references declared `scalar`: that is the layout they are checked in.
",
    );
    for shared in SHARED {
        shared.check()?;
        let _ = write!(source, "\n{}", shared.declaration());
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: &[SharedField] = &[
        SharedField {
            name: "position",
            ty: GlslType::Vec3,
            offset: 0,
        },
        SharedField {
            name: "weight",
            ty: GlslType::Float,
            offset: 12,
        },
    ];

    fn shared(size: usize, fields: &'static [SharedField]) -> SharedStruct {
        SharedStruct {
            name: "Particle",
            size,
            fields,
        }
    }

    #[test]
    fn a_declaration_lists_the_fields_in_order() {
        assert_eq!(
            shared(16, FIELDS).declaration(),
            "struct Particle {\n    vec3 position;\n    float weight;\n};\n"
        );
    }

    #[test]
    fn a_layout_both_sides_agree_on_checks_out() {
        assert_eq!(shared(16, FIELDS).check(), Ok(()));
    }

    #[test]
    fn a_field_rust_places_elsewhere_is_named() {
        // A `Vec4` after a `Vec3` in Rust: aligned to 16 there, at 12 in GLSL.
        const MISPLACED: &[SharedField] = &[
            SharedField {
                name: "position",
                ty: GlslType::Vec3,
                offset: 0,
            },
            SharedField {
                name: "color",
                ty: GlslType::Vec4,
                offset: 16,
            },
        ];
        assert_eq!(
            shared(32, MISPLACED).check(),
            Err("Particle.color: GLSL places it at byte 12, Rust at 16".to_owned())
        );
    }

    #[test]
    fn padding_or_a_missing_field_at_the_end_is_found() {
        assert_eq!(
            shared(20, FIELDS).check(),
            Err("Particle: GLSL's fields end at byte 16, Rust's type is 20 bytes".to_owned())
        );
    }

    #[test]
    fn every_shared_type_matches_its_rust_layout() {
        for shared in SHARED {
            assert_eq!(shared.check(), Ok(()), "{}", shared.name);
        }
    }

    #[test]
    fn the_include_declares_every_shared_type() {
        let source = types_glsl().expect("the shared types check out");
        for shared in SHARED {
            assert!(
                source.contains(&shared.declaration()),
                "{} is declared:\n{source}",
                shared.name
            );
        }
    }
}
