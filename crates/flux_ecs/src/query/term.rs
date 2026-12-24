use crate::Entity;
use crate::access::QueryAccess;
use crate::component::{Component, ComponentId, Home};
use crate::storage::{Column, Flags, SparseSet, Table, is_set};
use crate::structure::Structure;
use crate::tick::Run;
use std::marker::PhantomData;
use std::ops::Range;
use std::ptr::NonNull;

/// Part of a query: something it fetches or filters by.
///
/// Work is done as early as possible: `init` once per query, `plan` once per
/// table, `bind` once per visit of a table, and the rest per block, per 64 rows
/// or per row.
///
/// # Safety
///
/// `init` declares everything the other methods, and the items or slices made
/// from the columns, touch. `selects_block` and `selects` never reject less
/// than they should for `item` to be valid.
pub unsafe trait Term {
    /// Whether some entities of a matching table may still be rejected one by
    /// one, by [`selects`](Self::selects), after everything below.
    const SELECTS_ROWS: bool = false;
    /// Whether rows may be rejected 64 at a time, by [`bits`](Self::bits).
    const SELECTS_BITS: bool = false;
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

    /// Which of the 64 rows from `word * 64` on may match, lowest bit first.
    /// Rows that do not exist are the caller's business.
    #[inline]
    fn bits(_columns: &Self::Columns<'_>, _word: usize) -> u64 {
        !0
    }

    /// Whether the entity at `row` matches, given that its table does and its
    /// block is selected. Always knows, even where [`bits`](Self::bits) do.
    ///
    /// # Safety
    ///
    /// `row` is a row of the table that the columns were bound to, and its
    /// driver, if any, is the place of its entity.
    #[inline]
    unsafe fn selects(_columns: &Self::Columns<'_>, _row: Row) -> bool {
        true
    }

    /// The components a match must have that are kept in sparse sets, any of
    /// which can lead the way to all matches. A term that lists any selects
    /// rows.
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
    /// Set for components in sparse sets, unless nobody has one.
    set: Option<&'w SparseSet>,
    /// For flags: a bit per row.
    words: &'w [u64],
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
    /// How `T` is found in `table`: its column there, 0 if it is not kept in
    /// columns, or `None` if it cannot be there.
    pub fn plan(id: ComponentId, table: &Table) -> Option<usize> {
        match Home::of::<T>() {
            Home::Table => table.column_index(id),
            Home::Set | Home::Flag => Some(0),
        }
    }

    /// # Safety
    ///
    /// `id` is `T`'s and `plan` was made for this table.
    #[inline]
    pub unsafe fn bind(id: ComponentId, plan: usize, view: TableView<'w>) -> Self {
        let (mut set, mut words) = (None, &[][..]);
        let column = match Home::of::<T>() {
            Home::Table => view.table.column(plan),
            Home::Set => {
                let found = view.structure.sparse(id).expect("it is kept in a set");
                // Nobody needs to be looked up in an empty one.
                set = (found.table().len() > 0).then_some(found);
                found.table().column(0)
            }
            Home::Flag => {
                let flags = view.table.flags.get(id);
                words = flags.map_or(&[], Flags::words);
                flags.map_or_else(|| view.structure.no_flags(), Flags::column)
            }
        };
        Self {
            base: match Home::of::<T>() {
                Home::Table | Home::Set => column.base().cast(),
                Home::Flag => NonNull::dangling(),
            },
            column,
            set,
            words,
            run: view.run,
            _borrow: PhantomData,
        }
    }

    /// The row of `T`'s value in its column; `None` if the entity has none.
    #[inline]
    pub fn row(&self, row: Row) -> Option<usize> {
        match Home::of::<T>() {
            Home::Table => Some(row.index),
            Home::Set => {
                let set = self.set?;
                match row.driver {
                    Some(driver) if driver.set == std::ptr::from_ref(set).addr() => {
                        Some(driver.row)
                    }
                    _ => set.row(row.entity),
                }
            }
            Home::Flag => is_set(self.words, row.index).then_some(row.index),
        }
    }

    /// Which of 64 rows have a `T`, if it is a flag; see [`Term::bits`].
    #[inline]
    pub fn bits(&self, word: usize) -> u64 {
        match Home::of::<T>() {
            Home::Table | Home::Set => !0,
            Home::Flag => self.words.get(word).map_or(0, |&word| word),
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
        if Home::of::<T>() == Home::Table {
            self.column.set_blocks_changed(rows, self.run.this);
        }
    }
}
