use super::plan::{Plan, Stage, Step};
use super::{Node, ScheduleError};
use crate::World;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::resource::NonSendResources;
use crate::system::{Host, SystemError};
use crate::tick::Tick;
use std::any::Any;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc;

/// How a step ended; the outer error is a panic.
type Outcome = Result<Result<(), SystemError>, Box<dyn Any + Send>>;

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
            running.run_on_pool(world, non_send)
        };

        // A panic is about to unwind out of here, and nobody can say which
        // systems should still take effect: none does.
        let panicked = outcomes.iter().any(Result::is_err);
        let succeeded = outcomes
            .iter()
            .map(|outcome| !panicked && matches!(outcome, Ok(Ok(()))));
        let mut nodes: Vec<Option<&mut Node>> = nodes.iter_mut().map(Some).collect();
        let deferred = stage.steps.iter().map(|step| {
            let node = nodes[step.node].take().expect("in one stage only once");
            node.system.runner_mut().deferred_mut()
        });
        let mut settling: Vec<(&mut [Deferred], bool)> = deferred.zip(succeeded).collect();
        world.settle(&mut settling);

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

/// Waiting for the pool on one of its own threads could starve it.
fn on_pool_already() -> bool {
    rayon_core::current_thread_index().is_some() || rayon_core::current_num_threads() == 1
}

/// A stage being run.
struct Running<'a> {
    stage: &'a Stage,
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

    /// Runs steps on the pool as soon as they have nothing to wait for, and
    /// those that use non-send values on this thread.
    fn run_on_pool(&self, world: &World, non_send: &NonSendResources) -> Vec<Outcome> {
        let steps = &self.stage.steps;
        let mut outcomes: Vec<Option<Outcome>> = steps.iter().map(|_| None).collect();
        let mut waits_for: Vec<usize> = steps.iter().map(|step| step.waits_for).collect();
        let (sender, finished) = mpsc::channel();

        rayon_core::in_place_scope(|scope| {
            let mut ours = VecDeque::new();
            let start = |at: usize, ours: &mut VecDeque<usize>| {
                if steps[at].is_pinned {
                    ours.push_back(at);
                    return;
                }
                let sender = sender.clone();
                scope.spawn(move |_| {
                    // SAFETY: a step starts once, when everything it
                    // conflicts with and that goes before it is done, and it
                    // does not use non-send values.
                    let outcome = unsafe { self.run_step(at, world, None) };
                    sender.send((at, outcome)).expect("this scope is waiting");
                });
            };
            for (at, step) in steps.iter().enumerate() {
                if step.waits_for == 0 {
                    start(at, &mut ours);
                }
            }
            for _ in 0..steps.len() {
                let (at, outcome) = finished.try_recv().unwrap_or_else(|_| {
                    ours.pop_front().map_or_else(
                        || finished.recv().expect("steps are still running"),
                        // SAFETY: as above, on the thread that owns the
                        // non-send values.
                        |at| (at, unsafe { self.run_step(at, world, Some(non_send)) }),
                    )
                });
                outcomes[at] = Some(outcome);
                for &follower in &steps[at].followers {
                    waits_for[follower] -= 1;
                    if waits_for[follower] == 0 {
                        start(follower, &mut ours);
                    }
                }
            }
        });
        let all = outcomes.into_iter();
        all.map(|outcome| outcome.expect("every step ran"))
            .collect()
    }

    /// Runs a step's system if its conditions hold.
    ///
    /// # Safety
    ///
    /// The step runs only once, while nothing that conflicts with it does,
    /// and with non-send values if it uses them.
    unsafe fn run_step(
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
