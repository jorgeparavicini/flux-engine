//! What happens around structural changes: destructors, hooks, relations.

use flux_ecs::{
    Add, Bundle, ChildOf, Commands, Component, DeferredWorld, Discard, Entity, Insert, IntoSystems,
    On, Query, Remove, Res, ResMut, Resource, Schedule, Signal, World,
};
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
    let victim = world.spawn(());
    let result = catch_unwind(AssertUnwindSafe(|| world.spawn((A(1), A(2)))));
    let message = *result.unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("twice"), "{message}");
    assert_eq!(world.len(), 1);
    assert!(!world.has::<A>(victim) && world.insert(victim, A(1)));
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

/// Relations stay in step with their index even if user code panics while a
/// change is under way.
#[test]
fn panics_leave_no_relation_behind() {
    #[derive(Component)]
    struct Bomb(bool);
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(!std::mem::take(&mut self.0), "boom");
        }
    }

    let mut world = World::new();
    let [old, new] = [world.spawn(()), world.spawn(())];
    let bundles = (0..5).map(|n| {
        assert!(n < 3, "out of children");
        ChildOf(old)
    });
    assert!(catch_unwind(AssertUnwindSafe(|| world.spawn_batch(bundles))).is_err());
    let mut children = world.query::<&ChildOf>();
    let count = children.on(&mut world).count();
    assert_eq!(world.sources::<ChildOf>(old).len(), count);

    let child = world.spawn((ChildOf(old), Bomb(true)));
    let replace = || world.insert(child, (ChildOf(new), Bomb(false)));
    assert!(catch_unwind(AssertUnwindSafe(replace)).is_err());
    assert_eq!(world.sources::<ChildOf>(new), [child]);
    world.despawn(old);
    assert!(world.is_alive(child));
}

#[test]
fn a_table_that_cannot_grow_stays_as_it_was() {
    #[derive(Component)]
    struct Small(u8);
    #[derive(Component)]
    struct Big(#[expect(dead_code, reason = "only takes up space")] [u8; 1 << 10]);

    let mut world = World::new();
    let entity = world.spawn((Small(1), Big([0; 1 << 10])));
    for count in [usize::MAX, usize::MAX / 2, usize::MAX >> 4] {
        let reserve = || world.reserve::<(Small, Big)>(count);
        assert!(catch_unwind(AssertUnwindSafe(reserve)).is_err());
    }
    world.spawn_batch((0..20).map(|n| (Small(n), Big([0; 1 << 10]))));
    assert_eq!(world.get::<Small>(entity).unwrap().0, 1);
}

#[test]
fn a_stale_handle_has_no_components() {
    #[derive(Component)]
    #[component(sparse)]
    struct Marker;

    let mut world = World::new();
    let old = world.spawn(());
    world.despawn(old);
    let new = world.spawn(Marker);
    assert_eq!(world.components(new).count(), 1);
    assert_eq!(world.components(old).count(), 0);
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
    assert_eq!(world.components(entity).count(), 3);
}

/// What the hooks of [`Watched`] saw.
#[derive(Resource, Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[derive(Component)]
#[component(on_add = added, on_insert = inserted, on_discard = discarded, on_remove = removed)]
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

fn inserted(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
    note(world, "insert", entities);
}

fn discarded(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
    note(world, "discard", entities);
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
    assert_eq!(seen.take(), ["add [1]", "insert [1]"]);
    world.spawn_batch([Watched(2), Watched(3)]);
    assert_eq!(seen.take(), ["add [2, 3]", "insert [2, 3]"]);
    world.insert(one, Watched(4));
    assert_eq!(seen.take(), ["discard [1]", "insert [4]"]);
    world.insert(one, Companion(8));
    assert_eq!(seen.take(), [""; 0]);
    assert_eq!(world.take::<Watched>(one).unwrap().0, 4);
    assert_eq!(seen.take(), ["discard [4]", "remove [4]"]);
    world.remove::<Watched>(one);
    assert_eq!(seen.take(), [""; 0]);
    world.insert(one, Watched(5));
    assert_eq!(world.get(one), Some(&Companion(7)));
    assert_eq!(seen.take(), ["add [5]", "insert [5]"]);
    world.despawn(one);
    assert_eq!(seen.take(), ["discard [5]", "remove [5]"]);
}

#[test]
fn observers_react_to_components_that_know_nothing_of_them() {
    #[derive(Component)]
    struct Door;
    #[derive(Component)]
    #[component(sparse)]
    struct Open;
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Opened(u32);

    let mut world = World::new();
    world.insert_resource(Opened::default());
    // Tables and bundles exist before the observers do.
    let door = world.spawn((Door, Open));
    let mut draught = world.query::<&Companion>();

    world.observe(|on: On<Add, Open>, mut opened: ResMut<Opened>| {
        opened.0 += u32::try_from(on.entities().len()).unwrap();
    });
    world.observe(
        |on: On<Remove, Open>, doors: Query<&Door>, mut commands: Commands| {
            assert!(doors.contains(on.entities()[0]), "it is still there");
            commands.spawn(Companion(1));
        },
    );
    world.insert(door, Open);
    assert_eq!(world.resource(), Some(&Opened(0)), "it was open already");
    world.remove::<Open>(door);
    world.insert(door, Open);
    world.spawn_batch((0..3).map(|_| (Door, Open)));
    assert_eq!(world.resource(), Some(&Opened(4)));
    assert_eq!(draught.on(&mut world).count(), 1);
    world.despawn(door);
    assert_eq!(draught.on(&mut world).count(), 2);
}

#[derive(PartialEq, Debug)]
struct Hit(u32);
impl Signal for Hit {}
#[derive(Component, PartialEq, Debug)]
struct Health(u32);

#[test]
fn signals_reach_those_who_observe_them() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Heard(Vec<(Option<Entity>, u32)>);
    let mut world = World::new();
    world.insert_resource(Heard::default());
    let (tree, stone) = (world.spawn(Health(10)), world.spawn(Health(10)));

    let everywhere = world.observe(|on: On<Hit>, mut heard: ResMut<Heard>| {
        heard.0.push((on.target(), on.signal().0));
    });
    let at_tree = world
        .observe_at(
            tree,
            |on: On<Hit>, mut healths: Query<&mut Health>, mut commands: Commands| {
                let health = healths.get_mut(on.entities()[0]).unwrap();
                health.0 = health.0.saturating_sub(on.signal().0);
                if health.0 == 0 {
                    commands.entity(on.entities()[0]).despawn();
                }
            },
        )
        .unwrap();

    assert!(world.signal_at(tree, Hit(3)) && world.signal_at(stone, Hit(4)));
    world.signal(Hit(5));
    assert_eq!(world.get(tree), Some(&Health(7)));
    assert_eq!(world.get(stone), Some(&Health(10)), "nobody watches it");
    let heard = [(Some(tree), 3), (Some(stone), 4), (None, 5)];
    assert_eq!(world.resource::<Heard>().unwrap().0, heard);

    assert!(world.unobserve(everywhere) && !world.unobserve(everywhere));
    world
        .run_system(move |mut commands: Commands| commands.entity(tree).signal(Hit(7)).id())
        .unwrap();
    assert!(!world.is_alive(tree) && !world.signal_at(tree, Hit(1)));
    assert!(!world.unobserve(at_tree), "it went with the tree");
    assert_eq!(world.resource::<Heard>().unwrap().0.len(), 3);
    assert_eq!(world.observe_at(tree, |_: On<Hit>| {}), None);
}

#[test]
fn an_entity_can_be_observed_by_itself() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Lost(u32);
    let mut world = World::new();
    world.insert_resource(Lost::default());
    let entities = world.spawn_batch((0..3).map(Health));
    let on_loss = |_: On<Remove, Health>, mut lost: ResMut<Lost>| lost.0 += 1;
    world.observe_at(entities[1], on_loss).unwrap();
    world.remove::<Health>(entities[0]);
    assert_eq!(world.resource(), Some(&Lost(0)));
    world.despawn(entities[1]);
    // Whoever gets its place in storage is somebody else.
    let next = world.spawn(Health(0));
    world.despawn(next);
    assert_eq!(world.resource(), Some(&Lost(1)));
}

#[test]
fn a_failing_observer_is_reported_by_the_schedule_and_stays() {
    #[derive(Resource)]
    struct Missing;

    let mut world = World::new();
    world.observe(|_: On<Add, Health>, _: Res<Missing>| {});
    world.observe(|on: On<Add, Health>| -> Result<(), &str> {
        if on.entities().len() > 1 {
            Err("too many")
        } else {
            Ok(())
        }
    });
    let mut schedule = Schedule::new();
    schedule.add(|world: &mut World| {
        world.spawn_batch((0..2).map(Health));
    });
    for _ in 0..2 {
        let error = schedule.run(&mut world).unwrap_err();
        assert_eq!(error.failures.len(), 2, "{error}");
        assert!(error.failures[1].to_string().contains("too many"));
    }
    // Without a schedule there is nobody to tell.
    let spawn = AssertUnwindSafe(|| world.spawn(Health(0)));
    assert!(catch_unwind(spawn).is_err());
    world.insert_resource(Missing);
    world.spawn(Health(0));
}

#[test]
fn a_panicking_reaction_leaves_nothing_behind() {
    #[derive(Resource, Default)]
    struct Leaked(Option<Entity>);
    #[derive(Component)]
    #[component(on_add = spawn_more)]
    struct Fragile;
    fn spawn_more(world: &mut DeferredWorld<'_>, _: &[Entity]) {
        let mut commands = world.commands();
        commands.queue(|_| panic!("boom"));
        commands.spawn(Health(1));
    }

    let mut world = World::new();
    world.insert_resource(Leaked::default());
    let result = catch_unwind(AssertUnwindSafe(|| world.spawn(Fragile)));
    assert!(result.is_err());
    assert_eq!(
        world.len(),
        1,
        "only what was asked for, not what the hook spawned"
    );

    world.observe(
        |_: On<Add, Health>, mut commands: Commands, mut leaked: ResMut<Leaked>| {
            if leaked.0.is_none() {
                leaked.0 = Some(commands.spawn(()).id());
                panic!("boom");
            }
        },
    );
    let result = catch_unwind(AssertUnwindSafe(|| world.spawn(Health(1))));
    assert!(result.is_err());
    let leaked = world.resource::<Leaked>().unwrap().0.unwrap();
    assert!(!world.is_alive(leaked));
    for _ in 0..3 {
        assert_ne!(world.spawn(()), leaked, "the id is used up");
    }
    let count = world.len();
    world.spawn(Health(1));
    assert_eq!(
        world.len(),
        count + 1,
        "the observer is still there, and content"
    );
}

#[test]
fn a_replaced_value_that_panics_does_not_keep_others_from_hearing() {
    #[derive(Component)]
    struct Bomb(bool);
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(!self.0, "boom");
        }
    }
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Heard(i32);

    let mut world = World::new();
    world.insert_resource(Heard::default());
    world.observe(|_: On<Insert, Bomb>, mut heard: ResMut<Heard>| heard.0 += 1);
    world.observe(|_: On<Discard, Bomb>, mut heard: ResMut<Heard>| heard.0 -= 1);
    let entity = world.spawn(Bomb(true));
    let result = catch_unwind(AssertUnwindSafe(|| world.insert(entity, Bomb(false))));
    assert!(result.is_err());
    assert_eq!(
        world.resource(),
        Some(&Heard(1)),
        "one value, one insertion"
    );
}

#[test]
fn many_short_reactions_are_no_endless_loop() {
    #[derive(Component)]
    #[component(on_add = add_health)]
    struct Unit;
    fn add_health(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        for &entity in entities {
            world.commands().entity(entity).insert(Health(1));
        }
    }
    let count = if cfg!(miri) { 100 } else { 1_100_000 };
    let mut world = World::new();
    world.spawn_batch((0..count).map(|_| Unit));
    let mut healths = world.query::<&Health>();
    assert_eq!(healths.on(&mut world).count(), count);
}

#[test]
fn long_chains_of_reactions_are_fine() {
    /// Despawning a segment despawns the next.
    #[derive(Component)]
    #[component(on_remove = follow)]
    struct Segment(Option<Entity>);
    fn follow(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        if let Some(next) = world.get::<Segment>(entities[0]).unwrap().0 {
            world.commands().entity(next).despawn();
        }
    }

    let mut world = World::new();
    let mut head = None;
    for _ in 0..if cfg!(miri) { 200 } else { 100_000 } {
        head = Some(world.spawn(Segment(head)));
    }
    world.despawn(head.unwrap());
    assert!(world.is_empty());
}

#[test]
fn what_follows_from_a_command_comes_before_the_next_command() {
    #[derive(Component)]
    #[component(on_add = default_health)]
    struct Unit;
    fn default_health(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        world.commands().entity(entities[0]).insert(Health(100));
    }

    let mut world = World::new();
    let spawn = |mut commands: Commands| commands.spawn(Unit).insert(Health(50)).id();
    let unit = world.run_system(spawn).unwrap();
    assert_eq!(world.get(unit), Some(&Health(50)));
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
#[cfg_attr(miri, ignore = "runs a million reactions")]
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

#[test]
fn required_components_come_along_in_one_step() {
    #[derive(Component, Default, PartialEq, Debug)]
    struct Speed(u32);
    #[derive(Component, PartialEq, Debug)]
    #[component(sparse, requires(Speed = Speed(1)))]
    struct Awake(String);
    // They may require each other.
    #[derive(Component, Default)]
    #[component(requires(Enemy))]
    struct Brain;
    #[derive(Component, Default)]
    #[component(
        on_add = sees_all,
        requires(Brain, Speed = Speed(7), Health = Health(100), Awake = Awake("yes".into()))
    )]
    struct Enemy;
    fn sees_all(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        for &entity in entities {
            assert!(world.has::<Brain>(entity) && world.has::<Awake>(entity));
        }
    }
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Added(usize);

    let mut world = World::new();
    world.insert_resource(Added::default());
    world.observe(|on: On<Add, Awake>, mut added: ResMut<Added>| {
        added.0 += on.entities().len();
    });
    let boss = world.spawn((Health(900), Enemy));
    assert_eq!(world.get(boss), Some(&Health(900)), "what is given wins");
    assert_eq!(world.get(boss), Some(&Speed(7)), "the closest wins");
    assert_eq!(world.get(boss), Some(&Awake("yes".into())));

    let convert = world.spawn((Speed(3), Awake("no".into())));
    world.insert(convert, Brain);
    assert_eq!(world.get(convert), Some(&Speed(3)), "what is there stays");
    assert_eq!(world.get(convert), Some(&Awake("no".into())));
    assert!(world.has::<Enemy>(convert) && world.has::<Health>(convert));

    let crowd = world.spawn_batch((0..3).map(|_| Enemy));
    assert_eq!(world.components(crowd[2]).count(), 5);
    assert_eq!(world.resource(), Some(&Added(5)));

    // They are on their own afterwards.
    world.remove::<Enemy>(boss);
    assert!(world.has::<Brain>(boss) && !world.has::<Enemy>(boss));
}

#[test]
fn a_required_component_that_cannot_be_made_changes_nothing() {
    static MADE: AtomicIsize = AtomicIsize::new(0);
    #[derive(Component)]
    struct First(#[expect(dead_code, reason = "owns memory")] Box<u8>);
    impl Drop for First {
        fn drop(&mut self) {
            MADE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    #[derive(Component)]
    struct Second;
    #[derive(Component)]
    #[component(requires(First = first(), Second = panic!("boom")))]
    struct Needy(#[expect(dead_code, reason = "owns memory")] Box<u8>);
    fn first() -> First {
        MADE.fetch_add(1, Ordering::Relaxed);
        First(Box::new(1))
    }

    let mut world = World::new();
    let entity = world.spawn(Health(1));
    let insert = AssertUnwindSafe(|| world.insert(entity, Needy(Box::new(1))));
    assert!(catch_unwind(insert).is_err());
    let spawn = AssertUnwindSafe(|| world.spawn(Needy(Box::new(1))));
    assert!(catch_unwind(spawn).is_err());
    assert_eq!(MADE.load(Ordering::Relaxed), 0);
    assert_eq!((world.len(), world.components(entity).count()), (1, 1));
    world.insert(entity, Second);
    world.insert(entity, Needy(Box::new(1)));
    assert!(
        world.has::<First>(entity),
        "nothing has to be made up for `Second`"
    );
}

#[test]
fn a_batch_that_panics_halfway_is_complete_up_to_there() {
    static MADE: AtomicIsize = AtomicIsize::new(0);
    #[derive(Component)]
    struct Second;
    #[derive(Component)]
    #[component(requires(Second = second()))]
    struct Needy;
    fn second() -> Second {
        assert!(MADE.fetch_add(1, Ordering::Relaxed) < 2, "boom");
        Second
    }
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Added(usize);

    let mut world = World::new();
    world.insert_resource(Added::default());
    world.observe(|on: On<Add, Needy>, mut added: ResMut<Added>| added.0 += on.entities().len());
    let parent = world.spawn(());
    let batch = AssertUnwindSafe(|| {
        world.spawn_batch((0..5).map(|_| (Needy, ChildOf(parent))));
    });
    assert!(catch_unwind(batch).is_err());
    assert_eq!(world.sources::<ChildOf>(parent).len(), 2);
    assert_eq!(world.resource(), Some(&Added(2)));
    world.despawn(parent);
    assert!(world.is_empty());
}

#[test]
fn nothing_is_announced_if_a_requirement_cannot_be_made() {
    #[derive(Component)]
    #[component(requires(Never = panic!("boom")))]
    struct Needy;
    #[derive(Component)]
    struct Never;
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Discarded(u32);

    let mut world = World::new();
    world.insert_resource(Discarded::default());
    world.observe(|_: On<Discard, Health>, mut count: ResMut<Discarded>| count.0 += 1);
    let entity = world.spawn(Health(1));
    let insert = AssertUnwindSafe(|| world.insert(entity, (Health(2), Needy)));
    assert!(catch_unwind(insert).is_err());
    assert_eq!(world.resource(), Some(&Discarded(0)));
    assert_eq!(world.get(entity), Some(&Health(1)));
}

#[test]
fn sources_go_before_their_targets_across_relations() {
    #[derive(Component)]
    #[component(relation = despawn, on_remove = target_is_alive)]
    struct Guards(Entity);
    fn target_is_alive(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        let target = world.get::<Guards>(entities[0]).unwrap().0;
        assert!(world.is_alive(target));
    }
    let mut world = World::new();
    let root = world.spawn(());
    let guard = world.spawn(ChildOf(root));
    let king = world.spawn(ChildOf(root));
    world.insert(guard, Guards(king));
    world.despawn(root);
    assert!(world.is_empty());
}

#[test]
fn a_dying_entity_lets_go_of_what_dies_before_it() {
    #[derive(Component)]
    #[component(relation, on_remove = target_is_alive)]
    struct Likes(Entity);
    fn target_is_alive(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        let target = world.get::<Likes>(entities[0]).unwrap().0;
        assert!(world.is_alive(target));
        world.resource_mut::<Partings>().unwrap().0 += 1;
    }
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Partings(u32);

    for reversed in [false, true] {
        let mut world = World::new();
        world.insert_resource(Partings::default());
        let root = world.spawn(());
        let mut pair = [(); 2].map(|()| world.spawn(ChildOf(root)));
        if reversed {
            pair.reverse();
        }
        world.insert(pair[0], Likes(pair[1]));
        world.despawn(root);
        assert!(world.is_empty());
        assert_eq!(world.resource(), Some(&Partings(1)));
    }
}

#[test]
fn what_nobody_observes_any_more_costs_nothing() {
    #[derive(Component)]
    #[component(on_add = count)]
    struct Hooked;
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Count(u32);
    fn count(world: &mut DeferredWorld<'_>, _: &[Entity]) {
        world.resource_mut::<Count>().unwrap().0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Count::default());
    let twice = [(); 2]
        .map(|()| world.observe(|_: On<Add, Hooked>, mut count: ResMut<Count>| count.0 += 10));
    world.spawn(Hooked);
    assert_eq!(world.resource(), Some(&Count(21)));
    world.unobserve(twice[0]);
    world.spawn(Hooked);
    assert_eq!(world.resource(), Some(&Count(32)));
    world.unobserve(twice[1]);
    world.spawn(Hooked);
    assert_eq!(world.resource(), Some(&Count(33)), "the hook stays");
}

#[test]
fn an_observer_can_be_attached_by_command_and_remove_itself() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Hits(u32);
    let mut world = World::new();
    world.insert_resource(Hits::default());
    let target = world
        .run_system(|mut commands: Commands| {
            let once = |on: On<Hit>, mut hits: ResMut<Hits>, mut commands: Commands| {
                hits.0 += 1;
                commands.unobserve(on.observer());
            };
            commands.spawn(()).observe(once).id()
        })
        .unwrap();
    world.signal_at(target, Hit(1));
    world.signal_at(target, Hit(1));
    assert_eq!(world.resource(), Some(&Hits(1)));
}

#[test]
fn a_lent_resource_comes_back() {
    #[derive(Resource, PartialEq, Debug)]
    struct Map(u32);
    let mut world = World::new();
    assert_eq!(world.resource_scope::<Map, _>(|_, _| ()), None);
    world.insert_resource(Map(1));
    let result = world.resource_scope::<Map, _>(|world, mut map| {
        map.0 += 1;
        assert!(world.resource::<Map>().is_none());
        world.insert_resource(Map(9));
        map.0
    });
    assert_eq!((result, world.resource()), (Some(2), Some(&Map(2))));
    let scope = AssertUnwindSafe(|| world.resource_scope::<Map, ()>(|_, _| panic!("boom")));
    assert!(catch_unwind(scope).is_err());
    assert_eq!(world.remove_resource(), Some(Map(2)));
}

#[test]
fn batches_of_any_size_fill_gaps_and_grow_tables() {
    #[derive(Component)]
    struct Number(u32);
    #[derive(Component)]
    struct Kept(#[expect(dead_code, reason = "counts itself")] Counted);
    let alive = Arc::new(AtomicIsize::new(0));
    let mut world = World::new();
    let mut expected = Vec::new();
    let sizes = if cfg!(miri) {
        vec![1, 30, 300]
    } else {
        vec![1, 30, 300, 5000, 7]
    };
    for (round, size) in sizes.into_iter().enumerate() {
        let numbers = (0..size).map(|n| n + 10_000 * u32::try_from(round).unwrap());
        // An iterator that does not say how long it is makes the table grow
        // halfway through.
        let bundles = numbers.clone().filter(|_| true);
        let entities =
            world.spawn_batch(bundles.map(|n| (Number(n), Kept(Counted::new(&alive, false)))));
        expected.extend(entities.into_iter().zip(numbers));
        // Leaves gaps among the ids for the next round.
        for (entity, _) in expected.extract_if(.., |(_, n)| n.is_multiple_of(3)) {
            world.despawn(entity);
        }
    }
    let mut all = world.query::<(Entity, &Number)>();
    let mut found: Vec<_> = all
        .on(&mut world)
        .iter()
        .map(|(entity, n)| (entity, n.0))
        .collect();
    found.sort_unstable();
    expected.sort_unstable();
    assert_eq!(found, expected);
    for &(entity, n) in &expected {
        assert_eq!(world.get::<Number>(entity).unwrap().0, n);
    }
    assert_eq!(
        alive.load(Ordering::Relaxed),
        isize::try_from(expected.len()).unwrap()
    );
}

#[test]
fn a_lent_resource_keeps_its_place_in_line_and_its_changes_are_seen() {
    #[derive(Resource)]
    struct Device(Arc<Mutex<Vec<&'static str>>>, bool);
    #[derive(Resource)]
    struct Buffer(Arc<Mutex<Vec<&'static str>>>);
    #[derive(Resource)]
    struct Extra(Arc<Mutex<Vec<&'static str>>>);
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Seen(u32);
    macro_rules! logs_drop {
        ($($t:ident),*) => {
            $(impl Drop for $t {
                fn drop(&mut self) {
                    self.0.lock().unwrap().push(stringify!($t));
                }
            })*
        };
    }
    logs_drop!(Device, Buffer, Extra);

    for removes in [false, true] {
        let log = Arc::default();
        let mut world = World::new();
        world.insert_resource(Device(Arc::clone(&log), false));
        world.insert_resource(Buffer(Arc::clone(&log)));
        world.resource_scope::<Device, _>(|world, _| {
            world.insert_resource(Device(Arc::clone(&log), false));
            world.insert_resource(Extra(Arc::clone(&log)));
            if removes {
                world.remove_resource::<Device>();
            }
        });
        log.lock().unwrap().clear();
        drop(world);
        assert_eq!(*log.lock().unwrap(), ["Extra", "Buffer", "Device"]);
    }

    let mut world = World::new();
    world.insert_resource(Seen::default());
    world.insert_resource(Device(Arc::default(), false));
    let mut schedule = Schedule::new();
    let look = |mut seen: ResMut<Seen>| seen.0 += 1;
    schedule.add(look.run_if(flux_ecs::condition::resource_changed::<Device>));
    schedule.run(&mut world).unwrap();
    world.resource_scope::<Device, _>(|world, mut device| {
        schedule.run(world).unwrap();
        device.1 = true;
    });
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Seen(2)));
}

#[test]
fn a_world_can_start_over() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Gone(usize);
    let mut world = World::new();
    world.insert_resource(Gone::default());
    world.observe(|on: On<Remove, Health>, mut gone: ResMut<Gone>| gone.0 += on.entities().len());
    let parent = world.spawn(());
    world.spawn_batch((0..3).map(|n| (Health(n), ChildOf(parent))));
    world.spawn(Health(9));
    world.despawn_all();
    assert!(world.is_empty());
    assert_eq!(world.resource(), Some(&Gone(4)));
    assert_eq!(format!("{:?}", world.debug(parent)), "0v1 (dead)");
}

#[test]
fn an_entity_prints_what_it_has() {
    #[derive(Component, Debug)]
    #[component(debug)]
    struct Name(#[expect(dead_code, reason = "printed")] &'static str);
    #[derive(Component, Debug)]
    #[component(debug, sparse)]
    struct Asleep;
    let mut world = World::new();
    let entity = world.spawn((Name("Ada"), Health(1), Asleep));
    let text = format!("{:?}", world.debug(entity));
    assert!(
        text.contains(r#"Name("Ada")"#) && text.contains("Asleep"),
        "{text}"
    );
    assert!(
        text.contains("::Health") && !text.contains("Health(1)"),
        "{text}"
    );
}

/// An entity remembers its sparse sets in fewer bits than there are sets here.
#[test]
fn an_entity_leaves_all_of_many_sparse_sets() {
    #[derive(Component)]
    #[component(sparse)]
    struct Charge<const N: usize>(usize);
    macro_rules! with_each {
        ($run:ident: $($n:literal)*) => { $($run!($n);)* };
        ($run:ident) => {
            with_each!($run: 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25
                26 27 28 29 30 31 32 33 34 35 36 37 38 39)
        };
    }
    let mut world = World::new();
    let entities = world.spawn_batch((0..3).map(Health));
    macro_rules! insert {
        ($n:literal) => {
            world.insert(entities[$n % 3], Charge::<$n>($n));
        };
    }
    with_each!(insert);
    let count = |world: &World| world.components(entities[1]).count();
    assert_eq!(count(&world), 14);
    world.despawn(entities[0]);
    macro_rules! check {
        ($n:literal) => {
            let left = world.query::<&Charge<$n>>().on(&mut world).count();
            assert_eq!(left, usize::from($n % 3 != 0));
            let charge = world.get::<Charge<$n>>(entities[$n % 3]);
            assert_eq!(charge.map(|charge| charge.0), ($n % 3 != 0).then_some($n));
        };
    }
    with_each!(check);
}

#[test]
fn a_relation_prints_its_target() {
    let mut world = World::new();
    let parent = world.spawn(());
    let child = world.spawn(ChildOf(parent));
    let text = format!("{:?}", world.debug(child));
    assert!(text.contains(&format!("ChildOf({parent:?})")), "{text}");
}

/// What was inserted is on its way out of the call while the value it became is
/// freed.
#[test]
fn a_hook_may_replace_what_was_just_inserted() {
    #[derive(Component)]
    #[component(on_insert = renew)]
    struct Boxed(Box<u32>);
    fn renew(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        for &entity in entities {
            let boxed = world.get_mut::<Boxed>(entity).unwrap();
            let next = Box::new(*boxed.0 + 1);
            drop(std::mem::replace(&mut boxed.0, next));
        }
    }
    let mut world = World::new();
    let entity = world.spawn(Boxed(Box::new(1)));
    world.insert(entity, Boxed(Box::new(5)));
    assert_eq!(*world.get::<Boxed>(entity).unwrap().0, 6);
}

/// Cleaning up after a panic goes on past the next, and tells about the first.
#[test]
fn a_second_panic_leaves_nobody_behind() {
    static BUILT: Mutex<Vec<Entity>> = Mutex::new(Vec::new());
    #[derive(Component)]
    #[component(on_remove = protest)]
    struct Guarded;
    fn protest(_: &mut DeferredWorld<'_>, _: &[Entity]) {
        panic!("second");
    }
    fn build(mut late: Commands, mut early: Commands) {
        early.queue(|_| panic!("first"));
        let parent = early.spawn(Health(1)).id();
        let sibling = early.spawn(Health(2)).id();
        let child = late.spawn((Guarded, ChildOf(parent))).id();
        BUILT.lock().unwrap().extend([parent, sibling, child]);
    }
    let mut world = World::new();
    let run = AssertUnwindSafe(|| world.run_system(build).unwrap());
    let panic = catch_unwind(run).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"first"));
    let built = BUILT.lock().unwrap().clone();
    assert_eq!(built.len(), 3);
    for &entity in &built {
        assert!(!world.is_alive(entity), "{entity:?} is left");
    }
    assert!(world.is_empty());
}

/// Whatever is to be destroyed is, although hooks, observers and destructors
/// panic on the way.
#[test]
fn despawning_goes_through_with_it() {
    #[derive(Component)]
    struct Armor(#[expect(dead_code, reason = "a value to lose")] u32);
    #[derive(Resource, Default)]
    struct Told(u32);
    #[derive(Component)]
    #[component(on_remove = protest)]
    struct Guarded;
    fn protest(_: &mut DeferredWorld<'_>, entities: &[Entity]) {
        panic!("hook of {:?}", entities[0]);
    }
    #[derive(Component)]
    struct Explosive;
    impl Drop for Explosive {
        fn drop(&mut self) {
            assert!(std::thread::panicking(), "destructor");
        }
    }
    #[derive(Component)]
    #[component(relation, on_remove = protest)]
    struct Likes(Entity);
    let build = |world: &mut World| {
        let root = world.spawn(Health(1));
        let first = world.spawn((Guarded, Armor(1), ChildOf(root)));
        let second = world.spawn((Explosive, ChildOf(root)));
        let below = world.spawn((Guarded, ChildOf(second)));
        let friend = world.spawn((Health(2), Likes(root)));
        world.observe_at(first, |on: On<Remove, Armor>, mut told: ResMut<Told>| {
            told.0 += 1;
            assert!(on.entities().is_empty(), "observer");
        });
        world.observe_at(first, |_: On<Remove, Armor>, mut told: ResMut<Told>| {
            told.0 += 1;
        });
        ([root, first, second, below], friend)
    };
    let mut world = World::new();
    world.init_resource::<Told>();
    let (doomed, friend) = build(&mut world);
    catch_unwind(AssertUnwindSafe(|| world.despawn(doomed[0]))).unwrap_err();
    assert!(doomed.iter().all(|&entity| !world.is_alive(entity)));
    assert_eq!(world.entities().collect::<Vec<_>>(), [friend]);
    assert!(!world.has::<Likes>(friend) && world.sources::<Likes>(doomed[0]).is_empty());
    assert_eq!(world.resource::<Told>().unwrap().0, 2, "both are told");
    // And everything still works.
    build(&mut world);
    catch_unwind(AssertUnwindSafe(|| world.despawn_all())).unwrap_err();
    assert_eq!(world.resource::<Told>().unwrap().0, 4);
    assert!(world.is_empty());
    let root = world.spawn(Health(1));
    let child = world.spawn(ChildOf(root));
    assert!(world.despawn(root) && !world.is_alive(child));
}

#[test]
fn an_immutable_component_is_only_replaced() {
    #[derive(Component, PartialEq, Debug)]
    #[component(immutable, on_insert = count, on_discard = count)]
    struct Key(u32);
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Calls(u32);
    fn count(world: &mut DeferredWorld<'_>, _: &[Entity]) {
        world.resource_mut::<Calls>().unwrap().0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Calls::default());
    let entity = world.spawn(Key(1));
    world.insert(entity, Key(2));
    assert_eq!(world.get(entity), Some(&Key(2)));
    assert_eq!(world.resource(), Some(&Calls(3)));
}

#[test]
fn what_an_observer_holds_is_dropped_when_its_entity_is_gone() {
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(std::thread::panicking(), "dropped");
        }
    }
    struct Ping;
    impl Signal for Ping {}
    let mut world = World::new();
    let entity = world.spawn(Health(1));
    let bomb = Bomb;
    world.observe_at(entity, move |_: On<Ping>| {
        let _ = &bomb;
    });
    catch_unwind(AssertUnwindSafe(|| world.despawn(entity))).unwrap_err();
    assert!(!world.is_alive(entity) && world.is_empty());
}

/// Hooks come in pairs around every value, whoever else panics.
#[test]
fn a_panicking_hook_keeps_nothing_from_happening() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Listed(usize);
    fn list(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        world.resource_mut::<Listed>().unwrap().0 += entities.len();
    }
    fn unlist(world: &mut DeferredWorld<'_>, entities: &[Entity]) {
        world.resource_mut::<Listed>().unwrap().0 -= entities.len();
    }
    fn protest(_: &mut DeferredWorld<'_>, _: &[Entity]) {
        panic!("protest");
    }
    #[derive(Component)]
    #[component(on_insert = list, on_discard = unlist)]
    struct Before;
    #[derive(Component)]
    #[component(on_add = protest, on_remove = protest)]
    struct Grumpy(#[expect(dead_code, reason = "freed exactly once")] Box<u32>);
    #[derive(Component)]
    #[component(on_insert = list, on_discard = unlist)]
    struct After;
    type All = (Before, Grumpy, After);

    let mut world = World::new();
    world.init_resource::<Listed>();
    let listed = |world: &World| world.resource::<Listed>().unwrap().0;
    let protests = |run: &mut dyn FnMut()| {
        let panic = catch_unwind(AssertUnwindSafe(run)).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"protest"));
    };
    let entity = world.spawn(());
    let grumpy = || Grumpy(Box::new(1));
    protests(&mut || {
        world.insert(entity, (Before, grumpy(), After));
    });
    assert!(world.has::<Before>(entity) && world.has::<Grumpy>(entity));
    assert_eq!((world.has::<After>(entity), listed(&world)), (true, 2));
    // Nobody protests against a replacement.
    assert!(world.insert(entity, (Before, grumpy(), After)));
    assert_eq!(listed(&world), 2);
    protests(&mut || {
        world.remove::<All>(entity);
    });
    assert_eq!((world.components(entity).count(), listed(&world)), (0, 0));
    protests(&mut || {
        world.insert(entity, grumpy());
    });
    protests(&mut || {
        world.take::<Grumpy>(entity);
    });
    assert!(!world.has::<Grumpy>(entity));
    protests(&mut || {
        world.spawn_batch((0..3).map(|_| (Before, grumpy(), After)));
    });
    assert_eq!((world.len(), listed(&world)), (4, 6));
    protests(&mut || world.despawn_all());
    assert_eq!((world.len(), listed(&world)), (0, 0));
}

/// Pointing at a dead entity is as if it had died just after, even if something
/// panics in between.
#[test]
fn a_panic_leaves_no_relation_to_the_dead() {
    #[derive(Component)]
    struct Bullet;
    #[derive(Component)]
    #[component(relation)]
    struct AimedAt(Entity);
    #[derive(Resource)]
    struct Runs(u32);
    let mut world = World::new();
    let ship = world.spawn(());
    world.despawn(ship);
    let gun = world.spawn(());
    world.observe(|_: On<Add, Bullet>, runs: ResMut<Runs>| assert!(runs.0 == 0, "jammed"));
    world.insert_resource(Runs(1));
    for _ in 0..2 {
        let fire = AssertUnwindSafe(|| {
            world.spawn((Bullet, ChildOf(ship)));
        });
        catch_unwind(fire).unwrap_err();
        assert_eq!(world.entities().collect::<Vec<_>>(), [gun]);
        let aim = AssertUnwindSafe(|| world.insert(gun, (Bullet, AimedAt(ship))));
        catch_unwind(aim).unwrap_err();
        assert!(world.has::<Bullet>(gun) && !world.has::<AimedAt>(gun));
        assert_eq!(world.sources::<AimedAt>(ship), []);
        world.remove::<Bullet>(gun);
    }
}

/// A relation is asked for its target once, and before anything changes.
#[test]
fn a_relation_that_does_not_answer_changes_nothing() {
    use flux_ecs::__private::RelationKind;
    use flux_ecs::{Immutable, OnTargetDespawn, Relation};
    struct Fussy(Option<Entity>);
    impl Component for Fussy {
        const RELATION: Option<RelationKind> = Some(RelationKind::of::<Self>());
        type Writes = Immutable;
    }
    impl Relation for Fussy {
        const ON_TARGET_DESPAWN: OnTargetDespawn = OnTargetDespawn::Despawn;
        fn target(&self) -> Entity {
            self.0.expect("no target")
        }
    }
    let mut world = World::new();
    let target = world.spawn(());
    let source = world.spawn(Fussy(Some(target)));
    catch_unwind(AssertUnwindSafe(|| world.insert(source, Fussy(None)))).unwrap_err();
    catch_unwind(AssertUnwindSafe(|| world.spawn(Fussy(None)))).unwrap_err();
    let mixed = [Some(target), None].map(Fussy);
    catch_unwind(AssertUnwindSafe(|| world.spawn_batch(mixed))).unwrap_err();
    // What the batch yielded before is there.
    assert_eq!(world.len(), 3);
    assert_eq!(world.sources::<Fussy>(target).len(), 2);
    world.despawn(target);
    assert!(world.is_empty());
}

/// Within a command, whoever calls an operation learns of its panic as anywhere
/// else, and may deal with it.
#[test]
fn an_operation_within_a_command_panics_where_it_is_called() {
    #[derive(Component)]
    #[component(on_remove = protest)]
    struct Volatile;
    impl Drop for Volatile {
        fn drop(&mut self) {
            panic!("destructor");
        }
    }
    #[derive(Component)]
    #[component(on_add = protest, on_remove = protest)]
    struct Grumpy;
    fn protest(_: &mut DeferredWorld<'_>, _: &[Entity]) {
        panic!("protest");
    }
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Steps(Vec<&'static str>);
    fn work(mut commands: Commands) {
        commands.queue(|world| {
            let entity = world.spawn(Health(1));
            let caught = catch_unwind(AssertUnwindSafe(|| world.insert(entity, Grumpy)));
            assert!(caught.is_err() && world.has::<Grumpy>(entity));
            // The hook comes first, whatever the destructor does.
            world.insert(entity, Volatile);
            let caught = catch_unwind(AssertUnwindSafe(|| world.remove::<Volatile>(entity)));
            assert_eq!(caught.unwrap_err().downcast_ref::<&str>(), Some(&"protest"));
            assert!(!world.has::<Volatile>(entity));
            let caught = catch_unwind(AssertUnwindSafe(|| world.despawn(entity)));
            assert!(caught.is_err() && !world.is_alive(entity));
            world.resource_mut::<Steps>().unwrap().0.push("dealt with");
        });
        commands.queue(|world| {
            world.spawn(Grumpy);
            world.resource_mut::<Steps>().unwrap().0.push("not reached");
        });
        commands.queue(|world| world.resource_mut::<Steps>().unwrap().0.push("given up"));
    }
    let mut world = World::new();
    world.init_resource::<Steps>();
    let run = AssertUnwindSafe(|| world.run_system(work).unwrap());
    let panic = catch_unwind(run).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"protest"));
    assert_eq!(world.resource(), Some(&Steps(vec!["dealt with"])));
}

/// However many destructors panic, all run, and the process goes on.
#[test]
fn giving_up_commands_gives_up_all_of_them() {
    struct Bomb(&'static str, Arc<AtomicIsize>);
    impl Drop for Bomb {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::Relaxed);
            panic!("{}", self.0);
        }
    }
    let dropped = Arc::new(AtomicIsize::new(0));
    let bomb = |name| Bomb(name, dropped.clone());
    let bombs = Mutex::new(vec![bomb("d"), bomb("c"), bomb("b"), bomb("a")]);
    let fail = move |mut first: Commands, mut second: Commands| {
        let mut bombs = bombs
            .lock()
            .unwrap()
            .drain(..)
            .rev()
            .collect::<Vec<_>>()
            .into_iter();
        for bomb in bombs.by_ref().take(2) {
            first.queue(move |_| drop(bomb));
        }
        for bomb in bombs {
            second.queue(move |_| drop(bomb));
        }
        Err::<(), _>("on purpose")
    };
    let peer = |mut commands: Commands| {
        commands.spawn(Health(1));
    };
    let mut world = World::new();
    let mut schedule = Schedule::new();
    schedule.add((fail, peer)).single_threaded(true);
    let panic = catch_unwind(AssertUnwindSafe(|| schedule.run(&mut world))).unwrap_err();
    assert_eq!(panic.downcast_ref::<String>().unwrap(), "a");
    assert_eq!((dropped.load(Ordering::Relaxed), world.len()), (4, 1));
}

#[test]
fn the_first_of_several_panics_goes_on() {
    #[derive(Component)]
    #[component(on_add = protest)]
    struct Grumpy;
    fn protest(_: &mut DeferredWorld<'_>, _: &[Entity]) {
        panic!("hook");
    }
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("destructor");
        }
    }
    #[derive(Resource)]
    struct Config(#[expect(dead_code, reason = "dropped")] Option<Bomb>);
    let first = |run: &mut dyn FnMut()| -> &'static str {
        let panic = catch_unwind(AssertUnwindSafe(run)).unwrap_err();
        panic.downcast_ref::<&'static str>().unwrap()
    };
    let mut world = World::new();
    let message = first(&mut || {
        let mut left = 2;
        world.spawn_batch(std::iter::from_fn(|| {
            left -= 1;
            assert!(left != 0, "iterator");
            Some(Grumpy)
        }));
    });
    assert_eq!((message, world.len()), ("iterator", 1));
    world.insert_resource(Config(None));
    let message = first(&mut || {
        world.resource_scope::<Config, ()>(|world, _| {
            world.insert_resource(Config(Some(Bomb)));
            panic!("scope");
        });
    });
    assert_eq!(message, "scope");
    let message = first(&mut || {
        let work = |mut commands: Commands| {
            commands.queue(|_| panic!("command"));
            Bomb
        };
        drop(world.run_system(work));
    });
    assert_eq!(message, "command");
}
