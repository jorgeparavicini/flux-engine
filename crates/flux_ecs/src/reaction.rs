//! What happens when components arrive and leave.

use crate::Entity;
use crate::component::ComponentId;
use crate::world::DeferredWorld;
use std::any::TypeId;

/// A moment in the life of a component on an entity.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Lifecycle {
    /// After an entity that did not have the component received it.
    Add,
    /// After a value arrived, whether or not it replaced another.
    Insert,
    /// Before a value goes: replaced, removed, or despawned with its entity.
    Discard,
    /// Before an entity loses the component.
    Remove,
}

/// Part of a component's own definition: called at each [`Lifecycle`] moment.
///
/// It runs once per operation, with every entity affected. The value is there
/// to be read: the new one after it arrived, the old one before it goes. Hooks
/// may read anything, write values and queue commands; those apply when the
/// operation that caused them is complete.
///
/// Hooks belong to the author of a component. Everyone else reacts with an
/// observer; see [`World::observe`](crate::World::observe).
pub type Hook = fn(&mut DeferredWorld<'_>, &[Entity]);

/// The [`Hook`]s of one component type, one per moment in its life.
///
/// `on_insert` and `on_discard` come in pairs around every value, which makes
/// them the place to maintain an index. Writing in place calls neither, so a
/// component with an index should be [`Immutable`](crate::Immutable). `on_add` and `on_remove` come in pairs
/// around the time an entity has the component.
///
/// ```
/// use flux_ecs::{Component, DeferredWorld, Entity, Resource, World};
/// use std::collections::HashMap;
///
/// #[derive(Component)]
/// #[component(immutable, on_insert = list, on_discard = unlist)]
/// struct Name(&'static str);
///
/// #[derive(Resource, Default)]
/// struct Directory(HashMap<&'static str, Entity>);
///
/// fn list(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
///     for &entity in entities {
///         let name = world.get::<Name>(entity).unwrap().0;
///         world.resource_mut::<Directory>().unwrap().0.insert(name, entity);
///     }
/// }
/// fn unlist(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
///     for &entity in entities {
///         let name = world.get::<Name>(entity).unwrap().0;
///         world.resource_mut::<Directory>().unwrap().0.remove(name);
///     }
/// }
///
/// let mut world = World::new();
/// world.insert_resource(Directory::default());
/// let ada = world.spawn(Name("Ada"));
/// world.insert(ada, Name("Countess"));
/// let directory = world.resource::<Directory>().unwrap();
/// assert_eq!(directory.0.keys().collect::<Vec<_>>(), [&"Countess"]);
/// ```
#[derive(Copy, Clone, Debug)]
pub struct Hooks {
    /// After an entity that did not have the component received it.
    pub on_add: Option<Hook>,
    /// After a value arrived, whether or not it replaced another.
    pub on_insert: Option<Hook>,
    /// Before a value goes: replaced, removed, or despawned with its entity.
    pub on_discard: Option<Hook>,
    /// Before an entity loses the component.
    pub on_remove: Option<Hook>,
}

impl Hooks {
    /// No hooks.
    pub const NONE: Self = Self {
        on_add: None,
        on_insert: None,
        on_discard: None,
        on_remove: None,
    };

    pub(crate) const fn get(&self, lifecycle: Lifecycle) -> Option<Hook> {
        match lifecycle {
            Lifecycle::Add => self.on_add,
            Lifecycle::Insert => self.on_insert,
            Lifecycle::Discard => self.on_discard,
            Lifecycle::Remove => self.on_remove,
        }
    }
}

/// The moments of a component that a hook or an observer reacts to.
#[derive(Copy, Clone, Default)]
pub struct Reactions(u8);

impl Reactions {
    pub fn of(hooks: &Hooks) -> Self {
        let mut reactions = Self::default();
        for lifecycle in [
            Lifecycle::Add,
            Lifecycle::Insert,
            Lifecycle::Discard,
            Lifecycle::Remove,
        ] {
            reactions.set(lifecycle, hooks.get(lifecycle).is_some());
        }
        reactions
    }

    pub const fn set(&mut self, lifecycle: Lifecycle, yes: bool) {
        let bit = 1 << lifecycle as u8;
        self.0 = if yes { self.0 | bit } else { self.0 & !bit };
    }

    pub const fn has(self, lifecycle: Lifecycle) -> bool {
        self.0 & (1 << lifecycle as u8) != 0
    }

    pub const fn any(self) -> bool {
        self.0 != 0
    }

    pub const fn on_leaving(self) -> bool {
        self.has(Lifecycle::Discard) || self.has(Lifecycle::Remove)
    }
}

/// What sets off an observer.
#[doc(hidden)]
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Trigger {
    Component(ComponentId, Lifecycle),
    Signal(TypeId),
}
