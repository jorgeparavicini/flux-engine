//! The entities that share one set of components, one column per component.

use super::AbortOnUnwind;
use super::column::Column;
use super::flags::FlagSet;
use crate::component::{ComponentId, Components};
use crate::entity::Entity;
use crate::tick::Tick;
use std::alloc::Layout;
use std::ops::Range;

/// Marks a component that a table does not have.
const NO_COLUMN: u16 = u16::MAX;

/// What to say if a table cannot grow.
const TOO_LARGE: &str = "table exceeds memory";

/// Rows of entities with identical components. Rows are contiguous: removing
/// one moves the last into its place.
pub struct Table {
    /// Sorted, without duplicates.
    components: Box<[ComponentId]>,
    /// Parallel to `components`.
    columns: Box<[Column]>,
    /// Column of every component id up to the largest one present.
    lookup: Box<[u16]>,
    /// The columns whose values need dropping.
    drops: Box<[usize]>,
    /// The components that something reacts to when they leave.
    reacting_to_leaving: Box<[ComponentId]>,
    entities: Vec<Entity>,
    /// Components without data that some of the entities have.
    flags: FlagSet,
    /// Rows every column has room for.
    capacity: usize,
}

impl Table {
    /// # Panics
    ///
    /// If `components` is not sorted and free of duplicates, or has 65,536
    /// elements.
    #[must_use]
    pub(crate) fn new(components: Box<[ComponentId]>, infos: &Components) -> Self {
        assert!(
            components.is_sorted_by(|a, b| a < b),
            "a table's components are sorted and unique"
        );
        assert!(
            components.len() <= usize::from(NO_COLUMN),
            "an entity has too many components"
        );
        let mut lookup = vec![NO_COLUMN; components.last().map_or(0, |id| id.index() + 1)];
        for (column, id) in components.iter().enumerate() {
            lookup[id.index()] = u16::try_from(column).expect("checked above");
        }
        let columns: Box<[Column]> = components
            .iter()
            .map(|&id| Column::new(infos.info(id)))
            .collect();
        let mut table = Self {
            reacting_to_leaving: [].into(),
            drops: (0..columns.len())
                .filter(|&column| columns[column].needs_drop())
                .collect(),
            columns,
            components,
            lookup: lookup.into(),
            entities: Vec::new(),
            flags: FlagSet::default(),
            capacity: 0,
        };
        table.update_reactions(infos);
        table
    }

    /// Catches up with reactions added since the table was made.
    pub(crate) fn update_reactions(&mut self, infos: &Components) {
        let reacts = |id: &ComponentId| infos.info(*id).reactions.on_leaving();
        self.reacting_to_leaving = self.components.iter().copied().filter(reacts).collect();
    }

    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.entities.len()
    }

    #[must_use]
    pub(crate) fn entities(&self) -> &[Entity] {
        &self.entities
    }

    #[must_use]
    pub(crate) const fn components(&self) -> &[ComponentId] {
        &self.components
    }

    #[inline]
    #[must_use]
    pub(crate) fn column_index(&self, id: ComponentId) -> Option<usize> {
        match self.lookup.get(id.index()) {
            Some(&column) if column != NO_COLUMN => Some(usize::from(column)),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) fn has(&self, id: ComponentId) -> bool {
        self.column_index(id).is_some()
    }

    #[inline]
    #[must_use]
    pub(crate) const fn column(&self, index: usize) -> &Column {
        &self.columns[index]
    }

    pub(crate) const fn column_mut(&mut self, index: usize) -> &mut Column {
        &mut self.columns[index]
    }

    #[must_use]
    pub(crate) const fn drops(&self) -> &[usize] {
        &self.drops
    }

    #[must_use]
    pub(crate) const fn reacting_to_leaving(&self) -> &[ComponentId] {
        &self.reacting_to_leaving
    }

    /// Makes room for `additional` more rows.
    ///
    /// # Panics
    ///
    /// If they cannot fit into memory. The table is unchanged then.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) {
        if additional > self.capacity - self.len() {
            self.grow(additional);
        }
    }

    /// Gives back the room for rows there are not.
    pub(crate) fn shrink_to_fit(&mut self) {
        self.flags.shrink_to_fit();
        if self.len() < self.capacity {
            self.resize(self.len());
            self.entities.shrink_to_fit();
            for column in &mut self.columns {
                column.history.shrink_to(self.entities.len());
            }
        }
    }

    #[cold]
    fn grow(&mut self, additional: usize) {
        let needed = self.len().checked_add(additional).expect(TOO_LARGE);
        let capacity = needed.max(self.capacity.saturating_mul(2)).max(4);
        self.resize(capacity);
        self.entities.reserve(self.capacity - self.len());
    }

    /// Changes how many rows there is room for, which is no less than there
    /// are.
    fn resize(&mut self, capacity: usize) {
        // Sizes are checked first, so that this can still panic.
        let columns = self.columns.iter();
        let layouts: Option<Vec<Layout>> =
            columns.map(|column| column.layout_for(capacity)).collect();
        let layouts = layouts.expect(TOO_LARGE);
        let len = self.len();
        // Columns must agree on their capacity.
        let guard = AbortOnUnwind::arm();
        for (column, layout) in self.columns.iter_mut().zip(layouts) {
            // SAFETY: the layout is this column's for at least `len` rows, and
            // `self.capacity` is what it was last resized to.
            unsafe { column.resize(self.capacity, len, layout) };
        }
        self.capacity = capacity;
        guard.disarm();
    }

    pub(crate) const fn flags(&self) -> &FlagSet {
        &self.flags
    }

    pub(crate) const fn flags_mut(&mut self) -> &mut FlagSet {
        &mut self.flags
    }

    /// Appends a row for `entity` and returns it.
    ///
    /// # Safety
    ///
    /// Before anything else uses the table, every column of the row is
    /// initialised and its ticks entered.
    #[inline]
    pub(crate) unsafe fn push(&mut self, entity: Entity) -> usize {
        self.reserve(1);
        self.entities.push(entity);
        self.len() - 1
    }

    /// The number of rows there is room for.
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Makes the rows up to `end` part of the table, as added at `now`.
    /// `name` appends an entity for each.
    ///
    /// # Safety
    ///
    /// Every column is initialised up to there, which is within capacity.
    pub(crate) unsafe fn extend_to(
        &mut self,
        end: usize,
        now: Tick,
        name: impl FnOnce(Range<usize>, &mut Vec<Entity>),
    ) {
        let rows = self.len()..end;
        name(rows.clone(), &mut self.entities);
        assert!(self.len() == end, "every row has an entity");
        for column in &mut self.columns {
            column.history.enter_all_new(rows.clone(), now);
        }
    }

    /// Takes `row` out by moving the last row into it, and returns the entity
    /// that moved, if any.
    ///
    /// The values of the removed row are now past the end, where
    /// [`drop_detached`](Self::drop_detached) finds them. Values the caller
    /// already moved elsewhere are garbage there and must not be dropped.
    ///
    /// # Safety
    ///
    /// `row` is an existing row.
    #[inline]
    pub(crate) unsafe fn detach(&mut self, row: usize) -> Option<Entity> {
        let last = self.len() - 1;
        for column in &mut self.columns {
            // SAFETY: both rows exist.
            unsafe { column.swap_with_last(row, last) };
        }
        self.flags.swap_remove(row, last);
        self.entities.swap_remove(row);
        (row != last).then(|| self.entities[row])
    }

    /// Drops the value [`detach`](Self::detach) left behind in `column`.
    ///
    /// # Safety
    ///
    /// A row was just detached, and its value in `column` was neither moved
    /// out nor dropped.
    pub(crate) unsafe fn drop_detached(&self, column: usize) {
        // SAFETY: the detached row sits right after the last one.
        unsafe { self.columns[column].drop_values(self.len(), 1) };
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        let len = self.len();
        // Should a destructor panic, the remaining values leak.
        self.entities.clear();
        for column in &mut self.columns {
            // SAFETY: rows below `len` are initialised, and the entity list
            // was cleared, so nothing reaches them again.
            unsafe { column.drop_values(0, len) };
        }
        for column in &mut self.columns {
            // SAFETY: all columns were last resized to `capacity`.
            unsafe { column.release(self.capacity) };
        }
    }
}
