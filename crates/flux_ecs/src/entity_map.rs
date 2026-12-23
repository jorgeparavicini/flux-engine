//! Arrays indexed by entity, allocated a page at a time.

/// Entries per page.
pub const PAGE: usize = 1024;

/// A value per entity index. Pages without a value cost one pointer, so
/// indices may be handed out sparsely.
pub struct EntityMap<T> {
    pages: Vec<Option<Box<[T; PAGE]>>>,
}

impl<T> Default for EntityMap<T> {
    fn default() -> Self {
        Self { pages: Vec::new() }
    }
}

impl<T: Copy + Default> EntityMap<T> {
    /// The value at `index`, or the default if none was ever set.
    #[inline]
    pub fn get(&self, index: usize) -> T {
        match self.pages.get(index / PAGE) {
            Some(Some(page)) => page[index % PAGE],
            _ => T::default(),
        }
    }

    pub fn get_mut(&mut self, index: usize) -> &mut T {
        let page = index / PAGE;
        if page >= self.pages.len() {
            self.pages.resize_with(page + 1, || None);
        }
        let page = self.pages[page].get_or_insert_with(|| Box::new([T::default(); PAGE]));
        &mut page[index % PAGE]
    }
}
