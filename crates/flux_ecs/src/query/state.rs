use super::{Disabled, Query, QueryData, QueryFilter, ReadOnlyQueryData, Term};
use crate::World;
use crate::access::QueryAccess;
use crate::component::{ComponentId, Home};
use crate::entity::TableId;
use crate::tick::{Run, Tick};
use crate::world::WorldId;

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

/// The [`Prepared`] of a query.
pub type PreparedQuery<D, F> =
    Prepared<<D as Term>::State, <F as Term>::State, <D as Term>::Plan, <F as Term>::Plan>;

/// What a query keeps between runs. It names only what the query resolved to,
/// not the query, so that it lives as long as needed even if the query's type
/// mentions a borrow.
pub struct Prepared<DataState, FilterState, DataPlan, FilterPlan> {
    world: WorldId,
    pub data: DataState,
    pub filter: FilterState,
    pub matched: Vec<(TableId, (DataPlan, FilterPlan))>,
    /// The same plans again, by table; `None` for tables that do not match.
    pub by_table: Vec<Option<(DataPlan, FilterPlan)>>,
    /// Components in sparse sets that every matched entity has.
    pub sets: Vec<ComponentId>,
    /// [`Disabled`], unless the query mentions it.
    hidden: Option<ComponentId>,
}

impl<D: QueryData, F: QueryFilter> QueryState<D, F> {
    /// Prepares a query for `world`.
    pub fn new(world: &mut World) -> Self {
        Self {
            prepared: prepare::<D, F>(world, &mut QueryAccess::default()),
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
        let this = world.advance(1);
        let run = Run {
            last: std::mem::replace(&mut self.last, this),
            this,
        };
        // SAFETY: the world is borrowed mutably.
        unsafe { self.prepared.query(world, run) }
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
        unsafe { self.prepared.query(world, run) }
    }
}

/// Resolves a query for `world` and declares what it touches.
pub fn prepare<D: QueryData, F: QueryFilter>(
    world: &mut World,
    access: &mut QueryAccess,
) -> PreparedQuery<D, F> {
    const {
        assert!(
            !D::SHAPE.aliases_itself(),
            "this query fetches a component it also writes"
        );
    }
    let data = D::init(&mut world.structure, access);
    let filter = F::init(&mut world.structure, access);
    let disabled = world.structure.register::<Disabled>();
    let hidden = (!access.mentions(disabled)).then_some(disabled);
    if hidden.is_some() {
        access.exclude(disabled, Home::Table);
    }
    let mut sets = Vec::new();
    D::sets(&data, &mut sets);
    F::sets(&filter, &mut sets);
    Prepared {
        world: world.id(),
        data,
        filter,
        matched: Vec::new(),
        by_table: Vec::new(),
        sets,
        hidden,
    }
}

impl<DataState, FilterState, DataPlan: Copy, FilterPlan: Copy>
    Prepared<DataState, FilterState, DataPlan, FilterPlan>
{
    /// Catches up with tables added since the last call, and hands out the
    /// query.
    ///
    /// # Safety
    ///
    /// While the query is in use, nothing conflicts with its declared access.
    pub unsafe fn query<'w, D, F>(&mut self, world: &'w World, run: Run) -> Query<'w, '_, D, F>
    where
        D: QueryData<State = DataState, Plan = DataPlan>,
        F: QueryFilter<State = FilterState, Plan = FilterPlan>,
    {
        assert!(
            self.world == world.id(),
            "a query was prepared for one world and used on another"
        );
        if self.by_table.len() < world.structure.tables.len() {
            self.catch_up::<D, F>(world);
        }
        // SAFETY: passed on from the caller.
        unsafe { Query::new(world, self, run) }
    }

    #[cold]
    fn catch_up<D, F>(&mut self, world: &World)
    where
        D: QueryData<State = DataState, Plan = DataPlan>,
        F: QueryFilter<State = FilterState, Plan = FilterPlan>,
    {
        for (id, table) in world.structure.tables.iter_from(self.by_table.len()) {
            let is_hidden = self.hidden.is_some_and(|disabled| table.has(disabled));
            let plans = D::plan(&self.data, table)
                .zip(F::plan(&self.filter, table))
                .filter(|_| !is_hidden);
            // In this order, running out of memory leaves nothing listed twice.
            self.matched.reserve(1);
            self.by_table.push(plans);
            self.matched.extend(plans.map(|plans| (id, plans)));
        }
    }
}
