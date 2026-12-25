use super::term::{Row, TableView, Term, Values};
use crate::access::QueryAccess;
use crate::component::{Component, ComponentId, Home, Writes};
use crate::storage::Table;
use crate::structure::Structure;
use crate::tick::AtomicTick;
use std::marker::PhantomData;

/// Which entities a query leaves out.
///
/// [`With`], [`Without`], [`Added`], [`Changed`], [`MaybeChanged`], a tuple of
/// filters that must all pass, or [`Or`] of which one must.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a query filter",
    note = "filters are `With<T>`, `Without<T>`, `Added<T>`, `Changed<T>`, `MaybeChanged<T>`, `Or<(..)>`, or a tuple of these"
)]
pub trait QueryFilter: Term {}

/// Hides an entity from every query that does not mention this component, be it
/// as `With<Disabled>`, `Has<Disabled>` or otherwise.
///
/// It is for entities that wait to be used again. They keep their components, and
/// [`World::get`](crate::World::get) still reaches them. Queries do not, not even
/// by [`get`](crate::Query::get), and neither do the queries of observers: one
/// that cleans up after despawned entities should mention [`EvenDisabled`].
///
/// To remove the component is not a change to the others, so filters such as
/// [`Added`] do not pass because of it. Observe [`Remove`](crate::Remove) of
/// `Disabled` to act on that. The entity still has it at that moment, and may be
/// about to die: this is also observed when a disabled entity is despawned.
///
/// Children are not hidden along with their parent, and
/// [`propagate`](crate::propagate) keeps hidden entities up to date.
///
/// ```
/// use flux_ecs::{Component, Disabled, Entity, EvenDisabled, World};
///
/// #[derive(Component)]
/// struct Bullet;
///
/// let mut world = World::new();
/// let bullet = world.spawn((Bullet, Disabled));
/// assert_eq!(world.query::<&Bullet>().on(&mut world).count(), 0);
/// let mut all = world.query_filtered::<&Bullet, EvenDisabled>();
/// assert_eq!(all.on(&mut world).count(), 1);
/// world.remove::<Disabled>(bullet);
/// assert_eq!(world.query::<&Bullet>().on(&mut world).count(), 1);
/// ```
#[derive(flux_ecs_macros::Component, Copy, Clone, Default, PartialEq, Eq, Debug)]
#[component(debug)]
pub struct Disabled;

/// Passes every entity, those that are [`Disabled`] too.
pub struct EvenDisabled;

// SAFETY: touches nothing.
unsafe impl Term for EvenDisabled {
    type State = ();
    type Plan = ();
    type Columns<'w> = ();

    fn init(structure: &mut Structure, access: &mut QueryAccess) {
        access.mention(structure.register::<Disabled>());
    }

    fn plan((): &(), _table: &Table) -> Option<()> {
        Some(())
    }

    unsafe fn bind((): &(), (): (), _view: TableView<'_>) {}
}

impl QueryFilter for EvenDisabled {}
impl EntityFilter for EvenDisabled {}

/// Passes entities that have a `T`.
pub struct With<T>(PhantomData<fn() -> T>);

// SAFETY: touches only which entities have a `T`, which does not change
// while systems run.
unsafe impl<T: Component> Term for With<T> {
    const SELECTS_ROWS: bool = <&T as Term>::SELECTS_ROWS;
    const SELECTS_BITS: bool = <&T as Term>::SELECTS_BITS;
    type State = ComponentId;
    type Plan = usize;
    type Columns<'w> = Values<'w, T>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        let id = structure.register::<T>();
        access.mention(id);
        access.require(id, Home::of::<T>());
        id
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

impl<T: Component> QueryFilter for With<T> {}

/// Passes entities that do not have a `T`.
pub struct Without<T>(PhantomData<fn() -> T>);

// SAFETY: as for `With`.
unsafe impl<T: Component> Term for Without<T> {
    const SELECTS_ROWS: bool = <&T as Term>::SELECTS_ROWS;
    const SELECTS_BITS: bool = <&T as Term>::SELECTS_BITS;
    type State = ComponentId;
    type Plan = ();
    /// Set for components that are not kept in columns.
    type Columns<'w> = Option<Values<'w, T>>;

    fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
        let id = structure.register::<T>();
        access.mention(id);
        access.exclude(id, Home::of::<T>());
        id
    }

    fn plan(&id: &ComponentId, table: &Table) -> Option<()> {
        (!table.has(id)).then_some(())
    }

    #[inline]
    unsafe fn bind<'w>(&id: &ComponentId, (): (), view: TableView<'w>) -> Self::Columns<'w> {
        match Home::of::<T>() {
            Home::Table => None,
            // SAFETY: 0 is the plan of everything not kept in columns.
            Home::Set | Home::Flag => Some(unsafe { Values::bind(id, 0, view) }),
        }
    }

    #[inline]
    fn bits(values: &Option<Values<'_, T>>, word: usize) -> u64 {
        match (Home::of::<T>(), values) {
            (Home::Flag, Some(values)) => !values.bits(word),
            _ => !0,
        }
    }

    #[inline]
    unsafe fn selects(values: &Option<Values<'_, T>>, row: Row) -> bool {
        values.is_none_or(|values| values.row(row).is_none())
    }
}

impl<T: Component> QueryFilter for Without<T> {}

/// The ticks of `T` as seen from one table.
pub struct TickColumn<'w, T> {
    values: Values<'w, T>,
    /// The one that the filter is about, by row, if tracked that finely.
    rows: &'w [AtomicTick],
}

impl<T> Clone for TickColumn<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for TickColumn<'_, T> {}

/// Declares the filters that look at a column's ticks. They read the ticks a
/// writer stamps, so they count as reading the component. `precise` says
/// whether to look at every row of a table, or just at its blocks.
macro_rules! tick_filter {
    (
        $(#[$doc:meta])*
        $name:ident where $bound:ident;
        tick: $tick:ident;
        precise: $precise:expr;
    ) => {
        $(#[$doc])*
        pub struct $name<T>(PhantomData<fn() -> T>);

        // SAFETY: declares a read of `T`, and reads its ticks.
        unsafe impl<T: Component<Writes: $bound>> Term for $name<T> {
            const SELECTS_ROWS: bool = $precise || <&T as Term>::SELECTS_ROWS;
            const SELECTS_BITS: bool = <&T as Term>::SELECTS_BITS;
            const SELECTS_BLOCKS: bool = Home::of::<T>().keeps_blocks();
            type State = ComponentId;
            type Plan = usize;
            type Columns<'w> = TickColumn<'w, T>;

            fn init(structure: &mut Structure, access: &mut QueryAccess) -> ComponentId {
                let id = <&T>::init(structure, access);
                if Self::SELECTS_BLOCKS && !$precise {
                    access.judge_by_block(id);
                }
                id
            }

            fn plan(id: &ComponentId, table: &Table) -> Option<usize> {
                <&T>::plan(id, table)
            }

            #[inline]
            unsafe fn bind<'w>(
                id: &ComponentId,
                plan: usize,
                view: TableView<'w>,
            ) -> TickColumn<'w, T> {
                // SAFETY: passed on from the caller.
                let values: Values<'w, T> = unsafe { <&T>::bind(id, plan, view) };
                TickColumn {
                    values,
                    rows: values.changes().rows.map_or(&[], |rows| &*rows.$tick),
                }
            }

            #[inline]
            fn selects_block(ticks: &TickColumn<'_, T>, block: usize) -> bool {
                let values = &ticks.values;
                // A flag may have no ticks where nobody has it.
                let ticks = values.changes().blocks.get(block);
                !Self::SELECTS_BLOCKS
                    || ticks.is_some_and(|ticks| ticks.$tick.get() > values.run.last)
            }

            #[inline]
            fn bits(ticks: &TickColumn<'_, T>, word: usize) -> u64 {
                ticks.values.bits(word)
            }

            #[inline]
            unsafe fn selects(ticks: &TickColumn<'_, T>, row: Row) -> bool {
                let Some(row) = ticks.values.row(row) else {
                    return false;
                };
                let is_precise = Home::of::<T>().keeps_rows($precise);
                debug_assert!(!is_precise || row < ticks.rows.len(), "see `Home::keeps_rows`");
                // SAFETY: the caller vouches for the row, and a column that is
                // judged row by row has ticks for each.
                let tick = || unsafe { ticks.rows.get_unchecked(row) };
                !is_precise || tick().get() > ticks.values.run.last
            }

            fn sets(id: &ComponentId, out: &mut Vec<ComponentId>) {
                <&T>::sets(id, out);
            }
        }

        impl<T: Component<Writes: $bound>> QueryFilter for $name<T> {}
    };
}

tick_filter! {
    /// Passes entities that received their `T` since the query's last run.
    ///
    /// Only for components that are [`Tracked`](crate::Tracked) or
    /// [`Immutable`](crate::Immutable), as relations are: declare them with
    /// `#[component(tracked)]` or `#[component(immutable)]`.
    Added where TracksRows;
    tick: added;
    precise: true;
}

tick_filter! {
    /// Passes entities whose `T` was added or written since the query's last
    /// run.
    ///
    /// Only for components that are [`Tracked`](crate::Tracked) or
    /// [`Immutable`](crate::Immutable), as relations are: declare them with
    /// `#[component(tracked)]` or `#[component(immutable)]`. For others there is
    /// [`MaybeChanged`].
    ///
    /// ```
    /// use flux_ecs::{Changed, Component, Query, World};
    ///
    /// #[derive(Component)]
    /// #[component(tracked)]
    /// struct Health(u32);
    ///
    /// fn redraw(changed: Query<&Health, Changed<Health>>) {
    ///     for health in &changed {
    ///         println!("now at {}", health.0);
    ///     }
    /// }
    /// # let mut world = World::new();
    /// # world.spawn(Health(1));
    /// # world.run_system(redraw).unwrap();
    /// ```
    Changed where TracksRows;
    tick: changed;
    precise: true;
}

tick_filter! {
    /// Passes every entity whose `T` changed since the query's last run, and
    /// possibly some neighbours whose did not.
    ///
    /// Changes are recorded for blocks of consecutive entities, and mutable
    /// access counts as a change. Good for skipping work, such as uploading
    /// data that nobody touched, when doing some of it in vain is harmless.
    MaybeChanged where Writes;
    tick: changed;
    precise: false;
}

tick_filter! {
    /// [`Changed`] for components that are tracked, and otherwise
    /// [`MaybeChanged`]: for code that is generic over the component.
    ChangedAtBest where Writes;
    tick: changed;
    precise: <T::Writes as Writes>::TRACKS_ROWS;
}

/// A way of writing that records changes per entity.
#[diagnostic::on_unimplemented(
    message = "changes to this component are not tracked per entity",
    note = "declare it with `#[component(tracked)]`; the coarser `MaybeChanged` can stand in for `Changed`, and an observer of `On<Add, T>` for `Added`"
)]
pub trait TracksRows: Writes {}

impl TracksRows for crate::component::Tracked {}
impl TracksRows for crate::component::Immutable {}

/// A filter that judges each entity by itself, unlike [`MaybeChanged`].
///
/// Only these can be part of an [`Or`]: a query that writes what it filters
/// by would otherwise make neighbours pass while it runs.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be part of an `Or`",
    note = "`MaybeChanged` judges whole blocks of entities; use `Changed` on a tracked component"
)]
pub trait EntityFilter: QueryFilter {}

impl<T: Component> EntityFilter for With<T> {}
impl<T: Component> EntityFilter for Without<T> {}
impl<T: Component<Writes: TracksRows>> EntityFilter for Added<T> {}
impl<T: Component<Writes: TracksRows>> EntityFilter for Changed<T> {}

/// Passes entities that pass at least one filter of a tuple.
///
/// ```
/// use flux_ecs::{Component, Entity, Or, Query, With, Without, World};
///
/// #[derive(Component)]
/// struct Fire;
/// #[derive(Component)]
/// struct Poison;
/// #[derive(Component)]
/// struct Immune;
///
/// type Suffering = (Or<(With<Fire>, With<Poison>)>, Without<Immune>);
///
/// fn moan(suffering: Query<Entity, Suffering>) {
///     assert_eq!(suffering.count(), 2);
/// }
/// # let mut world = World::new();
/// # world.spawn(Fire);
/// # world.spawn((Fire, Poison));
/// # world.spawn((Fire, Immune));
/// # world.spawn(());
/// # world.run_system(moan).unwrap();
/// ```
pub struct Or<F>(PhantomData<fn() -> F>);

macro_rules! or_filter {
    ($($t:ident $i:tt),*) => {
        // SAFETY: every element declares for itself, but none limits the
        // query as a whole. An element without a plan is never consulted.
        unsafe impl<$($t: EntityFilter),*> Term for Or<($($t,)*)> {
            const SELECTS_ROWS: bool = false $(|| $t::SELECTS_ROWS)*;
            const SELECTS_BITS: bool = false $(|| $t::SELECTS_BITS)*;
            const SELECTS_BLOCKS: bool = false $(|| $t::SELECTS_BLOCKS)*;
            type State = ($($t::State,)*);
            type Plan = ($(Option<$t::Plan>,)*);
            type Columns<'w> = ($(Option<$t::Columns<'w>>,)*);

            fn init(structure: &mut Structure, access: &mut QueryAccess) -> Self::State {
                let mut inner = QueryAccess::default();
                let state = ($($t::init(structure, &mut inner),)*);
                access.touch_like(&inner);
                state
            }

            fn plan(state: &Self::State, table: &Table) -> Option<Self::Plan> {
                let plan = ($($t::plan(&state.$i, table),)*);
                (false $(|| plan.$i.is_some())*).then_some(plan)
            }

            #[inline]
            unsafe fn bind<'w>(
                state: &Self::State,
                plan: Self::Plan,
                view: TableView<'w>,
            ) -> Self::Columns<'w> {
                // SAFETY: passed on from the caller.
                ($(plan.$i.map(|plan| unsafe { $t::bind(&state.$i, plan, view) }),)*)
            }

            #[inline]
            fn selects_block(columns: &Self::Columns<'_>, block: usize) -> bool {
                false $(|| columns.$i.is_some_and(|columns| $t::selects_block(&columns, block)))*
            }

            #[inline]
            fn bits(columns: &Self::Columns<'_>, word: usize) -> u64 {
                0 $(| columns.$i.map_or(0, |columns| $t::bits(&columns, word)))*
            }

            #[inline]
            unsafe fn selects(columns: &Self::Columns<'_>, row: Row) -> bool {
                false $(|| columns.$i.is_some_and(|columns| {
                    $t::selects_block(&columns, row.index / crate::storage::BLOCK_ROWS)
                        // SAFETY: passed on from the caller.
                        && unsafe { $t::selects(&columns, row) }
                }))*
            }
        }

        impl<$($t: EntityFilter),*> QueryFilter for Or<($($t,)*)> {}
        impl<$($t: EntityFilter),*> EntityFilter for Or<($($t,)*)> {}
    };
}
for_each_tuple!(or_filter);

macro_rules! tuple_filter {
    ($($t:ident $i:tt),*) => {
        impl<$($t: QueryFilter),*> QueryFilter for ($($t,)*) {}
        impl<$($t: EntityFilter),*> EntityFilter for ($($t,)*) {}
    };
}
for_each_tuple!(tuple_filter, unit);
