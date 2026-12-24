use super::plan::{Plan, Stage, Step};
use super::{Node, ScheduleError, pool};
use crate::World;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::reaction::Cause;
use crate::resource::NonSendResources;
use crate::system::{Host, SystemError};
use crate::tick::Tick;
use std::any::Any;
use std::cell::UnsafeCell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

/// How a step ended.
pub enum Outcome {
    Done,
    /// It did not run, or had nothing to run on, and that is fine.
    Skipped,
    Failed(SystemError),
    Panicked(Box<dyn Any + Send>),
}

/// Runs the plan's stages. Reports every failure at the end.
pub fn run(
    nodes: &mut [Node],
    plan: &Plan,
    world: &mut World,
    non_send: &NonSendResources,
    single_threaded: bool,
) -> Result<(), ScheduleError> {
    let (mut failures, of_observers) = world
        .collecting_failures(|world| run_stages(nodes, plan, world, non_send, single_threaded));
    failures.extend(of_observers);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(ScheduleError { failures })
    }
}

fn run_stages(
    nodes: &mut [Node],
    plan: &Plan,
    world: &mut World,
    non_send: &NonSendResources,
    single_threaded: bool,
) -> Vec<SystemError> {
    let id = world.id();
    let cancelled: Vec<AtomicBool> = nodes.iter().map(|_| AtomicBool::new(false)).collect();
    // SAFETY: `UnsafeCell<T>` has the layout of `T`, and the nodes stay
    // mutably borrowed.
    let nodes = unsafe { &*(&raw mut *nodes as *const [UnsafeCell<Node>]) };
    let mut failures = Vec::new();
    for stage in &plan.stages {
        let running = Running {
            stage,
            nodes,
            cancelled: &cancelled,
            first_tick: world.advance(stage.steps.len()),
        };
        let outcomes = if stage.is_exclusive {
            running.run_alone(world)
        } else if single_threaded || stage.is_serial || on_pool_already() {
            running.run_in_order(world, non_send)
        } else {
            pool::run(&running, world, non_send)
        };
        if stage.lanes > 0 {
            running.settle(&outcomes, world);
        }
        for outcome in outcomes {
            match outcome {
                Outcome::Done | Outcome::Skipped => {}
                Outcome::Failed(failure) => failures.push(failure),
                Outcome::Panicked(panic) => resume_unwind(panic),
            }
        }
        assert!(
            world.id() == id,
            "a system or command replaced the world under a running schedule"
        );
    }
    failures
}

/// Waiting for the pool on one of its own threads could starve it.
fn on_pool_already() -> bool {
    rayon_core::current_thread_index().is_some() || rayon_core::current_num_threads() == 1
}

/// A stage being run.
pub struct Running<'a> {
    pub stage: &'a Stage,
    nodes: &'a [UnsafeCell<Node>],
    /// By node: whether it failed, or depends on one that did.
    cancelled: &'a [AtomicBool],
    /// Steps take consecutive ticks, so ticks follow the schedule order no
    /// matter who runs first.
    first_tick: Tick,
}

// SAFETY: a node is only touched by the thread that runs its step, every step
// is run once, and `settle` comes after all of them.
unsafe impl Sync for Running<'_> {}

impl Running<'_> {
    /// Runs the only step of an exclusive stage.
    fn run_alone(&self, world: &mut World) -> Vec<Outcome> {
        // SAFETY: run once, and nothing else runs.
        vec![unsafe { self.run_with_host(&self.stage.steps[0], Host::Exclusive(world)) }]
    }

    fn run_in_order(&self, world: &World, non_send: &NonSendResources) -> Vec<Outcome> {
        (0..self.stage.steps.len())
            // SAFETY: every step once, one after another, on the thread that
            // owns the non-send values.
            .map(|at| unsafe { self.run_step(at, world, Some(non_send)) })
            .collect()
    }

    /// # Safety
    ///
    /// The step runs only once, while nothing that conflicts with it does,
    /// and with non-send values if it uses them.
    pub unsafe fn run_step(
        &self,
        at: usize,
        world: &World,
        non_send: Option<&NonSendResources>,
    ) -> Outcome {
        let host = Host::Shared {
            world,
            non_send,
            cause: Cause::NONE,
        };
        // SAFETY: passed on from the caller; exclusive steps have stages of
        // their own.
        unsafe { self.run_with_host(&self.stage.steps[at], host) }
    }

    /// Runs a step unless it is cancelled or a condition says no.
    ///
    /// Relaxed operations are enough for both: a step runs after those it
    /// needs, and whatever makes sure of that also orders these.
    ///
    /// # Safety
    ///
    /// As for [`run_step`](Self::run_step), and the host fits the system.
    unsafe fn run_with_host(&self, step: &Step, host: Host<'_>) -> Outcome {
        let mut needs = step.needs.iter();
        if needs.any(|&node| self.cancelled[node].load(Ordering::Relaxed)) {
            self.cancel(step);
            return Outcome::Skipped;
        }
        if !step.gates.iter().all(|gate| gate.load(Ordering::Relaxed)) {
            return Outcome::Skipped;
        }
        // SAFETY: only this step uses the node.
        let node = unsafe { &mut *self.nodes[step.node].get() };
        let lane = Lane {
            index: step.first_lane,
            count: self.stage.lanes,
        };
        let tick = self.first_tick.after(step.offset);
        // Caught, because other steps may still be using the world.
        // SAFETY: passed on from the caller.
        let run = || unsafe { node.system.runner_mut().run(host, tick, lane) };
        match catch_unwind(AssertUnwindSafe(run)) {
            Ok(Ok(())) => Outcome::Done,
            Ok(Err(error)) if error.is_benign() => Outcome::Skipped,
            Ok(Err(error)) => {
                self.cancel(step);
                Outcome::Failed(error)
            }
            Err(panic) => {
                self.cancel(step);
                Outcome::Panicked(panic)
            }
        }
    }

    fn cancel(&self, step: &Step) {
        self.cancelled[step.node].store(true, Ordering::Relaxed);
    }

    /// Applies the commands of the stage's systems, all of which have ended.
    fn settle(&self, outcomes: &[Outcome], world: &mut World) {
        // A panic is about to unwind through the schedule, and nobody can say
        // which systems should still take effect: none does.
        let mut panics = outcomes.iter();
        let panicked = panics.any(|outcome| matches!(outcome, Outcome::Panicked(_)));
        let mut systems: Vec<(&mut [Deferred], bool)> = self
            .stage
            .steps
            .iter()
            .zip(outcomes)
            .map(|(step, outcome)| {
                // SAFETY: the step is over, and each has a node of its own.
                let node = unsafe { &mut *self.nodes[step.node].get() };
                let succeeded = !panicked && matches!(outcome, Outcome::Done);
                (node.system.runner_mut().deferred_mut(), succeeded)
            })
            .collect();
        world.settle(&mut systems);
    }
}
