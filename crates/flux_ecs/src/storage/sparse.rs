//! Components stored apart from their entity's table.

use super::table::Table;
use crate::entity::Entity;

/// Marks an entity that is not in the set.
const ABSENT: u32 = u32::MAX;

/// A one-column table of the entities that have a component, and the row of
/// each. Adding and removing move no other component.
pub struct SparseSet {
    table: Table,
    /// Row by entity index.
    rows: Vec<u32>,
}

impl SparseSet {
    pub const fn new(table: Table) -> Self {
        Self {
            table,
            rows: Vec::new(),
        }
    }

    pub const fn table(&self) -> &Table {
        &self.table
    }

    pub const fn table_mut(&mut self) -> &mut Table {
        &mut self.table
    }

    /// The row of a live entity.
    #[inline]
    pub fn row(&self, entity: Entity) -> Option<usize> {
        match self.rows.get(entity.index()) {
            Some(&row) if row != ABSENT => Some(row as usize),
            _ => None,
        }
    }

    /// Adds a row for `entity`, which has none.
    ///
    /// # Safety
    ///
    /// As for [`Table::push`].
    pub unsafe fn push(&mut self, entity: Entity) -> usize {
        if entity.index() >= self.rows.len() {
            self.rows.resize(entity.index() + 1, ABSENT);
        }
        // SAFETY: passed on to the caller.
        let row = unsafe { self.table.push(entity) };
        self.rows[entity.index()] = u32::try_from(row).expect("a row per entity index");
        row
    }

    /// Removes `entity`'s row; its value is left as [`Table::detach`] does.
    /// Returns false if it had none.
    pub fn detach(&mut self, entity: Entity) -> bool {
        let Some(row) = self.row(entity) else {
            return false;
        };
        self.rows[entity.index()] = ABSENT;
        // SAFETY: `rows` only holds existing rows.
        if let Some(moved) = unsafe { self.table.detach(row) } {
            self.rows[moved.index()] = u32::try_from(row).expect("a row per entity index");
        }
        true
    }
}
