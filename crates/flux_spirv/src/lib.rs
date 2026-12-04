//! Reads SPIR-V modules: the 32-bit words Vulkan consumes, as a header and
//! then a sequence of instructions.
//!
//! ```ignore
//! let module = flux_spirv::Module::new(words)?;
//! for entry_point in module.entry_points()? {
//!     println!("{:?} {}", entry_point.model, entry_point.name);
//! }
//! ```
//!
//! Only reads, never validates: a module this crate reads without error can
//! still be invalid SPIR-V (`spirv-val` and the driver decide that).

mod instruction;

use std::fmt;

pub use instruction::{Instruction, Instructions, op};

/// The first word of every module.
pub const MAGIC: u32 = 0x0723_0203;

/// Words in a module's header: magic, version, generator, id bound, schema.
pub const HEADER_WORDS: usize = 5;

/// Why words could not be read as a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Fewer words than a header.
    TooShort { words: usize },
    /// The first word is not [`MAGIC`].
    NotSpirv { first: u32 },
    /// The instruction at word `at` claims zero words.
    ZeroWordCount { at: usize },
    /// The instruction at word `at` claims `count` words, more than are left.
    Truncated { at: usize, count: usize },
    /// A string operand with no zero terminator, or not UTF-8.
    BadString,
    /// An instruction with fewer operands than its opcode requires.
    MissingOperands { opcode: u16 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { words } => {
                write!(f, "{words} words is shorter than a SPIR-V header")
            }
            Self::NotSpirv { first } => {
                write!(f, "not SPIR-V: the first word is {first:#010x}")
            }
            Self::ZeroWordCount { at } => {
                write!(f, "the instruction at word {at} claims zero words")
            }
            Self::Truncated { at, count } => write!(
                f,
                "the instruction at word {at} claims {count} words, past the module's end"
            ),
            Self::BadString => f.write_str("a string operand is unterminated or not UTF-8"),
            Self::MissingOperands { opcode } => {
                write!(f, "an instruction with opcode {opcode} lacks operands")
            }
        }
    }
}

impl std::error::Error for Error {}

/// The stage an entry point runs in (SPIR-V specification, section 3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionModel {
    Vertex,
    TessellationControl,
    TessellationEvaluation,
    Geometry,
    Fragment,
    GlCompute,
    /// Any other model: kernels, mesh and ray-tracing stages.
    Other(u32),
}

impl ExecutionModel {
    /// The model an `OpEntryPoint` operand encodes.
    #[must_use]
    pub const fn from_word(word: u32) -> Self {
        match word {
            0 => Self::Vertex,
            1 => Self::TessellationControl,
            2 => Self::TessellationEvaluation,
            3 => Self::Geometry,
            4 => Self::Fragment,
            5 => Self::GlCompute,
            other => Self::Other(other),
        }
    }
}

/// One `OpEntryPoint`: a function the module exports as a shader stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPoint {
    pub model: ExecutionModel,
    /// The result id of the function it names.
    pub function: u32,
    /// The name Vulkan selects it by (`main`, `fullscreen::vertex`).
    pub name: String,
}

/// A SPIR-V module, borrowed: a checked header and its instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Module<'a> {
    words: &'a [u32],
}

impl<'a> Module<'a> {
    /// `words` as a module, once its header checks out.
    ///
    /// Implementation checklist:
    /// - at least [`HEADER_WORDS`] words, else [`Error::TooShort`]
    /// - the first is [`MAGIC`], else [`Error::NotSpirv`]
    ///
    /// The instructions are not read here; [`Self::instructions`] reports
    /// their errors as it meets them.
    ///
    /// # Errors
    ///
    /// When `words` has no SPIR-V header.
    pub const fn new(words: &'a [u32]) -> Result<Self, Error> {
        if words.len() < HEADER_WORDS {
            return Err(Error::TooShort { words: words.len() });
        }

        if words[0] != MAGIC {
            return Err(Error::NotSpirv { first: words[0] });
        }

        Ok(Self { words })
    }

    /// Every word, header included.
    #[must_use]
    pub const fn words(&self) -> &'a [u32] {
        self.words
    }

    /// The instructions after the header, in order.
    #[must_use]
    pub fn instructions(&self) -> Instructions<'a> {
        Instructions::new(&self.words[HEADER_WORDS..], HEADER_WORDS)
    }

    /// Every `OpEntryPoint`, in order.
    ///
    /// # Errors
    ///
    /// The first malformed instruction or entry-point name.
    pub fn entry_points(&self) -> Result<Vec<EntryPoint>, Error> {
        let mut entry_points = Vec::new();
        for instruction in self.instructions() {
            let instruction = instruction?;
            if instruction.opcode != op::ENTRY_POINT {
                continue;
            }
            // Execution model, function id, then the name; interface ids
            // follow it and are not needed.
            let &[model, function, ..] = instruction.operands else {
                return Err(Error::MissingOperands {
                    opcode: instruction.opcode,
                });
            };
            let (name, _) = instruction.string(2)?;
            entry_points.push(EntryPoint {
                model: ExecutionModel::from_word(model),
                function,
                name,
            });
        }
        Ok(entry_points)
    }
}

/// Builders for hand-written modules in tests.
#[cfg(test)]
mod test_support {
    use super::{HEADER_WORDS, MAGIC};

    /// A module: a header (SPIR-V 1.6, no generator, id bound 1), then
    /// `instructions`.
    pub fn module(instructions: &[Vec<u32>]) -> Vec<u32> {
        let header = [MAGIC, 0x0001_0600, 0, 1, 0];
        debug_assert_eq!(header.len(), HEADER_WORDS);
        header
            .into_iter()
            .chain(instructions.iter().flatten().copied())
            .collect()
    }

    /// One instruction: its first word (word count, opcode), then `operands`.
    pub fn instruction(opcode: u16, operands: &[u32]) -> Vec<u32> {
        let count = u32::try_from(operands.len() + 1).expect("a small instruction");
        std::iter::once((count << 16) | u32::from(opcode))
            .chain(operands.iter().copied())
            .collect()
    }

    /// `text` as SPIR-V packs a string: UTF-8, then a zero terminator, padded
    /// with zeros to whole words, least significant byte first.
    pub fn string(text: &str) -> Vec<u32> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes.resize(bytes.len().div_ceil(4) * 4, 0);
        let (words, _) = bytes.as_chunks::<4>();
        words.iter().copied().map(u32::from_le_bytes).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{instruction, module, string};

    // ── the header ─────────────────────────────────────────────────────────

    #[test]
    fn a_header_alone_is_a_module() {
        let words = module(&[]);
        let module = Module::new(&words).expect("a module");
        assert_eq!(module.words(), words);
    }

    #[test]
    fn fewer_words_than_a_header_are_too_short() {
        assert_eq!(Module::new(&[]), Err(Error::TooShort { words: 0 }));
        assert_eq!(
            Module::new(&module(&[])[..4]),
            Err(Error::TooShort { words: 4 })
        );
    }

    #[test]
    fn a_wrong_magic_number_is_not_spirv() {
        let mut words = module(&[]);
        // The magic number's bytes swapped: a big-endian module read as
        // little-endian, or no module at all.
        words[0] = MAGIC.swap_bytes();
        assert_eq!(
            Module::new(&words),
            Err(Error::NotSpirv {
                first: MAGIC.swap_bytes()
            })
        );
    }

    // ── entry points ───────────────────────────────────────────────────────

    /// An `OpEntryPoint` for `model`, function `function`, named `name`,
    /// with two interface ids after the name.
    fn entry_point(model: u32, function: u32, name: &str) -> Vec<u32> {
        let operands: Vec<u32> = [model, function]
            .into_iter()
            .chain(string(name))
            .chain([10, 11])
            .collect();
        instruction(op::ENTRY_POINT, &operands)
    }

    fn entry_points(instructions: &[Vec<u32>]) -> Result<Vec<EntryPoint>, Error> {
        Module::new(&module(instructions))
            .expect("a module")
            .entry_points()
    }

    #[test]
    fn every_entry_point_is_read_in_order() {
        assert_eq!(
            entry_points(&[
                instruction(op::CAPABILITY, &[1]),
                entry_point(0, 4, "main"),
                entry_point(4, 9, "solid_color::fragment"),
            ]),
            Ok(vec![
                EntryPoint {
                    model: ExecutionModel::Vertex,
                    function: 4,
                    name: "main".to_owned(),
                },
                EntryPoint {
                    model: ExecutionModel::Fragment,
                    function: 9,
                    name: "solid_color::fragment".to_owned(),
                },
            ])
        );
    }

    #[test]
    fn a_module_without_entry_points_has_none() {
        assert_eq!(
            entry_points(&[instruction(op::CAPABILITY, &[1])]),
            Ok(vec![])
        );
    }

    #[test]
    fn unknown_execution_models_are_kept() {
        let read = entry_points(&[entry_point(5267, 4, "mesh")]).expect("entry points");
        assert_eq!(read[0].model, ExecutionModel::Other(5267));
    }

    #[test]
    fn a_malformed_instruction_fails_the_read() {
        let mut words = module(&[entry_point(0, 4, "main")]);
        words.extend([0x0009_000f, 0]);
        assert_eq!(
            Module::new(&words).expect("a module").entry_points(),
            Err(Error::Truncated {
                at: words.len() - 2,
                count: 9
            })
        );
    }

    #[test]
    fn an_entry_point_without_its_model_and_function_fails_the_read() {
        assert_eq!(
            entry_points(&[instruction(op::ENTRY_POINT, &[0])]),
            Err(Error::MissingOperands {
                opcode: op::ENTRY_POINT
            })
        );
    }

    #[test]
    fn an_entry_point_without_a_name_fails_the_read() {
        assert_eq!(
            entry_points(&[instruction(op::ENTRY_POINT, &[0, 4])]),
            Err(Error::BadString)
        );
    }

    #[test]
    fn execution_models_follow_the_specification() {
        assert_eq!(ExecutionModel::from_word(0), ExecutionModel::Vertex);
        assert_eq!(ExecutionModel::from_word(4), ExecutionModel::Fragment);
        assert_eq!(ExecutionModel::from_word(5), ExecutionModel::GlCompute);
        assert_eq!(ExecutionModel::from_word(6), ExecutionModel::Other(6));
    }
}
