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
use crate::system::{BoxError, Host, IntoSystem, ParamError, System};
use crate::tick::Run;
use std::marker::PhantomData;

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
pub const fn not<M, C: IntoSystem<M, bool>>(condition: C) -> impl IntoSystem<Of<M>, bool> {
    Not(condition)
}

/// Whether one of two conditions holds. The second is only asked if the first
/// says no, or cannot be asked.
///
/// For conditions that all have to hold, call
/// [`run_if`](crate::IntoSystems::run_if) several times.
pub const fn or<M, N, A: IntoSystem<M, bool>, B: IntoSystem<N, bool>>(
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

/// See [`not`]; around a function, or the system made of it.
struct Not<C>(C);

impl<M, C: IntoSystem<M, bool>> IntoSystem<Of<M>, bool> for Not<C> {
    const OBSERVES: usize = C::OBSERVES;
    type System = Not<C::System>;

    fn into_system(self) -> Self::System {
        Not(self.0.into_system())
    }
}

// SAFETY: everything but the answer is the inner system's.
unsafe impl<S: System<Out = bool>> System for Not<S> {
    type Out = bool;

    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.0.init(world, access);
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<bool, BoxError> {
        // SAFETY: passed on from the caller.
        Ok(!unsafe { self.0.run(host, run, first_lane, deferred) }?)
    }
}

/// See [`or`]; around functions, or the systems made of them.
struct Or<A, B>(A, B);

impl<M, N, A: IntoSystem<M, bool>, B: IntoSystem<N, bool>> IntoSystem<Of<(M, N)>, bool>
    for Or<A, B>
{
    const OBSERVES: usize = A::OBSERVES + B::OBSERVES;
    type System = Or<A::System, B::System>;

    fn into_system(self) -> Self::System {
        Or(self.0.into_system(), self.1.into_system())
    }
}

// SAFETY: declares what both use. They run one after the other, and neither
// changes anything.
unsafe impl<A: System<Out = bool>, B: System<Out = bool>> System for Or<A, B> {
    type Out = bool;

    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.0.init(world, access);
        let mut second = access.nested();
        self.1.init(world, &mut second);
        access.merge(&second);
        assert!(
            access.is_read_only(),
            "a condition combined with `{}` changes the world; conditions may only read",
            self.0.name()
        );
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<bool, BoxError> {
        // SAFETY: passed on from the caller.
        match unsafe { self.0.run(host, run, first_lane, deferred) } {
            Ok(true) => return Ok(true),
            Err(error) if !ParamError::is_benign(&error) => return Err(error),
            Ok(false) | Err(_) => {}
        }
        // SAFETY: as above.
        unsafe { self.1.run(host, run, first_lane, deferred) }
    }
}
