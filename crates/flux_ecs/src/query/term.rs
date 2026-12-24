use crate::Entity;
use crate::access::QueryAccess;
use crate::component::{Component, ComponentId, Storage};
use crate::storage::{Column, SparseSet, Table};
use crate::structure::Structure;
use crate::tick::Run;
use std::marker::PhantomData;
use std::ops::Range;
use std::ptr::NonNull;

/// Part of a query: something it fetches or filters by.
///
/// Work is done as early as possible: `init` once per query, `plan` once per
/// table, `bind` once per visit of a table, and the rest per block or row.
///
/// # Safety
///
/// `init` declares everything the other methods, and the items or slices made
/// from the columns, touch. `selects_block` and `selects` never reject less
/// than they should for `item` to be valid.
pub unsafe trait Term {
    /// Whether some entities of a matching table may still be rejected one by
    /// one, by [`selects`](Self::selects).
    const SELECTS_ROWS: bool = false;
    /// Whether whole blocks may be rejected, by
    /// [`selects_block`](Self::selects_block).
    const SELECTS_BLOCKS: bool = false;

    /// What the term resolved to in one world, such as component ids.
    type State: Send + Sync + 'static;
    /// How to serve one table, such as column indices.
    type Plan: Copy + Send + Sync + 'static;
    /// Pointers into one table, for one run.
    type Columns<'w>: Copy + Send + Sync;

    /// Resolves the term and declares what it touches.
    fn init(structure: &mut Structure, access: &mut QueryAccess) -> Self::State;

    /// How to serve a table, or `None` if none of its entities match.
    fn plan(state: &Self::State, table: &Table) -> Option<Self::Plan>;

    /// Turns a plan into pointers.
    ///
    /// # Safety
    ///
    /// `plan` was made for this table with this state.
    unsafe fn bind<'w>(
        state: &Self::State,
        plan: Self::Plan,
        view: TableView<'w>,
    ) -> Self::Columns<'w>;

    /// Whether any entity in a block of rows may match.
    #[inline]
    fn selects_block(_columns: &Self::Columns<'_>, _block: usize) -> bool {
        true
    }

    /// Whether the entity at `row` matches, given that its table does.
    #[inline]
    fn selects(_columns: &Self::Columns<'_>, _row: Row) -> bool {
        true
    }

    /// The sparse components a match must have, any of which can lead the
    /// way to all matches.
    /// A term that lists any selects rows.
    fn sparse(_state: &Self::State, _out: &mut Vec<ComponentId>) {}
}

/// One table as a running query sees it.
#[derive(Copy, Clone)]
pub struct TableView<'w> {
    pub(crate) structure: &'w Structure,
    pub(crate) table: &'w Table,
    pub(crate) run: Run,
}

/// One entity of a table.
#[derive(Copy, Clone)]
pub struct Row {
    pub(crate) entity: Entity,
    pub(crate) index: usize,
    /// Set if a sparse set led to the entity.
    pub(crate) driver: Option<Driver>,
}

/// A place in a sparse set, which saves looking it up.
#[derive(Copy, Clone)]
pub struct Driver {
    /// The set's address, which only tells which one it is.
    set: usize,
    row: usize,
}

impl Driver {
    pub fn new(set: &SparseSet, row: usize) -> Self {
        let set = std::ptr::from_ref(set).addr();
        Self { set, row }
    }
}

/// `T`'s column as seen from one table: its own, or the sparse set's.
pub struct Values<'w, T> {
    base: NonNull<T>,
    pub column: &'w Column,
    /// Set for sparse components.
    set: Option<&'w SparseSet>,
    pub run: Run,
    _borrow: PhantomData<&'w T>,
}

impl<T> Clone for Values<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Values<'_, T> {}

// SAFETY: `T` is `Send + Sync` for every component, and what may be done
// through the pointer is up to the terms' declared access.
unsafe impl<T: Component> Send for Values<'_, T> {}
// SAFETY: as above.
unsafe impl<T: Component> Sync for Values<'_, T> {}

impl<'w, T: Component> Values<'w, T> {
    /// How `T` is found in `table`: its column there, 0 if it is sparse, or
    /// `None` if it cannot be there.
    pub fn plan(id: ComponentId, table: &Table) -> Option<usize> {
        match T::STORAGE {
            Storage::Table => table.column_index(id),
            Storage::Sparse => Some(0),
        }
    }

    /// # Safety
    ///
    /// `id` is `T`'s and `plan` was made for this table.
    #[inline]
    pub unsafe fn bind(id: ComponentId, plan: usize, view: TableView<'w>) -> Self {
        let set = match T::STORAGE {
            Storage::Table => None,
            Storage::Sparse => Some(view.structure.sparse(id).expect("a sparse component")),
        };
        let column = set.map_or(view.table, SparseSet::table).column(plan);
        Self {
            base: column.base().cast(),
            column,
            set,
            run: view.run,
            _borrow: PhantomData,
        }
    }

    /// The row of `T`'s value in its column; `None` if the entity has none.
    #[inline]
    pub fn row(&self, row: Row) -> Option<usize> {
        match T::STORAGE {
            Storage::Table => Some(row.index),
            Storage::Sparse => {
                let set = self.set?;
                match row.driver {
                    Some(driver) if driver.set == std::ptr::from_ref(set).addr() => {
                        Some(driver.row)
                    }
                    _ => set.row(row.entity),
                }
            }
        }
    }

    /// # Safety
    ///
    /// `row` is a row of the column.
    #[inline]
    pub const unsafe fn ptr(&self, row: usize) -> NonNull<T> {
        // SAFETY: the column holds that many `T`s.
        unsafe { self.base.add(row) }
    }

    /// Records that the values of a span of table rows may be written.
    #[inline]
    pub fn touch(&self, rows: Range<usize>) {
        if T::STORAGE == Storage::Table {
            self.column.set_blocks_changed(rows, self.run.this);
        }
    }
}
