//! Running systems in an order that never depends on timing.

mod config;
mod execute;
mod plan;
mod pool;

pub use config::{IntoSystems, SystemSet, Systems};

use crate::World;
use crate::resource::NonSendResources;
use crate::system::{System, SystemError, SystemRunner};
use crate::world::WorldId;
use config::Label;
use plan::Plan;
use std::fmt;

/// An ordered collection of systems.
///
/// Systems run in the order they were added, refined by
/// [`before`](IntoSystems::before), [`after`](IntoSystems::after) and
/// [`chain`](IntoSystems::chain). Those that neither are ordered nor conflict
/// may run at the same time. The outcome is always that of running one after
/// another: of two systems that conflict, the earlier goes first, and a system
/// sees everything done by those it goes after, commands included.
///
/// ```
/// use flux_ecs::{Commands, Component, IntoSystems, Query, Res, Resource, Schedule, World};
///
/// #[derive(Component)]
/// struct Position(f32);
/// #[derive(Component)]
/// struct Velocity(f32);
/// #[derive(Resource)]
/// struct Time(f32);
///
/// fn spawn(mut commands: Commands) {
///     commands.spawn((Position(0.0), Velocity(2.0)));
/// }
/// fn integrate(time: Res<Time>, mut bodies: Query<(&mut Position, &Velocity)>) {
///     for (position, velocity) in &mut bodies {
///         position.0 += velocity.0 * time.0;
///     }
/// }
/// fn check(bodies: Query<&Position>) {
///     assert_eq!(bodies.single().unwrap().0, 1.0);
/// }
///
/// let mut world = World::new();
/// world.insert_resource(Time(0.5));
/// let mut schedule = Schedule::new();
/// schedule.add((spawn, integrate, check).chain());
/// schedule.run(&mut world).unwrap();
/// ```
///
/// Systems that nothing orders do not see each other's commands. A system
/// that needs what another inserts or spawns must say so.
#[derive(Default)]
pub struct Schedule {
    nodes: Vec<Node>,
    /// Positions in `nodes` that `chain` put in order.
    chained: Vec<(usize, usize)>,
    /// Pairs of sets, the first before the second.
    set_order: Vec<(Label, Label)>,
    plan: Option<Plan>,
    /// The world the systems and the plan were made for.
    world: Option<WorldId>,
    single_threaded: bool,
}

/// A system in a schedule.
struct Node {
    /// What constraints can call it: its function and its sets.
    labels: Vec<Label>,
    before: Vec<Label>,
    after: Vec<Label>,
    system: Prepared<()>,
    /// It runs only if all of these say so.
    conditions: Vec<Prepared<bool>>,
}

/// A system, bound to the schedule's world or not yet.
enum Prepared<Out> {
    Unbound(Box<dyn System<Out = Out>>),
    Bound(SystemRunner<Out>),
    /// Only while changing from one to the other.
    Taken,
}

impl<Out: 'static> Prepared<Out> {
    /// Binds the system to `world`; `again` starts over if it is bound.
    fn bind(&mut self, world: &mut World, again: bool) {
        *self = match std::mem::replace(self, Self::Taken) {
            Self::Bound(runner) if !again => Self::Bound(runner),
            Self::Bound(runner) => Self::Bound(SystemRunner::new(runner.into_system(), world)),
            Self::Unbound(system) => Self::Bound(SystemRunner::new(system, world)),
            Self::Taken => unreachable!("a panic while binding poisons the schedule"),
        };
    }

    fn runner(&self) -> &SystemRunner<Out> {
        match self {
            Self::Bound(runner) => runner,
            _ => unreachable!("bound before it is used"),
        }
    }

    fn runner_mut(&mut self) -> &mut SystemRunner<Out> {
        match self {
            Self::Bound(runner) => runner,
            _ => unreachable!("bound before it is used"),
        }
    }
}

/// Two systems that conflict and that nothing but the order they were added
/// in puts in order; see [`Schedule::implicit_order`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ImplicitOrder {
    /// The system that goes first.
    pub first: &'static str,
    /// The system that goes second.
    pub second: &'static str,
    /// The component or resource they fight over.
    pub contested: &'static str,
}

/// Systems of a schedule that failed.
#[derive(Debug)]
pub struct ScheduleError {
    /// At least one, in schedule order.
    pub failures: Vec<SystemError>,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, failure) in self.failures.iter().enumerate() {
            let separator = if position == 0 { "" } else { "; " };
            write!(f, "{separator}{failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ScheduleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let first = self.failures.first()?;
        Some(first)
    }
}

impl Schedule {
    /// An empty schedule.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a system, or a tuple of them.
    pub fn add<M>(&mut self, systems: impl IntoSystems<M>) -> &mut Self {
        let first = self.nodes.len();
        let Systems { nodes, chained, .. } = systems.into_systems();
        self.nodes.extend(nodes);
        let chained = chained.into_iter();
        self.chained
            .extend(chained.map(|(a, b)| (first + a, first + b)));
        self.plan = None;
        self
    }

    /// Orders whole sets: every system of `first` goes before every system of
    /// `second`, now and in the future.
    pub fn order_sets<A: SystemSet, B: SystemSet>(&mut self, first: A, second: B) -> &mut Self {
        self.set_order
            .push((Label::of_set(&first), Label::of_set(&second)));
        self.plan = None;
        self
    }

    /// Runs everything on the calling thread. The outcome is the same either
    /// way.
    pub const fn single_threaded(&mut self, yes: bool) -> &mut Self {
        self.single_threaded = yes;
        self
    }

    /// Runs every system whose conditions hold.
    ///
    /// The first run, and the first on another world, prepares the systems:
    /// what they kept from an earlier world is forgotten.
    ///
    /// # Errors
    ///
    /// If systems fail. What a failed system wrote stays, but its commands
    /// are discarded. Systems that did not have to wait for a failed one
    /// still take effect, up to the next point where commands are applied;
    /// nothing after that point runs.
    ///
    /// # Panics
    ///
    /// If a system panics, if the ordering has a cycle or names a system that
    /// was not added, or if parameters of one system conflict.
    pub fn run(&mut self, world: &mut World) -> Result<(), ScheduleError> {
        self.run_with(world, &mut NonSendResources::new())
    }

    /// [`run`](Self::run), with values that cannot leave this thread.
    ///
    /// # Errors
    ///
    /// As [`run`](Self::run).
    ///
    /// # Panics
    ///
    /// As [`run`](Self::run).
    pub fn run_with(
        &mut self,
        world: &mut World,
        non_send: &mut NonSendResources,
    ) -> Result<(), ScheduleError> {
        self.prepare(world);
        let plan = self.plan.as_ref().expect("just prepared");
        execute::run(&mut self.nodes, plan, world, non_send, self.single_threaded)
    }

    /// The pairs of systems that conflict and are only kept in order by the
    /// order they were added in. That order is reliable, but moving a line of
    /// setup code changes it; `before` or `after` states the intent.
    ///
    /// # Panics
    ///
    /// As [`run`](Self::run) does for faulty schedules.
    pub fn implicit_order(&mut self, world: &mut World) -> &[ImplicitOrder] {
        self.prepare(world);
        &self.plan.as_ref().expect("just prepared").implicit
    }

    fn prepare(&mut self, world: &mut World) {
        let moved = self.world.replace(world.id()) != Some(world.id());
        if !moved && self.plan.is_some() {
            return;
        }
        for node in &mut self.nodes {
            node.system.bind(world, moved);
            for condition in &mut node.conditions {
                condition.bind(world, moved);
                let runner = condition.runner();
                assert!(
                    runner.access().is_read_only(),
                    "run condition `{}` changes the world; conditions may only read",
                    runner.name()
                );
                assert!(
                    !runner.access().uses_non_send(),
                    "run condition `{}` uses non-send values, which is not supported",
                    runner.name()
                );
            }
        }
        self.plan = Some(Plan::new(
            &self.nodes,
            &self.chained,
            &self.set_order,
            world,
        ));
    }
}
