//! Components stored apart from their entity's table.

use super::table::Table;
use crate::entity::Entity;
use crate::entity_map::EntityMap;
use std::num::NonZeroU32;

/// A one-column table of the entities that have a component, and the row of
/// each. Adding and removing move no other component.
pub struct SparseSet {
    table: Table,
    /// The row of each entity plus one, which leaves 0 for those without.
    rows: EntityMap<Option<NonZeroU32>>,
}

impl SparseSet {
    pub fn new(table: Table) -> Self {
        Self {
            table,
            rows: EntityMap::default(),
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
        let row = self.rows.get(entity.index())?;
        Some(row.get() as usize - 1)
    }

    /// Adds a row for `entity`, which has none.
    ///
    /// # Safety
    ///
    /// As for [`Table::push`].
    pub unsafe fn push(&mut self, entity: Entity) -> usize {
        // SAFETY: passed on to the caller.
        let row = unsafe { self.table.push(entity) };
        self.set_row(entity, row);
        row
    }

    /// Gives back memory that is not needed for the rows there are.
    pub fn shrink_to_fit(&mut self) {
        self.table.shrink_to_fit();
        self.rows.shrink_to_fit();
    }

    fn set_row(&mut self, entity: Entity, row: usize) {
        let row = u32::try_from(row + 1).expect("no more rows than entities");
        *self.rows.get_mut(entity.index()) = NonZeroU32::new(row);
    }

    /// Removes `entity`'s row; its value is left as [`Table::detach`] does.
    /// Returns false if it had none.
    pub fn detach(&mut self, entity: Entity) -> bool {
        let Some(row) = self.rows.take(entity.index()) else {
            return false;
        };
        let row = row.get() as usize - 1;
        // SAFETY: `rows` only holds existing rows.
        if let Some(moved) = unsafe { self.table.detach(row) } {
            self.set_row(moved, row);
        }
        true
    }
}
