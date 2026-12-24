//! Running the steps of a stage on the thread pool.

use super::execute::Running;
use crate::World;
use crate::resource::NonSendResources;
use rayon_core::Scope;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, channel};

/// A stage in progress. A step runs once those it waits for are done, and
/// whoever completes the last of them sees to it.
#[derive(Copy, Clone)]
struct Pooled<'a> {
    running: &'a Running<'a>,
    world: &'a World,
}

/// A step that only the calling thread can run. It carries a sender to
/// announce more of them, and once all senders are gone the stage is done.
struct Pinned {
    at: usize,
    sender: Sender<Self>,
}

/// How to announce pinned steps; `None` if the stage has none.
type Announce = Option<Sender<Pinned>>;

/// Runs the stage's steps on the pool, and those that use non-send values on
/// this thread.
pub fn run(running: &Running<'_>, world: &World, non_send: &NonSendResources) {
    let steps = &running.stage.steps;
    for step in steps {
        step.waiting.store(step.waits_for, Ordering::Relaxed);
    }
    let stage = Pooled { running, world };
    let ready = (0..steps.len()).filter(|&at| steps[at].waits_for == 0);
    rayon_core::in_place_scope(|scope| {
        if !steps.iter().any(|step| step.is_pinned) {
            if let Some(first) = stage.hand_out(ready, scope, &None) {
                stage.run_from(first, scope, &None);
            }
            return;
        }
        let (sender, pinned) = channel();
        let sender = Some(sender);
        if let Some(first) = stage.hand_out(ready, scope, &sender) {
            stage.spawn(first, scope, sender);
        } else {
            drop(sender);
        }
        for Pinned { at, sender } in pinned {
            let sender = Some(sender);
            if let Some(next) = stage.run_step(at, Some(non_send), scope, &sender) {
                stage.spawn(next, scope, sender);
            }
        }
    });
}

impl<'a> Pooled<'a> {
    fn spawn(self, at: usize, scope: &Scope<'a>, announce: Announce) {
        scope.spawn(move |scope| self.run_from(at, scope, &announce));
    }

    /// Runs a step, then one that this unblocked, and so on: going on is
    /// cheaper than waking another thread.
    fn run_from(self, at: usize, scope: &Scope<'a>, announce: &Announce) {
        let mut next = Some(at);
        while let Some(at) = next {
            next = self.run_step(at, None, scope, announce);
        }
    }

    /// Runs one step and hands out those it unblocked, except one that is
    /// returned for the caller to run.
    fn run_step(
        self,
        at: usize,
        non_send: Option<&NonSendResources>,
        scope: &Scope<'a>,
        announce: &Announce,
    ) -> Option<usize> {
        // SAFETY: a step is handed out once, when everything it conflicts
        // with and that goes before it is done. Pinned steps only reach the
        // calling thread, which passes the non-send values.
        unsafe { self.running.run_step(at, self.world, non_send) };
        let steps = &self.running.stage.steps;
        let followers = steps[at].followers.iter().copied();
        // `AcqRel`, so that whoever runs a step sees all writes of those it
        // waited for.
        let unblocked =
            followers.filter(|&step| steps[step].waiting.fetch_sub(1, Ordering::AcqRel) == 1);
        self.hand_out(unblocked, scope, announce)
    }

    /// Has the given steps run, except one that is returned for the caller to
    /// run.
    fn hand_out(
        self,
        ready: impl Iterator<Item = usize>,
        scope: &Scope<'a>,
        announce: &Announce,
    ) -> Option<usize> {
        let mut kept = None;
        for at in ready {
            if self.running.stage.steps[at].is_pinned {
                let sender = announce.as_ref().expect("the stage has pinned steps");
                let pinned = Pinned {
                    at,
                    sender: sender.clone(),
                };
                sender
                    .send(pinned)
                    .expect("the calling thread listens until the stage is done");
            } else if kept.is_none() {
                kept = Some(at);
            } else {
                self.spawn(at, scope, announce.clone());
            }
        }
        kept
    }
}
