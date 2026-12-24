//! Sharing work among the threads of the pool.

use super::{QueryData, QueryFilter, QueryIter};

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
    mut parts: Vec<QueryIter<'_, '_, D, F>>,
    map: &(impl Fn(QueryIter<'_, '_, D, F>) -> Vec<T> + Send + Sync),
) -> Vec<T> {
    if parts.len() > 1 {
        let right = parts.split_off(parts.len() / 2);
        let (mut left, mut right) =
            rayon_core::join(|| collect(parts, map), || collect(right, map));
        left.append(&mut right);
        return left;
    }
    parts.pop().map_or_else(Vec::new, map)
}
