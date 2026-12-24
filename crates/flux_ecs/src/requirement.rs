//! Components that come with others.

use crate::component::{Component, ComponentId, ComponentInfo, Components};
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::mem::MaybeUninit;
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
    layout: Layout,
    /// How to drop the value; `None` if there is none, or no need to.
    drop: Option<unsafe fn(*mut u8, usize)>,
}

/// What fits in here needs no allocation.
type Small = [u64; 4];

/// Room for one value.
enum Memory {
    Inline(MaybeUninit<Small>),
    Allocated(NonNull<u8>),
}

impl Value {
    /// Makes the value of a requirement, whose component `info` describes.
    pub fn new(requirement: &Requirement, info: &ComponentInfo) -> Self {
        let layout = info.layout;
        let is_small = layout.size() <= size_of::<Small>() && layout.align() <= align_of::<Small>();
        let memory = if is_small {
            Memory::Inline(MaybeUninit::uninit())
        } else {
            // SAFETY: large or highly aligned. A type of size zero that is
            // the latter gets a byte.
            let data = unsafe { alloc(Self::heap_layout(layout)) };
            Memory::Allocated(NonNull::new(data).unwrap_or_else(|| handle_alloc_error(layout)))
        };
        let mut value = Self {
            memory,
            layout,
            // Should making it panic, there is only memory to give back.
            drop: None,
        };
        (requirement.make)(value.data());
        value.drop = info.drop;
        value
    }

    pub const fn layout(&self) -> Layout {
        self.layout
    }

    fn heap_layout(layout: Layout) -> Layout {
        let size = layout.size().max(1);
        Layout::from_size_align(size, layout.align()).expect("as valid as the original")
    }

    const fn data(&mut self) -> NonNull<u8> {
        match &mut self.memory {
            Memory::Inline(memory) => NonNull::from_mut(memory).cast(),
            Memory::Allocated(data) => *data,
        }
    }

    /// Moves the value to `slot`.
    ///
    /// # Safety
    ///
    /// `slot` has room for the component, and is not initialised.
    pub unsafe fn move_to(mut self, slot: *mut u8) {
        let size = self.layout.size();
        // SAFETY: guaranteed by the caller.
        unsafe { self.data().as_ptr().copy_to_nonoverlapping(slot, size) };
        self.drop = None;
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        /// Gives memory back even if dropping the value panics.
        struct Allocation(NonNull<u8>, Layout);
        impl Drop for Allocation {
            fn drop(&mut self) {
                // SAFETY: allocated in `new` with this layout.
                unsafe { dealloc(self.0.as_ptr(), self.1) };
            }
        }

        let _allocation = match self.memory {
            Memory::Inline(_) => None,
            Memory::Allocated(data) => Some(Allocation(data, Self::heap_layout(self.layout))),
        };
        if let Some(drop) = self.drop {
            // SAFETY: the value is initialised, and was not moved.
            unsafe { drop(self.data().as_ptr(), 1) };
        }
    }
}
