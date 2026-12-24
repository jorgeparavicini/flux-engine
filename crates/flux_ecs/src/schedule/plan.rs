use super::config::Label;
use super::execute::Progress;
use super::{ImplicitOrder, Node, Schedule};
use crate::World;
use crate::access::SystemAccess;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

/// What to run when: stages one after another, and within a stage each
/// system as soon as those before it are done.
pub struct Plan {
    pub stages: Vec<Stage>,
    /// By node: how far it got in the current run.
    pub progress: Box<[Progress]>,
    pub implicit: Vec<ImplicitOrder>,
}

/// Systems that run without the structure of the world changing. Commands
/// are applied between stages.
pub struct Stage {
    /// In schedule order.
    pub steps: Vec<Step>,
    /// How many [`Commands`](crate::Commands) the systems have together.
    pub lanes: usize,
    /// Whether this is just one system with the world to itself.
    pub is_exclusive: bool,
    /// Whether every step has to wait for the previous one.
    pub is_serial: bool,
}

pub struct Step {
    /// Position in the schedule's nodes.
    pub node: usize,
    /// The steps of this stage that wait for this one.
    pub followers: Vec<usize>,
    /// How many steps of this stage this one waits for.
    pub waits_for: usize,
    /// How many of those are still to be done, while the stage runs.
    pub waiting: AtomicUsize,
    /// The nodes this one was told to go after. If one of them failed, this
    /// one does not run.
    pub needs: Vec<usize>,
    /// Run conditions, answered by nodes among `needs`.
    pub gates: Vec<Arc<AtomicBool>>,
    /// The first of the lanes that belong to this system.
    pub first_lane: usize,
    /// Whether it has to run on the thread that runs the schedule.
    pub is_pinned: bool,
}

impl Plan {
    /// # Panics
    ///
    /// If the constraints form a cycle or name a system that is not there.
    pub fn new(schedule: &Schedule, world: &World) -> Self {
        let nodes = &schedule.nodes;
        let explicit = explicit_order(schedule);
        let inherited = inherited_order(schedule, &explicit);
        let mut constraints = explicit.clone();
        for &(first, condition) in &inherited {
            constraints[first].push(condition);
        }
        let order = sort(nodes, &constraints);
        let mut position = vec![0; nodes.len()];
        for (at, &node) in order.iter().enumerate() {
            position[node] = at;
        }

        // From here on, systems go by their position in the order.
        let access = |at: usize| nodes[order[at]].system.runner().access();
        let mut needs = vec![Vec::new(); order.len()];
        for (first, followers) in explicit.iter().enumerate() {
            for &second in followers {
                needs[position[second]].push(position[first]);
            }
        }
        // Unlike what a system needs, what it merely waits for may fail.
        let mut waits = needs.clone();
        for &(first, condition) in &inherited {
            waits[position[condition]].push(position[first]);
        }
        let conflicts = conflicts(order.len(), access);
        let implicit = implicit_order(&waits, &conflicts)
            .map(|(earlier, later)| {
                let contested = access(earlier).conflict(access(later));
                let contested = contested.expect("they conflict");
                ImplicitOrder {
                    first: access(earlier).system(),
                    second: access(later).system(),
                    contested: contested.name(&world.structure.components, &world.resources),
                }
            })
            .collect();

        let before: Vec<Vec<usize>> = waits
            .iter()
            .zip(&conflicts)
            .map(|(waits, conflicts)| {
                let mut before = [&**waits, conflicts].concat();
                before.sort_unstable();
                before.dedup();
                before
            })
            .collect();
        let stage_of = assign_stages(&before, access);

        let mut stages: Vec<Stage> = Vec::new();
        // Where each system is within its stage.
        let mut offset_of = Vec::with_capacity(order.len());
        for (at, &node) in order.iter().enumerate() {
            let stage_index = stage_of[at];
            if stages.len() <= stage_index {
                stages.resize_with(stage_index + 1, Stage::empty);
            }
            let stage = &mut stages[stage_index];
            let offset = stage.steps.len();
            offset_of.push(offset);
            let mut waits_for = 0;
            for &earlier in before[at].iter().filter(|&&b| stage_of[b] == stage_index) {
                stage.steps[offset_of[earlier]].followers.push(offset);
                waits_for += 1;
            }
            let follows_previous = offset
                .checked_sub(1)
                .is_none_or(|previous| stage.steps[previous].followers.last() == Some(&offset));
            stage.is_serial &= follows_previous;
            stage.is_exclusive |= access(at).is_exclusive();
            stage.steps.push(Step {
                node,
                followers: Vec::new(),
                waits_for,
                waiting: AtomicUsize::new(0),
                needs: needs[at].iter().map(|&earlier| order[earlier]).collect(),
                gates: gates_of(schedule, node).cloned().collect(),
                first_lane: stage.lanes,
                is_pinned: access(at).uses_non_send(),
            });
            stage.lanes += access(at).commands();
        }
        Self {
            stages,
            progress: nodes.iter().map(|_| Progress::default()).collect(),
            implicit,
        }
    }
}

impl Plan {
    /// See [`Schedule::describe`].
    pub fn describe<'a>(&self, name: impl Fn(usize) -> &'a str) -> String {
        let mut lines = Vec::new();
        for (number, stage) in (1..).zip(&self.stages) {
            let alone = if stage.is_exclusive { ", alone" } else { "" };
            lines.push(format!("stage {number}{alone}\n"));
            for (at, step) in stage.steps.iter().enumerate() {
                let waits_for = stage
                    .steps
                    .iter()
                    .filter(|step| step.followers.contains(&at));
                let waits_for: Vec<&str> = waits_for.map(|step| name(step.node)).collect();
                let after = if waits_for.is_empty() { "" } else { ", after " };
                let (name, waits_for) = (name(step.node), waits_for.join(", "));
                lines.push(format!("  {name}{after}{waits_for}\n"));
            }
        }
        lines.concat()
    }
}

impl Stage {
    const fn empty() -> Self {
        Self {
            steps: Vec::new(),
            lanes: 0,
            is_exclusive: false,
            is_serial: true,
        }
    }
}

/// For every system, the earlier ones it conflicts with.
fn conflicts<'a>(count: usize, access: impl Fn(usize) -> &'a SystemAccess) -> Vec<Vec<usize>> {
    (0..count)
        .map(|later| {
            let earlier = 0..later;
            earlier
                .filter(|&earlier| access(earlier).conflict(access(later)).is_some())
                .collect()
        })
        .collect()
}

/// The conflicts between systems that no chain of explicit constraints
/// orders, as pairs of an earlier and a later one.
fn implicit_order(
    needs: &[Vec<usize>],
    conflicts: &[Vec<usize>],
) -> impl Iterator<Item = (usize, usize)> {
    // By system: whether each other one must have gone before.
    let mut settled: Vec<Vec<bool>> = Vec::with_capacity(needs.len());
    for needs in needs {
        let mut before = vec![false; settled.len()];
        for &earlier in needs {
            before[earlier] = true;
            for (at, &settled) in settled[earlier].iter().enumerate() {
                before[at] |= settled;
            }
        }
        settled.push(before);
    }
    conflicts.iter().enumerate().flat_map(move |(later, all)| {
        let open: Vec<_> = all
            .iter()
            .filter(|&&earlier| !settled[later][earlier])
            .map(|&earlier| (earlier, later))
            .collect();
        open
    })
}

/// The stage of every system, given which ones it goes after.
fn assign_stages<'a>(
    before: &[Vec<usize>],
    access: impl Fn(usize) -> &'a SystemAccess,
) -> Vec<usize> {
    let mut stage_of: Vec<usize> = Vec::with_capacity(before.len());
    let mut latest = 0;
    for (at, before) in before.iter().enumerate() {
        // A system sees the commands of all it goes after, so it starts a
        // stage later than those that have any.
        let changes_structure = |at: usize| access(at).is_exclusive() || access(at).commands() > 0;
        let after = before.iter().map(|&earlier| {
            let apart = changes_structure(earlier) || access(at).is_exclusive();
            stage_of[earlier] + usize::from(apart)
        });
        let mut stage = after.max().unwrap_or(0);
        // Nor must an earlier system see commands of this one.
        if changes_structure(at) {
            stage = stage.max(latest);
        }
        latest = latest.max(stage);
        stage_of.push(stage);
    }
    stage_of
}

/// For every node, the nodes that a constraint puts after it.
fn explicit_order(schedule: &Schedule) -> Vec<Vec<usize>> {
    let nodes = &schedule.nodes;
    let members = |label: &Label| {
        let members: Vec<usize> = (0..nodes.len())
            .filter(|&node| nodes[node].labels.contains(label))
            .collect();
        // A set may be empty; a function that is not there is a mistake.
        assert!(
            matches!(label, Label::Set(_)) || !members.is_empty(),
            "a system is ordered against `{label}`, which is not in the schedule"
        );
        members
    };
    let mut after = vec![Vec::new(); nodes.len()];
    for &(first, second) in &schedule.chained {
        after[first].push(second);
    }
    for (node, constraints) in nodes.iter().enumerate() {
        for label in &constraints.before {
            after[node].extend(members(label));
        }
        for label in &constraints.after {
            for first in members(label) {
                after[first].push(node);
            }
        }
    }
    for (first, second) in &schedule.set_order {
        for first in members(first) {
            after[first].extend(members(second));
        }
    }
    after
}

/// The conditions that apply to a node, by itself or through its sets.
fn gates_of(schedule: &Schedule, node: usize) -> impl Iterator<Item = &Arc<AtomicBool>> {
    let node = &schedule.nodes[node];
    let of_sets = schedule.set_gates.iter();
    let of_sets = of_sets.filter(|(set, _)| node.labels.contains(set));
    node.gates.iter().chain(of_sets.map(|(_, gate)| gate))
}

/// A condition goes after whatever the systems that depend on it go after, to
/// see the same as they will. Left out is what comes after the condition
/// itself. Returns pairs of a node and a condition.
fn inherited_order(schedule: &Schedule, explicit: &[Vec<usize>]) -> Vec<(usize, usize)> {
    let nodes = &schedule.nodes;
    let mut after = explicit.to_vec();
    let mut inherited = Vec::new();
    for (condition, node) in nodes.iter().enumerate() {
        let Some(answer) = &node.opens else { continue };
        let depends = |&node: &usize| {
            let mut gates = gates_of(schedule, node);
            gates.any(|gate| Arc::ptr_eq(gate, answer))
        };
        let dependents: Vec<usize> = (0..nodes.len()).filter(depends).collect();
        let is_later = reachable(&after, condition);
        for first in 0..nodes.len() {
            let is_before = after[first].iter().any(|node| dependents.contains(node));
            if is_before && !is_later[first] && nodes[first].opens.is_none() {
                after[first].push(condition);
                inherited.push((first, condition));
            }
        }
    }
    inherited
}

/// By node: whether it is `start`, or some chain of constraints puts it
/// after that.
fn reachable(after: &[Vec<usize>], start: usize) -> Vec<bool> {
    let mut reached = vec![false; after.len()];
    let mut open = vec![start];
    while let Some(node) = open.pop() {
        if !std::mem::replace(&mut reached[node], true) {
            open.extend(&after[node]);
        }
    }
    reached
}

/// Sorts the nodes by the constraints and otherwise by when they were added.
fn sort(nodes: &[Node], after: &[Vec<usize>]) -> Vec<usize> {
    let mut waits_for = vec![0_usize; nodes.len()];
    for &second in after.iter().flatten() {
        waits_for[second] += 1;
    }
    let mut ready: BinaryHeap<Reverse<usize>> = (0..nodes.len())
        .filter(|&node| waits_for[node] == 0)
        .map(Reverse)
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(Reverse(node)) = ready.pop() {
        order.push(node);
        for &second in &after[node] {
            waits_for[second] -= 1;
            if waits_for[second] == 0 {
                ready.push(Reverse(second));
            }
        }
    }
    let stuck: Vec<&str> = (0..nodes.len())
        .filter(|&node| waits_for[node] > 0)
        .map(|node| nodes[node].system.runner().name())
        .collect();
    assert!(
        stuck.is_empty(),
        "these systems are ordered in a cycle, or after one: {stuck:?}"
    );
    order
}
