use super::config::Label;
use super::execute::Progress;
use super::{ImplicitOrder, Schedule};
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
    /// Whether some step has to run on the thread that runs the schedule.
    pub has_pinned: bool,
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
        let (explicit, gates) = explicit_order(schedule);
        let (order, inherited) = final_order(schedule, &gates, &explicit);
        // Those left out have no place, and nobody asks for it.
        let mut position = vec![usize::MAX; nodes.len()];
        for (at, &node) in order.iter().enumerate() {
            position[node] = at;
        }

        // From here on, systems go by their position in the order.
        let access = |at: usize| nodes[order[at]].system.runner().access();
        let mut needs = vec![Vec::new(); order.len()];
        let mut waits = needs.clone();
        for (first, followers) in explicit.iter().enumerate() {
            for &second in followers {
                let (earlier, later) = (position[first], position[second]);
                waits[later].push(earlier);
                // What is only waited for may fail. A condition needs nothing
                // but other conditions.
                let is_asked_anyway = nodes[second].opens.is_some() && nodes[first].opens.is_none();
                if !is_asked_anyway {
                    needs[later].push(earlier);
                }
            }
        }
        for &(first, condition) in &inherited {
            waits[position[condition]].push(position[first]);
        }
        let conflicts = conflicts(order.len(), access);
        let implicit = implicit_order(&waits, &conflicts)
            // An exclusive system may merely be kept apart from the other.
            .filter(|&(earlier, later)| access(earlier).conflict(access(later)).is_some())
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
            stage.has_pinned |= access(at).uses_non_send();
            stage.steps.push(Step {
                node,
                followers: Vec::new(),
                waits_for,
                waiting: AtomicUsize::new(0),
                needs: needs[at].iter().map(|&earlier| order[earlier]).collect(),
                gates: gates[node].clone(),
                first_lane: stage.lanes,
                is_pinned: access(at).uses_non_send(),
            });
            stage.lanes += access(at).commands();
        }
        for stage in &stages {
            assert!(
                !stage.is_exclusive || stage.steps.len() == 1,
                "an exclusive system runs by itself"
            );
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
            has_pinned: false,
        }
    }
}

/// For every system, the earlier ones it cannot run beside.
fn conflicts<'a>(count: usize, access: impl Fn(usize) -> &'a SystemAccess) -> Vec<Vec<usize>> {
    (0..count)
        .map(|later| {
            let earlier = 0..later;
            earlier
                .filter(|&earlier| access(earlier).rules_out(access(later)).is_some())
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
        let after = before.iter().map(|&earlier| {
            let apart = needs_new_stage(access(earlier), access(at));
            stage_of[earlier] + usize::from(apart)
        });
        let mut stage = after.max().unwrap_or(0);
        // Nor must an earlier system see commands of this one.
        if changes_structure(access(at)) {
            stage = stage.max(latest);
        }
        latest = latest.max(stage);
        stage_of.push(stage);
    }
    stage_of
}

/// For every node, the nodes that a constraint puts after it, and the
/// conditions that apply to it.
fn explicit_order(schedule: &Schedule) -> (Vec<Vec<usize>>, Vec<Gates>) {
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
    let gates = gates(schedule, &mut after);
    (after, gates)
}

/// The conditions that must all hold for a node to run.
type Gates = Vec<Arc<AtomicBool>>;

/// The conditions of every node, its own and those of its sets.
///
/// A condition is only asked if those that guard at least the same systems
/// hold: first the conditions of sets, in the order given, then those of the
/// systems themselves. That order is added to `after`.
fn gates(schedule: &Schedule, after: &mut [Vec<usize>]) -> Vec<Gates> {
    let nodes = &schedule.nodes;
    let of_sets = |node: usize| {
        let labels = &nodes[node].labels;
        let gates = schedule.set_gates.iter();
        gates.filter(|(set, _)| labels.contains(set))
    };
    let mut gates: Vec<Gates> = (0..nodes.len())
        .map(|node| {
            let of_sets = of_sets(node).map(|(_, gate)| gate);
            nodes[node].gates.iter().chain(of_sets).cloned().collect()
        })
        .collect();

    let guarded_by = |answer: &Arc<AtomicBool>| -> Vec<usize> {
        let nodes = (0..nodes.len()).filter(|&node| nodes[node].opens.is_none());
        nodes.filter(|&node| has(&gates[node], answer)).collect()
    };
    let position = |answer| {
        schedule
            .set_gates
            .iter()
            .position(|(_, gate)| Arc::ptr_eq(gate, answer))
    };
    let conditions = (0..nodes.len()).filter_map(|node| {
        let answer = nodes[node].opens.as_ref()?;
        Some(Condition {
            node,
            answer,
            guarded: guarded_by(answer),
            set_position: position(answer),
        })
    });
    let conditions: Vec<Condition<'_>> = conditions
        .filter(|condition| !condition.guarded.is_empty())
        .collect();
    for outer in &conditions {
        for inner in conditions.iter().filter(|inner| inner.node != outer.node) {
            if outer.comes_before(inner) && !has(&gates[inner.node], outer.answer) {
                gates[inner.node].push(Arc::clone(outer.answer));
                after[outer.node].push(inner.node);
            }
        }
    }
    gates
}

/// A run condition and what it is for.
struct Condition<'a> {
    node: usize,
    answer: &'a Arc<AtomicBool>,
    /// The systems that depend on it.
    guarded: Vec<usize>,
    /// Which of the conditions of sets it is, if it is one.
    set_position: Option<usize>,
}

impl Condition<'_> {
    /// Whether the other is only asked if this one holds.
    fn comes_before(&self, other: &Self) -> bool {
        let Some(position) = self.set_position else {
            return false;
        };
        let is_wider = self.guarded.len() > other.guarded.len();
        let is_earlier = other.set_position.is_none_or(|other| position < other);
        other.guarded.iter().all(|node| self.guarded.contains(node)) && (is_wider || is_earlier)
    }
}

fn has(gates: &Gates, answer: &Arc<AtomicBool>) -> bool {
    gates.iter().any(|gate| Arc::ptr_eq(gate, answer))
}

/// All nodes that anybody needs in the order they take effect in, and what
/// conditions [inherited](inherited_order).
fn final_order(
    schedule: &Schedule,
    gates: &[Gates],
    explicit: &[Vec<usize>],
) -> (Vec<usize>, Vec<(usize, usize)>) {
    let nodes = &schedule.nodes;
    let (settled, waves) = settled_order(schedule, gates, explicit);
    let inherited = inherited_order(schedule, gates, explicit, &settled);
    let mut constraints = settled;
    for &(first, condition) in &inherited {
        constraints[first].push(condition);
    }
    let mut order = sort(schedule, gates, &constraints, &waves);
    // Nobody wants to know what the conditions of an empty set say.
    order.retain(|&node| {
        let answer = nodes[node].opens.as_ref();
        answer.is_none_or(|answer| gates.iter().any(|gates| has(gates, answer)))
    });
    (order, inherited)
}

/// The explicit constraints, and which goes first of two systems to which that
/// matters. No condition may change that, so it is settled before there is
/// anything to [inherit](inherited_order). Also returns the wave of each node.
fn settled_order(
    schedule: &Schedule,
    gates: &[Gates],
    explicit: &[Vec<usize>],
) -> (Vec<Vec<usize>>, Vec<usize>) {
    let nodes = &schedule.nodes;
    let access = |node: usize| nodes[node].system.runner().access();
    let is_condition = |&node: &usize| nodes[node].opens.is_some();

    let mut order = sort(schedule, gates, explicit, &vec![0; nodes.len()]);
    order.retain(|node| !is_condition(node));
    let mut after = explicit.to_vec();
    // Systems move together with their conditions, so those count as part of
    // them.
    let parts: Vec<Vec<usize>> = (0..nodes.len())
        .map(|node| {
            let guards = |other: &usize| {
                let answer = nodes[*other].opens.as_ref();
                *other == node || answer.is_some_and(|answer| has(&gates[node], answer))
            };
            (0..nodes.len()).filter(guards).collect()
        })
        .collect();
    let conflict = |earlier: usize, later: usize| {
        let mut parts = parts[earlier]
            .iter()
            .flat_map(|&one| parts[later].iter().map(move |&other| (one, other)));
        parts.any(|(one, other)| access(one).rules_out(access(other)).is_some())
    };
    for (earlier, later) in pairs(&order) {
        if conflict(earlier, later) {
            after[earlier].push(later);
        }
    }

    let waves = waves(&order, &after, access);
    let mut order = sort(schedule, gates, &after, &waves);
    order.retain(|node| !is_condition(node));
    for (earlier, later) in pairs(&order) {
        // Whoever is later may see what the commands of the other did.
        if access(earlier).commands() > 0 || access(later).commands() > 0 {
            after[earlier].push(later);
        }
    }
    // A condition belongs right before the first system it guards.
    for (condition, node) in nodes.iter().enumerate() {
        let Some(answer) = &node.opens else { continue };
        let Some(place) = order.iter().position(|&node| has(&gates[node], answer)) else {
            continue;
        };
        for (at, &system) in order.iter().enumerate() {
            if access(condition).rules_out(access(system)).is_none() {
                continue;
            }
            if at < place {
                after[system].push(condition);
            } else {
                after[condition].push(system);
            }
        }
    }
    (after, waves)
}

/// All pairs of an earlier and a later element.
fn pairs(order: &[usize]) -> impl Iterator<Item = (usize, usize)> {
    let later = order.iter().enumerate();
    later.flat_map(|(at, &later)| order[..at].iter().map(move |&earlier| (earlier, later)))
}

/// By node: how often commands have to be applied before it can run, given the
/// systems in an `order` that respects what goes `after` what. Systems of one
/// wave fit in one stage.
fn waves<'a>(
    order: &[usize],
    after: &[Vec<usize>],
    access: impl Fn(usize) -> &'a SystemAccess,
) -> Vec<usize> {
    let mut waves = vec![0; after.len()];
    for &earlier in order {
        for &later in &after[earlier] {
            let is_next = needs_new_stage(access(earlier), access(later));
            waves[later] = waves[later].max(waves[earlier] + usize::from(is_next));
        }
    }
    waves
}

/// Whether a system that goes after another cannot share a stage with it.
fn needs_new_stage(earlier: &SystemAccess, later: &SystemAccess) -> bool {
    changes_structure(earlier) || later.is_exclusive()
}

fn changes_structure(access: &SystemAccess) -> bool {
    access.is_exclusive() || access.commands() > 0
}

/// A condition goes after whatever the systems that depend on it go after, to
/// see the same as they will. Left out is what comes after the condition
/// itself. Returns pairs of a node and a condition.
fn inherited_order(
    schedule: &Schedule,
    gates: &[Gates],
    explicit: &[Vec<usize>],
    settled: &[Vec<usize>],
) -> Vec<(usize, usize)> {
    let nodes = &schedule.nodes;
    // What is merely settled can forbid to inherit something, but is nothing to
    // inherit: nobody asked for it, and the condition would wait for commands.
    let mut told = explicit.to_vec();
    let mut after = settled.to_vec();
    let mut inherited = Vec::new();
    for (condition, node) in nodes.iter().enumerate() {
        let Some(answer) = &node.opens else { continue };
        let depends = |&node: &usize| has(&gates[node], answer);
        let dependents: Vec<usize> = (0..nodes.len()).filter(depends).collect();
        let is_later = reachable(&after, condition);
        for first in 0..nodes.len() {
            let is_before = told[first].iter().any(|node| dependents.contains(node));
            if is_before && !is_later[first] && nodes[first].opens.is_none() {
                told[first].push(condition);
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

/// Sorts the nodes by the constraints, then by wave, and otherwise by when they
/// were added.
/// A condition takes its place right before the first system it guards, so that
/// having one does not change the order of the others.
fn sort(schedule: &Schedule, gates: &[Gates], after: &[Vec<usize>], waves: &[usize]) -> Vec<usize> {
    let nodes = &schedule.nodes;
    let first_guarded = |node: usize| {
        let answer = nodes[node].opens.as_ref()?;
        let guarded = (0..nodes.len())
            .filter(|&other| nodes[other].opens.is_none() && has(&gates[other], answer));
        guarded.map(|node| (waves[node], node)).min()
    };
    let rank = |node: usize| {
        let place = first_guarded(node).unwrap_or((waves[node], node));
        // Conditions first among equals.
        (place, nodes[node].opens.is_none(), node)
    };
    let mut waits_for = vec![0_usize; nodes.len()];
    for &second in after.iter().flatten() {
        waits_for[second] += 1;
    }
    let mut ready: BinaryHeap<_> = (0..nodes.len())
        .filter(|&node| waits_for[node] == 0)
        .map(|node| Reverse(rank(node)))
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(Reverse((.., node))) = ready.pop() {
        order.push(node);
        for &second in &after[node] {
            waits_for[second] -= 1;
            if waits_for[second] == 0 {
                ready.push(Reverse(rank(second)));
            }
        }
    }
    if let Some(stuck) = (0..nodes.len()).find(|&node| waits_for[node] > 0) {
        let names = cycle_before(stuck, after, &waits_for).into_iter();
        let names: Vec<_> = names
            .map(|node| nodes[node].system.runner().name())
            .collect();
        panic!(
            "these systems are ordered in a cycle: {}",
            names.join(" -> ")
        );
    }
    order
}

/// A cycle that `node` is part of or comes after, first node repeated. All nodes
/// that still wait for something are.
fn cycle_before(node: usize, after: &[Vec<usize>], waits_for: &[usize]) -> Vec<usize> {
    let before = |node: usize| {
        let mut stuck = (0..after.len()).filter(|&other| waits_for[other] > 0);
        let first = stuck.find(|&other| after[other].contains(&node));
        first.expect("it waits for something")
    };
    let mut path = vec![node];
    loop {
        let next = before(*path.last().expect("it starts with one"));
        path.push(next);
        if let Some(start) = path.iter().position(|&node| node == next)
            && start + 1 < path.len()
        {
            path.drain(..start);
            path.reverse();
            return path;
        }
    }
}
