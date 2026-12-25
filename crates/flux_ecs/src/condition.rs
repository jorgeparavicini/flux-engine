//! Common conditions for [`run_if`](crate::IntoSystems::run_if).
//!
//! ```
//! use flux_ecs::{IntoSystems, Resource, Schedule, condition};
//!
//! #[derive(Resource)]
//! struct Settings;
//!
//! fn apply_settings() {}
//!
//! let mut schedule = Schedule::new();
//! schedule.add(apply_settings.run_if(condition::resource_changed::<Settings>));
//! ```
//!
//! A condition is any system that returns a `bool` and changes nothing, so
//! writing one is as easy as writing a system.

use crate::Entity;
use crate::World;
use crate::access::SystemAccess;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::event::EventReader;
use crate::query::{Query, QueryFilter};
use crate::resource::{Res, Resource};
use crate::system::{BoxError, Host, IntoSystem, Local, ParamError, System, Then};
use crate::tick::{Kept, Run, Tick};
use std::any::type_name;
use std::marker::PhantomData;

/// A system that can decide whether others run: one that returns a `bool` and
/// changes nothing. Implemented for all of them.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a run condition",
    label = "not a condition",
    note = "a condition is a function that returns `bool`, takes only system parameters such as `Query<..>` and `Res<..>`, and changes nothing"
)]
pub trait IntoCondition<M>: IntoSystem<M, bool> {}

#[diagnostic::do_not_recommend]
impl<M, S: IntoSystem<M, bool>> IntoCondition<M> for S {}

/// The opposite of another condition. One that cannot be asked, for lack of its
/// [`Single`](crate::Single) entity, says no either way.
///
/// ```
/// use flux_ecs::{IntoSystems, Resource, Schedule, condition};
///
/// #[derive(Resource)]
/// struct Paused;
///
/// fn walk() {}
///
/// let mut schedule = Schedule::new();
/// schedule.add(walk.run_if(condition::not(condition::resource_exists::<Paused>)));
/// ```
pub const fn not<M, C: IntoCondition<M>>(condition: C) -> impl IntoSystem<Of<M>, bool> {
    Not(condition)
}

/// Whether one of two conditions holds.
///
/// Both are asked every time, so that neither falls behind on changes and
/// events. One that cannot be asked, for lack of its
/// [`Single`](crate::Single) entity, does not count; if the other says no, this
/// cannot be asked either. One that fails, say because a resource is missing,
/// matters only if the other does not say yes, in either order. So one can
/// guard the other, as in `or(not(resource_exists::<Save>), save_is_old)`.
///
/// For conditions that all have to hold, call
/// [`run_if`](crate::IntoSystems::run_if) several times.
pub const fn or<M, N, A: IntoCondition<M>, B: IntoCondition<N>>(
    first: A,
    second: B,
) -> impl IntoSystem<Of<(M, N)>, bool> {
    Or(first, second)
}

/// Whether the resource exists.
#[must_use]
pub const fn resource_exists<T: Resource>(resource: Option<Res<'_, T>>) -> bool {
    resource.is_some()
}

/// Whether the resource exists and was inserted or written since the
/// condition was last asked.
#[must_use]
pub fn resource_changed<T: Resource>(resource: Option<Res<'_, T>>) -> bool {
    resource.is_some_and(|resource| resource.is_changed())
}

/// Whether the resource exists and equals `value`, for states and modes.
///
/// ```
/// use flux_ecs::{IntoSystems, Resource, Schedule, World, condition::resource_equals};
///
/// #[derive(Resource, PartialEq)]
/// enum Screen {
///     Menu,
///     Game,
/// }
///
/// fn play() {}
///
/// let mut world = World::new();
/// world.insert_resource(Screen::Menu);
/// let mut schedule = Schedule::new();
/// schedule.add(play.run_if(resource_equals(Screen::Game)));
/// schedule.run(&mut world).unwrap();
/// ```
pub fn resource_equals<T: Resource + PartialEq>(
    value: T,
) -> impl Fn(Option<Res<'_, T>>) -> bool + Send + Sync + 'static {
    move |resource| resource.is_some_and(|resource| *resource == value)
}

/// Whether the resource has come to equal `value` since the condition was last
/// asked: for what is to happen when a screen or mode is entered.
///
/// It only remembers what it saw when asked, so do not put it behind another
/// condition that may say no.
pub fn entered<T: Resource + PartialEq>(
    value: T,
) -> impl Fn(Local<'_, bool>, Option<Res<'_, T>>) -> bool + Send + Sync + 'static {
    move |mut was, now| {
        let is = now.is_some_and(|now| *now == value);
        !std::mem::replace(&mut *was, is) && is
    }
}

/// Whether the resource equalled `value` when the condition was last asked, and
/// no longer does; see [`entered`].
///
/// ```
/// use flux_ecs::{IntoSystems, ResMut, Resource, Schedule, World, condition::left};
///
/// #[derive(Resource, PartialEq)]
/// enum Screen {
///     Menu,
///     Game,
///     Pause,
/// }
/// #[derive(Resource, Default)]
/// struct Saved(u32);
///
/// let mut world = World::new();
/// world.init_resource::<Saved>();
/// let mut schedule = Schedule::new();
/// schedule.add((|mut saved: ResMut<Saved>| saved.0 += 1).run_if(left(Screen::Game)));
/// for screen in [Screen::Menu, Screen::Pause, Screen::Game, Screen::Game, Screen::Pause] {
///     world.insert_resource(screen);
///     schedule.run(&mut world).unwrap();
/// }
/// assert_eq!(world.resource::<Saved>().unwrap().0, 1);
/// ```
pub fn left<T: Resource + PartialEq>(
    value: T,
) -> impl Fn(Local<'_, bool>, Option<Res<'_, T>>) -> bool + Send + Sync + 'static {
    move |mut was, now| {
        let is = now.is_some_and(|now| *now == value);
        std::mem::replace(&mut *was, is) && !is
    }
}

/// Whether any entity passes the filter.
#[must_use]
pub fn any_with<F: QueryFilter>(query: Query<'_, '_, Entity, F>) -> bool {
    !query.is_empty()
}

/// Whether events were sent since the condition was last asked.
#[must_use]
pub fn on_event<E: Send + Sync + 'static>(mut events: EventReader<'_, '_, E>) -> bool {
    let any = !events.is_empty();
    events.clear();
    any
}

/// Marks conditions made of others.
#[doc(hidden)]
pub struct Of<M>(PhantomData<M>);

/// See [`not`].
struct Not<C>(C);

impl<M, C: IntoSystem<M, bool>> IntoSystem<Of<M>, bool> for Not<C> {
    const OBSERVES: usize = C::OBSERVES;
    type System = Then<C::System, fn(bool) -> Result<bool, BoxError>, bool>;

    fn into_system(self) -> Self::System {
        Then::named(type_name::<Self>(), self.0.into_system(), |answer| {
            Ok(!answer)
        })
    }
}

/// See [`or`].
struct Or<A, B>(A, B);

impl<M, N, A: IntoSystem<M, bool>, B: IntoSystem<N, bool>> IntoSystem<Of<(M, N)>, bool>
    for Or<A, B>
{
    const OBSERVES: usize = A::OBSERVES + B::OBSERVES;
    type System = Either<A::System, B::System>;

    fn into_system(self) -> Self::System {
        Either {
            name: type_name::<Self>(),
            first: Asked::new(self.0.into_system()),
            second: Asked::new(self.1.into_system()),
        }
    }
}

/// The system that [`or`] makes.
struct Either<A, B> {
    name: &'static str,
    first: Asked<A>,
    second: Asked<B>,
}

/// One of several conditions in a system. It keeps track of when it was last
/// asked, as it may fail when others do not.
struct Asked<S> {
    condition: S,
    /// When it last answered.
    last: Kept<Tick>,
}

impl<S: System<Out = bool>> Asked<S> {
    const fn new(condition: S) -> Self {
        Self {
            condition,
            last: Kept::new(Tick::ZERO),
        }
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        let mut own = access.nested_in(self.condition.name());
        self.condition.init(world, &mut own);
        assert!(
            own.is_read_only(),
            "run condition `{}` changes the world; conditions may only read",
            self.condition.name()
        );
        access.merge(&own);
        self.last = Kept::new(Tick::ZERO);
    }

    /// The answer, or the error that says that the condition cannot be asked.
    /// Any other error is the outer one.
    ///
    /// # Safety
    ///
    /// As for [`System::run`].
    unsafe fn ask(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<Result<bool, BoxError>, BoxError> {
        self.last.begin(run);
        let run = Run {
            last: self.last.value,
            this: run.this,
        };
        // SAFETY: passed on from the caller.
        match unsafe { self.condition.run(host, run, first_lane, deferred) } {
            Ok(answer) => {
                self.last.value = run.this;
                Ok(Ok(answer))
            }
            Err(error) if ParamError::is_benign(&error) => Ok(Err(error)),
            Err(error) => Err(format!("`{}`: {error}", self.condition.name()).into()),
        }
    }
}

// SAFETY: declares what both use. They run one after the other, and neither
// changes anything.
unsafe impl<A: System<Out = bool>, B: System<Out = bool>> System for Either<A, B> {
    type Out = bool;

    fn name(&self) -> &'static str {
        self.name
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.first.init(world, access);
        self.second.init(world, access);
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<bool, BoxError> {
        // SAFETY: passed on from the caller.
        let first = unsafe { self.first.ask(host, run, first_lane, deferred) };
        // SAFETY: as above.
        let second = unsafe { self.second.ask(host, run, first_lane, deferred) };
        if matches!(first, Ok(Ok(true))) || matches!(second, Ok(Ok(true))) {
            return Ok(true);
        }
        // Real errors before those that only say that nobody can tell.
        first?.and(second?)
    }
}
