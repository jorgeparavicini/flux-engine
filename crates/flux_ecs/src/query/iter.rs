use super::{Columns, Query, QueryData, QueryError, QueryFilter, ReadOnlyQueryData, Row, Term};
use crate::Entity;
use crate::entity::TableId;
use crate::storage::BLOCK_ROWS;
use std::hint::cold_path;
use std::iter::FusedIterator;
use std::ops::Range;

/// How a query's data and filter are served by a table that it matches.
pub type Plans<D, F> = (<D as Term>::Plan, <F as Term>::Plan);

/// Following a sparse set costs a lookup per entity, scanning tables a test
/// per row; this is roughly how many tests one lookup is worth.
const LOOKUP_COST: usize = 4;

/// Everything a query may visit, as ranges of consecutive rows.
///
/// This is the one place that decides where to look. Single rows of a span
/// may still be rejected by [`Columns::selects`].
pub struct Spans<'w, 's, D: QueryData, F: QueryFilter> {
    query: Query<'w, 's, D, F>,
    source: Source<'w>,
    /// The table of the latest span. It stays put while spans are of the same
    /// one, as those that follow a sparse set tend to be.
    pub(super) columns: Option<Columns<'w, D, F>>,
}

impl<D: ReadOnlyQueryData, F: QueryFilter> Clone for Spans<'_, '_, D, F> {
    fn clone(&self) -> Self {
        Self {
            // SAFETY: the query only reads.
            query: unsafe { self.query.duplicate() },
            source: self.source.clone(),
            columns: self.columns,
        }
    }
}

#[derive(Clone)]
enum Source<'w> {
    /// Go through the matched tables.
    Tables {
        next_table: usize,
        /// The first row of the current table not yet looked at.
        next_row: usize,
    },
    /// Go through some rows of the matched table at `position`.
    Rows { position: usize, rows: Range<usize> },
    /// Go through the entities of a small sparse set, or part of it.
    Set {
        entities: std::slice::Iter<'w, Entity>,
        /// The table that `columns` are of.
        bound: Option<TableId>,
    },
}

impl<'w, 's, D: QueryData, F: QueryFilter> Spans<'w, 's, D, F> {
    pub fn new(query: Query<'w, 's, D, F>) -> Self {
        let structure = &query.world.structure;
        let sets = query
            .prepared()
            .sparse
            .iter()
            .filter_map(|&id| structure.sparse(id));
        let smallest = sets
            .map(|set| set.table().entities())
            .min_by_key(|entities| entities.len())
            .filter(|entities| {
                let mut tables = query.prepared().matched.iter();
                let mut rows = 0;
                tables.any(|&(table, _)| {
                    rows += structure.tables.get(table).len();
                    rows > entities.len() * LOOKUP_COST
                })
            });
        Self {
            source: smallest.map_or(
                Source::Tables {
                    next_table: 0,
                    next_row: 0,
                },
                |entities| Source::Set {
                    entities: entities.iter(),
                    bound: None,
                },
            ),
            query,
            columns: None,
        }
    }

    /// The next span: rows of the table that [`columns`](Self::columns) are of
    /// from now on.
    #[expect(
        clippy::inline_always,
        reason = "keeps the iterator in registers, which makes loops several times faster"
    )]
    #[inline(always)]
    pub(super) fn next(&mut self) -> Option<Range<usize>> {
        let structure = &self.query.world.structure;
        let (columns, rows) = match &mut self.source {
            Source::Tables {
                next_table,
                next_row,
            } => loop {
                let &(table, plans) = self.query.prepared().matched.get(*next_table)?;
                let table = structure.tables.get(table);
                if table.len() == 0 {
                    *next_table += 1;
                    continue;
                }
                // SAFETY: the items of different spans never alias, and the
                // query's user vouches for everything else.
                let columns = unsafe { self.query.bind(plans, table) };
                let rows = columns.next_blocks(*next_row, table.len());
                *next_row = rows.end;
                if rows.end == table.len() {
                    *next_table += 1;
                    *next_row = 0;
                }
                if !rows.is_empty() {
                    break (columns, rows);
                }
            },
            Source::Rows { position, rows } => {
                if rows.start == rows.end {
                    return None;
                }
                let (table, plans) = self.query.prepared().matched[*position];
                // SAFETY: as above; no other part of the query has the rows.
                let columns = unsafe { self.query.bind(plans, structure.tables.get(table)) };
                let selected = columns.next_blocks(rows.start, rows.end);
                rows.start = selected.end;
                if selected.is_empty() {
                    return None;
                }
                (columns, selected)
            }
            Source::Set { entities, bound } => loop {
                let &entity = entities.next()?;
                let at = structure.entities.location(entity);
                let at = at.expect("it has a component");
                if *bound != Some(at.table) {
                    let plans = self.query.prepared().by_table[at.table.index()];
                    let Some(plans) = plans else { continue };
                    let table = structure.tables.get(at.table);
                    // SAFETY: as above; every entity is in a set only once.
                    self.columns = Some(unsafe { self.query.bind(plans, table) });
                    *bound = Some(at.table);
                }
                let row = at.row as usize;
                let columns = self.columns.as_ref().expect("bound above");
                let rows = columns.next_blocks(row, row + 1);
                if !rows.is_empty() {
                    if !Columns::<D, F>::SELECTS_ROWS {
                        columns.touch(rows.clone());
                    }
                    return Some(rows);
                }
            },
        };
        if !Columns::<D, F>::SELECTS_ROWS {
            columns.touch(rows.clone());
        }
        self.columns = Some(columns);
        Some(rows)
    }

    /// How many rows are still to come, if that can be told without looking at
    /// them.
    fn remaining(&self) -> Option<usize> {
        if Columns::<D, F>::SELECTS_ROWS || D::SELECTS_BLOCKS || F::SELECTS_BLOCKS {
            return None;
        }
        let tables = &self.query.world.structure.tables;
        Some(match &self.source {
            Source::Tables {
                next_table,
                next_row,
            } => {
                let rest = self.query.prepared().matched[*next_table..].iter();
                let rows: usize = rest.map(|&(table, _)| tables.get(table).len()).sum();
                rows - next_row
            }
            Source::Rows { rows, .. } => rows.len(),
            Source::Set { .. } => return None,
        })
    }

    /// Divides what is to be visited into parts of at most `rows` rows, which
    /// different threads may visit. Together they visit the same in the same
    /// order.
    pub fn split(self, rows: usize) -> Vec<QueryIter<'w, 's, D, F>> {
        let rows = rows.max(1);
        let part = |source| {
            QueryIter::from(Self {
                // SAFETY: the parts have no entity in common.
                query: unsafe { self.query.duplicate() },
                source,
                columns: None,
            })
        };
        if let Source::Set { entities, .. } = &self.source {
            let chunks = entities.as_slice().chunks(rows);
            return chunks
                .map(|chunk| Source::Set {
                    entities: chunk.iter(),
                    bound: None,
                })
                .map(part)
                .collect();
        }
        let tables = &self.query.world.structure.tables;
        let matched = self.query.prepared().matched.iter().enumerate();
        matched
            .flat_map(|(position, &(table, _))| {
                let len = tables.get(table).len();
                (0..len).step_by(rows).map(move |start| Source::Rows {
                    position,
                    rows: start..len.min(start.saturating_add(rows)),
                })
            })
            .map(part)
            .collect()
    }
}

impl<'w, D: QueryData, F: QueryFilter> Columns<'w, D, F> {
    /// The first run of rows within `start..end` whose blocks are selected;
    /// `end..end` if there is none.
    #[inline]
    pub fn next_blocks(&self, start: usize, end: usize) -> Range<usize> {
        if !D::SELECTS_BLOCKS && !F::SELECTS_BLOCKS {
            return start..end;
        }
        let selected = |block: &usize| {
            D::selects_block(&self.data, *block) && F::selects_block(&self.filter, *block)
        };
        let blocks = start / BLOCK_ROWS..end.div_ceil(BLOCK_ROWS);
        let Some(first) = blocks.clone().find(selected) else {
            return end..end;
        };
        let last = (first..blocks.end).take_while(selected).last();
        let last = last.expect("at least the first is selected");
        start.max(first * BLOCK_ROWS)..end.min((last + 1) * BLOCK_ROWS)
    }

    /// The item at `row` of a span, unless the row is rejected.
    ///
    /// # Safety
    ///
    /// The row is part of a span of these columns, and is visited once.
    #[inline]
    unsafe fn visit(&self, row: Row) -> Option<D::Item<'w>> {
        if Self::SELECTS_ROWS {
            if !self.selects(row) {
                return None;
            }
            self.touch(row.index..row.index + 1);
        }
        // SAFETY: the row exists and is selected; the caller excludes
        // aliasing.
        Some(unsafe { D::item(&self.data, row) })
    }

    /// The item of one entity, looked up by itself.
    ///
    /// # Safety
    ///
    /// The entity is in the table that these columns are of, at `index`, and
    /// the item does not alias others.
    #[inline]
    pub unsafe fn get(&self, entity: Entity, index: usize) -> Result<D::Item<'w>, QueryError> {
        if self.next_blocks(index, index + 1).is_empty() {
            return Err(QueryError::NoMatch(entity));
        }
        if !Self::SELECTS_ROWS {
            self.touch(index..index + 1);
        }
        // SAFETY: passed on from the caller.
        let item = unsafe { self.visit(Row { entity, index }) };
        item.ok_or(QueryError::NoMatch(entity))
    }

    /// [`visit`](Self::visit), by row number.
    ///
    /// # Safety
    ///
    /// As for [`visit`](Self::visit).
    #[inline]
    unsafe fn visit_at(&self, index: usize) -> Option<D::Item<'w>> {
        // SAFETY: the row exists. Unchecked, so that nothing remains of this
        // where the entity is not used.
        let entity = unsafe { *self.entities.get_unchecked(index) };
        // SAFETY: passed on from the caller.
        unsafe { self.visit(Row { entity, index }) }
    }
}

/// Visits the matches of a [`Query`]; see [`Query::iter`].
///
/// A `for` loop is as fast as `for_each`, `sum` and the like.
pub struct QueryIter<'w, 's, D: QueryData, F: QueryFilter = ()> {
    spans: Spans<'w, 's, D, F>,
    /// What is left of the current span.
    rows: Range<usize>,
}

impl<'w, 's, D: QueryData, F: QueryFilter> From<Spans<'w, 's, D, F>> for QueryIter<'w, 's, D, F> {
    fn from(spans: Spans<'w, 's, D, F>) -> Self {
        Self { spans, rows: 0..0 }
    }
}

impl<'w, D: QueryData, F: QueryFilter> Iterator for QueryIter<'w, '_, D, F> {
    type Item = D::Item<'w>;

    #[expect(
        clippy::inline_always,
        reason = "keeps the iterator in registers, which makes loops several times faster"
    )]
    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            for row in self.rows.by_ref() {
                // SAFETY: there are only rows once there are columns, which
                // they are a span of, and the range yields each once.
                let item = unsafe { self.spans.columns.unwrap_unchecked().visit_at(row) };
                if item.is_some() {
                    return item;
                }
            }
            // Told that rows are what matters, the compiler unrolls loops over
            // them.
            cold_path();
            self.rows = self.spans.next()?;
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rows = self.spans.remaining().map(|rows| rows + self.rows.len());
        (rows.unwrap_or(0), rows)
    }

    /// Does not visit anything if only the tables decide what matches.
    fn count(self) -> usize {
        match self.size_hint() {
            (_, Some(rows)) => rows,
            _ => self.fold(0, |count, _| count + 1),
        }
    }

    #[inline]
    fn fold<B, G: FnMut(B, Self::Item) -> B>(mut self, init: B, mut visit: G) -> B {
        let mut state = init;
        let mut current = Some(self.rows);
        while let Some(rows) = current {
            if let Some(columns) = self.spans.columns {
                for row in rows {
                    // SAFETY: as in `next`.
                    if let Some(item) = unsafe { columns.visit_at(row) } {
                        state = visit(state, item);
                    }
                }
            }
            current = self.spans.next();
        }
        state
    }
}

impl<D: QueryData, F: QueryFilter> FusedIterator for QueryIter<'_, '_, D, F> {}

impl<D: ReadOnlyQueryData, F: QueryFilter> Clone for QueryIter<'_, '_, D, F> {
    fn clone(&self) -> Self {
        Self {
            spans: self.spans.clone(),
            rows: self.rows.clone(),
        }
    }
}
