use super::{Disabled, Query, QueryData, QueryFilter, Term};
use crate::access::QueryAccess;
use crate::component::{ComponentId, Home};
use crate::entity::TableId;
use crate::structure::{Structure, WorldId};
use crate::tick::Run;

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

/// Resolves a query for a world and declares what it touches.
pub fn prepare<D: QueryData, F: QueryFilter>(
    structure: &mut Structure,
    access: &mut QueryAccess,
) -> PreparedQuery<D, F> {
    const {
        assert!(
            !D::SHAPE.aliases_itself(),
            "this query fetches a component it also writes"
        );
    }
    let data = D::init(structure, access);
    let filter = F::init(structure, access);
    let disabled = structure.register::<Disabled>();
    let hidden = (!access.mentions(disabled)).then_some(disabled);
    if hidden.is_some() {
        access.exclude(disabled, Home::Table);
    }
    let mut sets = Vec::new();
    D::sets(&data, &mut sets);
    F::sets(&filter, &mut sets);
    Prepared {
        world: structure.world,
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
    /// # Panics
    ///
    /// If this was not prepared for the world of `structure`.
    pub fn expect_world(&self, structure: &Structure) {
        assert!(
            self.world == structure.world,
            "a query was prepared for one world and used on another"
        );
    }

    /// Catches up with tables added since the last call, and hands out the
    /// query.
    ///
    /// # Safety
    ///
    /// While the query is in use, nothing conflicts with its declared access.
    pub unsafe fn query<'w, D, F>(
        &mut self,
        structure: &'w Structure,
        run: Run,
    ) -> Query<'w, '_, D, F>
    where
        D: QueryData<State = DataState, Plan = DataPlan>,
        F: QueryFilter<State = FilterState, Plan = FilterPlan>,
    {
        self.expect_world(structure);
        if self.by_table.len() < structure.tables.len() {
            self.catch_up::<D, F>(structure);
        }
        // SAFETY: passed on from the caller.
        unsafe { Query::new(structure, self, run) }
    }

    #[cold]
    fn catch_up<D, F>(&mut self, structure: &Structure)
    where
        D: QueryData<State = DataState, Plan = DataPlan>,
        F: QueryFilter<State = FilterState, Plan = FilterPlan>,
    {
        for (id, table) in structure.tables.iter_from(self.by_table.len()) {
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
