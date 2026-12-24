//! Functions that run over a world.

mod function;
mod param;

pub use function::{Fallible, IntoSystem, System, SystemOutput};
pub use param::{
    Local, NonSend, NonSendMut, ParamError, ParamSet, Single, Sources, SystemCx, SystemParam,
};

use crate::access::{Contested, SystemAccess};
use crate::command::{CommandQueue, Deferred};
use crate::component::Components;
use crate::entity::Lane;
use crate::observer::Cause;
use crate::resource::NonSendResources;
use crate::tick::{Run, Tick};
use crate::{Entity, World};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::NonNull;

/// Any error a system may return.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A system that did not do its work.
#[derive(Debug)]
pub struct SystemError {
    /// The name of its function.
    pub system: &'static str,
    /// What the system returned, or why it could not run.
    pub source: BoxError,
}

impl SystemError {
    /// Whether the system was just not needed, for lack of the one entity it
    /// deals with.
    pub(crate) fn is_benign(&self) -> bool {
        let error = self.source.downcast_ref::<ParamError>();
        error.is_some_and(|error| error.is_benign)
    }
}

impl fmt::Display for SystemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "system `{}` failed: {}", self.system, self.source)
    }
}

impl std::error::Error for SystemError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// The surroundings of a system while it runs.
#[derive(Copy, Clone)]
pub struct Host<'w> {
    /// Made from a mutable reference if the system uses the whole world.
    pub world: NonNull<World>,
    /// Only present on the thread they belong to.
    pub non_send: Option<&'w NonSendResources>,
    /// For observers: what set them off.
    pub cause: Cause<'w>,
}

impl<'w> Host<'w> {
    /// For systems that share the world with others.
    pub const fn shared(world: &'w World) -> Self {
        Self {
            world: NonNull::from_ref(world),
            non_send: None,
            cause: Cause::NONE,
        }
    }

    /// For any system, by itself.
    pub const fn exclusive(world: &'w mut World) -> Self {
        Self {
            world: NonNull::from_mut(world),
            non_send: None,
            cause: Cause::NONE,
        }
    }
}

/// A system bound to a world, with everything it keeps between runs.
pub struct SystemRunner<Out> {
    system: Box<dyn System<Out = Out>>,
    access: Box<SystemAccess>,
    /// One per [`Commands`](crate::Commands) parameter.
    deferred: Box<[Deferred]>,
    last: Tick,
}

impl<Out: 'static> SystemRunner<Out> {
    /// Prepares `system` for `world`.
    pub fn new(mut system: Box<dyn System<Out = Out>>, world: &mut World) -> Self {
        let mut access = SystemAccess::new(system.name());
        system.init(world, &mut access);
        Self {
            system,
            deferred: (0..access.commands())
                .map(|_| Deferred::default())
                .collect(),
            access: Box::new(access),
            last: Tick::ZERO,
        }
    }

    /// The system without what it kept, to prepare it for another world.
    pub fn into_system(self) -> Box<dyn System<Out = Out>> {
        self.system
    }

    pub fn name(&self) -> &'static str {
        self.system.name()
    }

    pub fn access(&self) -> &SystemAccess {
        &self.access
    }

    pub const fn deferred_mut(&mut self) -> &mut [Deferred] {
        &mut self.deferred
    }

    /// Runs the system at `tick`. Its commands stay in
    /// [`deferred_mut`](Self::deferred_mut), reserved from lane `first_lane`
    /// on. After a failure the next run looks back as far as this one did, so
    /// it misses nothing.
    ///
    /// # Safety
    ///
    /// Nothing that conflicts with [`access`](Self::access) uses the world
    /// meanwhile. The host is exclusive if the access is, and carries non-send
    /// values if the access uses them.
    pub unsafe fn run(
        &mut self,
        host: Host<'_>,
        tick: Tick,
        first_lane: Lane,
    ) -> Result<Out, SystemError> {
        let run = Run {
            last: self.last,
            this: tick,
        };
        // SAFETY: passed on from the caller.
        let result = unsafe { self.system.run(host, run, first_lane, &mut self.deferred) };
        match result {
            Ok(out) => {
                self.last = tick;
                Ok(out)
            }
            Err(source) => Err(SystemError {
                system: self.name(),
                source,
            }),
        }
    }
}

/// What to say when an observer is used as an ordinary system.
pub const ONLY_OBSERVERS: &str =
    "only observers can have an `On` parameter; add this system with `World::observe`";

impl World {
    /// Runs a system once, with fresh state, and applies its commands.
    ///
    /// ```
    /// use flux_ecs::{Component, Query, World};
    ///
    /// #[derive(Component)]
    /// struct Gold(u32);
    ///
    /// let mut world = World::new();
    /// world.spawn_batch((1..=3).map(Gold));
    /// let total = world.run_system(|purses: Query<&Gold>| purses.iter().map(|gold| gold.0).sum::<u32>());
    /// assert_eq!(total.unwrap(), 6);
    /// ```
    ///
    /// # Errors
    ///
    /// If a parameter is not available, such as a missing resource.
    ///
    /// # Panics
    ///
    /// If parameters of the system conflict.
    pub fn run_system<M, Out: 'static, S: IntoSystem<M, Out>>(
        &mut self,
        system: S,
    ) -> Result<Out, SystemError> {
        self.run_system_with(system, &mut NonSendResources::new())
    }

    /// [`run_system`](Self::run_system), with values that cannot leave this
    /// thread.
    ///
    /// # Errors
    ///
    /// As [`run_system`](Self::run_system).
    ///
    /// # Panics
    ///
    /// As [`run_system`](Self::run_system).
    pub fn run_system_with<M, Out: 'static, S: IntoSystem<M, Out>>(
        &mut self,
        system: S,
        non_send: &mut NonSendResources,
    ) -> Result<Out, SystemError> {
        const { assert!(S::OBSERVES == 0, "{}", ONLY_OBSERVERS) };
        let mut runner = SystemRunner::new(Box::new(system.into_system()), self);
        let tick = self.advance(1);
        let lane = Lane {
            index: 0,
            count: runner.deferred.len(),
        };
        let host = Host {
            non_send: Some(non_send),
            ..Host::exclusive(self)
        };
        // SAFETY: the world is borrowed mutably.
        let run = || unsafe { runner.run(host, tick, lane) };
        let result = catch_unwind(AssertUnwindSafe(run));
        let succeeded = matches!(result, Ok(Ok(_)));
        self.settle(&mut [(runner.deferred_mut(), succeeded)]);
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Applies the commands of systems that ran, in the given order, after
    /// bringing the entities they reserved to life. The commands of those
    /// that failed are thrown away.
    ///
    /// Should a command panic, those after it are thrown away too, and the
    /// entities they were to fill go with them.
    pub(crate) fn settle(&mut self, systems: &mut [(&mut [Deferred], bool)]) {
        let Adopted {
            mut queues,
            reserved,
            discarded,
        } = self.adopt(systems);
        let result = catch_unwind(AssertUnwindSafe(|| {
            drop(discarded);
            for queue in &mut queues {
                while queue.apply_next(self) {}
            }
        }));
        result.unwrap_or_else(|panic| {
            self.despawn_unplaced(&reserved);
            drop(queues);
            resume_unwind(panic)
        });
    }

    /// Takes over what systems recorded, and brings the entities they reserved
    /// to life, except those of systems that failed.
    pub(crate) fn adopt(&mut self, systems: &mut [(&mut [Deferred], bool)]) -> Adopted {
        let lanes = systems
            .iter_mut()
            .flat_map(|(deferred, succeeded)| deferred.iter_mut().map(|lane| (lane, *succeeded)));
        let (mut taken, mut failed) = (Vec::new(), Vec::new());
        let (mut queues, mut discarded) = (Vec::new(), Vec::new());
        for (lane, succeeded) in lanes {
            let first = taken.iter().sum::<usize>();
            taken.push(std::mem::take(&mut lane.reserved));
            let queue = std::mem::take(&mut lane.queue);
            if succeeded {
                queues.push(queue);
            } else {
                discarded.push(queue);
                failed.push(first..taken.iter().sum());
            }
        }
        let entities = &mut self.structure.entities;
        let reserved = entities.commit(&taken);
        // A failed system may have stored an id somewhere, so none of its ids
        // may ever name another entity.
        for &entity in failed.into_iter().flat_map(|lane| &reserved[lane]) {
            entities.free(entity);
        }
        Adopted {
            queues,
            reserved,
            discarded,
        }
    }
}

/// What systems recorded, once the world has taken it over.
pub struct Adopted {
    /// The commands still to be applied.
    pub queues: Vec<CommandQueue>,
    /// The entities those spawned, alive but without components, and dead ones
    /// of failed systems.
    pub reserved: Vec<Entity>,
    /// The commands of failed systems. Dropping them runs user code, so it is
    /// left to whoever is ready for that.
    pub discarded: Vec<CommandQueue>,
}

/// Reports parameters of one system that would alias.
fn reject_conflicts(
    system: &str,
    access: &SystemAccess,
    added: &SystemAccess,
    components: &Components,
    resources: &crate::resource::Resources,
) {
    if let Some(contested) = access.conflict(added) {
        panic!(
            "two parameters of system `{system}` use `{}`, and one of them writes it; \
             {}put them in a `ParamSet`",
            contested.name(components, resources),
            match contested {
                Contested::Component(_) =>
                    "tell them apart with `With` and `Without` of a component that is not `sparse`, or ",
                Contested::Resource(_) | Contested::World => "",
            }
        );
    }
}
