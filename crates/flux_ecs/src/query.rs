//! Finding entities by their components.

mod data;
mod filter;
mod iter;
mod lookup;
mod par;
mod shape;
mod state;
mod term;

pub use data::{Contiguous, Has, QueryData, ReadOnlyQueryData};
pub use filter::{
    Added, Changed, ChangedAtBest, Disabled, EvenDisabled, MaybeChanged, Or, QueryFilter, With,
    Without,
};
pub use iter::QueryIter;
pub use lookup::QueryLookup;
pub use shape::Shape;
pub use state::{PreparedQuery, prepare};
pub use term::{Row, TableView, Term};

use crate::Entity;
use crate::storage::Table;
use crate::structure::Structure;
use crate::tick::Run;
use iter::{Plans, Spans};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Range;
use std::ptr::NonNull;

/// The entities that have certain components, and access to those.
///
/// `D` says what to fetch, `F` which entities to leave out. As a system
/// parameter it is ready to use; with a [`World`](crate::World) at hand, make
/// one from a [`QueryState`](crate::QueryState).
///
/// ```
/// use flux_ecs::{Component, Query, With, World};
///
/// #[derive(Component)]
/// struct Position(f32);
/// #[derive(Component)]
/// struct Velocity(f32);
/// #[derive(Component)]
/// struct Player;
///
/// fn walk(mut movers: Query<(&mut Position, &Velocity)>, player: Query<&Position, With<Player>>) {
/// #   let _ = &player;
/// }
/// # fn correct(mut movers: Query<(&mut Position, &Velocity)>) {
/// for (position, velocity) in &mut movers {
///     position.0 += velocity.0;
/// }
/// # }
/// # let mut world = World::new();
/// # world.spawn((Position(0.0), Velocity(1.0)));
/// # world.run_system(correct).unwrap();
/// ```
///
/// The `walk` above is rejected when it is added to a schedule: both queries
/// can reach the player's position, and one writes it. `Without<Player>` on
/// the first settles it.
pub struct Query<'w, 's, D: QueryData, F: QueryFilter = ()> {
    structure: &'w Structure,
    /// Borrowed for `'s`. As a plain reference, it would make rustc answer
    /// every mistake in `D` or `F` with "not well-formed" and no reason.
    prepared: NonNull<PreparedQuery<D, F>>,
    run: Run,
    _prepared: PhantomData<&'s ()>,
}

// SAFETY: a query is a pair of shared references; what may be done through
// them is up to the access declared for it. The rest is `Send + Sync`.
unsafe impl<D: QueryData, F: QueryFilter> Send for Query<'_, '_, D, F> {}
// SAFETY: as above.
unsafe impl<D: QueryData, F: QueryFilter> Sync for Query<'_, '_, D, F> {}

/// Why a query has no answer for an entity.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum QueryError {
    /// The entity is dead, or its components are not placed yet.
    NoSuchEntity(Entity),
    /// The entity lacks a component, a filter rejects it, or it is
    /// [`Disabled`] and the query does not mention that.
    NoMatch(Entity),
    /// The entity was asked for twice at once.
    Duplicate(Entity),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchEntity(entity) => write!(f, "entity {entity:?} does not exist"),
            Self::NoMatch(entity) => write!(f, "entity {entity:?} does not match the query"),
            Self::Duplicate(entity) => write!(f, "entity {entity:?} was asked for twice"),
        }
    }
}

impl std::error::Error for QueryError {}

/// Why there is no single match.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SingleError {
    /// No entity matches.
    NoMatch,
    /// More than one entity matches.
    SeveralMatches,
}

impl fmt::Display for SingleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoMatch => "no entity matches the query",
            Self::SeveralMatches => "more than one entity matches the query",
        })
    }
}

impl std::error::Error for SingleError {}

impl<'w, 's, D: QueryData, F: QueryFilter> Query<'w, 's, D, F> {
    /// # Safety
    ///
    /// While the query is in use, nothing conflicts with the access that was
    /// declared when it was prepared.
    const unsafe fn new(
        structure: &'w Structure,
        prepared: &'s PreparedQuery<D, F>,
        run: Run,
    ) -> Self {
        Self {
            structure,
            prepared: NonNull::from_ref(prepared),
            run,
            _prepared: PhantomData,
        }
    }

    const fn prepared(&self) -> &'s PreparedQuery<D, F> {
        // SAFETY: made from a reference that lives as long.
        unsafe { self.prepared.as_ref() }
    }

    /// The same query once more.
    ///
    /// # Safety
    ///
    /// The two are not used in ways that alias, which holds if `self` stays
    /// mutably borrowed or `D` only reads.
    const unsafe fn duplicate<'a>(&self) -> Query<'a, 's, D, F>
    where
        'w: 'a,
    {
        Query { ..*self }
    }

    const fn read_only(&self) -> Query<'_, 's, D::ReadOnly, F> {
        Query {
            structure: self.structure,
            prepared: self.prepared,
            run: self.run,
            _prepared: PhantomData,
        }
    }

    /// Visits every match, reading only.
    #[must_use]
    pub fn iter(&self) -> QueryIter<'_, 's, D::ReadOnly, F> {
        Spans::new(self.read_only()).into()
    }

    /// Visits every match.
    pub fn iter_mut(&mut self) -> QueryIter<'_, 's, D, F> {
        // SAFETY: `self` stays mutably borrowed.
        Spans::new(unsafe { self.duplicate() }).into()
    }

    /// Visits every match, for as long as the world is borrowed.
    #[must_use]
    pub fn into_iter_mut(self) -> QueryIter<'w, 's, D, F> {
        Spans::new(self).into()
    }

    /// What the query fetches from `entity`, reading only.
    ///
    /// # Errors
    ///
    /// If the entity is dead or does not match.
    #[inline]
    pub fn get(&self, entity: Entity) -> Result<<D::ReadOnly as QueryData>::Item<'_>, QueryError> {
        // SAFETY: nothing is written.
        unsafe { self.read_only().get_unchecked(entity) }
    }

    /// What the query fetches from `entity`.
    ///
    /// # Errors
    ///
    /// If the entity is dead or does not match.
    #[inline]
    pub fn get_mut(&mut self, entity: Entity) -> Result<D::Item<'_>, QueryError> {
        // SAFETY: `self` stays mutably borrowed.
        unsafe { self.get_unchecked(entity) }
    }

    /// What the query fetches from several different entities at once.
    ///
    /// # Errors
    ///
    /// If one of them is dead, does not match, or appears twice.
    pub fn get_many_mut<const N: usize>(
        &mut self,
        entities: [Entity; N],
    ) -> Result<[D::Item<'_>; N], QueryError> {
        for (position, entity) in entities.iter().enumerate() {
            if entities[..position].contains(entity) {
                return Err(QueryError::Duplicate(*entity));
            }
        }
        // Looked at first, so that a failure marks nothing as changed.
        for entity in entities {
            self.get(entity)?;
        }
        Ok(entities.map(|entity| {
            // SAFETY: the entities differ, and `self` stays mutably borrowed.
            let item = unsafe { self.get_unchecked(entity) };
            item.unwrap_or_else(|_| unreachable!("it was just there"))
        }))
    }

    /// Visits every two matches together, each pair once, for things that act on
    /// each other.
    ///
    /// ```
    /// use flux_ecs::{Component, Query, World};
    ///
    /// #[derive(Component, Debug, PartialEq)]
    /// struct Position(f32);
    ///
    /// fn keep_apart(mut units: Query<&mut Position>) {
    ///     units.for_each_pair(|a, b| {
    ///         if (a.0 - b.0).abs() < 1.0 {
    ///             a.0 -= 0.5;
    ///             b.0 += 0.5;
    ///         }
    ///     });
    /// }
    /// # let mut world = World::new();
    /// # let units = world.spawn_batch([Position(0.0), Position(0.5), Position(9.0)]);
    /// # world.run_system(keep_apart).unwrap();
    /// # assert_eq!(world.get(units[0]), Some(&Position(-0.5)));
    /// # assert_eq!(world.get(units[1]), Some(&Position(1.0)));
    /// ```
    pub fn for_each_pair(&mut self, visit: impl FnMut(D::Item<'_>, D::Item<'_>)) {
        // Looked at first, so that one alone is not marked as changed.
        if self.iter().nth(1).is_some() {
            // SAFETY: `self` stays mutably borrowed.
            unsafe { self.duplicate() }
                .into_iter_mut()
                .for_each_pair(visit);
        }
    }

    /// As [`get_mut`](Self::get_mut), through a shared query.
    ///
    /// # Safety
    ///
    /// While the item is in use, nothing else fetches from `entity`, unless
    /// both only read.
    #[inline]
    pub(crate) unsafe fn get_unchecked<'a>(&self, entity: Entity) -> Result<D::Item<'a>, QueryError>
    where
        'w: 'a,
    {
        let Some(at) = self.structure.entities.location(entity) else {
            return Err(QueryError::NoSuchEntity(entity));
        };
        let Some(&Some(plans)) = self.prepared().by_table.get(at.table.index()) else {
            return Err(QueryError::NoMatch(entity));
        };
        // SAFETY: the plans belong to this table, which holds the row; the
        // caller excludes aliasing.
        unsafe {
            let columns = self.bind(plans, self.structure.tables.get(at.table));
            columns.get(entity, at.row as usize)
        }
    }

    /// Prepares for looking up many entities, reading only.
    ///
    /// [`get`](Self::get) finds everything out anew each time. This does it
    /// once per table up front, which pays off from a few dozen lookups on.
    #[must_use]
    pub fn lookup(&self) -> QueryLookup<'_, D::ReadOnly, F> {
        QueryLookup::new(&self.read_only())
    }

    /// [`lookup`](Self::lookup) that can write, through
    /// [`get_unchecked`](QueryLookup::get_unchecked): for code that goes
    /// through entities in an order of its own, on several threads.
    #[must_use]
    pub fn lookup_unchecked(&mut self) -> QueryLookup<'_, D, F> {
        // SAFETY: `self` stays mutably borrowed.
        QueryLookup::new(&unsafe { self.duplicate() })
    }

    /// The only match, reading only.
    ///
    /// # Errors
    ///
    /// If there is none, or more than one.
    pub fn single(&self) -> Result<<D::ReadOnly as QueryData>::Item<'_>, SingleError> {
        only(self.iter())
    }

    /// The only match.
    ///
    /// # Errors
    ///
    /// If there is none, or more than one.
    pub fn single_mut(&mut self) -> Result<D::Item<'_>, SingleError> {
        // Counted first, so that a failed call marks nothing as changed.
        only(self.iter())?;
        only(self.iter_mut())
    }

    /// Whether nothing matches.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    /// The number of matches. It has to visit them if the query looks at
    /// sparse components or changes.
    #[must_use]
    pub fn count(&self) -> usize {
        self.iter().count()
    }

    /// Whether `entity` matches.
    #[must_use]
    pub fn contains(&self, entity: Entity) -> bool {
        self.get(entity).is_ok()
    }

    /// Calls `visit` with every match, on several threads.
    ///
    /// The order is arbitrary. Rows are handed out in batches sized for cheap
    /// work; if each call is expensive, choose the size with
    /// [`par_for_each_batched`](Self::par_for_each_batched).
    pub fn par_for_each(&mut self, visit: impl Fn(D::Item<'_>) + Send + Sync) {
        const CHEAP: usize = 1024;
        self.par_for_each_batched(CHEAP, visit);
    }

    /// [`par_for_each`](Self::par_for_each) with at most `rows` matches per
    /// batch.
    pub fn par_for_each_batched(&mut self, rows: usize, visit: impl Fn(D::Item<'_>) + Send + Sync) {
        // SAFETY: `self` stays mutably borrowed.
        let query = unsafe { self.duplicate() };
        par::visit(Spans::new(query).split(rows), &|batch| {
            batch.for_each(&visit);
        });
    }

    /// Calls `map` with every match, on several threads, and collects what it
    /// returns in the order in which [`iter`](Self::iter) visits.
    ///
    /// The outcome does not depend on the number of threads, which makes this
    /// the way to spawn, despawn or send events based on parallel work:
    /// collect first, then go through the result.
    ///
    /// ```
    /// # use flux_ecs::{Commands, Component, Entity, Query, World};
    /// #[derive(Component)]
    /// struct Health(i32);
    ///
    /// fn bury(mut healths: Query<(Entity, &Health)>, mut commands: Commands) {
    ///     let dead = healths.par_filter_map(256, |(entity, health)| (health.0 <= 0).then_some(entity));
    ///     for entity in dead {
    ///         commands.entity(entity).despawn();
    ///     }
    /// }
    /// # let mut world = World::new();
    /// # world.spawn_batch((-2..3).map(Health));
    /// # world.run_system(bury).unwrap();
    /// # assert_eq!(world.len(), 2);
    /// ```
    pub fn par_filter_map<T: Send>(
        &mut self,
        rows: usize,
        map: impl Fn(D::Item<'_>) -> Option<T> + Send + Sync,
    ) -> Vec<T> {
        // SAFETY: `self` stays mutably borrowed.
        let query = unsafe { self.duplicate() };
        par::collect(Spans::new(query).split(rows), &|batch| {
            batch.filter_map(&map).collect()
        })
    }

    /// [`chunks_mut`](Self::chunks_mut), reading only.
    pub fn chunks(&self) -> impl Iterator<Item = <D::ReadOnly as Contiguous>::Slice<'_>>
    where
        D: QueryData<ReadOnly: Contiguous>,
    {
        self.read_only().into_chunks()
    }

    /// Visits every match as slices of consecutive entities, one per
    /// component, for loops the compiler can vectorise.
    ///
    /// Only for components kept in tables, without filters that pick single
    /// entities. Other queries do not compile, though `cargo check` misses it:
    ///
    /// ```compile_fail,E0080
    /// # use flux_ecs::{Component, World};
    /// #[derive(Component)]
    /// #[component(sparse)]
    /// struct Burning(u32);
    /// # let mut world = World::new();
    /// world.query::<&Burning>().on(&mut world).chunks_mut().count();
    /// ```
    pub fn chunks_mut(&mut self) -> impl Iterator<Item = D::Slice<'_>>
    where
        D: Contiguous,
    {
        // SAFETY: `self` stays mutably borrowed.
        unsafe { self.duplicate() }.into_chunks()
    }

    fn into_chunks(self) -> impl Iterator<Item = D::Slice<'w>>
    where
        D: Contiguous,
    {
        const {
            assert!(
                !Columns::<D, F>::SELECTS_ROWS && !Columns::<D, F>::SELECTS_BITS,
                "this query selects single entities, which have no slices"
            );
        }
        let mut spans = Spans::new(self);
        std::iter::from_fn(move || {
            let rows = spans.next()?;
            let columns = spans.columns.as_ref()?;
            // SAFETY: spans are disjoint ranges of existing rows, and the
            // query selects all of them.
            Some(unsafe { D::slice(&columns.data, rows) })
        })
    }

    /// Resolves the columns of `table`, which `plans` were made for, to
    /// pointers.
    ///
    /// # Safety
    ///
    /// The items made from the result do not alias others.
    #[inline]
    unsafe fn bind<'a>(&self, (data, filter): Plans<D, F>, table: &'a Table) -> Columns<'a, D, F>
    where
        'w: 'a,
    {
        let view = TableView {
            structure: self.structure,
            table,
            run: self.run,
        };
        let prepared = self.prepared();
        // SAFETY: the plans were made for this table.
        unsafe {
            Columns {
                entities: view.table.entities(),
                data: D::bind(&prepared.data, data, view),
                filter: F::bind(&prepared.filter, filter, view),
            }
        }
    }
}

fn only<T>(mut items: impl Iterator<Item = T>) -> Result<T, SingleError> {
    let first = items.next().ok_or(SingleError::NoMatch)?;
    match items.next() {
        None => Ok(first),
        Some(_) => Err(SingleError::SeveralMatches),
    }
}

/// A query's columns in one table.
struct Columns<'w, D: QueryData, F: QueryFilter> {
    entities: &'w [Entity],
    data: D::Columns<'w>,
    filter: F::Columns<'w>,
}

impl<D: QueryData, F: QueryFilter> Clone for Columns<'_, D, F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: QueryData, F: QueryFilter> Copy for Columns<'_, D, F> {}

impl<D: QueryData, F: QueryFilter> Columns<'_, D, F> {
    /// Whether single rows of a span may still be rejected.
    const SELECTS_ROWS: bool = D::SELECTS_ROWS || F::SELECTS_ROWS;
    /// Whether rows of a span may be rejected 64 at a time.
    const SELECTS_BITS: bool = D::SELECTS_BITS || F::SELECTS_BITS;

    /// # Safety
    ///
    /// As for [`Term::selects`](term::Term::selects).
    #[inline]
    unsafe fn selects(&self, row: Row) -> bool {
        // SAFETY: passed on from the caller.
        unsafe { D::selects(&self.data, row) && F::selects(&self.filter, row) }
    }

    /// Records that a row that was picked may be written.
    #[inline]
    fn touch_row(&self, row: usize) {
        D::touch_row(&self.data, row);
    }

    /// Records that a span of rows, all of them, may be written.
    #[inline]
    fn touch_span(&self, rows: Range<usize>) {
        D::touch_span(&self.data, rows);
    }
}

impl<'a, 's, D: QueryData, F: QueryFilter> IntoIterator for &'a Query<'_, 's, D, F> {
    type Item = <D::ReadOnly as QueryData>::Item<'a>;
    type IntoIter = QueryIter<'a, 's, D::ReadOnly, F>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, 's, D: QueryData, F: QueryFilter> IntoIterator for &'a mut Query<'_, 's, D, F> {
    type Item = D::Item<'a>;
    type IntoIter = QueryIter<'a, 's, D, F>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
