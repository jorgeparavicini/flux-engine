use super::{Columns, Query, QueryData, QueryError, QueryFilter, ReadOnlyQueryData};
use crate::entity::{Entities, Entity};

/// A [`Query`] made ready for many lookups; see [`Query::lookup`].
pub struct QueryLookup<'w, D: QueryData, F: QueryFilter = ()> {
    entities: &'w Entities,
    /// By table; `None` for those that do not match.
    columns: Vec<Option<Columns<'w, D, F>>>,
}

impl<'w, D: QueryData, F: QueryFilter> QueryLookup<'w, D, F> {
    pub(super) fn new(query: &Query<'w, '_, D, F>) -> Self {
        let structure = &query.world.structure;
        let tables = structure.tables.iter_from(0);
        Self {
            entities: &structure.entities,
            columns: tables
                .zip(&query.prepared().by_table)
                .map(|((_, table), &plans)| {
                    // SAFETY: the plans are for this table. Items are only
                    // made by `get_unchecked`.
                    plans.map(|plans| unsafe { query.bind(plans, table) })
                })
                .collect(),
        }
    }

    /// What the query fetches from `entity`, reading only.
    ///
    /// # Errors
    ///
    /// If the entity is dead or does not match.
    #[inline]
    pub fn get(&self, entity: Entity) -> Result<D::Item<'w>, QueryError>
    where
        D: ReadOnlyQueryData,
    {
        // SAFETY: nothing is written.
        unsafe { self.get_unchecked(entity) }
    }

    /// As [`get`](Self::get), for queries that write.
    ///
    /// # Errors
    ///
    /// If the entity is dead or does not match.
    ///
    /// # Safety
    ///
    /// While the item is in use, nothing else fetches from `entity`, unless
    /// both only read.
    #[inline]
    pub unsafe fn get_unchecked(&self, entity: Entity) -> Result<D::Item<'w>, QueryError> {
        let Some(at) = self.entities.location(entity) else {
            return Err(QueryError::NoSuchEntity(entity));
        };
        let Some(Some(columns)) = self.columns.get(at.table.index()) else {
            return Err(QueryError::NoMatch(entity));
        };
        // SAFETY: the row is where the entity is; the caller excludes
        // aliasing.
        unsafe { columns.get(entity, at.row as usize) }
    }
}
