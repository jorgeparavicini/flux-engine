//! Instructions: everything after a module's header, one after another.

use std::{iter::FusedIterator, ops::ControlFlow};

use crate::Error;

/// The opcodes this crate's users look for (SPIR-V specification, section
/// 3.52, *Instructions*).
pub mod op {
    /// `OpEntryPoint`: execution model, function id, name, interface ids.
    pub const ENTRY_POINT: u16 = 15;
    /// `OpCapability`: one capability the module declares.
    pub const CAPABILITY: u16 = 17;
}

/// One instruction: its opcode, and the words after its first, as the opcode
/// defines them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instruction<'a> {
    pub opcode: u16,
    pub operands: &'a [u32],
}

impl Instruction<'_> {
    /// The literal string starting at operand `index`, and how many words it
    /// spans, so the operand after it is at `index + words`.
    ///
    /// SPIR-V packs a string as UTF-8, four bytes per word, the first byte in
    /// a word's least significant bits, and ends it with a zero byte; the
    /// rest of that last word is zero padding. A string whose length is a
    /// multiple of four therefore spans one extra word, holding only the
    /// terminator: `"main"` spans 2 words, `""` spans 1.
    ///
    /// Implementation checklist:
    /// - walk the operands from `index`, splitting each word into its four
    ///   bytes with `u32::to_le_bytes`, until the first zero byte
    /// - the bytes before it, as UTF-8 (`String::from_utf8`), and the number
    ///   of words walked, including the one holding the zero
    /// - no zero byte before the operands end, or bytes that are not UTF-8:
    ///   [`Error::BadString`]
    ///
    /// # Errors
    ///
    /// [`Error::BadString`] when the operands from `index` hold no
    /// terminated UTF-8 string.
    pub fn string(&self, index: usize) -> Result<(String, usize), Error> {
        // An index past the operands holds no string, like an empty tail.
        let outcome = self
            .operands
            .get(index..)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .flat_map(|(word_index, op)| op.to_le_bytes().map(move |byte| (word_index, byte)))
            .try_fold(Vec::new(), |mut acc, (word_index, byte)| {
                if byte == 0 {
                    ControlFlow::Break((acc, word_index + 1))
                } else {
                    acc.push(byte);
                    ControlFlow::Continue(acc)
                }
            });

        match outcome {
            ControlFlow::Break((collected, word_index)) => Ok((
                String::from_utf8(collected).or(Err(Error::BadString))?,
                word_index,
            )),
            ControlFlow::Continue(_) => Err(Error::BadString),
        }
    }
}

/// A module's instructions, in order: from [`Module::instructions`].
///
/// A malformed instruction is yielded as an error, after which the iterator
/// ends: the word count is what finds the next instruction, so nothing past
/// a bad one can be trusted.
///
/// [`Module::instructions`]: crate::Module::instructions
#[derive(Debug, Clone)]
pub struct Instructions<'a> {
    /// The words not yet read.
    rest: &'a [u32],
    /// The module word index of `rest[0]`, for errors.
    at: usize,
    /// Set once an error was yielded.
    failed: bool,
}

impl<'a> Instructions<'a> {
    /// The instructions in `words`, the first at module word index `at`.
    pub(crate) const fn new(words: &'a [u32], at: usize) -> Self {
        Self {
            rest: words,
            at,
            failed: false,
        }
    }
}

impl<'a> Iterator for Instructions<'a> {
    type Item = Result<Instruction<'a>, Error>;

    /// Implementation checklist:
    /// - after an error, or with no words left: `None`
    /// - the first word holds the instruction's word count (itself included)
    ///   in its high 16 bits, its opcode in the low 16
    /// - a count of 0 never advances: [`Error::ZeroWordCount`]. A count
    ///   running past the words left: [`Error::Truncated`]. Both carry
    ///   `self.at`; set `failed` and yield the error
    /// - otherwise yield the opcode and the `count - 1` operand words, and
    ///   move `rest` and `at` past the instruction
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.rest.is_empty() {
            return None;
        }

        let word_count = (self.rest[0] >> 16) as u16;
        let opcode = (self.rest[0] & 0xFFFF) as u16;

        if word_count == 0 {
            self.failed = true;
            return Some(Err(Error::ZeroWordCount { at: self.at }));
        }

        if self.rest.len() < word_count as usize {
            self.failed = true;
            return Some(Err(Error::Truncated {
                at: self.at,
                count: word_count as usize,
            }));
        }

        let instruction = Instruction {
            opcode,
            operands: &self.rest[1..word_count as usize],
        };
        self.rest = &self.rest[word_count as usize..];
        self.at += word_count as usize;
        Some(Ok(instruction))
    }
}

impl FusedIterator for Instructions<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{instruction, module, string};
    use crate::{HEADER_WORDS, Module};

    fn instructions(words: &[u32]) -> Vec<Result<Instruction<'_>, Error>> {
        Module::new(words)
            .expect("a module")
            .instructions()
            .collect()
    }

    // ── iteration ──────────────────────────────────────────────────────────

    #[test]
    fn each_instruction_comes_with_its_operands() {
        let words = module(&[
            instruction(op::CAPABILITY, &[1]),
            instruction(op::ENTRY_POINT, &[0, 4, 7, 8]),
            instruction(op::CAPABILITY, &[]),
        ]);
        assert_eq!(
            instructions(&words),
            [
                Ok(Instruction {
                    opcode: op::CAPABILITY,
                    operands: &[1],
                }),
                Ok(Instruction {
                    opcode: op::ENTRY_POINT,
                    operands: &[0, 4, 7, 8],
                }),
                Ok(Instruction {
                    opcode: op::CAPABILITY,
                    operands: &[],
                }),
            ]
        );
    }

    #[test]
    fn a_header_alone_has_no_instructions() {
        assert_eq!(instructions(&module(&[])), Vec::new());
    }

    #[test]
    fn a_zero_word_count_is_an_error_and_ends_the_iteration() {
        let mut words = module(&[instruction(op::CAPABILITY, &[1])]);
        words.extend([0, 0x0002_0011, 1]);
        assert_eq!(
            instructions(&words),
            [
                Ok(Instruction {
                    opcode: op::CAPABILITY,
                    operands: &[1],
                }),
                Err(Error::ZeroWordCount {
                    at: HEADER_WORDS + 2
                }),
            ],
            "nothing after the bad word is read"
        );
    }

    #[test]
    fn an_instruction_running_past_the_end_is_truncated() {
        let mut words = module(&[]);
        // Claims three words; two are there.
        words.extend([0x0003_0011, 1]);
        assert_eq!(
            instructions(&words),
            [Err(Error::Truncated {
                at: HEADER_WORDS,
                count: 3
            })]
        );
    }

    // ── strings ────────────────────────────────────────────────────────────

    /// An instruction whose operands are `before`, then `text` as a string.
    fn with_string(before: &[u32], text: &str) -> Vec<u32> {
        before.iter().copied().chain(string(text)).collect()
    }

    fn read(operands: &[u32], index: usize) -> Result<(String, usize), Error> {
        Instruction {
            opcode: op::ENTRY_POINT,
            operands,
        }
        .string(index)
    }

    #[test]
    fn a_string_is_read_up_to_its_terminator() {
        let operands = with_string(&[0, 4], "fullscreen::vertex");
        // 18 bytes and the terminator: 19, in 5 words.
        assert_eq!(read(&operands, 2), Ok(("fullscreen::vertex".to_owned(), 5)));
    }

    #[test]
    fn a_string_filling_whole_words_takes_one_more_for_its_terminator() {
        assert_eq!(read(&string("main"), 0), Ok(("main".to_owned(), 2)));
        assert_eq!(read(&string(""), 0), Ok((String::new(), 1)));
    }

    #[test]
    fn what_follows_a_string_is_not_part_of_it() {
        let mut operands = string("abc");
        operands.push(u32::from_le_bytes(*b"zzzz"));
        assert_eq!(read(&operands, 0), Ok(("abc".to_owned(), 1)));
    }

    #[test]
    fn a_string_without_a_terminator_is_an_error() {
        let operands = [u32::from_le_bytes(*b"main")];
        assert_eq!(read(&operands, 0), Err(Error::BadString));
        assert_eq!(read(&[], 0), Err(Error::BadString), "no words at all");
        assert_eq!(
            read(&string("main"), 5),
            Err(Error::BadString),
            "past the operands"
        );
    }

    #[test]
    fn a_string_that_is_not_utf8_is_an_error() {
        let operands = [u32::from_le_bytes([0xff, 0xfe, 0, 0])];
        assert_eq!(read(&operands, 0), Err(Error::BadString));
    }
}
