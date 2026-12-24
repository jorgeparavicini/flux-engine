use super::filter::TracksRows;
use super::shape::Shape;
use super::term::{Row, TableView, Term, Values};
use crate::Entity;
use crate::access::QueryAccess;
use crate::component::{Component, ComponentId, Home, Untracked, Writes, WritesInPlace};
use crate::storage::Table;
use crate::structure::Structure;
use crate::tick::Ref;
use std::marker::PhantomData;
use std::ops::Range;

/// What a query fetches from each entity.
///
/// - `&T` and `&mut T`: a component the entity must have;
/// - [`Ref<T>`]: like `&T`, and knows whether it changed;
/// - `Option<D>`: `D` if the entity has it;
/// - [`Has<T>`]: whether it has `T`;
/// - [`Entity`]: its handle;
/// - tuples of these.
///
/// # Safety
///
/// `SHAPE` lists every component fetched. `ReadOnly` fetches the same without
/// writing.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be fetched by a query",
    note = "ask for components by reference, `&T` or `&mut T`, for `Entity`, `Option<..>`, `Has<T>`, or a tuple of these"
)]
pub unsafe trait QueryData: Term {
    /// The components fetched, for rejecting queries that alias themselves.
    const SHAPE: &'static Shape;
    /// The same data without write access.
    type ReadOnly: ReadOnlyQueryData<State = Self::State, Plan = Self::Plan>;
    /// What each entity yields.
    type Item<'w>;

    /// Records that a row may be written, before its item is made, in a query that
    /// picks single rows.
    #[inline]
    fn touch_row(_columns: &Self::Columns<'_>, _row: usize) {}

    /// Records that a span of rows may be written, before any item is made, in a
    /// query that takes all rows.
    #[inline]
    fn touch_span(_columns: &Self::Columns<'_>, _rows: Range<usize>) {}

    /// Fetches from one entity.
    ///
    /// # Safety
    ///
    /// The row exists and was selected, its driver, if any, is the place of its
    /// entity, and no other item of the same entity aliases this one.
    unsafe fn item<'w>(columns: &Self::Columns<'w>, row: Row) -> Self::Item<'w>;
}

/// Query data that writes nothing.
///
/// # Safety
///
/// `init` declares no writes, and neither items nor slices allow any.
pub unsafe trait ReadOnlyQueryData: QueryData {}

/// Query data available as slices.
///
/// # Safety
///
/// As for [`QueryData`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not available as slices",
    note = "only `&T`, `Entity`, and `&mut T` of components that are not `tracked` are"
)]
pub unsafe trait Contiguous: QueryData {
    /// What each run of rows yields.
    type Slice<'w>;

    /// Fetches a run of rows.
    ///
    /// # Safety
    ///
    /// The rows exist and are all selected, and no other slice or item
    /// aliases them.
    unsafe fn slice<'w>(columns: &Self::Columns<'w>, rows: Range<usize>) -> Self::Slice<'w>;
}

fn init_component<T: Component>(
    structure: &mut Structure,
    access: &mut QueryAccess,
    declare: impl FnOnce(&mut QueryAccess, ComponentId),
) -> ComponentId {
    let id = structure.register::<T>();
    declare(access, id);
    access.mention(id);
    access.require(id, Home::of::<T>());
    id
}

// SAFETY: declares a read of `T`, and only reads it. For sparse components,
// `selects` rejects the entities without one.
unsafe impl<T: Component> Term for &T {
    const SELECTS_ROWS: bool = matches!(Home::of::<T>(), Home::Set);
    const SELECTS_BITS: bool = matches!(Home::of::<T>(), Home::Flag);
    type State = ComponentId;
    type Plan = usize;
    type Columns<'w> = Values<'w, T>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        init_component::<T>(structure, access, QueryAccess::read)
    }

    fn plan(&id: &ComponentId, table: &Table) -> Option<usize> {
        Values::<T>::plan(id, table)
    }

    #[inline]
    unsafe fn bind<'w>(&id: &ComponentId, plan: usize, view: TableView<'w>) -> Values<'w, T> {
        // SAFETY: passed on from the caller.
        unsafe { Values::bind(id, plan, view) }
    }

    #[inline]
    fn bits(values: &Values<'_, T>, word: usize) -> u64 {
        values.bits(word)
    }

    #[inline]
    unsafe fn selects(values: &Values<'_, T>, row: Row) -> bool {
        values.row(row).is_some()
    }

    fn sets(&id: &ComponentId, out: &mut Vec<ComponentId>) {
        if Home::of::<T>() == Home::Set {
            out.push(id);
        }
    }
}

// SAFETY: fetches just `T`, for reading.
unsafe impl<T: Component> QueryData for &T {
    const SHAPE: &'static Shape = &Shape::of::<T>(false);
    type ReadOnly = Self;
    type Item<'w> = &'w T;

    #[inline]
    unsafe fn item<'w>(values: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
        let row = values.row(row).expect("the row was selected");
        // SAFETY: the row exists, and nothing writes it while this query's
        // declared read is honoured.
        unsafe { values.ptr(row).as_ref() }
    }
}

// SAFETY: only reads.
unsafe impl<T: Component> ReadOnlyQueryData for &T {}

// SAFETY: as for `QueryData`.
unsafe impl<T: Component> Contiguous for &T {
    type Slice<'w> = &'w [T];

    #[inline]
    unsafe fn slice<'w>(values: &Self::Columns<'w>, rows: Range<usize>) -> Self::Slice<'w> {
        // SAFETY: as in `item`, for every row.
        unsafe { std::slice::from_raw_parts(values.ptr(rows.start).as_ptr(), rows.len()) }
    }
}

// SAFETY: as for `&T`.
unsafe impl<T: Component<Writes: TracksRows>> Term for Ref<'_, T> {
    const SELECTS_ROWS: bool = <&T as Term>::SELECTS_ROWS;
    const SELECTS_BITS: bool = <&T as Term>::SELECTS_BITS;
    type State = ComponentId;
    type Plan = usize;
    type Columns<'w> = Values<'w, T>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        <&T>::init(structure, access)
    }

    fn plan(id: &ComponentId, table: &Table) -> Option<usize> {
        <&T>::plan(id, table)
    }

    #[inline]
    unsafe fn bind<'w>(id: &ComponentId, plan: usize, view: TableView<'w>) -> Values<'w, T> {
        // SAFETY: passed on from the caller.
        unsafe { <&T>::bind(id, plan, view) }
    }

    #[inline]
    fn bits(values: &Values<'_, T>, word: usize) -> u64 {
        values.bits(word)
    }

    #[inline]
    unsafe fn selects(values: &Values<'_, T>, row: Row) -> bool {
        // SAFETY: passed on from the caller.
        unsafe { <&T>::selects(values, row) }
    }

    fn sets(id: &ComponentId, out: &mut Vec<ComponentId>) {
        <&T>::sets(id, out);
    }
}

// SAFETY: fetches just `T`, for reading.
unsafe impl<T: Component<Writes: TracksRows>> QueryData for Ref<'_, T> {
    const SHAPE: &'static Shape = <&T as QueryData>::SHAPE;
    type ReadOnly = Self;
    type Item<'w> = Ref<'w, T>;

    #[inline]
    unsafe fn item<'w>(values: &Self::Columns<'w>, row: Row) -> Ref<'w, T> {
        let row = values.row(row).expect("the row was selected");
        // SAFETY: as for `&T`.
        let value = unsafe { values.ptr(row).as_ref() };
        Ref::new(value, values.changes().ticks(row), values.run)
    }
}

// SAFETY: only reads.
unsafe impl<T: Component<Writes: TracksRows>> ReadOnlyQueryData for Ref<'_, T> {}

// SAFETY: as for `&T`, with a write declared.
unsafe impl<T: Component<Writes: WritesInPlace>> Term for &mut T {
    const SELECTS_ROWS: bool = <&T as Term>::SELECTS_ROWS;
    const SELECTS_BITS: bool = <&T as Term>::SELECTS_BITS;
    type State = ComponentId;
    type Plan = usize;
    type Columns<'w> = Values<'w, T>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        init_component::<T>(structure, access, QueryAccess::write)
    }

    fn plan(id: &ComponentId, table: &Table) -> Option<usize> {
        <&T>::plan(id, table)
    }

    #[inline]
    unsafe fn bind<'w>(id: &ComponentId, plan: usize, view: TableView<'w>) -> Values<'w, T> {
        // SAFETY: passed on from the caller.
        unsafe { <&T>::bind(id, plan, view) }
    }

    #[inline]
    fn bits(values: &Values<'_, T>, word: usize) -> u64 {
        values.bits(word)
    }

    #[inline]
    unsafe fn selects(values: &Values<'_, T>, row: Row) -> bool {
        // SAFETY: passed on from the caller.
        unsafe { <&T>::selects(values, row) }
    }

    fn sets(id: &ComponentId, out: &mut Vec<ComponentId>) {
        <&T>::sets(id, out);
    }
}

// SAFETY: fetches just `T`, for writing.
unsafe impl<T: Component<Writes: WritesInPlace>> QueryData for &mut T {
    const SHAPE: &'static Shape = &Shape::of::<T>(true);
    type ReadOnly = &'static T;
    type Item<'w> = <T::Writes as WritesInPlace>::Mut<'w, T>;

    #[inline]
    fn touch_row(values: &Values<'_, T>, row: usize) {
        if !T::Writes::TRACKS_ROWS {
            values.touch_row(row);
        }
    }

    #[inline]
    fn touch_span(values: &Values<'_, T>, rows: Range<usize>) {
        if !T::Writes::TRACKS_ROWS {
            values.touch_span(rows);
        }
    }

    #[inline]
    unsafe fn item<'w>(values: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
        let row = values.row(row).expect("the row was selected");
        if !T::Writes::TRACKS_ROWS && Home::of::<T>() != Home::Table {
            values.changes().write(row, values.run.this);
        }
        // SAFETY: the row exists; the declared write and the caller exclude
        // every other use of it.
        let value = unsafe { values.ptr(row).as_mut() };
        T::Writes::wrap(value, || values.changes().stamp(row, values.run))
    }
}

// SAFETY: as for `QueryData`.
unsafe impl<T: Component<Writes = Untracked>> Contiguous for &mut T {
    type Slice<'w> = &'w mut [T];

    #[inline]
    unsafe fn slice<'w>(values: &Self::Columns<'w>, rows: Range<usize>) -> Self::Slice<'w> {
        // SAFETY: as in `item`, for every row.
        unsafe { std::slice::from_raw_parts_mut(values.ptr(rows.start).as_ptr(), rows.len()) }
    }
}

// SAFETY: touches no component.
unsafe impl Term for Entity {
    type State = ();
    type Plan = ();
    type Columns<'w> = &'w [Self];

    fn init(_structure: &mut Structure, _access: &mut QueryAccess) {}

    fn plan((): &(), _table: &Table) -> Option<()> {
        Some(())
    }

    #[inline]
    unsafe fn bind<'w>((): &(), (): (), view: TableView<'w>) -> &'w [Self] {
        view.table.entities()
    }
}

// SAFETY: fetches no component.
unsafe impl QueryData for Entity {
    const SHAPE: &'static Shape = Shape::EMPTY;
    type ReadOnly = Self;
    type Item<'w> = Self;

    #[inline]
    unsafe fn item<'w>(_entities: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
        row.entity
    }
}

// SAFETY: only reads.
unsafe impl ReadOnlyQueryData for Entity {}

// SAFETY: as for `QueryData`.
unsafe impl Contiguous for Entity {
    type Slice<'w> = &'w [Self];

    #[inline]
    unsafe fn slice<'w>(entities: &Self::Columns<'w>, rows: Range<usize>) -> Self::Slice<'w> {
        &entities[rows]
    }
}

// SAFETY: declares what `D` touches, and yields its items only where `D`
// would select the entity.
unsafe impl<D: QueryData> Term for Option<D> {
    type State = D::State;
    type Plan = Option<D::Plan>;
    type Columns<'w> = Option<D::Columns<'w>>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> D::State {
        let mut inner = QueryAccess::default();
        let state = D::init(structure, &mut inner);
        access.touch_like(&inner);
        state
    }

    fn plan(state: &D::State, table: &Table) -> Option<Option<D::Plan>> {
        Some(D::plan(state, table))
    }

    #[inline]
    unsafe fn bind<'w>(
        state: &D::State,
        plan: Option<D::Plan>,
        view: TableView<'w>,
    ) -> Option<D::Columns<'w>> {
        let plan = plan?;
        // SAFETY: passed on from the caller.
        Some(unsafe { D::bind(state, plan, view) })
    }
}

// SAFETY: fetches what `D` does.
unsafe impl<D: QueryData> QueryData for Option<D> {
    const SHAPE: &'static Shape = D::SHAPE;
    type ReadOnly = Option<D::ReadOnly>;
    type Item<'w> = Option<D::Item<'w>>;

    #[inline]
    fn touch_row(columns: &Option<D::Columns<'_>>, row: usize) {
        if let Some(columns) = columns {
            D::touch_row(columns, row);
        }
    }

    #[inline]
    fn touch_span(columns: &Option<D::Columns<'_>>, rows: Range<usize>) {
        if let Some(columns) = columns {
            D::touch_span(columns, rows);
        }
    }

    #[inline]
    unsafe fn item<'w>(columns: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
        let columns = columns
            .as_ref()
            // SAFETY: passed on from the caller.
            .filter(|columns| unsafe { D::selects(columns, row) })?;
        // SAFETY: `D` selected the row; the rest is the caller's promise.
        Some(unsafe { D::item(columns, row) })
    }
}

// SAFETY: only reads, because `D` does.
unsafe impl<D: ReadOnlyQueryData> ReadOnlyQueryData for Option<D> {}

/// Fetches whether an entity has a `T`, without touching the value.
pub struct Has<T>(PhantomData<fn() -> T>);

// SAFETY: touches only which entities have a `T`, which does not change
// while systems run.
unsafe impl<T: Component> Term for Has<T> {
    type State = ComponentId;
    type Plan = Option<usize>;
    type Columns<'w> = Option<Values<'w, T>>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        let id = structure.register::<T>();
        access.mention(id);
        id
    }

    fn plan(&id: &ComponentId, table: &Table) -> Option<Option<usize>> {
        Some(Values::<T>::plan(id, table))
    }

    #[inline]
    unsafe fn bind<'w>(
        &id: &ComponentId,
        plan: Option<usize>,
        view: TableView<'w>,
    ) -> Option<Values<'w, T>> {
        let plan = plan?;
        // SAFETY: passed on from the caller.
        Some(unsafe { Values::bind(id, plan, view) })
    }
}

// SAFETY: fetches no value.
unsafe impl<T: Component> QueryData for Has<T> {
    const SHAPE: &'static Shape = Shape::EMPTY;
    type ReadOnly = Self;
    type Item<'w> = bool;

    #[inline]
    unsafe fn item<'w>(values: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
        values.is_some_and(|values| values.row(row).is_some())
    }
}

// SAFETY: only reads.
unsafe impl<T: Component> ReadOnlyQueryData for Has<T> {}

macro_rules! tuple_data {
    ($($t:ident $i:tt),*) => {
        // SAFETY: every element declares and selects for itself.
        unsafe impl<$($t: QueryData),*> QueryData for ($($t,)*) {
            const SHAPE: &'static Shape = &Shape::All(&[$($t::SHAPE),*]);
            type ReadOnly = ($($t::ReadOnly,)*);
            type Item<'w> = ($($t::Item<'w>,)*);

            #[inline]
            fn touch_row(columns: &Self::Columns<'_>, row: usize) {
                $($t::touch_row(&columns.$i, row);)*
            }

            #[inline]
            fn touch_span(columns: &Self::Columns<'_>, rows: Range<usize>) {
                $($t::touch_span(&columns.$i, rows.clone());)*
            }

            #[inline]
            unsafe fn item<'w>(columns: &Self::Columns<'w>, row: Row) -> Self::Item<'w> {
                // SAFETY: passed on from the caller; `SHAPE` was checked, so
                // the elements do not alias each other.
                ($(unsafe { $t::item(&columns.$i, row) },)*)
            }
        }

        // SAFETY: only reads, because every element does.
        unsafe impl<$($t: ReadOnlyQueryData),*> ReadOnlyQueryData for ($($t,)*) {}

        // SAFETY: as for `QueryData`.
        unsafe impl<$($t: Contiguous),*> Contiguous for ($($t,)*) {
            type Slice<'w> = ($($t::Slice<'w>,)*);

            #[inline]
            unsafe fn slice<'w>(columns: &Self::Columns<'w>, rows: Range<usize>) -> Self::Slice<'w> {
                // SAFETY: as in `item`.
                ($(unsafe { $t::slice(&columns.$i, rows.clone()) },)*)
            }
        }
    };
}
for_each_tuple!(tuple_data);

macro_rules! tuple_term {
    ($($t:ident $i:tt),*) => {
        // SAFETY: every element declares and selects for itself.
        #[allow(unused_variables, clippy::unused_unit, reason = "the empty tuple")]
        unsafe impl<$($t: Term),*> Term for ($($t,)*) {
            const SELECTS_ROWS: bool = false $(|| $t::SELECTS_ROWS)*;
            const SELECTS_BITS: bool = false $(|| $t::SELECTS_BITS)*;
            const SELECTS_BLOCKS: bool = false $(|| $t::SELECTS_BLOCKS)*;
            type State = ($($t::State,)*);
            type Plan = ($($t::Plan,)*);
            type Columns<'w> = ($($t::Columns<'w>,)*);

            fn init(structure: &mut Structure, access: &mut QueryAccess) -> Self::State {
                ($($t::init(structure, access),)*)
            }

            fn plan(state: &Self::State, table: &Table) -> Option<Self::Plan> {
                Some(($($t::plan(&state.$i, table)?,)*))
            }

            #[inline]
            unsafe fn bind<'w>(
                state: &Self::State,
                plan: Self::Plan,
                view: TableView<'w>,
            ) -> Self::Columns<'w> {
                // SAFETY: passed on from the caller.
                ($(unsafe { $t::bind(&state.$i, plan.$i, view) },)*)
            }

            #[inline]
            fn selects_block(columns: &Self::Columns<'_>, block: usize) -> bool {
                true $(&& $t::selects_block(&columns.$i, block))*
            }

            #[inline]
            fn bits(columns: &Self::Columns<'_>, word: usize) -> u64 {
                !0 $(& $t::bits(&columns.$i, word))*
            }

            #[inline]
            unsafe fn selects(columns: &Self::Columns<'_>, row: Row) -> bool {
                // SAFETY: passed on from the caller.
                true $(&& unsafe { $t::selects(&columns.$i, row) })*
            }

            fn sets(state: &Self::State, out: &mut Vec<ComponentId>) {
                $($t::sets(&state.$i, out);)*
            }
        }
    };
}
for_each_tuple!(tuple_term, unit);
