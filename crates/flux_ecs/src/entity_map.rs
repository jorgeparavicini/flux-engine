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

    #[inline]
    pub fn get_mut(&mut self, index: usize) -> &mut T {
        if !matches!(self.pages.get(index / PAGE), Some(Some(_))) {
            self.add_page(index / PAGE);
        }
        let page = self.pages[index / PAGE].as_mut();
        &mut page.expect("just made sure")[index % PAGE]
    }

    /// All values of a page.
    pub fn page_mut(&mut self, page: usize) -> &mut [T; PAGE] {
        if !matches!(self.pages.get(page), Some(Some(_))) {
            self.add_page(page);
        }
        self.pages[page].as_mut().expect("just made sure")
    }

    #[cold]
    fn add_page(&mut self, page: usize) {
        if page >= self.pages.len() {
            self.pages.resize_with(page + 1, || None);
        }
        self.pages[page] = Some(Box::new([T::default(); PAGE]));
    }
}
