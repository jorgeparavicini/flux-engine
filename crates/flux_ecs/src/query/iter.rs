use super::term::Driver;
use super::{Columns, Query, QueryData, QueryError, QueryFilter, ReadOnlyQueryData, Row, Term};
use crate::Entity;
use crate::entity::TableId;
use crate::storage::{BLOCK_ROWS, SparseSet, WORD_ROWS};
use std::hint::cold_path;
use std::iter::FusedIterator;
use std::ops::Range;

/// How a query's data and filter are served by a table that it matches.
pub type Plans<D, F> = (<D as Term>::Plan, <F as Term>::Plan);

/// With more than this many of 64 rows to visit, there are runs of them.
const MOST: u32 = 40;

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
    /// Set if the latest span is a single row that a sparse set led to.
    driver: Option<Driver>,
}

impl<D: QueryData, F: QueryFilter> Spans<'_, '_, D, F> {
    /// The same spans once more.
    ///
    /// # Safety
    ///
    /// As for [`Query::duplicate`].
    unsafe fn duplicate(&self) -> Self {
        Self {
            // SAFETY: passed on from the caller.
            query: unsafe { self.query.duplicate() },
            source: self.source.clone(),
            columns: self.columns,
            driver: self.driver,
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
    /// Go through a small sparse set, or part of it.
    Set(Trail<'w>),
}

/// The entities of some rows of a sparse set, which are in any table.
#[derive(Clone)]
struct Trail<'w> {
    set: &'w SparseSet,
    rows: Range<usize>,
    /// The table of the latest entity.
    bound: Option<TableId>,
}

impl<'w> Trail<'w> {
    const fn new(set: &'w SparseSet, rows: Range<usize>) -> Self {
        Self {
            set,
            rows,
            bound: None,
        }
    }

    /// The next entity in a matched table: its row there, and its place in the
    /// set. From now on `columns` are of that table.
    ///
    /// There is nothing to touch yet: queries that look at a sparse set
    /// judge every row by itself.
    ///
    /// # Safety
    ///
    /// No other part of the query has the rows, and `columns` are the same every
    /// time and changed by nobody else.
    #[expect(
        clippy::inline_always,
        reason = "following a set takes a third longer otherwise"
    )]
    #[inline(always)]
    unsafe fn next<D: QueryData, F: QueryFilter>(
        &mut self,
        query: &Query<'w, '_, D, F>,
        columns: &mut Option<Columns<'w, D, F>>,
    ) -> Option<(usize, Driver)> {
        debug_assert!(Columns::<D, F>::SELECTS_ROWS, "see `Term::sets`");
        let structure = query.structure;
        for row in self.rows.by_ref() {
            let entity = self.set.table().entities()[row];
            let at = structure.entities.location(entity);
            let at = at.expect("it has a component");
            if self.bound != Some(at.table) {
                let Some(plans) = query.prepared().by_table[at.table.index()] else {
                    continue;
                };
                let table = structure.tables.get(at.table);
                // SAFETY: passed on from the caller; every entity is in a set
                // only once.
                *columns = Some(unsafe { query.bind(plans, table) });
                self.bound = Some(at.table);
            }
            let index = at.row as usize;
            let columns = columns.as_ref().expect("bound above");
            if columns.may_select(index) {
                return Some((index, Driver::new(self.set, row)));
            }
        }
        None
    }
}

impl<'w, 's, D: QueryData, F: QueryFilter> Spans<'w, 's, D, F> {
    pub fn new(query: Query<'w, 's, D, F>) -> Self {
        let structure = query.structure;
        let sets = query
            .prepared()
            .sets
            .iter()
            .filter_map(|&id| structure.set(id));
        let smallest = sets.min_by_key(|set| set.table().len()).filter(|set| {
            let mut tables = query.prepared().matched.iter();
            let mut rows = 0;
            tables.any(|&(table, _)| {
                rows += structure.tables.get(table).len();
                rows > set.table().len() * LOOKUP_COST
            })
        });
        Self {
            source: smallest.map_or(
                Source::Tables {
                    next_table: 0,
                    next_row: 0,
                },
                |set| Source::Set(Trail::new(set, 0..set.table().len())),
            ),
            query,
            columns: None,
            driver: None,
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
        let structure = self.query.structure;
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
            Source::Set(trail) => {
                // SAFETY: as above.
                let next = unsafe { trail.next(&self.query, &mut self.columns) };
                let (row, driver) = next?;
                self.driver = Some(driver);
                return Some(row..row + 1);
            }
        };
        if !Columns::<D, F>::SELECTS_ROWS && !Columns::<D, F>::SELECTS_BITS {
            columns.touch_span(rows.clone());
        }
        self.columns = Some(columns);
        Some(rows)
    }

    /// How many rows are still to come, if that can be told without looking at
    /// them.
    fn remaining(&self) -> Option<usize> {
        let is_picky = Columns::<D, F>::SELECTS_ROWS || Columns::<D, F>::SELECTS_BITS;
        if is_picky || D::SELECTS_BLOCKS || F::SELECTS_BLOCKS {
            return None;
        }
        let tables = &self.query.structure.tables;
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
            Source::Set(_) => return None,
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
                driver: None,
            })
        };
        if let Source::Set(Trail { set, rows: all, .. }) = &self.source {
            let starts = all.clone().step_by(rows);
            return starts
                .map(|start| start..all.end.min(start.saturating_add(rows)))
                .map(|rows| part(Source::Set(Trail::new(set, rows))))
                .collect();
        }
        let tables = &self.query.structure.tables;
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

    /// Whether a row is rejected neither with its block nor with its word.
    #[inline]
    fn may_select(&self, row: usize) -> bool {
        let bits = D::bits(&self.data, row / WORD_ROWS) & F::bits(&self.filter, row / WORD_ROWS);
        !self.next_blocks(row, row + 1).is_empty() && bits & (1 << (row % WORD_ROWS)) != 0
    }

    /// Takes the next up to 64 rows off a span. Returns the first and, lowest
    /// bit first, which of them are not rejected; `None` if none are left.
    #[inline]
    fn next_bits(&self, rows: &mut Range<usize>) -> Option<(usize, u64)> {
        while rows.start < rows.end {
            let word = rows.start / WORD_ROWS;
            let first = word * WORD_ROWS;
            let end = rows.end.min(first + WORD_ROWS);
            let in_span = (!0 << (rows.start - first)) & (!0 >> (first + WORD_ROWS - end));
            rows.start = end;
            let bits = in_span & D::bits(&self.data, word) & F::bits(&self.filter, word);
            if bits != 0 {
                if !Self::SELECTS_ROWS {
                    // They share a block, so one stands for all.
                    self.touch_row(first);
                }
                return Some((first, bits));
            }
        }
        None
    }

    /// The item at `row` of a span, unless the row is rejected.
    ///
    /// # Safety
    ///
    /// The row is part of a span of these columns, and no other item of it is in
    /// use. Its driver, if any, is the place of its entity.
    #[inline]
    unsafe fn visit(&self, row: Row) -> Option<D::Item<'w>> {
        if Self::SELECTS_ROWS {
            // SAFETY: passed on from the caller.
            if unsafe { !self.selects(row) } {
                return None;
            }
            self.touch_row(row.index);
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
        if !self.may_select(index) {
            return Err(QueryError::NoMatch(entity));
        }
        if !Self::SELECTS_ROWS {
            self.touch_row(index);
        }
        // SAFETY: passed on from the caller.
        let item = unsafe {
            self.visit(Row {
                entity,
                index,
                driver: None,
            })
        };
        item.ok_or(QueryError::NoMatch(entity))
    }

    /// [`visit`](Self::visit), by row number.
    ///
    /// # Safety
    ///
    /// As for [`visit`](Self::visit).
    #[inline]
    unsafe fn visit_at(&self, index: usize, driver: Option<Driver>) -> Option<D::Item<'w>> {
        // SAFETY: the row exists. Unchecked, so that nothing remains of this
        // where the entity is not used.
        let entity = unsafe { *self.entities.get_unchecked(index) };
        // SAFETY: passed on from the caller.
        unsafe {
            self.visit(Row {
                entity,
                index,
                driver,
            })
        }
    }
}

/// Visits the matches of a [`Query`]; see [`Query::iter`].
///
/// A `for` loop is as fast as `for_each`, `sum` and the like, except where a
/// marker leaves out a few entities among many: those visit whole runs at once.
pub struct QueryIter<'w, 's, D: QueryData, F: QueryFilter = ()> {
    spans: Spans<'w, 's, D, F>,
    /// What is left of the current span.
    rows: Range<usize>,
    /// If rows are looked at 64 at a time: the first of those that are, and
    /// which of them are still to be visited.
    bits: (usize, u64),
}

impl<'w, 's, D: QueryData, F: QueryFilter> From<Spans<'w, 's, D, F>> for QueryIter<'w, 's, D, F> {
    fn from(spans: Spans<'w, 's, D, F>) -> Self {
        Self {
            spans,
            rows: 0..0,
            bits: (0, 0),
        }
    }
}

impl<D: QueryData, F: QueryFilter> QueryIter<'_, '_, D, F> {
    /// The next row of the current span that is not rejected along with those
    /// around it.
    #[expect(clippy::inline_always, reason = "as for `next`")]
    #[inline(always)]
    fn next_row(&mut self) -> Option<usize> {
        if !Columns::<D, F>::SELECTS_BITS {
            return self.rows.next();
        }
        if self.bits.1 == 0 {
            self.bits = self.spans.columns.as_ref()?.next_bits(&mut self.rows)?;
        }
        let (first, bits) = &mut self.bits;
        let row = *first + bits.trailing_zeros() as usize;
        *bits &= *bits - 1;
        Some(row)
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
            while let Some(row) = self.next_row() {
                // SAFETY: there are only rows once there are columns, which
                // they are a span of, and each is yielded once.
                let item = unsafe {
                    let columns = self.spans.columns.unwrap_unchecked();
                    columns.visit_at(row, self.spans.driver)
                };
                if item.is_some() {
                    return item;
                }
            }
            // Told that rows are what matters, the compiler unrolls loops over
            // them. Not if every row is judged, or a set yields them singly.
            if !Columns::<D, F>::SELECTS_ROWS {
                cold_path();
            }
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
        if let Source::Set(trail) = &self.spans.source {
            // The same as below, with everything at hand: spans of single rows
            // are not worth going through `Spans` for.
            let (mut trail, mut columns) = (trail.clone(), self.spans.columns);
            debug_assert!(self.rows.is_empty(), "a single row does not stay around");
            // SAFETY: as for `Spans::next`, which is not used again.
            while let Some((row, driver)) = unsafe { trail.next(&self.spans.query, &mut columns) } {
                let columns = columns.as_ref().expect("bound along with the row");
                // SAFETY: as in `next`.
                if let Some(item) = unsafe { columns.visit_at(row, Some(driver)) } {
                    state = visit(state, item);
                }
            }
            return state;
        }
        while let Some(row) = self.next_row() {
            // SAFETY: as in `next`.
            let item = unsafe { self.spans.columns.unwrap_unchecked().visit_at(row, None) };
            if let Some(item) = item {
                state = visit(state, item);
            }
        }
        while let Some(mut rows) = self.spans.next() {
            let Some(columns) = self.spans.columns else {
                break;
            };
            // SAFETY: as in `next`.
            let item = |row| unsafe { columns.visit_at(row, None) };
            if Columns::<D, F>::SELECTS_BITS {
                while let Some((first, mut bits)) = columns.next_bits(&mut rows) {
                    // Counting bits takes a while on the oldest processors that
                    // are supported, and without neighbours there are no runs.
                    if bits & (bits >> 1) != 0 && bits.count_ones() > MOST {
                        // Few are left out, so there are runs of rows, which a
                        // loop goes through faster than picking each.
                        while bits != 0 {
                            let start = bits.trailing_zeros();
                            let end = start + (bits >> start).trailing_ones();
                            for row in first + start as usize..first + end as usize {
                                if let Some(item) = item(row) {
                                    state = visit(state, item);
                                }
                            }
                            // Shifting by all 64 bits is not allowed at once.
                            bits &= (!0 << (end - 1)) << 1;
                        }
                        continue;
                    }
                    while bits != 0 {
                        if let Some(item) = item(first + bits.trailing_zeros() as usize) {
                            state = visit(state, item);
                        }
                        bits &= bits - 1;
                    }
                }
            } else {
                for row in rows {
                    if let Some(item) = item(row) {
                        state = visit(state, item);
                    }
                }
            }
        }
        state
    }
}

impl<D: QueryData, F: QueryFilter> FusedIterator for QueryIter<'_, '_, D, F> {}

impl<'w, D: QueryData, F: QueryFilter> QueryIter<'w, '_, D, F> {
    /// What is left once more.
    ///
    /// # Safety
    ///
    /// The two never yield the same entity while an item of it is in use, unless
    /// `D` only reads.
    unsafe fn duplicate(&self) -> Self {
        Self {
            // SAFETY: passed on from the caller.
            spans: unsafe { self.spans.duplicate() },
            rows: self.rows.clone(),
            bits: self.bits,
        }
    }

    /// Calls `visit` with every two of the matches that are left.
    pub(super) fn for_each_pair(mut self, mut visit: impl FnMut(D::Item<'_>, D::Item<'_>)) {
        while let Some((columns, row, driver)) = self.next_place() {
            // SAFETY: `self` yields nothing until this is used up.
            let others = unsafe { self.duplicate() };
            others.for_each(|second| {
                // SAFETY: the place was just found. Those that are left are other
                // rows, and `visit` could not keep what it got before.
                let first = unsafe { columns.visit_at(row, driver) };
                // What a query looks at to select a row, nobody changes while it
                // is in use, except that its own writes make rows pass.
                visit(first.expect("it was selected"), second);
            });
        }
    }

    /// Where the next match is, in place of the match itself.
    fn next_place(&mut self) -> Option<(Columns<'w, D, F>, usize, Option<Driver>)> {
        loop {
            while let Some(row) = self.next_row() {
                let (columns, driver) = (self.spans.columns?, self.spans.driver);
                // SAFETY: as in `next`; the item is dropped at once.
                if unsafe { columns.visit_at(row, driver) }.is_some() {
                    return Some((columns, row, driver));
                }
            }
            self.rows = self.spans.next()?;
        }
    }
}

impl<D: ReadOnlyQueryData, F: QueryFilter> Clone for QueryIter<'_, '_, D, F> {
    fn clone(&self) -> Self {
        // SAFETY: the query only reads.
        unsafe { self.duplicate() }
    }
}
