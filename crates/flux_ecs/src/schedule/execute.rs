use super::plan::{Plan, Stage};
use super::{Around, Node, ScheduleError, pool};
use crate::World;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::resource::NonSendResources;
use crate::system::{Host, SystemError};
use crate::threads;
use crate::tick::Tick;
use crate::world::WORLD_REPLACED;
use std::any::Any;
use std::cell::UnsafeCell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

/// How far a system got during a run of the schedule.
///
/// Relaxed operations are enough: a step runs after those it needs, and
/// whatever makes sure of that also orders these.
#[derive(Default)]
pub struct Progress(AtomicU8);

impl Progress {
    /// It has not run yet, or had nothing to run on, and that is fine.
    const IDLE: u8 = 0;
    const DONE: u8 = 1;
    /// It failed, or was told to go after one that did.
    const FAILED: u8 = 2;

    fn is(&self, state: u8) -> bool {
        self.0.load(Ordering::Relaxed) == state
    }

    fn set(&self, state: u8) {
        self.0.store(state, Ordering::Relaxed);
    }
}

/// What went wrong in a step.
enum Mishap {
    Error(SystemError),
    Panic(Box<dyn Any + Send>),
}

/// Runs the plan's stages. Reports every failure at the end.
pub fn run(
    nodes: &mut [Node],
    plan: &mut Plan,
    world: &mut World,
    non_send: &NonSendResources,
    around: Option<&Around>,
) -> Result<(), ScheduleError> {
    let (mut failures, of_observers) = world.undisturbed(|world| {
        world.collecting_failures(|world| {
            let mut failures = Vec::new();
            run_stages(nodes, plan, world, non_send, around, &mut failures);
            failures
        })
    });
    failures.extend(of_observers);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(ScheduleError { failures })
    }
}

fn run_stages(
    nodes: &mut [Node],
    plan: &mut Plan,
    world: &mut World,
    non_send: &NonSendResources,
    around: Option<&Around>,
    failures: &mut Vec<SystemError>,
) {
    let id = world.id();
    for progress in &mut plan.progress {
        *progress = Progress::default();
    }
    // A condition that is not asked, for whatever reason, says no.
    for answer in nodes.iter().filter_map(|node| node.opens.as_ref()) {
        answer.store(false, Ordering::Relaxed);
    }
    // SAFETY: `UnsafeCell<T>` has the layout of `T`, and the nodes stay
    // mutably borrowed.
    let nodes = unsafe { &*(&raw mut *nodes as *const [UnsafeCell<Node>]) };
    for stage in &plan.stages {
        let running = Running {
            stage,
            nodes,
            progress: &plan.progress,
            around,
            mishaps: Mutex::default(),
            first_tick: world.advance(stage.steps.len()),
        };
        if stage.is_exclusive {
            // SAFETY: run once, and nothing else runs.
            unsafe {
                running.run_with_host(
                    0,
                    Host {
                        non_send: Some(non_send),
                        ..Host::exclusive(world)
                    },
                );
            }
        } else if stage.is_serial
            || !threads::have_help()
            || (stage.has_pinned && threads::is_in_pool())
        {
            // Pinned steps have the calling thread wait for them, which would be
            // one less in the pool if it is of that.
            for at in 0..stage.steps.len() {
                // SAFETY: every step once, one after another, on the thread
                // that owns the non-send values.
                unsafe { running.run_step(at, world, Some(non_send)) };
            }
        } else {
            pool::run(&running, world, non_send);
        }
        running.finish(world, failures);
        assert!(world.id() == id, "{WORLD_REPLACED}");
    }
}

/// A stage being run.
pub struct Running<'a> {
    pub stage: &'a Stage,
    nodes: &'a [UnsafeCell<Node>],
    /// By node.
    progress: &'a [Progress],
    around: Option<&'a Around>,
    /// What went wrong, with the position of each step in the stage.
    mishaps: Mutex<Vec<(usize, Mishap)>>,
    /// Steps take consecutive ticks, so ticks follow the schedule order no
    /// matter who runs first.
    first_tick: Tick,
}

// SAFETY: a node is only touched by the thread that runs its step, every step
// is run once, and `finish` comes after all of them.
unsafe impl Sync for Running<'_> {}

impl Running<'_> {
    /// # Safety
    ///
    /// The step runs only once, while nothing that conflicts with it does,
    /// and with non-send values if it uses them.
    pub unsafe fn run_step(&self, at: usize, world: &World, non_send: Option<&NonSendResources>) {
        let host = Host {
            non_send,
            ..Host::shared(world)
        };
        // SAFETY: passed on from the caller; exclusive steps have stages of
        // their own.
        unsafe { self.run_with_host(at, host) }
    }

    /// Runs a step unless it is cancelled or a condition says no.
    ///
    /// # Safety
    ///
    /// As for [`run_step`](Self::run_step), and the host fits the system.
    unsafe fn run_with_host(&self, at: usize, host: Host<'_>) {
        let step = &self.stage.steps[at];
        let progress = &self.progress[step.node];
        let mut needs = step.needs.iter();
        if needs.any(|&node| self.progress[node].is(Progress::FAILED)) {
            progress.set(Progress::FAILED);
            return;
        }
        if !step.gates.iter().all(|gate| gate.load(Ordering::Relaxed)) {
            return;
        }
        // SAFETY: only this step uses the node.
        let node = unsafe { &mut *self.nodes[step.node].get() };
        let watched = self
            .around
            .map(|around| (around, node.system.runner().name()));
        let lane = Lane {
            index: step.first_lane,
            count: self.stage.lanes,
        };
        let tick = self.first_tick.after(at as u64);
        // SAFETY: passed on from the caller.
        let mut run = || unsafe { node.system.runner_mut().run(host, tick, lane) };
        // Caught, because other steps may still be using the world.
        let result = catch_unwind(AssertUnwindSafe(|| match watched {
            None => Some(run()),
            Some((around, name)) => {
                // It is up to `around` whether to call this, and how often.
                let (mut run, mut result) = (Some(run), None);
                around(name, &mut || {
                    if let Some(mut run) = run.take() {
                        // In case it panics and `around` hides that.
                        progress.set(Progress::FAILED);
                        result = Some(run());
                    }
                });
                result
            }
        }));
        let mishap = match result {
            Ok(Some(Ok(()))) => return progress.set(Progress::DONE),
            Ok(None) if progress.is(Progress::FAILED) => Mishap::Error(SystemError {
                system: node.system.runner().name(),
                source: "it panicked, which the function given to `around` kept quiet".into(),
            }),
            Ok(None) => return,
            Ok(Some(Err(error))) if error.is_benign() => return progress.set(Progress::IDLE),
            Ok(Some(Err(error))) => Mishap::Error(error),
            Err(panic) => Mishap::Panic(panic),
        };
        progress.set(Progress::FAILED);
        let mishaps = self.mishaps.lock();
        mishaps
            .unwrap_or_else(PoisonError::into_inner)
            .push((at, mishap));
    }

    /// Applies the commands of the stage's systems, all of which have ended,
    /// and reports what went wrong. If a system panicked, so does this.
    fn finish(mut self, world: &mut World, failures: &mut Vec<SystemError>) {
        let mishaps = self.mishaps.get_mut();
        let mut mishaps = std::mem::take(mishaps.unwrap_or_else(PoisonError::into_inner));
        // They were noted in the order they happened.
        mishaps.sort_by_key(|(at, _)| *at);
        let mut panics = mishaps.iter();
        let panicked = panics.any(|(_, mishap)| matches!(mishap, Mishap::Panic(_)));
        if panicked {
            self.forget();
        }
        if self.stage.lanes > 0 {
            self.settle(panicked, world);
        }
        for (_, mishap) in mishaps {
            match mishap {
                Mishap::Error(error) => failures.push(error),
                Mishap::Panic(panic) => resume_unwind(panic),
            }
        }
    }

    /// Has the systems whose commands are about to be discarded look back as far
    /// again next time, and the conditions, which may have led to those.
    fn forget(&self) {
        for step in &self.stage.steps {
            // SAFETY: the step is over, and each has a node of its own.
            let node = unsafe { &mut *self.nodes[step.node].get() };
            let runner = node.system.runner_mut();
            if node.opens.is_some() || runner.access().commands() > 0 {
                runner.forget_run(self.first_tick);
            }
        }
    }

    fn settle(&self, panicked: bool, world: &mut World) {
        let mut systems: Vec<(&mut [Deferred], bool)> = self
            .stage
            .steps
            .iter()
            .map(|step| {
                // SAFETY: the step is over, and each has a node of its own.
                let node = unsafe { &mut *self.nodes[step.node].get() };
                // A panic is about to unwind through the schedule, and nobody
                // can say which systems should still take effect: none does.
                let succeeded = !panicked && self.progress[step.node].is(Progress::DONE);
                (node.system.runner_mut().deferred_mut(), succeeded)
            })
            .collect();
        world.settle(&mut systems);
    }
}
