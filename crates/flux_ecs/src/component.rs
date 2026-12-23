//! Component types and what a world knows about each.

use crate::Entity;
use crate::hash::FastMap;
use crate::relation::RelationKind;
use crate::tick::{Mut, Stamp};
use crate::world::DeferredWorld;
use std::alloc::Layout;
use std::any::{TypeId, type_name};
use std::ops::DerefMut;

/// Data that can be attached to an entity, at most once per type.
///
/// Implement it with `#[derive(Component)]`, which accepts:
///
/// - `#[component(sparse)]`: see [`Storage::Sparse`];
/// - `#[component(tracked)]`: see [`Tracked`];
/// - `#[component(on_add = path, on_replace = path, on_remove = path)]`: see
///   [`Hook`];
/// - `#[component(relation)]`: see [`Relation`](crate::Relation).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a component",
    note = "add `#[derive(Component)]` to `{Self}`"
)]
pub trait Component: Send + Sync + Sized + 'static {
    /// Where values are kept.
    const STORAGE: Storage = Storage::Table;
    /// Called when a value arrives, changes hands or leaves.
    const HOOKS: Hooks = Hooks::NONE;
    /// Set for components that point at another entity.
    const RELATION: Option<RelationKind> = None;
    /// How values may be written: [`Untracked`], [`Tracked`] or [`Immutable`].
    type Writes: Writes;
}

/// Where a component's values are kept.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Storage {
    /// Next to the entity's other components: the fastest to iterate.
    Table,
    /// In a set of its own, so adding and removing it moves nothing else.
    /// For components that come and go, and markers that switch things on
    /// and off.
    Sparse,
}

/// A way of writing a component; see [`Component::Writes`].
pub trait Writes: 'static {
    /// Whether every row keeps its own ticks, rather than sharing its block's.
    const TRACKS_ROWS: bool;
}

/// A way of writing that allows writing in place.
#[diagnostic::on_unimplemented(
    message = "this component cannot be changed in place",
    note = "relations are replaced instead, by inserting a new value"
)]
pub trait WritesInPlace: Writes {
    /// What `&mut T` in a query yields.
    type Mut<'w, T: 'w>: DerefMut<Target = T>;

    /// Wraps a value on its way out of storage. The value's block has already
    /// been stamped, or is stamped through `stamp`.
    #[doc(hidden)]
    fn wrap<'w, T>(value: &'w mut T, stamp: impl FnOnce() -> Stamp<'w>) -> Self::Mut<'w, T>;
}

/// Plain `&mut T` access. Changes are recorded per block of rows, which
/// [`MaybeChanged`](crate::MaybeChanged) can see.
pub struct Untracked;

/// Changes are recorded per entity, so [`Added`](crate::Added) and
/// [`Changed`](crate::Changed) work and are exact. Mutable access yields
/// [`Mut`], which marks a value only when it is actually written.
pub struct Tracked;

/// Values are only ever replaced as a whole; arrivals are tracked per entity.
pub struct Immutable;

impl Writes for Untracked {
    const TRACKS_ROWS: bool = false;
}

impl WritesInPlace for Untracked {
    type Mut<'w, T: 'w> = &'w mut T;

    #[inline]
    fn wrap<'w, T>(value: &'w mut T, _stamp: impl FnOnce() -> Stamp<'w>) -> &'w mut T {
        value
    }
}

impl Writes for Tracked {
    const TRACKS_ROWS: bool = true;
}

impl WritesInPlace for Tracked {
    type Mut<'w, T: 'w> = Mut<'w, T>;

    #[inline]
    fn wrap<'w, T>(value: &'w mut T, stamp: impl FnOnce() -> Stamp<'w>) -> Mut<'w, T> {
        Mut::new(value, stamp())
    }
}

impl Writes for Immutable {
    const TRACKS_ROWS: bool = true;
}

/// A reaction to a component arriving or leaving.
///
/// It runs once per operation with every entity affected, after an arrival
/// and before a departure, so the value is readable either way. It may read
/// and write values and queue commands; those apply when the operation that
/// caused it is complete.
pub type Hook = fn(&mut DeferredWorld<'_>, &[Entity]);

/// The [`Hook`]s of one component type.
#[derive(Copy, Clone, Debug)]
pub struct Hooks {
    /// After entities that did not have the component received it.
    pub on_add: Option<Hook>,
    /// After an existing value was replaced by inserting another.
    pub on_replace: Option<Hook>,
    /// Before the component leaves, by removal or despawn.
    pub on_remove: Option<Hook>,
}

impl Hooks {
    /// No hooks.
    pub const NONE: Self = Self {
        on_add: None,
        on_replace: None,
        on_remove: None,
    };
}

/// Dense index of a component type in one world.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ComponentId(u32);

impl ComponentId {
    #[inline]
    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// What the type-erased parts of a world need to know about a component.
pub struct ComponentInfo {
    pub name: &'static str,
    pub layout: Layout,
    pub drop: Option<unsafe fn(*mut u8, usize)>,
    pub storage: Storage,
    pub track_rows: bool,
    pub hooks: Hooks,
    pub relation: Option<RelationKind>,
}

/// The component types a world has met.
#[derive(Default)]
pub struct Components {
    infos: Vec<ComponentInfo>,
    by_type: FastMap<TypeId, ComponentId>,
}

impl Components {
    /// `T`'s id, assigned on first use.
    ///
    /// # Panics
    ///
    /// If `T` claims to be another type's relation.
    pub(crate) fn register<T: Component>(&mut self) -> ComponentId {
        if let Some(id) = self.get::<T>() {
            return id;
        }
        let relation = T::RELATION;
        assert!(
            relation.is_none_or(RelationKind::describes::<T>),
            "`{}` declares the relation of another component",
            type_name::<T>()
        );
        let id = ComponentId(u32::try_from(self.infos.len()).expect("out of component ids"));
        self.infos.push(ComponentInfo {
            name: type_name::<T>(),
            layout: Layout::new::<T>(),
            drop: std::mem::needs_drop::<T>().then_some(drop_values::<T> as _),
            storage: T::STORAGE,
            track_rows: <T::Writes as Writes>::TRACKS_ROWS,
            hooks: T::HOOKS,
            relation,
        });
        self.by_type.insert(TypeId::of::<T>(), id);
        id
    }

    /// `T`'s id, if this world has met it.
    #[inline]
    pub(crate) fn get<T: Component>(&self) -> Option<ComponentId> {
        self.by_type.get(&TypeId::of::<T>()).copied()
    }

    #[inline]
    pub(crate) fn info(&self, id: ComponentId) -> &ComponentInfo {
        &self.infos[id.index()]
    }

    pub(crate) const fn len(&self) -> usize {
        self.infos.len()
    }

    /// Every id assigned so far, in order.
    pub(crate) fn ids(&self) -> impl Iterator<Item = ComponentId> + use<> {
        (0..u32::try_from(self.infos.len()).expect("ids fit")).map(ComponentId)
    }
}

/// # Safety
///
/// `values` points at `count` initialised `T`s that are not used again.
unsafe fn drop_values<T>(values: *mut u8, count: usize) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        std::ptr::slice_from_raw_parts_mut(values.cast::<T>(), count).drop_in_place();
    }
}

impl ComponentInfo {
    /// Whether anything besides storage has to happen when a value arrives
    /// or leaves.
    pub const fn is_reactive(&self) -> bool {
        self.relation.is_some()
            || self.hooks.on_add.is_some()
            || self.hooks.on_replace.is_some()
            || self.hooks.on_remove.is_some()
    }
}
