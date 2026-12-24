//! What observers react to, and what they are told.

use crate::Entity;
use crate::access::SystemAccess;
use crate::component::{Component, ComponentId};
use crate::reaction::Lifecycle;
use crate::system::{ParamError, SystemCx, SystemParam};
use crate::world::{ObserverId, World};
use std::any::{Any, TypeId};
use std::marker::PhantomData;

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
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a signal",
    note = "write `impl Signal for {Self} {{}}`, or observe a component with `On<Add, C>`"
)]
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
    /// Who is being told.
    pub observer: Option<ObserverId>,
}

impl Cause<'_> {
    /// For systems that are not observers.
    pub const NONE: Self = Self {
        entities: &[],
        signal: None,
        observer: None,
    };
}

/// Makes a system an observer: says what it reacts to, and tells it about the
/// occasion.
///
/// `On<Add, C>` and the like react to a component `C`, `On<S>` to a
/// [`Signal`] `S`. See [`World::observe`].
pub struct On<'w, E: Observable<C>, C = ()> {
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

    /// The observer itself, for one that has seen enough to
    /// [remove](crate::Commands::unobserve) itself.
    #[must_use]
    pub fn observer(&self) -> ObserverId {
        let observer = self.cause.observer;
        observer.unwrap_or_else(|| unreachable!("only observers have an `On` parameter"))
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
            cause: *cx.host.cause,
            _reacts_to: PhantomData,
        })
    }
}
