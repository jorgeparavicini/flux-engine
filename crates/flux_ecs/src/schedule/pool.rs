//! Running the steps of a stage on the thread pool.

use super::execute::{Outcome, Running};
use crate::World;
use crate::resource::NonSendResources;
use rayon_core::Scope;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};

/// A stage in progress. A step runs once those it waits for are done, and
/// whoever completes the last of them sees to it.
#[derive(Copy, Clone)]
struct Pooled<'a> {
    running: &'a Running<'a>,
    world: &'a World,
    /// By step: how many it still waits for.
    waits_for: &'a [AtomicUsize],
    outcomes: &'a [Mutex<Option<Outcome>>],
}

/// A step that only the calling thread can run. It carries a sender to
/// announce more of them, and once all senders are gone the stage is done.
struct Pinned {
    at: usize,
    sender: Sender<Self>,
}

/// Runs the stage's steps on the pool, and those that use non-send values on
/// this thread.
pub fn run(running: &Running<'_>, world: &World, non_send: &NonSendResources) -> Vec<Outcome> {
    let steps = &running.stage.steps;
    let waits_for: Vec<AtomicUsize> = steps
        .iter()
        .map(|step| AtomicUsize::new(step.waits_for))
        .collect();
    let outcomes: Vec<Mutex<Option<Outcome>>> = steps.iter().map(|_| Mutex::new(None)).collect();
    let stage = Pooled {
        running,
        world,
        waits_for: &waits_for,
        outcomes: &outcomes,
    };

    rayon_core::in_place_scope(|scope| {
        let (sender, pinned) = channel();
        {
            let sender = sender;
            let ready = (0..steps.len()).filter(|&at| steps[at].waits_for == 0);
            let first = stage.hand_out(ready, scope, &sender);
            let wanted_here = steps.iter().any(|step| step.is_pinned);
            match first {
                Some(at) if wanted_here => stage.spawn(at, scope, sender),
                Some(at) => stage.run_from(at, scope, &sender),
                None => {}
            }
        }
        for Pinned { at, sender } in pinned {
            if let Some(next) = stage.run_step(at, Some(non_send), scope, &sender) {
                stage.spawn(next, scope, sender);
            }
        }
    });
    let outcomes = outcomes.into_iter();
    outcomes
        .map(|outcome| outcome.into_inner().unwrap_or_else(PoisonError::into_inner))
        .map(|outcome| outcome.expect("every step was run"))
        .collect()
}

impl<'a> Pooled<'a> {
    fn spawn(self, at: usize, scope: &Scope<'a>, sender: Sender<Pinned>) {
        scope.spawn(move |scope| self.run_from(at, scope, &sender));
    }

    /// Runs a step, then one that this unblocked, and so on: going on is
    /// cheaper than waking another thread.
    fn run_from(self, at: usize, scope: &Scope<'a>, sender: &Sender<Pinned>) {
        let mut next = Some(at);
        while let Some(at) = next {
            next = self.run_step(at, None, scope, sender);
        }
    }

    /// Runs one step and hands out those it unblocked, except one that is
    /// returned for the caller to run.
    fn run_step(
        self,
        at: usize,
        non_send: Option<&NonSendResources>,
        scope: &Scope<'a>,
        sender: &Sender<Pinned>,
    ) -> Option<usize> {
        // SAFETY: a step is handed out once, when everything it conflicts
        // with and that goes before it is done. Pinned steps only reach the
        // calling thread, which passes the non-send values.
        let outcome = unsafe { self.running.run_step(at, self.world, non_send) };
        *self.outcomes[at]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        let followers = self.running.stage.steps[at].followers.iter().copied();
        // `AcqRel`, so that whoever runs a step sees all writes of those it
        // waited for.
        let unblocked =
            followers.filter(|&step| self.waits_for[step].fetch_sub(1, Ordering::AcqRel) == 1);
        self.hand_out(unblocked, scope, sender)
    }

    /// Has the given steps run, except one that is returned for the caller to
    /// run.
    fn hand_out(
        self,
        ready: impl Iterator<Item = usize>,
        scope: &Scope<'a>,
        sender: &Sender<Pinned>,
    ) -> Option<usize> {
        let mut kept = None;
        for at in ready {
            let sender = sender.clone();
            if self.running.stage.steps[at].is_pinned {
                let pinned = Pinned { at, sender };
                pinned
                    .sender
                    .clone()
                    .send(pinned)
                    .expect("the calling thread listens until the stage is done");
            } else if kept.is_none() {
                kept = Some(at);
            } else {
                self.spawn(at, scope, sender);
            }
        }
        kept
    }
}
