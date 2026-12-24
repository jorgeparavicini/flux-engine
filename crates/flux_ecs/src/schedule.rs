//! Running systems in an order that never depends on timing.

mod config;
mod execute;
mod plan;
mod pool;

pub use config::{IntoSystems, SystemSet, Systems};

use crate::World;
use crate::condition::IntoCondition;
use crate::resource::NonSendResources;
use crate::structure::WorldId;
use crate::system::{System, SystemError, SystemRunner};
use crate::threads;
use config::Label;
use plan::Plan;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// An ordered collection of systems.
///
/// Systems that conflict run in the order they were added, refined by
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
/// Do not count on seeing, or not seeing, the commands of a system that nothing
/// orders, nor on which of two such systems has its commands applied first: that
/// is the same in every run, but any other system may change it. One that needs what another inserts or spawns must say
/// so, and so must two that insert the same.
#[derive(Default)]
pub struct Schedule {
    nodes: Vec<Node>,
    /// Positions in `nodes` that `chain` put in order.
    chained: Vec<(usize, usize)>,
    /// Pairs of sets, the first before the second.
    set_order: Vec<(Label, Label)>,
    /// Conditions that apply to whole sets.
    set_gates: Vec<(Label, Arc<AtomicBool>)>,
    plan: Option<Plan>,
    /// The world the systems and the plan were made for.
    world: Option<WorldId>,
    single_threaded: bool,
    around: Option<Box<Around>>,
}

/// Runs a system, whose name it is told, by calling the function.
type Around = dyn Fn(&'static str, &mut dyn FnMut()) + Send + Sync;

/// A system in a schedule.
struct Node {
    /// What constraints can call it: its function and its sets.
    labels: Vec<Label>,
    before: Vec<Label>,
    after: Vec<Label>,
    system: Bound,
    /// For run conditions: where the answer goes.
    opens: Option<Arc<AtomicBool>>,
    /// It runs only if all of these are true. The conditions that set them
    /// are nodes of their own, ordered before this one.
    gates: Vec<Arc<AtomicBool>>,
}

/// A system that is bound to the schedule's world, or not yet.
enum Bound {
    No(Box<dyn System<Out = ()>>),
    Yes(SystemRunner<()>),
    /// Only while changing from one to the other.
    Changing,
}

impl Bound {
    /// Binds the system to `world`; `again` starts over if it is bound.
    fn bind(&mut self, world: &mut World, again: bool) {
        *self = match std::mem::replace(self, Self::Changing) {
            Self::Yes(runner) if !again => Self::Yes(runner),
            Self::Yes(runner) => Self::Yes(SystemRunner::new(runner.into_system(), world)),
            Self::No(system) => Self::Yes(SystemRunner::new(system, world)),
            Self::Changing => panic!("an earlier attempt to prepare this schedule panicked"),
        };
    }

    fn name(&self) -> &'static str {
        match self {
            Self::No(system) => system.name(),
            Self::Yes(runner) => runner.name(),
            Self::Changing => "a system that could not be prepared",
        }
    }

    fn runner(&self) -> &SystemRunner<()> {
        match self {
            Self::Yes(runner) => runner,
            _ => unreachable!("bound before it is used"),
        }
    }

    fn runner_mut(&mut self) -> &mut SystemRunner<()> {
        match self {
            Self::Yes(runner) => runner,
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
pub struct ScheduleError {
    /// At least one, in schedule order.
    pub failures: Vec<SystemError>,
}

/// The same as for people: this is what a `main` that returns the error prints.
impl fmt::Debug for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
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

impl fmt::Debug for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let systems = self.nodes.iter().map(|node| node.system.name());
        f.debug_list().entries(systems).finish()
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
            .push((Label::of_set(first), Label::of_set(second)));
        self.plan = None;
        self
    }

    /// Runs the systems of `set`, now and in the future, only if `condition`
    /// returns true. It is asked once per run, before the first of them.
    pub fn run_set_if<M>(
        &mut self,
        set: impl SystemSet,
        condition: impl IntoCondition<M>,
    ) -> &mut Self {
        let set = Label::of_set(set);
        let (mut gate, is_open) = Node::gate(condition);
        gate.before.push(set.clone());
        self.nodes.push(gate);
        self.set_gates.push((set, is_open));
        self.plan = None;
        self
    }

    /// Runs everything on the calling thread, including what systems would share
    /// among threads by themselves. The outcome is the same either way.
    pub const fn single_threaded(&mut self, yes: bool) -> &mut Self {
        self.single_threaded = yes;
        self
    }

    /// Has every system and condition run by `around`, which is told its name
    /// and gets a function to call: the place for a profiler, or a log.
    ///
    /// ```
    /// use flux_ecs::{Schedule, World};
    /// use std::time::Instant;
    ///
    /// fn think() {}
    ///
    /// let mut schedule = Schedule::new();
    /// schedule.add(think).around(|name, run| {
    ///     let start = Instant::now();
    ///     run();
    ///     println!("{name} took {:?}", start.elapsed());
    /// });
    /// schedule.run(&mut World::new()).unwrap();
    /// ```
    ///
    /// A system that `around` does not run counts as skipped, and one that
    /// panics as failed, even if `around` catches that. It is called on
    /// the thread the system runs on.
    pub fn around(
        &mut self,
        around: impl Fn(&'static str, &mut dyn FnMut()) + Send + Sync + 'static,
    ) -> &mut Self {
        self.around = Some(Box::new(around));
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
    /// are discarded, and systems that were told to go after it do not run.
    /// All others do. A failed or skipped system looks back further the next
    /// time, so it misses no change, and no event that is still there; see
    /// [`EventReader::missed`](crate::EventReader::missed). That is not so for its
    /// [conditions](crate::IntoSystems::run_if), which did not fail.
    ///
    /// # Panics
    ///
    /// If a system or a command panics. What the other systems of its stage
    /// recorded is applied before the panic goes on.
    ///
    /// A system that panicked keeps what it wrote but not its commands, and sees
    /// the same changes and events next time. One whose command panicked counts as
    /// having run: the rest of its commands are lost, and it does not see the same
    /// again.
    ///
    /// Also if the ordering has a cycle or names a system that was not added, or
    /// if parameters of one system conflict.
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
        let plan = self.plan.as_mut().expect("just prepared");
        let around = self.around.as_deref();
        let mut run = || execute::run(&mut self.nodes, plan, world, non_send, around);
        if self.single_threaded {
            threads::alone(run)
        } else {
            run()
        }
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

    /// The order the systems run in, for debugging: which stage each is in,
    /// between which commands are applied, and what it waits for there.
    ///
    /// ```
    /// # use flux_ecs::{Commands, IntoSystems, Schedule, World};
    /// fn spawn(_: Commands) {}
    /// fn steer() {}
    /// fn walk() {}
    ///
    /// let mut schedule = Schedule::new();
    /// schedule.add((spawn, steer, walk.after(steer), (|_: &mut World| {}).after(spawn)));
    /// let plan = schedule.describe(&mut World::new());
    /// assert!(plan.starts_with("stage 1\n  "));
    /// assert!(plan.contains("walk, after "));
    /// assert!(plan.contains("stage 2, alone\n"));
    /// ```
    ///
    /// # Panics
    ///
    /// As [`run`](Self::run) does for faulty schedules.
    pub fn describe(&mut self, world: &mut World) -> String {
        self.prepare(world);
        let plan = self.plan.as_ref().expect("just prepared");
        plan.describe(|node| self.nodes[node].system.runner().name())
    }

    fn prepare(&mut self, world: &mut World) {
        let moved = self.world != Some(world.id());
        if !moved && self.plan.is_some() {
            return;
        }
        // Should this fail halfway, the next attempt starts over.
        self.world = None;
        for node in &mut self.nodes {
            node.system.bind(world, moved);
            let runner = node.system.runner();
            assert!(
                node.opens.is_none() || runner.access().is_read_only(),
                "run condition `{}` changes the world; conditions may only read",
                runner.name()
            );
        }
        self.plan = Some(Plan::new(self, world));
        self.world = Some(world.id());
    }
}
