//! Functions that run over a world.

mod function;
mod param;

pub use function::{IntoSystem, System, SystemOutput};
pub use param::{
    Local, NonSend, NonSendMut, ParamError, ParamSet, Single, Sources, SystemCx, SystemParam,
};

use crate::access::SystemAccess;
use crate::command::{CommandQueue, Deferred};
use crate::component::Components;
use crate::entity::Lane;
use crate::resource::NonSendResources;
use crate::tick::{Run, Tick};
use crate::{Entity, World};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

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

/// The world as handed to a system.
pub enum Host<'w> {
    /// Shared with systems that do not conflict.
    Shared {
        world: &'w World,
        /// Only present on the thread they belong to.
        non_send: Option<&'w NonSendResources>,
        /// For observers: the entities concerned.
        triggered_by: &'w [Entity],
    },
    Exclusive(&'w mut World),
}

/// A system bound to a world, with everything it keeps between runs.
pub struct SystemRunner<Out> {
    system: Box<dyn System<Out = Out>>,
    access: SystemAccess,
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
            access,
            last: Tick::ZERO,
        }
    }

    /// # Panics
    ///
    /// If the system has a parameter that only an observer can have.
    pub fn assert_not_observer(&self) {
        assert!(
            self.access.triggers().is_empty(),
            "system `{}` has an `On` parameter, which only observers can have; add it with `World::observe`",
            self.name()
        );
    }

    /// The system without what it kept, to prepare it for another world.
    pub fn into_system(self) -> Box<dyn System<Out = Out>> {
        self.system
    }

    pub fn name(&self) -> &'static str {
        self.system.name()
    }

    pub const fn access(&self) -> &SystemAccess {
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
    /// meanwhile. The host is exclusive exactly if the access is, and carries
    /// non-send values if the access uses them.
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
    /// If parameters of the system conflict, or it uses non-send values.
    pub fn run_system<M, Out: 'static>(
        &mut self,
        system: impl IntoSystem<M, Out>,
    ) -> Result<Out, SystemError> {
        let mut runner = SystemRunner::new(Box::new(system.into_system()), self);
        assert!(
            !runner.access.uses_non_send(),
            "system `{}` uses non-send values, which only a schedule can provide",
            runner.name()
        );
        runner.assert_not_observer();
        let tick = self.advance(1);
        let lane = Lane {
            index: 0,
            count: runner.deferred.len(),
        };
        let host = if runner.access.is_exclusive() {
            Host::Exclusive(self)
        } else {
            Host::Shared {
                world: self,
                non_send: None,
                triggered_by: &[],
            }
        };
        // SAFETY: the world is borrowed mutably, and the host fits.
        let run = || unsafe { runner.run(host, tick, lane) };
        let result = catch_unwind(AssertUnwindSafe(run));
        let succeeded = matches!(result, Ok(Ok(_)));
        self.settle(&mut [(runner.deferred_mut(), succeeded)]);
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Applies the commands of systems that ran, in the given order, after
    /// bringing the entities they reserved to life. The commands of those
    /// that failed are thrown away.
    pub(crate) fn settle(&mut self, systems: &mut [(&mut [Deferred], bool)]) {
        /// Should a command panic, those after it are dropped with this, and
        /// the entities they were to fill go with them.
        struct Settling<'w> {
            world: &'w mut World,
            queues: std::vec::IntoIter<CommandQueue>,
            reserved: Vec<Entity>,
        }
        impl Drop for Settling<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let entities = &mut self.world.structure.entities;
                    for &entity in &self.reserved {
                        if entities.is_alive(entity) && entities.location(entity).is_none() {
                            entities.free(entity);
                        }
                    }
                }
            }
        }

        let (queues, reserved) = self.adopt(systems);
        let mut settling = Settling {
            world: self,
            queues: queues.into_iter(),
            reserved,
        };
        for mut queue in settling.queues.by_ref() {
            while queue.apply_next(settling.world) {}
        }
    }

    /// Takes over what systems recorded: brings the entities they reserved to
    /// life, and returns their commands and those entities. Of systems that
    /// failed, nothing remains.
    pub(crate) fn adopt(
        &mut self,
        systems: &mut [(&mut [Deferred], bool)],
    ) -> (Vec<CommandQueue>, Vec<Entity>) {
        let lanes = systems
            .iter_mut()
            .flat_map(|(deferred, succeeded)| deferred.iter_mut().map(|lane| (lane, *succeeded)));
        let (mut taken, mut queues, mut discarded) = (Vec::new(), Vec::new(), Vec::new());
        for (lane, succeeded) in lanes {
            let first = taken.iter().sum::<usize>();
            taken.push(std::mem::take(&mut lane.reserved));
            let mut queue = std::mem::take(&mut lane.queue);
            if succeeded {
                queues.push(queue);
            } else {
                discarded.push(first..first + taken.last().copied().unwrap_or(0));
                queue.clear();
            }
        }
        let entities = &mut self.structure.entities;
        let reserved = entities.commit(&taken);
        // A failed system may have stored an id somewhere, so none of its ids
        // may ever name another entity.
        for &entity in discarded.into_iter().flat_map(|lane| &reserved[lane]) {
            entities.free(entity);
        }
        (queues, reserved)
    }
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
             tell them apart with `With` and `Without` of a component that is not `sparse`, \
             or put them in a `ParamSet`",
            contested.name(components, resources)
        );
    }
}
