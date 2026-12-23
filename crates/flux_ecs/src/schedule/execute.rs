use super::plan::{Plan, Stage, Step};
use super::{Node, ScheduleError, pool};
use crate::World;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::resource::NonSendResources;
use crate::system::{Host, SystemError};
use crate::tick::Tick;
use std::any::Any;
use std::cell::UnsafeCell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// How a step ended; the outer error is a panic.
pub type Outcome = Result<Result<(), SystemError>, Box<dyn Any + Send>>;

/// Runs the plan's stages until one has a failure.
pub fn run(
    nodes: &mut [Node],
    plan: &Plan,
    world: &mut World,
    non_send: &NonSendResources,
    single_threaded: bool,
) -> Result<(), ScheduleError> {
    let id = world.id();
    for stage in &plan.stages {
        let running = Running::new(stage, nodes, world);
        let outcomes = if stage.is_exclusive {
            running.run_alone(world)
        } else if single_threaded || stage.steps.len() == 1 || on_pool_already() {
            running.run_in_order(world, non_send)
        } else {
            pool::run(&running, world, non_send)
        };

        if stage.lanes > 0 {
            settle(stage, nodes, &outcomes, world);
        }

        let mut failures = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(failure)) => failures.push(failure),
                Err(panic) => resume_unwind(panic),
            }
        }
        if !failures.is_empty() {
            return Err(ScheduleError { failures });
        }
        assert!(
            world.id() == id,
            "a system or command replaced the world under a running schedule"
        );
    }
    Ok(())
}

/// Applies the commands of the stage's systems.
fn settle(stage: &Stage, nodes: &mut [Node], outcomes: &[Outcome], world: &mut World) {
    // A panic is about to unwind through the schedule, and nobody can say
    // which systems should still take effect: none does.
    let panicked = outcomes.iter().any(Result::is_err);
    let mut nodes: Vec<Option<&mut Node>> = nodes.iter_mut().map(Some).collect();
    let mut systems: Vec<(&mut [Deferred], bool)> = stage
        .steps
        .iter()
        .zip(outcomes)
        .map(|(step, outcome)| {
            let node = nodes[step.node].take().expect("in a stage only once");
            let succeeded = !panicked && matches!(outcome, Ok(Ok(())));
            (node.system.runner_mut().deferred_mut(), succeeded)
        })
        .collect();
    world.settle(&mut systems);
}

/// Waiting for the pool on one of its own threads could starve it.
fn on_pool_already() -> bool {
    rayon_core::current_thread_index().is_some() || rayon_core::current_num_threads() == 1
}

/// A stage being run.
pub struct Running<'a> {
    pub stage: &'a Stage,
    nodes: &'a [UnsafeCell<Node>],
    /// Steps take consecutive ticks, so ticks follow the schedule order no
    /// matter who runs first.
    first_tick: Tick,
}

// SAFETY: a node is only touched by the thread that runs its step, and every
// step is run once.
unsafe impl Sync for Running<'_> {}

impl<'a> Running<'a> {
    const fn new(stage: &'a Stage, nodes: &'a mut [Node], world: &mut World) -> Self {
        Self {
            stage,
            // SAFETY: `UnsafeCell<T>` has the layout of `T`, and the nodes
            // stay mutably borrowed.
            nodes: unsafe { &*(&raw mut *nodes as *const [UnsafeCell<Node>]) },
            first_tick: world.advance(stage.steps.len()),
        }
    }

    /// Runs the only step of an exclusive stage.
    fn run_alone(&self, world: &mut World) -> Vec<Outcome> {
        let step = &self.stage.steps[0];
        // SAFETY: run once, and nothing else runs.
        let outcome = catch(|| unsafe {
            if self.conditions_hold(step, world)? {
                self.run_system(step, Host::Exclusive(world))
            } else {
                Ok(())
            }
        });
        vec![outcome]
    }

    fn run_in_order(&self, world: &World, non_send: &NonSendResources) -> Vec<Outcome> {
        (0..self.stage.steps.len())
            // SAFETY: every step once, one after another, on the thread that
            // owns the non-send values.
            .map(|at| unsafe { self.run_step(at, world, Some(non_send)) })
            .collect()
    }

    /// Runs a step's system if its conditions hold.
    ///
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
        let step = &self.stage.steps[at];
        // SAFETY: passed on from the caller.
        catch(|| unsafe {
            if self.conditions_hold(step, world)? {
                self.run_system(step, Host::Shared(world, non_send))
            } else {
                Ok(())
            }
        })
    }

    /// # Safety
    ///
    /// As for [`run_step`](Self::run_step).
    unsafe fn conditions_hold(&self, step: &Step, world: &World) -> Result<bool, SystemError> {
        // SAFETY: only this step uses the node.
        let node = unsafe { &mut *self.nodes[step.node].get() };
        for condition in &mut node.conditions {
            // SAFETY: passed on from the caller; conditions only read, and
            // reserve nothing.
            let holds = unsafe {
                condition.runner_mut().run(
                    Host::Shared(world, None),
                    self.first_tick.after(step.offset),
                    Lane::ONLY,
                )
            }?;
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// # Safety
    ///
    /// As for [`run_step`](Self::run_step), and the host fits the system.
    unsafe fn run_system(&self, step: &Step, host: Host<'_>) -> Result<(), SystemError> {
        // SAFETY: only this step uses the node.
        let node = unsafe { &mut *self.nodes[step.node].get() };
        let lane = Lane {
            index: step.first_lane,
            count: self.stage.lanes,
        };
        let tick = self.first_tick.after(step.offset);
        // SAFETY: passed on from the caller.
        unsafe { node.system.runner_mut().run(host, tick, lane) }
    }
}

/// Runs a step without letting a panic through: other steps may still be
/// using the world.
fn catch(step: impl FnOnce() -> Result<(), SystemError>) -> Outcome {
    catch_unwind(AssertUnwindSafe(step))
}
