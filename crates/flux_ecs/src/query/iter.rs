use super::{Columns, Query, QueryData, QueryFilter, ReadOnlyQueryData, Row, Term};
use crate::Entity;
use crate::storage::BLOCK_ROWS;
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
}

impl<D: ReadOnlyQueryData, F: QueryFilter> Clone for Spans<'_, '_, D, F> {
    fn clone(&self) -> Self {
        Self {
            // SAFETY: the query only reads.
            query: unsafe { self.query.duplicate() },
            source: self.source.clone(),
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
    /// Go through the entities of a small sparse set.
    Set(std::slice::Iter<'w, Entity>),
}

impl<'w, 's, D: QueryData, F: QueryFilter> Spans<'w, 's, D, F> {
    pub fn new(query: Query<'w, 's, D, F>) -> Self {
        let structure = &query.world.structure;
        let sets = query.sparse.iter().filter_map(|&id| structure.sparse(id));
        let smallest = sets
            .map(|set| set.table().entities())
            .min_by_key(|entities| entities.len())
            .filter(|entities| {
                let mut tables = query.matched.iter();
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
                |entities| Source::Set(entities.iter()),
            ),
            query,
        }
    }

    /// The next span: a table's columns, and rows of it.
    #[inline]
    pub fn next(&mut self) -> Option<(Columns<'w, D, F>, Range<usize>)> {
        let structure = &self.query.world.structure;
        let (columns, rows) = match &mut self.source {
            Source::Tables {
                next_table,
                next_row,
            } => loop {
                let &(table, plans) = self.query.matched.get(*next_table)?;
                let table = structure.tables.get(table);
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
            Source::Set(entities) => loop {
                let &entity = entities.next()?;
                let at = structure
                    .entities
                    .location(entity)
                    .expect("has a component");
                if let Some(plans) = self.query.by_table[at.table.index()] {
                    let table = structure.tables.get(at.table);
                    // SAFETY: as above; every entity is in a set only once.
                    let columns = unsafe { self.query.bind(plans, table) };
                    let row = at.row as usize;
                    let rows = columns.next_blocks(row, row + 1);
                    if !rows.is_empty() {
                        break (columns, rows);
                    }
                }
            },
        };
        if !Columns::<D, F>::SELECTS_ROWS {
            columns.touch(rows.clone());
        }
        Some((columns, rows))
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
    pub unsafe fn visit(&self, row: Row) -> Option<D::Item<'w>> {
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
/// `for_each`, `sum` and the other methods that consume the whole iterator
/// run faster than a `for` loop.
pub struct QueryIter<'w, 's, D: QueryData, F: QueryFilter = ()> {
    spans: Spans<'w, 's, D, F>,
    columns: Option<Columns<'w, D, F>>,
    rows: Range<usize>,
}

impl<'w, 's, D: QueryData, F: QueryFilter> QueryIter<'w, 's, D, F> {
    pub(super) fn new(query: Query<'w, 's, D, F>) -> Self {
        Self {
            spans: Spans::new(query),
            columns: None,
            rows: 0..0,
        }
    }
}

impl<'w, D: QueryData, F: QueryFilter> Iterator for QueryIter<'w, '_, D, F> {
    type Item = D::Item<'w>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(columns) = &self.columns {
                for row in self.rows.by_ref() {
                    // SAFETY: the range yields every row of the span once.
                    if let Some(item) = unsafe { columns.visit_at(row) } {
                        return Some(item);
                    }
                }
            }
            let (columns, rows) = self.spans.next()?;
            self.columns = Some(columns);
            self.rows = rows;
        }
    }

    #[inline]
    fn fold<B, G: FnMut(B, Self::Item) -> B>(mut self, init: B, mut visit: G) -> B {
        let mut state = init;
        let started = self.columns.take().map(|columns| (columns, self.rows));
        let mut current = started.or_else(|| self.spans.next());
        while let Some((columns, rows)) = current {
            for row in rows {
                // SAFETY: as in `next`.
                if let Some(item) = unsafe { columns.visit_at(row) } {
                    state = visit(state, item);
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
            columns: self.columns,
            rows: self.rows.clone(),
        }
    }
}

/// Rows of one table, visited by one thread.
type Batch<'w, D, F> = (Columns<'w, D, F>, Range<usize>);

/// See [`Query::par_for_each_batched`].
pub fn par_for_each<D: QueryData, F: QueryFilter>(
    query: Query<'_, '_, D, F>,
    batch: usize,
    visit: &(impl Fn(D::Item<'_>) + Send + Sync),
) {
    let mut spans = Spans::new(query);
    let mut batches = Vec::new();
    while let Some((columns, rows)) = spans.next() {
        let starts = rows.clone().step_by(batch);
        batches.extend(starts.map(|start| (columns, start..rows.end.min(start + batch))));
    }
    split(&batches, batch, visit);
}

/// Halves the work until a part is no more than one batch, which matters when
/// batches are single rows.
fn split<D: QueryData, F: QueryFilter>(
    batches: &[Batch<'_, D, F>],
    batch: usize,
    visit: &(impl Fn(D::Item<'_>) + Send + Sync),
) {
    let rows: usize = batches.iter().map(|(_, rows)| rows.len()).sum();
    if batches.len() > 1 && rows > batch {
        let (left, right) = batches.split_at(batches.len() / 2);
        rayon_core::join(|| split(left, batch, visit), || split(right, batch, visit));
        return;
    }
    for (columns, rows) in batches {
        for row in rows.clone() {
            // SAFETY: batches are disjoint ranges of selected spans.
            if let Some(item) = unsafe { columns.visit_at(row) } {
                visit(item);
            }
        }
    }
}
