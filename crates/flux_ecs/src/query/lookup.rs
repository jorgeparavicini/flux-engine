use super::{Columns, Query, QueryError, QueryFilter, ReadOnlyQueryData};
use crate::entity::{Entities, Entity};

/// A read-only [`Query`] made ready for many lookups; see [`Query::lookup`].
pub struct QueryLookup<'w, D: ReadOnlyQueryData, F: QueryFilter = ()> {
    entities: &'w Entities,
    /// By table; `None` for those that do not match.
    columns: Vec<Option<Columns<'w, D, F>>>,
}

impl<'w, D: ReadOnlyQueryData, F: QueryFilter> QueryLookup<'w, D, F> {
    pub(super) fn new(query: &Query<'w, '_, D, F>) -> Self {
        let structure = &query.world.structure;
        let tables = structure.tables.iter_from(0);
        Self {
            entities: &structure.entities,
            columns: tables
                .zip(query.by_table)
                .map(|((_, table), &plans)| {
                    // SAFETY: the plans are for this table, and nothing is
                    // written.
                    plans.map(|plans| unsafe { query.bind(plans, table) })
                })
                .collect(),
        }
    }

    /// What the query fetches from `entity`.
    ///
    /// # Errors
    ///
    /// If the entity is dead or does not match.
    #[inline]
    pub fn get(&self, entity: Entity) -> Result<D::Item<'w>, QueryError> {
        let Some(at) = self.entities.location(entity) else {
            return Err(QueryError::NoSuchEntity(entity));
        };
        let Some(Some(columns)) = self.columns.get(at.table.index()) else {
            return Err(QueryError::NoMatch(entity));
        };
        // SAFETY: the row is where the entity is, and nothing is written.
        unsafe { columns.get(entity, at.row as usize) }
    }
}
