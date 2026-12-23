//! Functions that run over a world.

mod function;
mod param;

pub use function::{IntoSystem, System, SystemOutput};
pub use param::{
    Local, NonSend, NonSendMut, ParamError, ParamSet, Single, Sources, SystemCx, SystemParam,
};

use crate::World;
use crate::access::SystemAccess;
use crate::command::Deferred;
use crate::component::Components;
use crate::entity::Lane;
use crate::resource::NonSendResources;
use crate::tick::{Run, Tick};
use std::fmt;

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
    /// Shared with systems that do not conflict. Non-send values are only
    /// present on the thread they belong to.
    Shared(&'w World, Option<&'w NonSendResources>),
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
        let tick = self.advance(1);
        let lane = Lane {
            index: 0,
            count: runner.deferred.len(),
        };
        let host = if runner.access.is_exclusive() {
            Host::Exclusive(self)
        } else {
            Host::Shared(self, None)
        };
        // SAFETY: the world is borrowed mutably, and the host fits.
        let result = unsafe { runner.run(host, tick, lane) };
        self.settle(&mut [(runner.deferred_mut(), result.is_ok())]);
        result
    }

    /// Brings the entities reserved by systems to life, then applies their
    /// commands, in the given order. For those that failed, both are thrown
    /// away.
    pub(crate) fn settle(&mut self, systems: &mut [(&mut [Deferred], bool)]) {
        let entities = &mut self.structure.entities;
        let taken: Vec<usize> = systems
            .iter()
            .flat_map(|(deferred, _)| deferred.iter())
            .map(|deferred| deferred.reserved)
            .collect();
        let mut first = 0;
        let mut orphans = Vec::new();
        for (deferred, succeeded) in &mut *systems {
            for (offset, deferred) in deferred.iter_mut().enumerate() {
                let reserved = std::mem::take(&mut deferred.reserved);
                if !*succeeded {
                    let lane = Lane {
                        index: first + offset,
                        count: taken.len(),
                    };
                    orphans.extend((0..reserved).map(|n| entities.reserve(lane, n)));
                }
            }
            first += deferred.len();
        }
        entities.commit(&taken);
        // The failed system may have stored an id somewhere, so it must never
        // name another entity.
        for entity in orphans {
            entities.free(entity);
        }
        for (deferred, succeeded) in systems {
            for deferred in deferred.iter_mut() {
                if *succeeded {
                    deferred.queue.apply(self);
                } else {
                    deferred.queue.clear();
                }
            }
        }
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
             tell them apart with `With` and `Without`, or put them in a `ParamSet`",
            contested.name(components, resources)
        );
    }
}
