use super::World;
use crate::access::QueryAccess;
use crate::query::{PreparedQuery, Query, QueryData, QueryFilter, ReadOnlyQueryData, prepare};
use crate::tick::{Run, Tick};

/// A prepared query: the tables that match, kept up to date, and when it last
/// ran.
///
/// Systems keep one for each of their queries. Use it directly to query a
/// [`World`]:
///
/// ```
/// use flux_ecs::{Component, World};
///
/// #[derive(Component)]
/// struct Health(u32);
///
/// let mut world = World::new();
/// world.spawn(Health(3));
/// let mut healths = world.query::<&mut Health>();
/// for health in &mut healths.on(&mut world) {
///     health.0 += 1;
/// }
/// assert_eq!(healths.on(&mut world).single().unwrap().0, 4);
/// ```
///
/// Fetching a component twice does not compile if one of the two writes,
/// though `cargo check` misses it:
///
/// ```compile_fail,E0080
/// # use flux_ecs::{Component, World};
/// # #[derive(Component)]
/// # struct Health(u32);
/// # let mut world = World::new();
/// world.query::<(&Health, &mut Health)>();
/// ```
pub struct QueryState<D: QueryData, F: QueryFilter = ()> {
    prepared: PreparedQuery<D, F>,
    last: Tick,
}

impl<D: QueryData, F: QueryFilter> QueryState<D, F> {
    /// Prepares a query for `world`.
    pub fn new(world: &mut World) -> Self {
        Self {
            prepared: prepare::<D, F>(&mut world.structure, &mut QueryAccess::default()),
            last: Tick::ZERO,
        }
    }

    /// The query, ready to run on `world`. Filters such as
    /// [`Changed`](crate::Changed) look back to the previous call.
    ///
    /// # Panics
    ///
    /// If this state was prepared for another world.
    pub fn on<'w>(&mut self, world: &'w mut World) -> Query<'w, '_, D, F> {
        // Before anything is noted down.
        self.prepared.expect_world(&world.structure);
        let this = world.advance(1);
        let run = Run {
            last: std::mem::replace(&mut self.last, this),
            this,
        };
        // SAFETY: the world is borrowed mutably.
        unsafe { self.prepared.query(&world.structure, run) }
    }

    /// When the query last ran.
    pub(crate) const fn last(&self) -> Tick {
        self.last
    }

    /// Makes the next run look back to `last`.
    pub(crate) const fn rewind(&mut self, last: Tick) {
        self.last = last;
    }

    /// The query, ready to run on a shared `world`. It keeps no track of
    /// runs: to filters such as [`Changed`](crate::Changed), everything is
    /// new.
    ///
    /// # Panics
    ///
    /// If this state was prepared for another world.
    pub fn read<'w>(&mut self, world: &'w World) -> Query<'w, '_, D, F>
    where
        D: ReadOnlyQueryData,
    {
        let run = Run {
            last: Tick::ZERO,
            this: Tick::ZERO,
        };
        // SAFETY: the query only reads, and writers need the world mutably.
        unsafe { self.prepared.query(&world.structure, run) }
    }
}
