//! The scheduler against an independent account of what it promises.
//!
//! Random schedules run for real, on the pool and on one thread. The oracle
//! below replays them the simplest way possible: one system after another, in
//! the order that DESIGN.md describes, worked out without looking at the planner.

use flux_ecs::{
    BoxError, Commands, Component, Entity, IntoSystems, Query, QueryState, ResMut, Resource,
    Schedule, SystemSet, World,
};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// Which systems there are is fixed; what they do is not.
const SYSTEMS: usize = 6;
const CELLS: usize = 3;

#[derive(Debug, Clone)]
struct Plan {
    systems: Vec<Behaviour>,
    /// Whether each fails in the second run, and what its condition says then.
    second_run: Vec<(bool, bool)>,
    /// Pairs of which the first goes before the second.
    order: Vec<(usize, usize)>,
    /// Systems that share a condition, which always holds.
    group: Vec<bool>,
}

#[derive(Debug, Clone)]
struct Behaviour {
    reach: Reach,
    /// The cell it appends its number to.
    writes: Option<usize>,
    reads: Option<usize>,
    /// Whether it takes `Commands`, and spawns something.
    spawns: bool,
    fails: bool,
    condition: Option<Condition>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reach {
    /// What the other fields say.
    Some,
    /// `&mut World`. It spawns directly, so that lasts even if it fails.
    World,
    /// No parameters at all.
    Nothing,
}

impl Behaviour {
    fn spawns(&self) -> bool {
        self.spawns && self.reach != Reach::Nothing
    }

    /// Whether it takes `Commands`; see [`add`].
    fn has_commands(&self) -> bool {
        self.reach == Reach::Some && self.spawns
    }

    /// Whether what it spawns is there afterwards, given that it ran.
    fn takes_effect(&self) -> bool {
        self.spawns() && (!self.fails || self.reach == Reach::World)
    }
}

#[derive(Debug, Clone, Copy)]
struct Condition {
    /// Whether it is given after the system was added, if it is for the set, or
    /// after the system was ordered.
    is_late: bool,
    /// Whether it is given for the system's set rather than the system.
    for_set: bool,
    answer: bool,
}

fn plan() -> impl Strategy<Value = Plan> {
    let cell = || prop::option::of(0..CELLS);
    let condition = (any::<bool>(), any::<bool>(), prop::bool::weighted(0.7)).prop_map(
        |(is_late, for_set, answer)| Condition {
            is_late,
            for_set,
            answer,
        },
    );
    let reach = prop_oneof![
        4 => Just(Reach::Some),
        1 => Just(Reach::World),
        1 => Just(Reach::Nothing),
    ];
    let behaviour = (
        reach,
        cell(),
        cell(),
        any::<bool>(),
        prop::bool::weighted(0.15),
        prop::option::weighted(0.4, condition),
    )
        .prop_map(
            |(reach, writes, reads, spawns, fails, condition)| Behaviour {
                reach,
                writes,
                reads,
                spawns,
                fails,
                condition,
            },
        );
    (
        prop::collection::vec(behaviour, SYSTEMS),
        prop::collection::vec((prop::bool::weighted(0.15), any::<bool>()), SYSTEMS),
        prop::collection::vec((0..SYSTEMS, 0..SYSTEMS), 0..5),
        Just((0..SYSTEMS).collect::<Vec<_>>()).prop_shuffle(),
        prop::collection::vec(any::<bool>(), SYSTEMS),
    )
        .prop_map(|(systems, second_run, pairs, rank, group)| Plan {
            group,
            systems,
            second_run,
            // Ranked at random, so that constraints often go against the
            // order of insertion but never form a cycle.
            order: pairs
                .into_iter()
                .filter(|(a, b)| rank[*a] < rank[*b])
                .collect(),
        })
}

impl Plan {
    /// The plan as it is in the second run.
    fn second(&self) -> Self {
        let mut plan = self.clone();
        for (system, &(fails, answer)) in plan.systems.iter_mut().zip(&self.second_run) {
            system.fails = fails;
            if let Some(condition) = &mut system.condition {
                condition.answer = answer;
            }
        }
        plan
    }
}

/// What a system noted about its run.
#[derive(Debug, Clone, PartialEq)]
struct Report {
    /// The numbers it found in the cell it reads.
    read: Vec<usize>,
    /// Which systems' entities it saw.
    seen: BTreeSet<usize>,
}

#[derive(Resource)]
struct Cell<const C: usize>(Vec<usize>);
#[derive(Component)]
struct SpawnedBy(usize);
#[derive(Debug, PartialEq, Clone, Copy)]
struct Nth(usize);
impl SystemSet for Nth {}
#[derive(Debug, PartialEq, Clone, Copy)]
struct Group;
impl SystemSet for Group {}

/// What everyone noted during one run.
struct Notes {
    is_second_run: bool,
    /// By system, and after those by system for their conditions.
    reports: Vec<Option<Report>>,
}

impl Notes {
    fn new(is_second_run: bool) -> Self {
        Self {
            is_second_run,
            reports: vec![None; 2 * SYSTEMS],
        }
    }
}

type Reports = std::sync::Arc<Mutex<Notes>>;

fn seen(entities: &Query<&SpawnedBy>) -> BTreeSet<usize> {
    entities.iter().map(|spawned| spawned.0).collect()
}

/// Adds system `n` to the schedule. What it touches has to be in its type, so
/// there is one closure per combination.
#[expect(clippy::too_many_lines, reason = "one closure per combination")]
fn add(schedule: &mut Schedule, n: usize, plan: &Plan, reports: &Reports) {
    let Behaviour {
        reach,
        writes,
        reads,
        spawns,
        fails,
        condition,
    } = plan.systems[n].clone();
    let reports = Reports::clone(reports);
    let asked = Reports::clone(&reports);
    let answer = condition.is_none_or(|condition| condition.answer);
    let (fails_later, answer_later) = plan.second_run[n];
    let ask = move |entities: Query<&SpawnedBy>, cell: flux_ecs::Res<Cell<0>>| {
        let mut notes = asked.lock().unwrap();
        notes.reports[SYSTEMS + n] = Some(Report {
            read: cell.0.clone(),
            seen: seen(&entities),
        });
        if notes.is_second_run {
            answer_later
        } else {
            answer
        }
    };
    let note = move |read: &[usize], seen: BTreeSet<usize>| -> Result<(), BoxError> {
        let mut notes = reports.lock().unwrap();
        notes.reports[n] = Some(Report {
            read: read.to_vec(),
            seen,
        });
        let is_second_run = notes.is_second_run;
        drop(notes);
        let fails = if is_second_run { fails_later } else { fails };
        if fails {
            Err("as planned".into())
        } else {
            Ok(())
        }
    };
    let before = plan.order.iter().filter(|(first, _)| *first == n);
    let before: Vec<usize> = before.map(|(_, second)| *second).collect();
    let for_set = condition.filter(|condition| condition.for_set);
    let for_system = condition.filter(|condition| !condition.for_set);
    let early = for_system.filter(|condition| !condition.is_late);
    let constrain = |mut systems: flux_ecs::Systems| {
        systems = systems.in_set(Nth(n));
        if plan.group[n] {
            systems = systems.in_set(Group);
        }
        if early.is_some() {
            systems = systems.run_if(ask.clone());
        }
        for &second in &before {
            systems = systems.before(Nth(second));
        }
        systems
    };
    if for_set.is_some_and(|condition| !condition.is_late) {
        schedule.run_set_if(Nth(n), ask.clone());
    }

    macro_rules! with_cells {
        ($(($w:tt, $r:tt))*) => {
            match (writes, reads, spawns) {
                $(
                    (Some($w), Some($r), true) => constrain((
                        move |mut w: ResMut<Cell<$w>>, r: flux_ecs::Res<Cell<$r>>, e: Query<&SpawnedBy>, mut c: Commands| {
                            w.0.push(n);
                            c.spawn(SpawnedBy(n));
                            note(&r.0, seen(&e))
                        },
                    ).in_set(Nth(n))),
                    (Some($w), Some($r), false) => constrain((
                        move |mut w: ResMut<Cell<$w>>, r: flux_ecs::Res<Cell<$r>>, e: Query<&SpawnedBy>| {
                            w.0.push(n);
                            note(&r.0, seen(&e))
                        },
                    ).in_set(Nth(n))),
                )*
                (_, _, true) => constrain((move |e: Query<&SpawnedBy>, mut c: Commands| {
                    c.spawn(SpawnedBy(n));
                    note(&[], seen(&e))
                },).in_set(Nth(n))),
                _ => constrain((move |e: Query<&SpawnedBy>| note(&[], seen(&e)),).in_set(Nth(n))),
            }
        };
    }
    let systems = match reach {
        Reach::Some => with_cells!((0, 1)(0, 2)(1, 0)(1, 2)(2, 0)(2, 1)),
        Reach::Nothing => constrain((move || note(&[], BTreeSet::new()),).in_set(Nth(n))),
        Reach::World => constrain(
            (
                move |world: &mut World, e: &mut QueryState<&'static SpawnedBy>| {
                    let seen = seen(&e.on(world));
                    if spawns {
                        world.spawn(SpawnedBy(n));
                    }
                    note(&[], seen)
                },
            )
                .in_set(Nth(n)),
        ),
    };
    schedule.add(if for_system.is_some_and(|condition| condition.is_late) {
        systems.run_if(ask.clone())
    } else {
        systems
    });
    if for_set.is_some_and(|condition| condition.is_late) {
        schedule.run_set_if(Nth(n), ask);
    }
}

/// What a system touches once the combinations without a closure of their own
/// are mapped to those that have one.
fn cells(behaviour: &Behaviour) -> Option<(usize, usize)> {
    let (writes, reads) = (behaviour.writes?, behaviour.reads?);
    (behaviour.reach == Reach::Some && writes != reads).then_some((writes, reads))
}

fn conflict(a: &Behaviour, b: &Behaviour) -> bool {
    if a.reach == Reach::Nothing || b.reach == Reach::Nothing {
        return false;
    }
    if a.reach == Reach::World || b.reach == Reach::World {
        return true;
    }
    match (cells(a), cells(b)) {
        (Some((w1, r1)), Some((w2, r2))) => w1 == w2 || w1 == r2 || w2 == r1,
        _ => false,
    }
}

/// Always the first system in the order of `rank` whose predecessors are done.
fn sort(order: &[(usize, usize)], rank: impl Fn(usize) -> usize) -> Vec<usize> {
    let mut sequence = Vec::new();
    while sequence.len() < SYSTEMS {
        let is_ready = |n: &usize| {
            let mut order = order.iter();
            !sequence.contains(n)
                && order.all(|(first, second)| second != n || sequence.contains(first))
        };
        let next = (0..SYSTEMS).filter(is_ready).min_by_key(|&n| (rank(n), n));
        sequence.push(next.expect("no cycle"));
    }
    sequence
}

/// The order of insertion, refined by the constraints, tells which of two
/// systems that conflict goes first. Given that, those that have to wait for
/// fewer rounds of commands go first.
fn sequence(plan: &Plan) -> Vec<usize> {
    let by_insertion = sort(&plan.order, |_| 0);
    let mut order = plan.order.clone();
    for (at, &later) in by_insertion.iter().enumerate() {
        for &earlier in &by_insertion[..at] {
            let (first, second) = (&plan.systems[earlier], &plan.systems[later]);
            // The whole world conflicts even with those that touch nothing.
            let is_exclusive = [first, second]
                .iter()
                .any(|system| system.reach == Reach::World);
            // So does what their conditions read.
            let is_watched = |watcher: &Behaviour, writer: &Behaviour| {
                watcher.condition.is_some() && cells(writer).is_some_and(|(cell, _)| cell == 0)
            };
            if is_exclusive
                || conflict(first, second)
                || is_watched(first, second)
                || is_watched(second, first)
            {
                order.push((earlier, later));
            }
        }
    }
    let mut rounds = [0; SYSTEMS];
    for &later in &by_insertion {
        for &(earlier, _) in order.iter().filter(|(_, second)| *second == later) {
            let (first, second) = (&plan.systems[earlier], &plan.systems[later]);
            let is_apart =
                first.has_commands() || first.reach == Reach::World || second.reach == Reach::World;
            rounds[later] = rounds[later].max(rounds[earlier] + usize::from(is_apart));
        }
    }
    sort(&order, |n| rounds[n])
}

/// Checks one run's reports, and which entities are left, against what the
/// documentation promises.
fn check(plan: &Plan, reports: &[Option<Report>], left: &BTreeSet<usize>) {
    let sequence = sequence(plan);
    let position = |n: usize| sequence.iter().position(|&at| at == n).unwrap();
    let is_ordered = |a: usize, b: usize| plan.order.contains(&(a, b));

    // Whatever was told to go after a failure does not run, nor does a system
    // whose condition says no; all else does.
    let mut cancelled = [false; SYSTEMS];
    let mut ran = [false; SYSTEMS];
    for &n in &sequence {
        let condition = plan.systems[n].condition;
        assert_eq!(
            reports[SYSTEMS + n].is_some(),
            condition.is_some(),
            "whether {n} was asked"
        );
        cancelled[n] = (0..SYSTEMS).any(|first| is_ordered(first, n) && cancelled[first]);
        ran[n] = !cancelled[n] && condition.is_none_or(|condition| condition.answer);
        cancelled[n] |= ran[n] && plan.systems[n].fails;
        assert_eq!(reports[n].is_some(), ran[n], "whether {n} ran");
    }

    // A condition sees what its system was told to go after, and nothing that
    // comes later than the system.
    for (n, report) in reports[SYSTEMS..].iter().enumerate() {
        let Some(report) = report else { continue };
        if plan.order.is_empty() {
            // It counts as added right before its system, and goes after those
            // that write what it reads and were added before.
            let writers = (0..n)
                .filter(|&w| ran[w] && cells(&plan.systems[w]).is_some_and(|(cell, _)| cell == 0));
            assert_eq!(
                report.read,
                writers.collect::<Vec<_>>(),
                "what condition {n} read"
            );
        }
        for spawner in (0..SYSTEMS).filter(|&s| plan.systems[s].spawns()) {
            let took_effect = ran[spawner] && plan.systems[spawner].takes_effect();
            let sees = report.seen.contains(&spawner);
            assert!(
                !is_ordered(spawner, n) || sees == took_effect,
                "asked {n} too early"
            );
            assert!(
                !sees || position(spawner) < position(n),
                "asked {n} too late"
            );
        }
    }

    for (n, report) in reports[..SYSTEMS].iter().enumerate() {
        let Some(report) = report else { continue };
        // Of systems that conflict, the earlier goes first: a reader finds
        // exactly what earlier writers wrote.
        if let Some((_, reads)) = cells(&plan.systems[n]) {
            let writers = sequence[..position(n)].iter().copied();
            let expected: Vec<usize> = writers
                .filter(|&w| {
                    ran[w] && cells(&plan.systems[w]).is_some_and(|(cell, _)| cell == reads)
                })
                .collect();
            assert_eq!(report.read, expected, "what {n} read");
        }
        if plan.systems[n].reach == Reach::Nothing {
            continue;
        }
        for spawner in (0..SYSTEMS).filter(|&s| plan.systems[s].spawns() && s != n) {
            let took_effect = ran[spawner] && plan.systems[spawner].takes_effect();
            let sees = report.seen.contains(&spawner);
            // It sees all commands of those it goes after, and none of those
            // that failed or are later in the sequence.
            let goes_after = is_ordered(spawner, n)
                || (position(spawner) < position(n)
                    && conflict(&plan.systems[spawner], &plan.systems[n]));
            assert!(!goes_after || sees == took_effect, "{n} after {spawner}");
            assert!(!sees || took_effect, "{n} saw the work of a failure");
            assert!(
                !sees || position(spawner) < position(n),
                "{n} saw the future"
            );
        }
    }
    let expected = (0..SYSTEMS)
        .filter(|&n| ran[n] && plan.systems[n].takes_effect())
        .collect();
    assert_eq!(*left, expected);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 400 }))]
    #[test]
    fn schedules_keep_their_promises(plan in plan()) {
        let run = |plan: &Plan, single_threaded| {
            let mut world = World::new();
            let reports = Reports::new(Mutex::new(Notes::new(false)));
            let mut schedule = Schedule::new();
            schedule.single_threaded(single_threaded);
            schedule.run_set_if(Group, || true);
            for n in 0..SYSTEMS {
                add(&mut schedule, n, plan, &reports);
            }
            [false, true].map(|is_second_run| {
                world.insert_resource(Cell::<0>(Vec::new()));
                world.insert_resource(Cell::<1>(Vec::new()));
                world.insert_resource(Cell::<2>(Vec::new()));
                *reports.lock().unwrap() = Notes::new(is_second_run);
                let _ = schedule.run(&mut world);
                let mut left = world.query::<(Entity, &SpawnedBy)>();
                let left: Vec<(Entity, usize)> =
                    left.on(&mut world).iter().map(|(entity, by)| (entity, by.0)).collect();
                for &(entity, _) in &left {
                    world.despawn(entity);
                }
                (reports.lock().unwrap().reports.clone(), left)
            })
        };
        let on_pool = run(&plan, false);
        for (plan, (reports, left)) in [plan.clone(), plan.second()].iter().zip(&on_pool) {
            check(plan, reports, &left.iter().map(|(_, by)| *by).collect());
        }
        prop_assert_eq!(&on_pool, &run(&plan, true), "threads make a difference");
        if plan.order.is_empty() {
            // The condition of the group has nothing to go after.
            let without = Plan { group: vec![false; SYSTEMS], ..plan };
            prop_assert_eq!(on_pool, run(&without, true), "a condition makes a difference");
        }
    }
}
