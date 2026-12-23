//! What happens when components arrive and leave.

use crate::Entity;
use crate::access::SystemAccess;
use crate::component::{Component, ComponentId};
use crate::system::{ParamError, SystemCx, SystemParam};
use crate::world::{DeferredWorld, World};
use std::marker::PhantomData;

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
/// observer; see [`World::observe`].
pub type Hook = fn(&mut DeferredWorld<'_>, &[Entity]);

/// The [`Hook`]s of one component type, one per moment in its life.
///
/// `on_insert` and `on_discard` come in pairs around every value, which makes
/// them the place to maintain an index. `on_add` and `on_remove` come in pairs
/// around the time an entity has the component.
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
            if hooks.get(lifecycle).is_some() {
                reactions.add(lifecycle);
            }
        }
        reactions
    }

    pub const fn add(&mut self, lifecycle: Lifecycle) {
        self.0 |= 1 << lifecycle as u8;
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

/// Names a [`Lifecycle`] moment in the type of [`On`].
pub trait Moment: 'static {
    /// The moment named.
    const LIFECYCLE: Lifecycle;
}

macro_rules! moments {
    ($($name:ident)*) => {
        $(
            #[doc = concat!("See [`Lifecycle::", stringify!($name), "`].")]
            pub struct $name;

            impl Moment for $name {
                const LIFECYCLE: Lifecycle = Lifecycle::$name;
            }
        )*
    };
}
moments!(Add Insert Discard Remove);

/// Makes a system an observer: says which moment `M` of which component `C`
/// it reacts to, and tells it the entities concerned.
///
/// See [`World::observe`].
pub struct On<'w, M, C> {
    entities: &'w [Entity],
    _reacts_to: PhantomData<fn() -> (M, C)>,
}

impl<'w, M: Moment, C: Component> On<'w, M, C> {
    /// The entities concerned. There are several if a batch was spawned.
    #[must_use]
    pub const fn entities(&self) -> &'w [Entity] {
        self.entities
    }
}

/// What an observer reacts to.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct Trigger {
    pub component: ComponentId,
    pub lifecycle: Lifecycle,
}

// SAFETY: the entities are handed to the run, not taken from the world.
unsafe impl<M: Moment, C: Component> SystemParam for On<'_, M, C> {
    type State = ();
    type Item<'w, 's> = On<'w, M, C>;

    fn init(world: &mut World, access: &mut SystemAccess) {
        access.react_to(Trigger {
            component: world.structure.register::<C>(),
            lifecycle: M::LIFECYCLE,
        });
    }

    unsafe fn fetch<'w, 's>(
        (): &'s mut (),
        cx: &SystemCx<'w, 's>,
    ) -> Result<On<'w, M, C>, ParamError> {
        Ok(On {
            entities: cx.triggered_by,
            _reacts_to: PhantomData,
        })
    }
}
