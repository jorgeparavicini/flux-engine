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

    /// The row of `entity`, and whether it was added for it just now.
    ///
    /// # Safety
    ///
    /// If it was, as for [`Table::push`].
    #[inline]
    pub unsafe fn row_or_push(&mut self, entity: Entity) -> (usize, bool) {
        let row = self.rows.get_mut(entity.index());
        if let Some(row) = row {
            return (row.get() as usize - 1, false);
        }
        // SAFETY: passed on to the caller.
        let new = unsafe { self.table.push(entity) };
        *row = one_based(new);
        (new, true)
    }

    /// Gives back memory that is not needed for the rows there are.
    pub fn shrink_to_fit(&mut self) {
        self.table.shrink_to_fit();
        self.rows.shrink_to_fit();
    }

    fn set_row(&mut self, entity: Entity, row: usize) {
        *self.rows.get_mut(entity.index()) = one_based(row);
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

fn one_based(row: usize) -> Option<NonZeroU32> {
    NonZeroU32::new(u32::try_from(row + 1).expect("no more rows than entities"))
}
