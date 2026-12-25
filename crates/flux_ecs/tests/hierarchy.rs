//! `propagate` skips what did not change. Whatever happens to a hierarchy,
//! nobody must be able to tell.

use flux_ecs::{ChildOf, Component, Entity, Schedule, World, propagate};
use proptest::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Component, Clone, Copy, PartialEq, Debug)]
#[component(tracked)]
struct Own(u64);
#[derive(Component, Clone, Copy, PartialEq, Debug)]
#[component(tracked)]
struct Path(u64);

const fn at_root(own: Own) -> Path {
    Path(own.0)
}

const fn below(parent: Path, own: Own) -> Path {
    Path(parent.0.wrapping_mul(31).wrapping_add(own.0))
}

/// A schedule with just `propagate`, and how often it computed a child.
fn schedule() -> (Schedule, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut schedule = Schedule::new();
    schedule.add(propagate(
        |own: &Own| at_root(*own),
        move |parent: &Path, own: &Own| {
            counted.fetch_add(1, Ordering::Relaxed);
            below(*parent, *own)
        },
    ));
    (schedule, calls)
}

/// What an entity's value should be; `None` if nobody computes it.
fn expected(world: &World, entity: Entity) -> Option<Path> {
    let (own, _) = world.get::<Own>(entity).zip(world.get::<Path>(entity))?;
    match world.get::<ChildOf>(entity) {
        None => Some(at_root(*own)),
        Some(&ChildOf(parent)) => Some(below(expected(world, parent)?, *own)),
    }
}

#[derive(Debug, Clone)]
enum Op {
    Own(usize, u64),
    Overwrite(usize, u64),
    Attach(usize, usize),
    Detach(usize),
    Lose(usize),
    Regain(usize),
    Despawn(usize),
    Spawn(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let at = || any::<usize>();
    prop_oneof![
        (at(), 0..3_u64).prop_map(|(at, value)| Op::Own(at, value)),
        (at(), 0..3_u64).prop_map(|(at, value)| Op::Overwrite(at, value)),
        (at(), at()).prop_map(|(child, parent)| Op::Attach(child, parent)),
        at().prop_map(Op::Detach),
        at().prop_map(Op::Lose),
        at().prop_map(Op::Regain),
        at().prop_map(Op::Despawn),
        at().prop_map(Op::Spawn),
    ]
}

/// Applies `op`, picking among `entities`.
fn apply(world: &mut World, entities: &mut Vec<Entity>, op: &Op) {
    let pick = |at: usize| entities[at % entities.len()];
    match *op {
        Op::Own(at, value) => {
            world.insert(pick(at), Own(value));
        }
        Op::Overwrite(at, value) => {
            if let Some(mut path) = world.get_mut::<Path>(pick(at)) {
                path.0 = value;
            }
        }
        Op::Attach(child, parent) => {
            let (child, parent) = (pick(child), pick(parent));
            let mut above = Some(parent);
            while let Some(entity) = above {
                if entity == child {
                    return;
                }
                above = world.get::<ChildOf>(entity).map(|&ChildOf(parent)| parent);
            }
            world.insert(child, ChildOf(parent));
        }
        Op::Detach(at) => {
            world.remove::<ChildOf>(pick(at));
        }
        Op::Lose(at) => {
            world.remove::<Path>(pick(at));
        }
        Op::Regain(at) => {
            world.insert(pick(at), Path(0));
        }
        Op::Despawn(at) => {
            // Not from the top, which would leave little to test.
            let lower = &entities[entities.len() / 2..];
            if lower.len() > 25 {
                world.despawn(lower[at % lower.len()]);
            }
        }
        Op::Spawn(at) => {
            let entity = world.spawn((Own(1), Path(0), ChildOf(pick(at))));
            entities.push(entity);
        }
    }
    entities.retain(|&entity| world.is_alive(entity));
}

/// A tree in which entity `n` hangs on entity `n / 3`.
fn tree(world: &mut World, count: usize) -> Vec<Entity> {
    let mut entities = vec![world.spawn((Own(1), Path(0)))];
    for n in 1..count {
        let parent = ChildOf(entities[n / 3]);
        entities.push(world.spawn((Own(n as u64), Path(0), parent)));
    }
    entities
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 200 }))]
    #[test]
    fn values_are_right_whatever_happens(
        rounds in prop::collection::vec(prop::collection::vec(op(), 0..6), 1..8),
    ) {
        let mut world = World::new();
        let mut entities = tree(&mut world, if cfg!(miri) { 60 } else { 400 });
        let (mut schedule, _) = schedule();
        schedule.run(&mut world).unwrap();
        for ops in &rounds {
            for op in ops {
                apply(&mut world, &mut entities, op);
            }
            schedule.run(&mut world).unwrap();
            for &entity in &entities {
                if let Some(path) = expected(&world, entity) {
                    prop_assert_eq!(world.get(entity), Some(&path));
                }
            }
        }
    }
}

#[test]
fn only_what_is_below_a_change_is_computed() {
    let mut world = World::new();
    let entities = tree(&mut world, 1000);
    let (mut schedule, calls) = schedule();
    let mut calls = move |world: &mut World| {
        schedule.run(world).unwrap();
        calls.swap(0, Ordering::Relaxed)
    };
    assert_eq!(calls(&mut world), 999);
    assert_eq!(calls(&mut world), 0, "nothing changed");
    world.insert(entities[999], Own(5));
    assert_eq!(calls(&mut world), 1, "a leaf");
    // Entity 150 has the children 450 to 452, and those have none.
    world.insert(entities[150], Own(5));
    assert_eq!(calls(&mut world), 4);
}

/// Its children were never computed, and its own value happens to be right.
#[test]
fn a_subtree_that_comes_loose_is_computed() {
    let mut world = World::new();
    let others = tree(&mut world, 100);
    let bare = world.spawn(());
    let child = world.spawn((Own(0), Path(0), ChildOf(bare)));
    let grandchild = world.spawn((Own(1), Path(0), ChildOf(child)));
    let (mut schedule, _) = schedule();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.get(grandchild), Some(&Path(0)), "left alone");
    world.remove::<ChildOf>(child);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.get(grandchild), Some(&Path(1)));
    assert!(world.is_alive(others[0]));
}

/// Wide enough to be split at every level, and deep enough that doing so must
/// not nest.
#[test]
fn deep_and_wide_hierarchies_do_not_overflow_the_stack() {
    let (depth, width) = if cfg!(miri) { (3, 34) } else { (5_000, 40) };
    let mut world = World::new();
    let mut parent = world.spawn((Own(1), Path(0)));
    for _ in 0..depth {
        let children = (0..width).map(|_| (Own(1), Path(0), ChildOf(parent)));
        parent = world.spawn_batch(children)[width / 2];
    }
    let (mut schedule, calls) = schedule();
    schedule.run(&mut world).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), depth * width);
    let mut last = at_root(Own(1));
    for _ in 0..depth {
        last = below(last, Own(1));
    }
    assert_eq!(world.get(parent), Some(&last));
}

#[test]
fn a_child_is_up_to_date_when_it_is_enabled_again() {
    let mut world = World::new();
    let parent = world.spawn((Own(1), Path(0)));
    let child = world.spawn((Own(2), Path(0), ChildOf(parent), flux_ecs::Disabled));
    let (mut schedule, _) = schedule();
    schedule.run(&mut world).unwrap();
    world.insert(parent, Own(3));
    schedule.run(&mut world).unwrap();
    world.remove::<flux_ecs::Disabled>(child);
    schedule.run(&mut world).unwrap();
    let expected = below(at_root(Own(3)), Own(2));
    assert_eq!(world.get(child), Some(&expected));
}

#[test]
fn a_panic_costs_only_what_is_below() {
    let after = |single_threaded| {
        let mut world = World::new();
        let root = world.spawn((Own(0), Path(0)));
        let children: Vec<_> = (0..100)
            .map(|n| world.spawn((Own(n + 1), Path(0), ChildOf(root))))
            .collect();
        let below: Vec<_> = children
            .iter()
            .map(|&child| world.spawn((Own(1), Path(0), ChildOf(child))))
            .collect();
        let mut schedule = flux_ecs::Schedule::new();
        schedule.single_threaded(single_threaded);
        schedule.add(flux_ecs::propagate(
            |_: &Own| Path(1),
            |parent: &Path, own: &Own| {
                assert!(own.0 != 41 && own.0 != 71, "at {}", own.0);
                Path(parent.0 + 1)
            },
        ));
        let run = std::panic::AssertUnwindSafe(|| schedule.run(&mut world));
        let panic = std::panic::catch_unwind(run).unwrap_err();
        let paths = |all: &[flux_ecs::Entity]| -> Vec<_> {
            all.iter()
                .map(|&entity| world.get::<Path>(entity).unwrap().0)
                .collect()
        };
        (
            panic.downcast_ref::<String>().cloned(),
            paths(&children),
            paths(&below),
        )
    };
    let (message, children, below) = after(true);
    assert_eq!(message.as_deref(), Some("at 41"));
    let expected = |value| -> Vec<_> {
        (0..100)
            .map(|n| if n == 40 || n == 70 { 0 } else { value })
            .collect()
    };
    assert_eq!((&children, &below), (&expected(2), &expected(3)));
    assert_eq!(after(false), (message, children, below));
}

/// The same for roots, whether all are visited or only those with news.
#[test]
fn a_panic_at_a_root_costs_no_other_tree() {
    let after = |single_threaded: bool, is_first_run: bool| {
        let mut world = World::new();
        let roots: Vec<_> = (0..600).map(|n| world.spawn((Own(n), Path(0)))).collect();
        let below: Vec<_> = roots
            .iter()
            .map(|&root| world.spawn((Own(1), Path(0), ChildOf(root))))
            .collect();
        let limit = std::sync::Arc::new(AtomicUsize::new(usize::MAX));
        let mut schedule = flux_ecs::Schedule::new();
        schedule.single_threaded(single_threaded);
        let limit_of_system = limit.clone();
        schedule.add(flux_ecs::propagate(
            move |own: &Own| {
                let limit = limit_of_system.load(Ordering::Relaxed) as u64;
                assert!(own.0 < limit || own.0 % 100 != 7, "at {}", own.0);
                Path(own.0)
            },
            |parent: &Path, own: &Own| Path(parent.0 + own.0),
        ));
        if !is_first_run {
            schedule.run(&mut world).unwrap();
        }
        for &n in &[7_usize, 8, 307, 308] {
            world.insert(roots[n], Own(1000 + n as u64));
        }
        limit.store(1000, Ordering::Relaxed);
        let run = std::panic::AssertUnwindSafe(|| schedule.run(&mut world));
        let panic = std::panic::catch_unwind(run).unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap().clone();
        let at = |n: usize| world.get::<Path>(below[n]).unwrap().0;
        (message, [at(7), at(8), at(307), at(308), at(599)])
    };
    for single_threaded in [true, false] {
        let (message, paths) = after(single_threaded, true);
        assert_eq!((&*message, paths), ("at 1007", [0, 1009, 0, 1309, 600]));
        let (message, paths) = after(single_threaded, false);
        assert_eq!((&*message, paths), ("at 1007", [8, 1009, 308, 1309, 600]));
    }
}

#[test]
fn a_hierarchy_can_be_walked_both_ways() {
    fn check(parts: flux_ecs::Sources<ChildOf>, all: flux_ecs::Query<(Entity, Option<&ChildOf>)>) {
        let parent = |entity: Entity| all.get(entity).unwrap().1.map(|parent| parent.0);
        for (entity, _) in &all {
            let above: Vec<Entity> = parts.above(entity).collect();
            let mut expected = Vec::new();
            let mut next = parent(entity);
            while let Some(up) = next.filter(|up| *up != entity && !expected.contains(up)) {
                expected.push(up);
                next = parent(up);
            }
            assert_eq!(above, expected);

            let below: Vec<Entity> = parts.below(entity).collect();
            for (at, &part) in below.iter().enumerate() {
                let up = parent(part).unwrap();
                assert!(up == entity || below[..at].contains(&up), "too early");
                assert!(!below[..at].contains(&part), "twice");
            }
            let count = all
                .iter()
                .filter(|(part, _)| *part != entity && parts.above(*part).any(|up| up == entity));
            assert_eq!(below.len(), count.count());
        }
    }
    let mut world = World::new();
    let root = world.spawn(());
    let mut last = root;
    for n in 0..20 {
        let next = world.spawn(ChildOf(last));
        world.spawn(ChildOf(next));
        if n % 3 != 0 {
            last = next;
        }
    }
    // A cycle, with something hanging off it.
    let a = world.spawn(());
    let b = world.spawn(ChildOf(a));
    let c = world.spawn(ChildOf(b));
    world.insert(a, ChildOf(c));
    world.spawn(ChildOf(b));
    world.run_system(check).unwrap();

    // The handle of a dead entity finds nothing, whoever has its slot now.
    let old = world.spawn(ChildOf(root));
    world.despawn(old);
    let new = world.spawn(ChildOf(root));
    world
        .run_system(move |parts: flux_ecs::Sources<ChildOf>| {
            assert_eq!(parts.above(old).count(), 0);
            assert_eq!(parts.above(new).collect::<Vec<_>>(), [root]);
        })
        .unwrap();
}

/// How often values are cloned must not depend on how the work is split.
#[test]
fn values_are_cloned_as_often_on_the_pool() {
    #[derive(Component)]
    #[component(tracked)]
    struct Counted(u64, Arc<AtomicUsize>);
    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.1.fetch_add(1, Ordering::Relaxed);
            Self(self.0, self.1.clone())
        }
    }
    impl PartialEq for Counted {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    let clones = |single_threaded| {
        let count = Arc::new(AtomicUsize::new(0));
        let mut world = World::new();
        let value = || Counted(0, count.clone());
        let root = world.spawn((Own(1), value()));
        world.spawn_batch((0..500).map(|_| (Own(1), value(), ChildOf(root))));
        let counter = count.clone();
        let mut schedule = flux_ecs::Schedule::new();
        schedule.single_threaded(single_threaded);
        schedule.add(flux_ecs::propagate(
            move |own: &Own| Counted(own.0, counter.clone()),
            |parent: &Counted, own: &Own| Counted(parent.0 + own.0, parent.1.clone()),
        ));
        schedule.run(&mut world).unwrap();
        count.load(Ordering::Relaxed)
    };
    assert_eq!((clones(true), clones(false)), (1, 1));
}
