use super::config::Label;
use super::{ImplicitOrder, Node};
use crate::World;
use crate::access::SystemAccess;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// What to run when: stages one after another, and within a stage each
/// system as soon as those before it are done.
pub struct Plan {
    pub stages: Vec<Stage>,
    pub implicit: Vec<ImplicitOrder>,
}

/// Systems that run without changing the structure of the world. Commands
/// are applied between stages.
pub struct Stage {
    /// In schedule order.
    pub steps: Vec<Step>,
    /// How many [`Commands`](crate::Commands) the systems have together.
    pub lanes: usize,
    /// Whether this is just one system with the world to itself.
    pub is_exclusive: bool,
}

pub struct Step {
    /// Position in the schedule's nodes.
    pub node: usize,
    /// The steps of this stage that wait for this one.
    pub followers: Vec<usize>,
    /// How many steps of this stage this one waits for.
    pub waits_for: usize,
    /// The first of the lanes that belong to this system.
    pub first_lane: usize,
    /// Position in the stage, which is also how many ticks after its start
    /// the system runs.
    pub offset: u64,
    /// Whether it has to run on the thread that runs the schedule.
    pub is_pinned: bool,
}

impl Plan {
    /// # Panics
    ///
    /// If the constraints form a cycle or name a system that is not there.
    pub fn new(
        nodes: &[Node],
        chained: &[(usize, usize)],
        set_order: &[(Label, Label)],
        world: &World,
    ) -> Self {
        let explicit = explicit_order(nodes, chained, set_order);
        let order = sort(nodes, &explicit);
        let accesses: Vec<SystemAccess> = nodes.iter().map(access_of).collect();
        let mut position = vec![0; nodes.len()];
        for (at, &node) in order.iter().enumerate() {
            position[node] = at;
        }

        // From here on, systems go by their position in the order.
        let count = order.len();
        let access = |at: usize| &accesses[order[at]];
        let mut before = vec![Vec::new(); count];
        for (first, followers) in explicit.iter().enumerate() {
            for &second in followers {
                before[position[second]].push(position[first]);
            }
        }
        let mut implicit = Vec::new();
        // Whether `a` goes before `b` through a chain of explicit constraints.
        let mut ordered = vec![vec![false; count]; count];
        for later in 0..count {
            for earlier in before[later].clone() {
                ordered[earlier][later] = true;
                for row in ordered.iter_mut().take(earlier) {
                    row[later] |= row[earlier];
                }
            }
            for earlier in 0..later {
                let Some(contested) = access(earlier).conflict(access(later)) else {
                    continue;
                };
                before[later].push(earlier);
                if !ordered[earlier][later] {
                    implicit.push(ImplicitOrder {
                        first: nodes[order[earlier]].system.runner().name(),
                        second: nodes[order[later]].system.runner().name(),
                        contested: contested.name(&world.structure.components, &world.resources),
                    });
                }
            }
        }

        // A system must see the commands of all it goes after, so it starts
        // a stage later than those that have any.
        let mut stage_of = vec![0_usize; count];
        for at in 0..count {
            let alone = access(at).is_exclusive();
            stage_of[at] = before[at]
                .iter()
                .map(|&earlier| {
                    let flush =
                        alone || access(earlier).is_exclusive() || access(earlier).commands() > 0;
                    stage_of[earlier] + usize::from(flush)
                })
                .max()
                .unwrap_or(0);
        }

        let stages = stage_of.iter().max().map_or(0, |&last| last + 1);
        let stages = (0..stages).map(|stage| {
            let members: Vec<usize> = (0..count).filter(|&at| stage_of[at] == stage).collect();
            let mut lanes = 0;
            let steps = members.iter().zip(0..).map(|(&at, offset)| {
                let first_lane = lanes;
                lanes += access(at).commands();
                let follows = |later: &usize| before[members[*later]].contains(&at);
                let mut waits_for: Vec<usize> = before[at].clone();
                waits_for.retain(|earlier| stage_of[*earlier] == stage);
                waits_for.sort_unstable();
                waits_for.dedup();
                Step {
                    node: order[at],
                    followers: (0..members.len()).filter(follows).collect(),
                    waits_for: waits_for.len(),
                    first_lane,
                    offset,
                    is_pinned: access(at).uses_non_send(),
                }
            });
            let steps = steps.collect();
            Stage {
                steps,
                lanes,
                is_exclusive: members.iter().any(|&at| access(at).is_exclusive()),
            }
        });
        Self {
            stages: stages.collect(),
            implicit,
        }
    }
}

/// What a system and its conditions touch together.
fn access_of(node: &Node) -> SystemAccess {
    let mut access = node.system.runner().access().clone();
    for condition in &node.conditions {
        access.merge(condition.runner().access());
    }
    access
}

/// For every node, the nodes that a constraint puts after it.
fn explicit_order(
    nodes: &[Node],
    chained: &[(usize, usize)],
    set_order: &[(Label, Label)],
) -> Vec<Vec<usize>> {
    let members = |label: &Label| {
        let members: Vec<usize> = (0..nodes.len())
            .filter(|&node| nodes[node].labels.contains(label))
            .collect();
        assert!(
            label.is_set || !members.is_empty(),
            "a system is ordered against `{}`, which is not in the schedule",
            label.name
        );
        members
    };
    let mut after = vec![Vec::new(); nodes.len()];
    for &(first, second) in chained {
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
    for (first, second) in set_order {
        for first in members(first) {
            after[first].extend(members(second));
        }
    }
    after
}

/// Sorts the nodes by the constraints and otherwise by when they were added.
fn sort(nodes: &[Node], after: &[Vec<usize>]) -> Vec<usize> {
    let mut waits_for = vec![0_usize; nodes.len()];
    for &second in after.iter().flatten() {
        waits_for[second] += 1;
    }
    let ready = |waits_for: &[usize], node: usize| waits_for[node] == 0;
    let mut heap: BinaryHeap<Reverse<usize>> = (0..nodes.len())
        .filter(|&node| ready(&waits_for, node))
        .map(Reverse)
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(Reverse(node)) = heap.pop() {
        order.push(node);
        for &second in &after[node] {
            waits_for[second] -= 1;
            if ready(&waits_for, second) {
                heap.push(Reverse(second));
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
