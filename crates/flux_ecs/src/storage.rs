//! Where component values live. This layer knows nothing of worlds, systems
//! or queries; [`structure`](crate::structure) is its only writer.

mod column;
mod sparse;
mod table;

pub use column::{BLOCK_ROWS, Column};
pub use sparse::SparseSet;
pub use table::Table;

use crate::component::{ComponentId, Components};
use std::collections::HashMap;

/// Ends the process if it is dropped, which only a panic can cause: storage
/// that is half changed must not be seen by anyone.
///
/// Nothing in the code it guards calls user code or panics by itself. What is
/// left is running out of memory, which a program may turn into a panic.
pub struct AbortOnUnwind(());

impl AbortOnUnwind {
    pub const fn arm() -> Self {
        Self(())
    }

    /// Storage is consistent again.
    pub const fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        std::process::abort();
    }
}

/// Index of a table in its world.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct TableId(pub(crate) u32);

impl TableId {
    /// The table of entities without table components; it always exists.
    pub const EMPTY: Self = Self(0);

    /// No table has this id or a higher one.
    pub const END: Self = Self(u32::MAX - 1);

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Every table of a world, one per set of components.
pub struct Tables {
    list: Vec<Table>,
    by_components: HashMap<Box<[ComponentId]>, TableId>,
}

impl Default for Tables {
    fn default() -> Self {
        let mut tables = Self {
            list: Vec::new(),
            by_components: HashMap::new(),
        };
        tables.get_or_create(&[], &Components::default());
        tables
    }
}

impl Tables {
    /// The table for `components`, which are sorted and unique.
    pub fn get_or_create(&mut self, components: &[ComponentId], infos: &Components) -> TableId {
        if let Some(&id) = self.by_components.get(components) {
            return id;
        }
        let id = u32::try_from(self.list.len()).map(TableId);
        let id = id.ok().filter(|&id| id < TableId::END);
        let id = id.expect("out of table ids");
        self.list.push(Table::new(components.into(), infos));
        self.by_components.insert(components.into(), id);
        id
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.list.len()
    }

    #[inline]
    pub fn get(&self, id: TableId) -> &Table {
        &self.list[id.index()]
    }

    pub fn get_mut(&mut self, id: TableId) -> &mut Table {
        &mut self.list[id.index()]
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Table> {
        self.list.iter_mut()
    }

    /// Two different tables at once.
    ///
    /// # Panics
    ///
    /// If they are the same.
    pub fn get_two(&mut self, a: TableId, b: TableId) -> (&mut Table, &mut Table) {
        self.list
            .get_disjoint_mut([a.index(), b.index()])
            .expect("two different tables")
            .into()
    }

    /// Catches up with reactions added since the tables were made.
    pub fn update_reactions(&mut self, infos: &Components) {
        for table in &mut self.list {
            table.update_reactions(infos);
        }
    }

    /// The tables from the `first`-th on, with their ids. Tables are only ever
    /// added, so whoever remembers how many there were can ask for the rest.
    pub fn iter_from(&self, first: usize) -> impl Iterator<Item = (TableId, &Table)> {
        let first_id = u32::try_from(first).expect("table ids fit");
        (first_id..).map(TableId).zip(&self.list[first..])
    }
}
