//! Component types and what a world knows about each.

use crate::hash::FastMap;
use crate::reaction::{Hooks, Reactions};
use crate::relation::RelationKind;
use crate::requirement::{Requirement, Requirements};
use crate::tick::{Mut, Stamp};
use std::alloc::Layout;
use std::any::{Any, TypeId, type_name};
use std::fmt;
use std::ops::DerefMut;

/// Data that can be attached to an entity, at most once per type.
///
/// Implement it with `#[derive(Component)]`, which accepts:
///
/// - `#[component(sparse)]`: see [`Storage::Sparse`];
/// - `#[component(tracked)]`: see [`Tracked`];
/// - `#[component(immutable)]`: see [`Immutable`];
/// - `#[component(requires(A, B = value))]`: see [`require`](Self::require);
/// - `#[component(debug)]`: see [`debug`](Self::debug);
/// - `#[component(on_add = f, on_insert = f, on_discard = f, on_remove = f)]`:
///   see [`Hooks`];
/// - `#[component(relation)]`: see [`Relation`](crate::Relation).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a component",
    note = "add `#[derive(Component)]` to `{Self}`"
)]
pub trait Component: Send + Sync + Sized + 'static {
    /// Where values are kept.
    const STORAGE: Storage = Storage::Table;
    /// Called when a value arrives or leaves.
    const HOOKS: Hooks = Hooks::NONE;
    /// Set for components that point at another entity.
    const RELATION: Option<RelationKind> = None;
    /// How values may be written: [`Untracked`], [`Tracked`] or [`Immutable`].
    type Writes: Writes;

    /// The value, if [`World::debug`](crate::World::debug) should print it.
    fn debug(&self) -> Option<&(dyn fmt::Debug + 'static)> {
        None
    }

    /// Lists the components that every entity with this one should have too.
    ///
    /// An entity that receives this component without them gets them in the
    /// same step, so that hooks and observers find all in place. Values that
    /// are there already, or come in the same bundle, are left alone. After
    /// that the components are on their own: any may be removed.
    ///
    /// ```
    /// use flux_ecs::{Component, World};
    ///
    /// #[derive(Component, Default, PartialEq, Debug)]
    /// struct Velocity(f32);
    /// #[derive(Component, PartialEq, Debug)]
    /// struct Health(u32);
    ///
    /// #[derive(Component)]
    /// #[component(requires(Velocity, Health = Health(100)))]
    /// struct Enemy;
    ///
    /// let mut world = World::new();
    /// let boss = world.spawn((Enemy, Health(900)));
    /// assert_eq!(world.get(boss), Some(&Health(900)));
    /// assert_eq!(world.get(boss), Some(&Velocity(0.0)));
    /// ```
    fn require(_requirements: &mut Requirements<'_>) {}
}

/// Where a component's values are kept.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Storage {
    /// Next to the entity's other components: the fastest to iterate.
    Table,
    /// Apart from the entity's other components, so adding and removing it moves
    /// nothing else. For components that come and go, and markers that switch
    /// things on and off. A marker without data takes a bit, and is as quick to
    /// filter by as it is to toggle, unless it is [`Tracked`].
    Sparse,
}

/// How a component is kept to do what its author asked for with [`Storage`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Home {
    /// In a column of the entity's table.
    Table,
    /// In a sparse set.
    Set,
    /// As a bit next to the entity's row.
    Flag,
}

impl Home {
    pub const fn of<T: Component>() -> Self {
        let has_data =
            size_of::<T>() > 0 || std::mem::needs_drop::<T>() || <T::Writes as Writes>::TRACKS_ROWS;
        match T::STORAGE {
            Storage::Table => Self::Table,
            Storage::Sparse if has_data => Self::Set,
            Storage::Sparse => Self::Flag,
        }
    }

    /// Whether changes are recorded by block, as neighbours are visited
    /// together. In a sparse set they have nothing in common, and may even be
    /// written by different systems at the same time.
    pub const fn keeps_blocks(self) -> bool {
        !matches!(self, Self::Set)
    }

    /// Whether changes are recorded by row, given whether the component is
    /// tracked.
    pub const fn keeps_rows(self, is_tracked: bool) -> bool {
        is_tracked || !self.keeps_blocks()
    }
}

/// A way of writing a component; see [`Component::Writes`].
pub trait Writes: 'static {
    /// Whether every row keeps its own ticks, rather than sharing its block's.
    const TRACKS_ROWS: bool;
}

/// A way of writing that allows writing in place.
#[diagnostic::on_unimplemented(
    message = "this component cannot be changed in place",
    note = "relations and `immutable` components are replaced instead, by inserting a new value"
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

/// Values are only ever replaced as a whole; arrivals are tracked per entity. So
/// whoever goes by [`Hooks`] or observers misses nothing, which an index needs.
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
    /// Lets a pointer to a value say what it points at.
    pub as_any: fn(*const u8) -> *const dyn Any,
    /// See [`Component::debug`]. Takes a pointer to a value.
    pub debug: unsafe fn(*const u8) -> Option<*const dyn fmt::Debug>,
    pub home: Home,
    pub track_rows: bool,
    pub hooks: Hooks,
    /// When something reacts: a hook, or an observer.
    pub reactions: Reactions,
    pub relation: Option<RelationKind>,
    pub requires: Vec<Requirement>,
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
            as_any: |value| value.cast::<T>() as *const dyn Any,
            debug: debug::<T>,
            home: Home::of::<T>(),
            track_rows: Home::of::<T>().keeps_rows(<T::Writes as Writes>::TRACKS_ROWS),
            hooks: T::HOOKS,
            reactions: Reactions::of(&T::HOOKS),
            relation,
            requires: Vec::new(),
        });
        self.by_type.insert(TypeId::of::<T>(), id);
        // Afterwards, as components may require each other.
        self.infos[id.index()].requires = Requirements::of::<T>(self);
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

    pub(crate) fn info_mut(&mut self, id: ComponentId) -> &mut ComponentInfo {
        &mut self.infos[id.index()]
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
/// `value` points at a `T`.
unsafe fn debug<T: Component>(value: *const u8) -> Option<*const dyn fmt::Debug> {
    // SAFETY: guaranteed by the caller.
    let value = unsafe { &*value.cast::<T>() };
    value.debug().map(std::ptr::from_ref)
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

/// A component of some entity, whatever its type; see
/// [`World::components`](crate::World::components).
///
/// Its `Debug` output is that of the value if the component is declared
/// `#[component(debug)]`, and otherwise the name of the type. Relations show
/// their target in any case.
#[derive(Copy, Clone)]
pub struct ComponentRef<'w> {
    info: &'w ComponentInfo,
    value: *const u8,
}

impl<'w> ComponentRef<'w> {
    /// # Safety
    ///
    /// For `'w`, `value` points at a value of the type that `info` describes,
    /// and nobody writes it.
    pub(crate) const unsafe fn new(info: &'w ComponentInfo, value: *const u8) -> Self {
        Self { info, value }
    }

    /// The name of the component's type, with its path.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        self.info.name
    }

    /// The value, to be downcast.
    #[must_use]
    pub fn value(&self) -> &'w dyn Any {
        // SAFETY: guaranteed by whoever made this.
        unsafe { &*(self.info.as_any)(self.value) }
    }
}

impl fmt::Debug for ComponentRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: guaranteed by whoever made this.
        if let Some(value) = unsafe { (self.info.debug)(self.value).map(|value| &*value) } {
            return value.fmt(f);
        }
        f.write_str(self.info.name)?;
        if let Some(kind) = self.info.relation {
            // SAFETY: as above.
            write!(f, "({:?})", unsafe { kind.target(self.value) })?;
        }
        Ok(())
    }
}
