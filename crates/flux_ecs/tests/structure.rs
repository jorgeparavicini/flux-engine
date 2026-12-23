//! What happens around structural changes: destructors, hooks, relations.

use flux_ecs::{Bundle, ChildOf, Component, DeferredWorld, Entity, Resource, World};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

/// Counts how many of its kind are alive, owns memory so that Miri notices
/// double drops, and panics when dropped if told to.
struct Counted {
    alive: Arc<AtomicIsize>,
    explosive: bool,
    _memory: Box<u8>,
}

impl Counted {
    fn new(alive: &Arc<AtomicIsize>, explosive: bool) -> Self {
        alive.fetch_add(1, Ordering::Relaxed);
        Self {
            alive: Arc::clone(alive),
            explosive,
            _memory: Box::new(0),
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let before = self.alive.fetch_sub(1, Ordering::Relaxed);
        assert!(before > 0, "dropped twice");
        assert!(!self.explosive, "boom");
    }
}

#[derive(Component)]
struct First(#[expect(dead_code, reason = "held to be dropped")] Counted);
#[derive(Component)]
struct Second(#[expect(dead_code, reason = "held to be dropped")] Counted);
#[derive(Component)]
#[component(sparse)]
struct Third(#[expect(dead_code, reason = "held to be dropped")] Counted);

type All = (First, Second, Third);

fn all(alive: &Arc<AtomicIsize>, explosive: Option<usize>) -> All {
    (
        First(Counted::new(alive, explosive == Some(0))),
        Second(Counted::new(alive, explosive == Some(1))),
        Third(Counted::new(alive, explosive == Some(2))),
    )
}

#[test]
fn a_panicking_destructor_drops_nothing_twice_and_leaves_the_world_usable() {
    let operations: [fn(&mut World, Entity, &Arc<AtomicIsize>); 5] = [
        |world, entity, _| {
            world.despawn(entity);
        },
        |world, entity, _| {
            world.remove::<All>(entity);
        },
        |world, entity, _| {
            world.remove::<(First, Third)>(entity);
        },
        |world, entity, alive| {
            world.insert(entity, all(alive, None));
        },
        |world, entity, _| {
            drop(world.take::<Second>(entity));
        },
    ];
    for operation in operations {
        for explosive in 0..3 {
            let alive = Arc::new(AtomicIsize::new(0));
            let mut world = World::new();
            let before = world.spawn(all(&alive, None));
            let victim = world.spawn(all(&alive, Some(explosive)));
            let after = world.spawn(all(&alive, None));
            let result = catch_unwind(AssertUnwindSafe(|| operation(&mut world, victim, &alive)));
            for entity in [before, after] {
                assert!(world.has::<First>(entity) && world.has::<Third>(entity));
            }
            let fresh = world.spawn(all(&alive, None));
            assert!(world.has::<Second>(fresh));
            if result.is_err() {
                // The bomb went off, so nothing is left to panic.
                drop(world);
                assert!(alive.load(Ordering::Relaxed) >= 0);
            } else {
                std::mem::forget(world);
            }
        }
    }
}

#[test]
fn every_value_is_dropped_once() {
    let alive = Arc::new(AtomicIsize::new(0));
    let mut world = World::new();
    let entities = world.spawn_batch((0..700).map(|_| all(&alive, None)));
    for (position, &entity) in entities.iter().enumerate() {
        match position % 4 {
            0 => assert!(world.despawn(entity)),
            1 => assert!(world.remove::<(First, Third)>(entity)),
            2 => assert!(world.insert(entity, all(&alive, None))),
            _ => {}
        }
    }
    assert_eq!(alive.load(Ordering::Relaxed), 175 + 2 * 525);
    drop(world);
    assert_eq!(alive.load(Ordering::Relaxed), 0);
}

#[test]
fn a_rejected_bundle_leaves_no_trace() {
    #[derive(Component)]
    struct A(#[expect(dead_code, reason = "only stored")] u8);

    let mut world = World::new();
    let victim = world.spawn(A(1));
    let result = catch_unwind(AssertUnwindSafe(|| world.spawn((A(1), A(2)))));
    let message = *result.unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("twice"), "{message}");
    assert_eq!(world.len(), 1);
    assert!(world.has::<A>(victim));
}

#[test]
fn an_iterator_that_panics_mid_batch_keeps_what_it_yielded() {
    #[derive(Component, PartialEq, Debug)]
    struct A(Box<u8>);

    let mut world = World::new();
    let bundles = (0..5).map(|n| {
        assert!(n < 3, "out of entities");
        A(Box::new(n))
    });
    assert!(catch_unwind(AssertUnwindSafe(|| world.spawn_batch(bundles))).is_err());
    assert_eq!(world.len(), 3);
    let mut query = world.query::<&A>();
    assert_eq!(query.on(&mut world).iter().map(|a| *a.0).sum::<u8>(), 3);
}

#[test]
fn types_of_the_same_name_are_different_components() {
    fn write(world: &mut World) -> Entity {
        #[derive(Component)]
        struct Value(#[expect(dead_code, reason = "only stored")] u8);
        world.spawn(Value(2))
    }
    fn read(world: &World, entity: Entity) -> Option<bool> {
        #[derive(Component)]
        struct Value(bool);
        world.get::<Value>(entity).map(|value| value.0)
    }
    let mut world = World::new();
    let entity = write(&mut world);
    assert_eq!(read(&world, entity), None);
}

#[test]
fn generic_components_and_derived_bundles_work() {
    #[derive(Component, PartialEq, Debug)]
    struct Handle<T>(u32, std::marker::PhantomData<T>);
    #[derive(Component, PartialEq, Debug)]
    struct Speed {
        value: f32,
    }
    #[derive(Bundle)]
    struct Enemy {
        handles: (Handle<u8>, Handle<u16>),
        speed: Speed,
    }

    let mut world = World::new();
    let entity = world.spawn(Enemy {
        handles: (
            Handle(1, std::marker::PhantomData),
            Handle(2, std::marker::PhantomData),
        ),
        speed: Speed { value: 3.0 },
    });
    assert_eq!(world.get::<Handle<u8>>(entity).unwrap().0, 1);
    assert_eq!(world.get::<Handle<u16>>(entity).unwrap().0, 2);
    assert_eq!(world.get::<Speed>(entity).unwrap().value, 3.0);
    assert_eq!(world.component_names(entity).count(), 3);
}

/// What the hooks of [`Watched`] saw.
#[derive(Resource, Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

#[derive(Component)]
#[component(on_add = added, on_replace = replaced, on_remove = removed)]
struct Watched(u32);

/// Inserted by a hook.
#[derive(Component, PartialEq, Debug)]
struct Companion(u32);

fn note(world: &DeferredWorld<'_>, what: &str, entities: &[Entity]) {
    let values = entities
        .iter()
        .map(|&entity| world.get::<Watched>(entity).unwrap().0);
    let values: Vec<u32> = values.collect();
    let seen = world.resource::<Seen>().unwrap();
    seen.0.lock().unwrap().push(format!("{what} {values:?}"));
}

fn added(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
    note(world, "add", entities);
    for &entity in entities {
        world.commands().entity(entity).insert(Companion(7));
    }
}

fn replaced(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
    note(world, "replace", entities);
}

fn removed(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
    note(world, "remove", entities);
}

#[test]
fn hooks_see_the_value_and_run_once_per_operation() {
    let mut world = World::new();
    let seen = Seen::default();
    world.insert_resource(seen.clone());

    let one = world.spawn(Watched(1));
    assert_eq!(world.get(one), Some(&Companion(7)), "applied on return");
    world.spawn_batch([Watched(2), Watched(3)]);
    world.insert(one, Watched(4));
    world.insert(one, Companion(8));
    assert_eq!(world.take::<Watched>(one).unwrap().0, 4);
    world.remove::<Watched>(one);
    world.insert(one, Watched(5));
    assert_eq!(world.get(one), Some(&Companion(7)));
    world.despawn(one);
    assert_eq!(
        *seen.0.lock().unwrap(),
        [
            "add [1]",
            "add [2, 3]",
            "replace [4]",
            "remove [4]",
            "add [5]",
            "remove [5]"
        ]
    );
}

#[test]
fn a_hook_may_spawn_and_despawn_while_a_batch_is_spawned() {
    #[derive(Component)]
    #[component(on_add = duplicate)]
    struct Egg;
    #[derive(Component)]
    struct Chick;
    fn duplicate(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        for &entity in entities {
            let mut commands = world.commands();
            let chick = commands.spawn(Chick).id();
            commands.entity(entity).despawn();
            assert!(world.is_alive(chick), "its id is real at once");
        }
    }

    let mut world = World::new();
    let eggs = world.spawn_batch((0..10).map(|_| Egg));
    assert!(eggs.iter().all(|&egg| !world.is_alive(egg)));
    assert_eq!(world.len(), 10);
    let mut chicks = world.query::<&Chick>();
    assert_eq!(chicks.on(&mut world).count(), 10);
}

#[test]
fn hooks_that_trigger_themselves_forever_are_stopped() {
    #[derive(Component)]
    #[component(on_add = again)]
    struct Loop;
    fn again(world: &mut DeferredWorld<'_>, _: &[Entity]) {
        world.commands().spawn(Loop);
    }

    let mut world = World::new();
    for _ in 0..2 {
        let result = catch_unwind(AssertUnwindSafe(|| world.spawn(Loop)));
        let message = *result.unwrap_err().downcast::<&str>().unwrap();
        assert!(message.contains("keep triggering"), "{message}");
    }
}

#[test]
fn a_child_attached_while_its_parent_dies_dies_too() {
    #[derive(Component)]
    #[component(on_remove = attach)]
    struct Clingy;
    fn attach(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        world.commands().spawn(ChildOf(entities[0]));
    }

    let mut world = World::new();
    let parent = world.spawn(Clingy);
    world.despawn(parent);
    assert!(world.is_empty());
}

#[test]
fn deep_and_cyclic_hierarchies_are_despawned_without_recursion() {
    let depth = if cfg!(miri) { 100 } else { 200_000 };
    let mut world = World::new();
    let root = world.spawn(());
    let mut last = root;
    for _ in 0..depth {
        last = world.spawn(ChildOf(last));
    }
    world.insert(root, ChildOf(last));
    assert!(world.despawn(last));
    assert!(world.is_empty());
}

#[test]
fn relating_entities_creates_no_tables_per_target() {
    #[derive(Component)]
    struct Payload(#[expect(dead_code, reason = "only stored")] u64);

    let mut world = World::new();
    let parents = world.spawn_batch((0..2000).map(Payload));
    for &parent in &parents {
        world.spawn((Payload(0), ChildOf(parent)));
    }
    // Slices come one per table, so this counts tables.
    let mut children = world.query::<(&Payload, &ChildOf)>();
    assert_eq!(children.on(&mut world).chunks_mut().count(), 1);
}

#[test]
fn a_despawned_handle_stays_dead_forever() {
    let mut world = World::new();
    let old = world.spawn(());
    world.despawn(old);
    let new = world.spawn(());
    assert_ne!(old, new);
    assert!(!world.is_alive(old) && !world.insert(old, ChildOf(new)));
    assert_eq!(Entity::from_bits(new.to_bits()), Some(new));
}

#[test]
fn resources_outlive_entities_and_drop_newest_first() {
    #[derive(Resource)]
    struct Device(Arc<Mutex<Vec<&'static str>>>);
    #[derive(Resource)]
    struct Memory(Arc<Mutex<Vec<&'static str>>>);
    #[derive(Component)]
    struct Mesh(Arc<Mutex<Vec<&'static str>>>);
    macro_rules! logs_drop {
        ($($t:ident),*) => {
            $(impl Drop for $t {
                fn drop(&mut self) {
                    self.0.lock().unwrap().push(stringify!($t));
                }
            })*
        };
    }
    logs_drop!(Device, Memory, Mesh);

    let log = Arc::default();
    let mut world = World::new();
    world.insert_resource(Device(Arc::clone(&log)));
    world.insert_resource(Memory(Arc::clone(&log)));
    world.spawn(Mesh(Arc::clone(&log)));
    // Replacing keeps the place in line.
    world.insert_resource(Device(Arc::clone(&log)));
    assert_eq!(*log.lock().unwrap(), ["Device"]);
    drop(world);
    assert_eq!(*log.lock().unwrap(), ["Device", "Mesh", "Memory", "Device"]);
}
