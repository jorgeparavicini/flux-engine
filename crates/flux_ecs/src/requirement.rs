//! Components that come with others.

use crate::component::{Component, ComponentId, ComponentInfo, Components};
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::ptr::NonNull;
use std::sync::Arc;

/// The components that a component requires; see [`Component::require`].
pub struct Requirements<'a> {
    components: &'a mut Components,
    list: Vec<Requirement>,
}

/// One required component.
#[derive(Clone)]
pub struct Requirement {
    pub id: ComponentId,
    /// Writes a new value to where it is told.
    make: Arc<dyn Fn(NonNull<u8>) + Send + Sync>,
}

impl<'a> Requirements<'a> {
    pub(crate) fn of<T: Component>(components: &'a mut Components) -> Vec<Requirement> {
        let mut requirements = Self {
            components,
            list: Vec::new(),
        };
        T::require(&mut requirements);
        requirements.list
    }

    /// Requires a `T`, which `make` provides unless there is one already.
    pub fn add<T: Component>(&mut self, make: fn() -> T) {
        const {
            assert!(
                T::RELATION.is_none(),
                "a relation cannot be required: there is no telling whom it should point at"
            );
        }
        self.list.push(Requirement {
            id: self.components.register::<T>(),
            make: Arc::new(move |slot| {
                // SAFETY: `Value::new` provides room for the component `id`
                // stands for, which is `T`.
                unsafe { slot.cast::<T>().write(make()) };
            }),
        });
    }
}

/// A component value without its type, on its way into storage.
pub struct Value {
    memory: Memory,
    /// How to drop the value; `None` if there is none, or no need to.
    drop: Option<unsafe fn(*mut u8, usize)>,
}

/// Room for one value.
struct Memory {
    data: NonNull<u8>,
    layout: Layout,
}

impl Memory {
    fn new(layout: Layout) -> Self {
        let data = if layout.size() == 0 {
            layout.dangling_ptr()
        } else {
            // SAFETY: the size is not zero.
            let data = unsafe { alloc(layout) };
            NonNull::new(data).unwrap_or_else(|| handle_alloc_error(layout))
        };
        Self { data, layout }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if self.layout.size() != 0 {
            // SAFETY: allocated in `new` with this layout.
            unsafe { dealloc(self.data.as_ptr(), self.layout) };
        }
    }
}

impl Value {
    /// Makes the value of a requirement, whose component `info` describes.
    pub fn new(requirement: &Requirement, info: &ComponentInfo) -> Self {
        let memory = Memory::new(info.layout);
        (requirement.make)(memory.data);
        Self {
            memory,
            drop: info.drop,
        }
    }

    /// Moves the value to `slot`.
    ///
    /// # Safety
    ///
    /// `slot` has room for the component, and is not initialised.
    pub unsafe fn move_to(mut self, slot: *mut u8) {
        let Memory { data, layout } = &self.memory;
        // SAFETY: guaranteed by the caller.
        unsafe { data.as_ptr().copy_to_nonoverlapping(slot, layout.size()) };
        self.drop = None;
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        if let Some(drop) = self.drop {
            // SAFETY: the value is initialised, and was not moved.
            unsafe { drop(self.memory.data.as_ptr(), 1) };
        }
    }
}
