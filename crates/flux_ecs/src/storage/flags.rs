//! Components that are nothing but a mark, one bit per row.

use super::column::{BLOCK_ROWS, Column};
use crate::component::ComponentId;
use crate::tick::{Tick, Ticks, TicksRef};
use std::alloc::Layout;

/// Rows per word of bits.
pub const WORD_ROWS: usize = u64::BITS as usize;

const _: () = assert!(
    BLOCK_ROWS.is_multiple_of(WORD_ROWS),
    "a word is within one block"
);

/// Which rows of a table have a component that has no data. Setting and
/// clearing one moves nothing, and 64 rows are tested at once.
///
/// Bits at and past the end of the table are clear, whether or not there is a
/// word for them.
pub struct Flags {
    id: ComponentId,
    words: Vec<u64>,
    /// How many rows have it.
    count: usize,
    /// Without values. Its blocks know when a flag was last set.
    column: Column,
}

impl Flags {
    const fn new(id: ComponentId, layout: Layout) -> Self {
        Self {
            id,
            words: Vec::new(),
            count: 0,
            column: Column::without_values(layout),
        }
    }

    pub const fn id(&self) -> ComponentId {
        self.id
    }

    pub fn words(&self) -> &[u64] {
        &self.words
    }

    pub const fn column(&self) -> &Column {
        &self.column
    }

    #[inline]
    pub fn has(&self, row: usize) -> bool {
        is_set(&self.words, row)
    }

    /// Sets the flag of `row`. Returns false if it was set already.
    #[inline]
    pub fn set(&mut self, row: usize, ticks: TicksRef<'_>) -> bool {
        let (word, bit) = (row / WORD_ROWS, 1 << (row % WORD_ROWS));
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let was_clear = self.words[word] & bit == 0;
        self.words[word] |= bit;
        self.count += usize::from(was_clear);
        self.column.note(row, ticks);
        was_clear
    }

    /// Clears the flag of `row`. Returns false if it was clear already.
    #[inline]
    pub fn clear(&mut self, row: usize) -> bool {
        let was_set = self.has(row);
        if was_set {
            self.words[row / WORD_ROWS] &= !(1 << (row % WORD_ROWS));
            self.count -= 1;
        }
        was_set
    }

    /// Fills `row` from the last row, `last`, as removing a row does.
    #[inline]
    fn swap_remove(&mut self, row: usize, last: usize) {
        if self.clear(last) && row != last {
            let ticks = Ticks::copy_of(self.column.ticks(last));
            self.set(row, ticks.by_ref());
        } else {
            self.clear(row);
        }
    }
}

/// Whether bit `row` is set.
#[inline]
pub fn is_set(words: &[u64], row: usize) -> bool {
    let word = words.get(row / WORD_ROWS);
    word.is_some_and(|word| word & (1 << (row % WORD_ROWS)) != 0)
}

/// The flags of one table: only those that some row has had.
#[derive(Default)]
pub struct FlagSet(Vec<Flags>);

impl FlagSet {
    #[inline]
    pub fn get(&self, id: ComponentId) -> Option<&Flags> {
        self.0.iter().find(|flags| flags.id == id)
    }

    /// The flags that are set for `row`.
    pub fn of(&self, row: usize) -> impl Iterator<Item = &Flags> {
        self.0
            .iter()
            .filter(move |flags| flags.count > 0 && flags.has(row))
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Sets flag `id`, a component of the given layout, for `row` at `now`.
    /// Returns false if it was set already.
    #[inline]
    pub fn set(&mut self, id: ComponentId, layout: Layout, row: usize, now: Tick) -> bool {
        self.entry(id, layout)
            .set(row, Ticks::added_at(now).by_ref())
    }

    fn entry(&mut self, id: ComponentId, layout: Layout) -> &mut Flags {
        let known = self.0.iter().position(|flags| flags.id == id);
        let position = known.unwrap_or_else(|| {
            self.0.push(Flags::new(id, layout));
            self.0.len() - 1
        });
        &mut self.0[position]
    }

    /// Clears flag `id` for `row`. Returns false if it was clear already.
    #[inline]
    pub fn clear(&mut self, id: ComponentId, row: usize) -> bool {
        let flags = self.0.iter_mut().find(|flags| flags.id == id);
        flags.is_some_and(|flags| flags.clear(row))
    }

    /// Gives `row` the flags that `source_row` of another table has.
    #[inline]
    pub fn copy_from(&mut self, row: usize, source: &Self, source_row: usize) {
        for flags in source.of(source_row) {
            let ticks = flags.column.ticks(source_row);
            self.entry(flags.id, flags.column.layout()).set(row, ticks);
        }
    }

    /// Fills `row` from the last row, `last`, as removing a row does.
    #[inline]
    pub fn swap_remove(&mut self, row: usize, last: usize) {
        for flags in self.0.iter_mut().filter(|flags| flags.count > 0) {
            flags.swap_remove(row, last);
        }
    }

    pub fn shrink_to_fit(&mut self) {
        self.0.retain(|flags| flags.count > 0);
        for Flags { words, column, .. } in &mut self.0 {
            while words.pop_if(|word| *word == 0).is_some() {}
            words.shrink_to_fit();
            column.forget_rows_from(words.len() * WORD_ROWS);
        }
    }
}
