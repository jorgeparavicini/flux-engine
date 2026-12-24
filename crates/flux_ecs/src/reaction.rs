//! What happens when components arrive and leave.

use crate::Entity;
use crate::access::SystemAccess;
use crate::component::{Component, ComponentId};
use crate::system::{ParamError, SystemCx, SystemParam};
use crate::world::{DeferredWorld, World};
use std::any::{Any, TypeId};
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

/// Something that happened, told to observers by [`World::signal`] and
/// [`World::signal_at`].
///
/// ```
/// use flux_ecs::{Component, On, Query, Signal, World};
///
/// struct Hit(u32);
/// impl Signal for Hit {}
///
/// #[derive(Component)]
/// struct Health(u32);
///
/// let mut world = World::new();
/// world.observe(|on: On<Hit>, mut healths: Query<&mut Health>| {
///     if let Some(target) = on.target() {
///         healths.get_mut(target).unwrap().0 -= on.signal().0;
///     }
/// });
/// let player = world.spawn(Health(10));
/// world.signal_at(player, Hit(3));
/// assert_eq!(world.get::<Health>(player).unwrap().0, 7);
/// ```
///
/// A signal is dealt with on the spot, by whoever observes it, and then gone.
/// Events, sent by an [`EventWriter`](crate::EventWriter), wait for systems to
/// come and read them, which suits what happens many times per frame.
pub trait Signal: Send + Sync + 'static {}

/// What an observer can react to: a [`Signal`], or with `C` a component one
/// of the moments [`Add`], [`Insert`], [`Discard`] and [`Remove`].
#[diagnostic::on_unimplemented(
    message = "nothing to observe is called `On<{Self}, {C}>`",
    note = "observe a component with `On<Add, C>`, or `Insert`, `Discard` or `Remove`; or a type that implements `Signal` with `On<S>`"
)]
pub trait Observable<C>: 'static {
    #[doc(hidden)]
    fn trigger(world: &mut World) -> Trigger;
}

impl<S: Signal> Observable<()> for S {
    fn trigger(_world: &mut World) -> Trigger {
        Trigger::Signal(TypeId::of::<S>())
    }
}

macro_rules! moments {
    ($($name:ident)*) => {
        $(
            #[doc = concat!("See [`Lifecycle::", stringify!($name), "`].")]
            pub struct $name;

            impl<C: Component> Observable<C> for $name {
                fn trigger(world: &mut World) -> Trigger {
                    Trigger::Component(world.structure.register::<C>(), Lifecycle::$name)
                }
            }
        )*
    };
}
moments!(Add Insert Discard Remove);

/// What sets off an observer.
#[doc(hidden)]
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Trigger {
    Component(ComponentId, Lifecycle),
    Signal(TypeId),
}

/// What an observer is told about the occasion.
#[derive(Copy, Clone)]
pub struct Cause<'w> {
    pub entities: &'w [Entity],
    pub signal: Option<&'w (dyn Any + Send + Sync)>,
}

impl Cause<'_> {
    /// For systems that are not observers.
    pub const NONE: Self = Self {
        entities: &[],
        signal: None,
    };
}

/// Makes a system an observer: says what it reacts to, and tells it about the
/// occasion.
///
/// `On<Add, C>` and the like react to a component `C`, `On<S>` to a
/// [`Signal`] `S`. See [`World::observe`].
pub struct On<'w, E, C = ()> {
    cause: Cause<'w>,
    _reacts_to: PhantomData<fn() -> (E, C)>,
}

impl<'w, E: Observable<C>, C> On<'w, E, C> {
    /// The entities concerned. There are several if a batch was spawned, and
    /// none if a signal was not sent to an entity.
    #[must_use]
    pub const fn entities(&self) -> &'w [Entity] {
        self.cause.entities
    }
}

impl<'w, S: Signal> On<'w, S> {
    /// The signal.
    #[must_use]
    pub fn signal(&self) -> &'w S {
        let signal = self.cause.signal.and_then(|signal| signal.downcast_ref());
        signal.unwrap_or_else(|| unreachable!("only its own signals set off an observer"))
    }

    /// The entity the signal was sent to, if any.
    #[must_use]
    pub const fn target(&self) -> Option<Entity> {
        self.cause.entities.first().copied()
    }
}

// SAFETY: the cause is handed to the run, not taken from the world.
unsafe impl<E: Observable<C>, C: 'static> SystemParam for On<'_, E, C> {
    const OBSERVES: usize = 1;
    type State = ();
    type Item<'w, 's> = On<'w, E, C>;

    fn init(world: &mut World, access: &mut SystemAccess) {
        access.react_to(E::trigger(world));
    }

    unsafe fn fetch<'w, 's>(
        (): &'s mut (),
        cx: &SystemCx<'w, 's>,
    ) -> Result<On<'w, E, C>, ParamError> {
        Ok(On {
            cause: cx.host.cause,
            _reacts_to: PhantomData,
        })
    }
}
