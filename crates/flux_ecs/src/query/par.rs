//! Sharing work among the threads of the pool.

use super::{QueryData, QueryFilter, QueryIter};
use crate::threads;

/// Calls `visit` with every part, on several threads.
pub fn visit<D: QueryData, F: QueryFilter>(
    parts: Vec<QueryIter<'_, '_, D, F>>,
    visit: &(impl Fn(QueryIter<'_, '_, D, F>) + Send + Sync),
) {
    collect(parts, &|part| {
        visit(part);
        Vec::<()>::new()
    });
}

/// Calls `map` with every part, on several threads, and joins the results in
/// the order of the parts.
pub fn collect<D: QueryData, F: QueryFilter, T: Send>(
    parts: Vec<QueryIter<'_, '_, D, F>>,
    map: &(impl Fn(QueryIter<'_, '_, D, F>) -> Vec<T> + Send + Sync),
) -> Vec<T> {
    let mut parts: Vec<_> = parts.into_iter().map(Part::Waiting).collect();
    map_each(&mut parts, map);
    let mut results = parts.into_iter().map(|part| match part {
        Part::Done(result) => result,
        Part::Waiting(_) => unreachable!("every part was mapped"),
    });
    let mut all = results.next().unwrap_or_default();
    results.for_each(|mut result| all.append(&mut result));
    all
}

/// Part of the work, or what became of it.
enum Part<I, T> {
    Waiting(I),
    Done(Vec<T>),
}

fn map_each<I: Send, T: Send>(
    parts: &mut [Part<I, T>],
    map: &(impl Fn(I) -> Vec<T> + Send + Sync),
) {
    if parts.len() > 1 {
        let (left, right) = parts.split_at_mut(parts.len() / 2);
        threads::join(|| map_each(left, map), || map_each(right, map));
        return;
    }
    for part in parts {
        if let Part::Waiting(work) = std::mem::replace(part, Part::Done(Vec::new())) {
            *part = Part::Done(map(work));
        }
    }
}
