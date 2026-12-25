//! Systems and schedules.

use flux_ecs::{
    Added, BoxError, Changed, ChildOf, Commands, Component, Entity, EventReader, EventWriter,
    IntoSystems, Local, MaybeChanged, NonSend, NonSendMut, NonSendResources, Or, ParamSet, Query,
    QueryState, Ref, Res, ResMut, Resource, Schedule, Single, Sources, SystemParam, SystemSet,
    With, Without, World, condition, propagate,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Barrier;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, ThreadId};
use std::time::Duration;

#[derive(Component, Copy, Clone, PartialEq, Debug)]
struct A(u32);
#[derive(Component, Copy, Clone, PartialEq, Debug)]
struct B(u32);
#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(tracked)]
struct T(u32);
#[derive(Component)]
struct Tag;
#[derive(Resource, Default)]
struct Log(Vec<&'static str>);
#[derive(Resource, Default, PartialEq, Debug)]
struct Counter(u32);

fn schedule<M>(systems: impl IntoSystems<M>) -> Schedule {
    let mut schedule = Schedule::new();
    schedule.add(systems);
    schedule
}

fn panic_message(run: impl FnOnce()) -> String {
    let panic = catch_unwind(AssertUnwindSafe(run)).expect_err("should have panicked");
    match panic.downcast::<String>() {
        Ok(message) => *message,
        Err(panic) => (*panic.downcast::<&str>().unwrap()).to_owned(),
    }
}

macro_rules! log {
    ($($name:ident),*) => {
        $(fn $name(mut log: ResMut<Log>) {
            log.0.push(stringify!($name));
        })*
    };
}
log!(one, two, three, four);

fn order<M>(systems: impl IntoSystems<M>) -> Vec<&'static str> {
    let mut world = World::new();
    world.insert_resource(Log::default());
    schedule(systems).run(&mut world).unwrap();
    world.remove_resource::<Log>().unwrap().0
}

#[test]
fn systems_that_conflict_run_in_the_order_added_unless_told_otherwise() {
    #[derive(Debug, PartialEq)]
    struct Late;
    impl SystemSet for Late {}

    assert_eq!(order((one, two, three)), ["one", "two", "three"]);
    assert_eq!(
        order((one.after(three), two, three)),
        ["two", "three", "one"]
    );
    assert_eq!(
        order((one, two, three.before(one))),
        ["two", "three", "one"]
    );
    assert_eq!(
        order(((one, two).in_set(Late), (three, four).before(Late))),
        ["three", "four", "one", "two"]
    );
    assert_eq!(
        order((((three, four), one).chain(), two.before(three))),
        ["four", "two", "three", "one"]
    );
}

#[test]
fn sets_can_be_ordered_before_they_have_members() {
    #[derive(Debug, PartialEq)]
    enum Phase {
        Early,
        Late,
    }
    impl SystemSet for Phase {}

    let mut world = World::new();
    world.insert_resource(Log::default());
    let mut schedule = Schedule::new();
    schedule.order_sets(Phase::Early, Phase::Late);
    schedule
        .add(one.in_set(Phase::Late))
        .add(two.in_set(Phase::Early));
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, ["two", "one"]);
}

#[test]
fn faulty_schedules_are_explained() {
    fn upstream() {}
    fn downstream() {}
    fn aliasing(_: Query<&mut A>, _: Query<&A, With<B>>) {}
    fn writes(_: ResMut<Counter>) -> bool {
        true
    }

    let mut world = World::new();
    world.insert_resource(Log::default());
    let cycle = panic_message(|| {
        let _ = schedule((one.after(two), two.after(one))).run(&mut world);
    });
    assert!(cycle.contains("cycle") && cycle.contains("one"), "{cycle}");
    let cycle = panic_message(|| {
        let looped = (one.after(two), two.after(one).after(upstream));
        let mut schedule = schedule((downstream.after(two), looped, upstream));
        let _ = schedule.run(&mut World::new());
    });
    assert!(!cycle.contains("stream"), "{cycle}");
    assert_eq!(cycle.matches(" -> ").count(), 2, "{cycle}");
    let missing = panic_message(|| {
        let _ = schedule(one.after(two)).run(&mut world);
    });
    assert!(missing.contains("two") && missing.contains("not in the schedule"));

    let conflict = panic_message(|| {
        let _ = schedule(aliasing).run(&mut world);
    });
    assert!(
        conflict.contains("aliasing") && conflict.contains("::A`"),
        "{conflict}"
    );

    let condition = panic_message(|| {
        let _ = schedule(one.run_if(writes)).run(&mut world);
    });
    assert!(condition.contains("may only read"), "{condition}");
}

#[test]
fn filters_settle_conflicts_wherever_the_component_is_kept() {
    #[derive(Component)]
    #[component(sparse)]
    struct Marked;
    #[derive(Component)]
    #[component(sparse)]
    struct Weighed(#[expect(dead_code, reason = "keeps it from being a flag")] u8);

    type Changes<F> = (F, MaybeChanged<A>);
    type Either = Or<(With<Marked>, With<Tag>)>;

    fn by_table(_: Query<&mut A, With<Tag>>, _: Query<&A, Without<Tag>>) {}
    fn by_flag(_: Query<&mut A, With<Marked>>, _: Query<&A, Without<Marked>>) {}
    fn by_set(_: Query<(&mut A, &Weighed)>, _: Query<&mut A, Without<Weighed>>) {}
    // Blocks are shared by entities that only a flag tells apart, but not by
    // those of different tables.
    fn blocks_by_table(_: Query<&mut A, With<Tag>>, _: Query<&A, Changes<Without<Tag>>>) {}
    fn blocks_by_flag(_: Query<&mut A, With<Marked>>, _: Query<&A, Changes<Without<Marked>>>) {}
    fn one_of(_: Query<&mut A, Either>, _: Query<&A, Without<Marked>>) {}

    let mut world = World::new();
    world.run_system(by_table).unwrap();
    world.run_system(by_flag).unwrap();
    world.run_system(by_set).unwrap();

    world.run_system(blocks_by_table).unwrap();
    let message = panic_message(|| world.run_system(blocks_by_flag).unwrap());
    assert!(message.contains("looks at neighbours"), "{message}");
    assert!(message.contains("use `Changed`"), "{message}");
    panic_message(|| world.run_system(one_of).unwrap());
}

/// Entities next to each other, written by two systems at once.
#[test]
fn systems_that_a_flag_keeps_apart_share_tables() {
    #[derive(Component)]
    #[component(sparse)]
    struct Odd;
    #[derive(Component)]
    #[component(tracked)]
    struct Watched(usize);
    fn odd(mut all: Query<(&mut A, &mut Watched), With<Odd>>) {
        for (a, mut watched) in &mut all {
            a.0 += 1;
            watched.0 += 1;
        }
    }
    fn even(mut all: Query<(&mut A, &mut Watched), Without<Odd>>) {
        for (a, mut watched) in &mut all {
            a.0 += 2;
            watched.0 += 2;
        }
    }
    fn look(
        blocks: Query<&A, MaybeChanged<A>>,
        rows: Query<&Watched, Changed<Watched>>,
        mut log: ResMut<Counter>,
    ) {
        assert_eq!((blocks.count(), rows.count()), (300, 300));
        log.0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    let entities = world.spawn_batch((0..300).map(|_| (A(0), Watched(0))));
    for entity in entities.iter().skip(1).step_by(2) {
        world.insert(*entity, Odd);
    }
    // Looks from before, between and after the two.
    let mut schedule = schedule((odd, look, even));
    let runs = if cfg!(miri) { 3 } else { 100 };
    for _ in 0..runs {
        schedule.run(&mut world).unwrap();
    }
    let mut apart = Schedule::new();
    apart.add((odd, even));
    apart.run(&mut world).unwrap();
    assert_eq!(apart.implicit_order(&mut world), []);
    assert_eq!(world.resource::<Counter>().unwrap().0, runs);
    for (n, &entity) in entities.iter().enumerate() {
        let expected = (runs + 1) * if n % 2 == 1 { 1 } else { 2 };
        assert_eq!(world.get::<A>(entity).unwrap().0, expected as _);
        assert_eq!(world.get::<Watched>(entity).unwrap().0, expected as usize);
    }
}

/// A resource system groups share, through a derived parameter.
#[derive(SystemParam)]
struct Bank<'w, 's> {
    accounts: Query<'w, 's, &'static mut A>,
    counter: ResMut<'w, Counter>,
    runs: Local<'s, u32>,
}

#[test]
fn derived_parameters_declare_what_they_contain() {
    static INSIDE: AtomicU32 = AtomicU32::new(0);
    fn enter(mut bank: Bank) {
        assert_eq!(INSIDE.fetch_add(1, Ordering::SeqCst), 0, "ran together");
        thread::sleep(Duration::from_micros(200));
        for account in &mut bank.accounts {
            account.0 += 1;
        }
        bank.counter.0 += 1;
        *bank.runs += 1;
        INSIDE.fetch_sub(1, Ordering::SeqCst);
    }
    fn also_enter(bank: (Bank, Commands)) {
        enter(bank.0);
    }

    let mut world = World::new();
    world.insert_resource(Counter(0));
    let entity = world.spawn(A(0));
    let mut schedule = schedule((enter, also_enter));
    let runs = if cfg!(miri) { 3 } else { 100 };
    for _ in 0..runs {
        schedule.run(&mut world).unwrap();
    }
    assert_eq!(world.get(entity), Some(&A(2 * runs)));
}

#[test]
fn systems_that_do_not_conflict_run_at_the_same_time() {
    static MEETING: Barrier = Barrier::new(2);
    fn left(_: Query<&mut A, With<Tag>>) {
        MEETING.wait();
    }
    fn right(_: Query<&mut A, Without<Tag>>) {
        MEETING.wait();
    }
    let has_pool = rayon_core::current_num_threads() > 1;
    // CI says so where it is all about the pool.
    let expects_pool = std::env::var("FLUX_ECS_EXPECTS_POOL").is_ok_and(|yes| yes == "1");
    assert!(has_pool || !expects_pool, "one thread does not make a pool");
    if has_pool {
        schedule((left, right)).run(&mut World::new()).unwrap();
    }
}

#[test]
fn commands_are_visible_to_whatever_is_ordered_after() {
    fn insert(mut commands: Commands) {
        // Neither of the two takes the id the other was promised.
        commands.insert_resource(Counter(1));
        let parent = commands.spawn(A(1)).id();
        commands.spawn((B(2), ChildOf(parent))).insert(Tag);
    }
    fn check(
        counter: Res<Counter>,
        parent: Single<(Entity, &A)>,
        child: Single<&ChildOf, With<Tag>>,
    ) {
        assert_eq!(*counter, Counter(1));
        assert_eq!(child.0, parent.0);
    }
    for single_threaded in [false, true] {
        let mut world = World::new();
        let mut schedule = schedule((insert, check).chain());
        schedule.single_threaded(single_threaded);
        schedule.run(&mut world).unwrap();
        assert_eq!(world.len(), 2);
    }
}

#[test]
fn a_missing_resource_is_an_error_that_names_it() {
    fn needs(_: Res<Counter>) {}
    fn copes(counter: Option<Res<Counter>>) {
        assert!(counter.is_none());
    }
    let mut world = World::new();
    schedule(copes).run(&mut world).unwrap();
    let error = schedule(needs).run(&mut world).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("needs") && message.contains("Counter"),
        "{message}"
    );
}

#[test]
fn a_failed_system_changes_no_structure_and_misses_nothing() {
    #[derive(Resource, Default)]
    struct Handle(Option<Entity>);

    fn fail_once(
        mut commands: Commands,
        changed: Query<&T, Changed<T>>,
        mut handle: ResMut<Handle>,
        mut runs: Local<u32>,
    ) -> Result<(), BoxError> {
        *runs += 1;
        assert_eq!(changed.count(), usize::from(*runs < 3));
        let entity = commands.spawn(A(*runs)).id();
        if *runs == 1 {
            handle.0 = Some(entity);
            return Err("not today".into());
        }
        Ok(())
    }
    fn later(mut counter: ResMut<Counter>, _: Query<&A>) {
        counter.0 += 1;
    }
    fn much_later(mut runs: Local<u32>, counter: Res<Counter>) {
        *runs += 1;
        assert!(counter.0 > 10, "it ran though its predecessor did not");
    }
    fn unrelated(mut counter: ResMut<Counter>, _: Query<&mut A>) {
        counter.0 += 10;
    }

    let mut world = World::new();
    world.insert_resource(Handle::default());
    world.insert_resource(Counter(0));
    world.spawn(T(0));
    let mut schedule = schedule((fail_once, later).chain());
    schedule.add((much_later.after(later), unrelated));
    let error = schedule.run(&mut world).unwrap_err();
    assert_eq!(error.failures.len(), 1);
    assert!(error.to_string().contains("not today"));
    assert_eq!(world.len(), 1);
    assert_eq!(
        world.resource(),
        Some(&Counter(10)),
        "only what does not depend on it ran"
    );

    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.len(), 3);
    let leaked = world.resource::<Handle>().unwrap().0.unwrap();
    assert!(
        !world.is_alive(leaked),
        "the leaked id names no other entity"
    );
}

#[test]
fn a_panic_waits_for_the_others_and_comes_through() {
    fn explode(mut commands: Commands) {
        commands.spawn(A(1));
        panic!("kaboom");
    }
    fn work(mut values: Query<&mut B>) {
        thread::sleep(Duration::from_millis(5));
        values.iter_mut().for_each(|b| b.0 += 1);
    }
    let mut world = World::new();
    let entity = world.spawn(B(0));
    let mut schedule = schedule((explode, work));
    let message = panic_message(|| {
        let _ = schedule.run(&mut world);
    });
    assert_eq!(message, "kaboom");
    assert_eq!(world.get(entity), Some(&B(1)));
    assert_eq!(world.len(), 1);
}

#[test]
fn conditions_decide_and_a_skipped_system_misses_nothing() {
    fn even(counter: Res<Counter>) -> bool {
        counter.0.is_multiple_of(2)
    }
    fn count(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    fn react(added: Query<&T, Added<T>>, mut log: ResMut<Log>) {
        log.0.extend(added.iter().map(|_| "added"));
    }
    let mut world = World::new();
    world.insert_resource(Counter(1));
    world.insert_resource(Log::default());
    world.spawn(T(0));
    let mut schedule = schedule((react.run_if(even), count).chain());
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, [] as [&str; 0]);
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, ["added"]);
}

#[test]
fn non_send_values_stay_on_the_calling_thread() {
    struct Window(Rc<ThreadId>);
    fn draw(window: NonSend<Window>, _: Query<&A>) {
        assert_eq!(*window.0, thread::current().id());
    }
    fn resize(mut window: NonSendMut<Window>) {
        window.0 = Rc::clone(&window.0);
        assert_eq!(*window.0, thread::current().id());
    }
    fn elsewhere(_: Query<&mut B>) {}

    let mut values = NonSendResources::new();
    values.insert(Window(Rc::new(thread::current().id())));
    let mut world = World::new();
    let mut schedule = schedule((draw, elsewhere, resize));
    for _ in 0..20 {
        schedule.run_with(&mut world, &mut values).unwrap();
    }
    let error = schedule.run(&mut world).unwrap_err();
    assert!(error.to_string().contains("Window"));
}

#[test]
fn events_reach_every_reader_once_even_in_the_first_frame() {
    fn send(mut events: EventWriter<u32>, mut next: Local<u32>) {
        events.send(*next);
        events.send_batch([*next + 1]);
        *next += 2;
    }
    fn receive(mut events: EventReader<u32>, mut expected: Local<u32>) {
        for &event in events.read() {
            assert_eq!(event, *expected);
            *expected += 1;
        }
        assert!(expected.is_multiple_of(2) && *expected > 0);
    }
    fn dawdle(mut events: EventReader<u32>) {
        assert!(events.read().take(1).count() <= 1);
    }
    let mut world = World::new();
    let mut schedule = schedule((send, receive, dawdle));
    for _ in 0..5 {
        schedule.run(&mut world).unwrap();
        world.end_frame();
    }
}

#[test]
fn events_expire_whether_read_or_not() {
    let mut world = World::new();
    world.send_event(1_u8);
    world.end_frame();
    world.send_event(2_u8);
    let mut missed = schedule(
        |mut events: EventReader<u8>, mut counter: ResMut<Counter>, mut runs: Local<u32>| {
            if *runs == 0 {
                assert_eq!(events.read().next(), Some(&1));
            } else {
                assert_eq!(events.read().count(), 0);
                counter.0 = u32::try_from(events.missed()).unwrap();
            }
            *runs += 1;
        },
    );
    world.insert_resource(Counter(0));
    missed.run(&mut world).unwrap();
    let count = |mut events: EventReader<u8>| events.read().copied().collect::<Vec<_>>();
    assert_eq!(world.run_system(count).unwrap(), [1, 2]);
    world.end_frame();
    assert_eq!(world.run_system(count).unwrap(), [2]);
    world.end_frame();
    assert_eq!(world.run_system(count).unwrap(), [0_u8; 0]);
    missed.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(1)));
}

#[test]
fn a_schedule_moved_to_another_world_starts_over() {
    fn count(mut runs: Local<u32>, mut counter: ResMut<Counter>, _: Query<&A>) {
        *runs += 1;
        counter.0 = *runs;
    }
    let mut schedule = schedule(count);
    for _ in 0..2 {
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.spawn(A(0));
        schedule.run(&mut world).unwrap();
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource(), Some(&Counter(2)));
    }
}

#[test]
fn exclusive_systems_run_alone_and_see_everything() {
    fn spawn(mut commands: Commands) {
        commands.spawn(A(1));
    }
    fn alone(world: &mut World) {
        assert_eq!(world.len(), 1);
        world.spawn(A(2));
    }
    fn after(all: Query<&A>) {
        assert_eq!(all.count(), 2);
    }
    schedule((spawn, alone, after))
        .run(&mut World::new())
        .unwrap();
}

#[test]
fn a_replaced_world_is_noticed() {
    fn replace(world: &mut World) {
        *world = World::new();
    }
    let message = panic_message(|| {
        let _ = schedule((replace, one)).run(&mut World::new());
    });
    assert!(message.contains("replaced the world"), "{message}");
}

#[test]
fn implicit_order_is_reported() {
    fn read(_: Query<&A>) {}
    fn write(_: Query<&mut A>) {}
    fn write_after(_: Query<&mut A>) {}
    let mut world = World::new();
    let mut schedule = schedule((write, read, write_after.after(write)));
    let pairs = schedule.implicit_order(&mut world);
    let pairs: Vec<_> = pairs
        .iter()
        .map(|pair| {
            assert!(pair.contested.ends_with("::A"));
            (pair.first.contains("write"), pair.second.ends_with("read"))
        })
        .collect();
    assert_eq!(pairs, [(true, true), (false, false)]);
}

#[test]
fn propagation_reaches_every_level_and_lone_roots() {
    #[derive(Component, Clone, PartialEq, Debug)]
    #[component(tracked)]
    struct Depth(u32);

    let mut world = World::new();
    let lone = world.spawn((A(5), Depth(0)));
    let root = world.spawn((A(1), Depth(0)));
    let mut level = vec![root];
    let mut all = vec![vec![root]];
    for _ in 0..if cfg!(miri) { 4 } else { 12 } {
        let children = level.iter().flat_map(|&parent| [parent; 2]);
        level = world.spawn_batch(children.map(|parent| (A(1), Depth(0), ChildOf(parent))));
        all.push(level.clone());
    }
    let system = propagate(
        |own: &A| Depth(own.0),
        |parent: &Depth, own: &A| Depth(parent.0 + own.0),
    );
    let mut schedule = schedule(system);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.get(lone), Some(&Depth(5)));
    for (depth, level) in (1..).zip(&all) {
        assert!(level.iter().all(|&e| world.get(e) == Some(&Depth(depth))));
    }

    let mut changed = world.query_filtered::<Entity, Changed<Depth>>();
    changed.on(&mut world);
    schedule.run(&mut world).unwrap();
    assert_eq!(changed.on(&mut world).count(), 0, "nothing moved");
    let leaf = level[0];
    world.get_mut::<A>(leaf).unwrap().0 = 3;
    schedule.run(&mut world).unwrap();
    assert_eq!(changed.on(&mut world).single(), Ok(leaf));
}

/// The same systems over the same worlds must leave the same traces, however
/// many threads there are.
#[test]
fn threads_do_not_change_the_outcome() {
    #[derive(Resource, Default)]
    struct Trace(Vec<(u8, u64, u32)>);

    fn spawn_a(mut commands: Commands, mut n: Local<u32>) {
        for _ in 0..*n % 5 {
            let entity = commands.spawn((A(*n), T(*n))).id();
            commands.spawn((B(*n), ChildOf(entity)));
        }
        *n += 1;
    }
    fn spawn_b(mut commands: Commands, mut n: Local<u32>, mut sent: EventWriter<Entity>) {
        for _ in 0..*n % 3 {
            sent.send(commands.spawn((B(*n), T(1))).id());
        }
        *n += 1;
    }
    fn despawn(mut commands: Commands, candidates: Query<(Entity, &A)>) {
        for (entity, _) in candidates.iter().step_by(4) {
            commands.entity(entity).despawn();
        }
    }
    fn mutate(mut values: Query<(&A, &mut T)>) {
        values.par_for_each_batched(2, |(a, mut t)| {
            if a.0 % 2 == 0 {
                t.0 += a.0;
            }
        });
    }
    fn swap(mut b: Query<(Entity, &mut B)>, mut commands: Commands) {
        for (entity, b) in &mut b {
            b.0 += 1;
            if b.0 % 7 == 0 {
                commands.entity(entity).insert(Tag).remove::<T>();
            }
        }
    }
    fn trace_changes(changed: Query<(Entity, &T), Changed<T>>, mut trace: ResMut<Trace>) {
        trace
            .0
            .extend(changed.iter().map(|(e, t)| (0, e.to_bits(), t.0)));
    }
    fn trace_added(added: Query<(Entity, &T), Added<T>>, mut trace: ResMut<Trace>) {
        trace
            .0
            .extend(added.iter().map(|(e, t)| (1, e.to_bits(), t.0)));
    }
    fn trace_events(mut events: EventReader<Entity>, b: Query<&B>, mut trace: ResMut<Trace>) {
        let events = events.read();
        trace
            .0
            .extend(events.map(|&e| (2, e.to_bits(), b.get(e).unwrap().0)));
    }
    fn trace_children(children: Sources<ChildOf>, all: Query<Entity>, mut trace: ResMut<Trace>) {
        let counts = all
            .iter()
            .map(|e| (3, e.to_bits(), u32::try_from(children.of(e).len()).unwrap()));
        trace.0.extend(counts);
    }

    let run = |single_threaded| {
        let mut world = World::new();
        world.insert_resource(Trace::default());
        let mut schedule = Schedule::new();
        schedule.single_threaded(single_threaded);
        schedule.add((spawn_a, spawn_b, despawn, mutate.after(spawn_a)));
        schedule.add((
            swap,
            trace_changes,
            trace_added,
            trace_events,
            trace_children,
        ));
        for _ in 0..if cfg!(miri) { 5 } else { 60 } {
            schedule.run(&mut world).unwrap();
            world.end_frame();
        }
        world.remove_resource::<Trace>().unwrap().0
    };
    let expected = run(true);
    assert!(expected.len() > 50);
    for _ in 0..if cfg!(miri) { 1 } else { 10 } {
        assert!(run(false) == expected, "a pooled run differs");
    }
}

#[test]
fn a_condition_for_a_group_is_asked_once() {
    #[derive(Debug, PartialEq)]
    struct Wave;
    impl SystemSet for Wave {}

    fn is_due(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    fn reset(mut counter: ResMut<Counter>, mut log: ResMut<Log>) {
        counter.0 = 5;
        log.0.push("reset");
    }
    let run = |schedule: &mut Schedule| {
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.insert_resource(Log::default());
        schedule.run(&mut world).unwrap();
        schedule.run(&mut world).unwrap();
        world.remove_resource::<Log>().unwrap().0
    };
    let mut group = schedule((reset, one).chain().run_if(is_due));
    assert_eq!(run(&mut group), ["reset", "one"]);

    let mut set = Schedule::new();
    set.run_set_if(Wave, is_due);
    set.add((reset, one).chain().in_set(Wave)).add(two);
    assert_eq!(run(&mut set), ["reset", "one", "two", "two"]);
}

#[test]
fn a_condition_sees_what_its_systems_go_after() {
    fn insert(mut commands: Commands) {
        commands.insert_resource(Counter(0));
    }
    fn exists(counter: Option<Res<Counter>>) -> bool {
        counter.is_some()
    }
    fn count(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    fn count_again(mut counter: ResMut<Counter>) {
        counter.0 += 10;
    }
    let group = (count.after(insert), count_again.after(count));
    let mut world = World::new();
    schedule((group.run_if(exists), insert))
        .run(&mut world)
        .unwrap();
    assert_eq!(world.resource(), Some(&Counter(11)));
}

#[test]
fn a_system_without_its_single_entity_is_skipped_quietly() {
    fn follow(_player: Single<&A, With<Tag>>, mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    fn draw(mut counter: ResMut<Counter>) {
        counter.0 += 10;
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    let mut schedule = schedule((follow, draw).chain());
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(10)));
    world.spawn((A(0), Tag));
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(21)));
}

#[test]
fn no_system_sees_commands_of_a_later_one() {
    fn spawn(mut commands: Commands) {
        commands.spawn(A(1));
    }
    fn check(all: Query<&A>) {
        assert_eq!(all.count(), 2);
    }
    fn despawn(mut commands: Commands, all: Query<Entity, With<A>>) {
        all.iter()
            .for_each(|entity| commands.entity(entity).despawn());
    }
    let mut world = World::new();
    world.spawn(A(0));
    // Both wait for `spawn` and then run side by side, which `check` must not
    // notice.
    schedule((spawn, check.after(spawn), despawn.after(spawn)))
        .run(&mut world)
        .unwrap();
}

/// Entities of different tables are neighbours in a sparse set. Systems that
/// write one and not the other must not disturb each other's change ticks.
#[test]
fn neighbours_in_a_sparse_set_do_not_share_changes() {
    #[derive(Component)]
    #[component(sparse)]
    struct S(u32);

    fn slow(mut query: Query<&mut S, With<Tag>>) {
        thread::sleep(Duration::from_millis(1));
        query.iter_mut().for_each(|s| s.0 += 1);
    }
    fn read(changed: Query<&S, (MaybeChanged<S>, Without<Tag>)>, mut seen: ResMut<Counter>) {
        seen.0 += u32::try_from(changed.count()).unwrap();
    }
    fn write(mut query: Query<&mut S, Without<Tag>>) {
        query.iter_mut().for_each(|s| s.0 += 1);
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    world.spawn((Tag, S(0)));
    world.spawn(S(0));
    let mut schedule = schedule((slow, read, write));
    for _ in 0..5 {
        schedule.run(&mut world).unwrap();
    }
    assert_eq!(world.resource(), Some(&Counter(5)));
}

#[test]
fn a_panicking_system_or_command_leaves_nothing_for_later() {
    #[derive(Resource, Default)]
    struct Leaked(Option<Entity>);

    fn explode(mut commands: Commands, mut leaked: ResMut<Leaked>) {
        leaked.0 = Some(commands.spawn(A(1)).id());
        panic!("kaboom");
    }
    fn explode_later(mut commands: Commands, mut runs: Local<u32>) {
        *runs += 1;
        if *runs == 1 {
            commands.queue(|_| panic!("kaboom"));
        }
        commands.spawn(A(*runs));
    }
    let mut world = World::new();
    world.insert_resource(Leaked::default());
    panic_message(|| world.run_system(explode).unwrap());
    let leaked = world.resource::<Leaked>().unwrap().0.unwrap();
    let next = world.spawn(());
    assert!(next != leaked && !world.is_alive(leaked));
    world.despawn(next);

    let mut schedule = schedule(explode_later);
    panic_message(|| schedule.run(&mut world).unwrap());
    assert_eq!(world.len(), 0);
    schedule.run(&mut world).unwrap();
    let mut all = world.query::<&A>();
    assert_eq!(all.on(&mut world).single(), Ok(&A(2)));
}

#[test]
fn a_failed_reader_gets_its_events_again() {
    fn read(mut events: EventReader<u8>, mut runs: Local<u32>) -> Result<(), BoxError> {
        *runs += 1;
        assert_eq!(events.read().count(), [2, 2, 0][*runs as usize - 1]);
        if *runs == 1 {
            Err("later".into())
        } else {
            Ok(())
        }
    }
    let mut world = World::new();
    world.send_event(1_u8);
    world.send_event(2_u8);
    let mut schedule = schedule(read);
    schedule.run(&mut world).unwrap_err();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
}

#[test]
fn a_condition_that_cannot_be_asked_says_no() {
    fn is_low(player: Single<&A, With<Tag>>) -> bool {
        player.0 == 0
    }
    fn beat(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    let player = world.spawn((A(0), Tag));
    let mut schedule = schedule(beat.run_if(is_low));
    schedule.run(&mut world).unwrap();
    world.despawn(player);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(1)));
}

#[test]
fn a_reader_in_a_param_set_reads_every_event_once() {
    fn relay(mut set: ParamSet<(EventReader<u8>, EventWriter<u8>)>, mut counter: ResMut<Counter>) {
        while let Some(event) = { set.p0().read().next().copied() } {
            counter.0 += 1;
            if event > 0 {
                set.p1().send(event - 1);
            }
        }
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    world.send_event(3_u8);
    schedule(relay).run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(4)));
}

/// Order that is stated from the other side, or through sets, counts too.
#[test]
fn a_condition_sees_what_goes_before_its_systems() {
    #[derive(Debug, PartialEq)]
    enum Phase {
        Load,
        Play,
    }
    impl SystemSet for Phase {}
    fn insert(mut commands: Commands) {
        commands.insert_resource(Counter(0));
    }
    fn count(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    let count_once = |schedule: &mut Schedule| {
        let mut world = World::new();
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource(), Some(&Counter(1)));
    };
    let exists = || condition::resource_exists::<Counter>;

    count_once(schedule(count.run_if(exists())).add(insert.before(count)));
    let mut sets = schedule(count.in_set(Phase::Play).run_if(exists()));
    count_once(
        sets.order_sets(Phase::Load, Phase::Play)
            .add(insert.in_set(Phase::Load)),
    );
    let mut sets = schedule(count.in_set(Phase::Play));
    count_once(
        sets.run_set_if(Phase::Play, exists())
            .order_sets(Phase::Load, Phase::Play)
            .add(insert.in_set(Phase::Load)),
    );
}

#[test]
fn a_condition_does_not_wait_for_what_comes_after_its_own_systems() {
    fn yes(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    let mut world = World::new();
    world.insert_resource(Log::default());
    world.insert_resource(Counter(0));
    let ends = (one.before(two), three.after(two)).run_if(yes);
    schedule((ends, two)).run(&mut world).unwrap();
    let log = world.remove_resource::<Log>().unwrap().0;
    assert_eq!(log, ["one", "two", "three"]);
}

#[test]
fn conditions_are_asked_in_the_order_given() {
    fn needs_counter(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    let guarded = one
        .run_if(condition::resource_exists::<Counter>)
        .run_if(needs_counter);
    let mut schedule = schedule(guarded);
    let mut world = World::new();
    world.insert_resource(Log::default());
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, [""; 0]);
    world.insert_resource(Counter(0));
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, ["one"]);
}

/// The first system stored the id it reserved. If dropping its commands kept
/// the ids of the stage from being used up, that id would name another entity.
#[test]
fn ids_are_used_up_even_if_discarded_commands_panic() {
    #[derive(Resource, Default)]
    struct Leaked(Option<Entity>);
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("boom");
        }
    }
    fn fail(mut commands: Commands, mut leaked: ResMut<Leaked>) -> Result<(), &'static str> {
        leaked.0 = Some(commands.spawn(A(0)).id());
        let bomb = Bomb;
        commands.queue(move |_| std::mem::forget(bomb));
        Err("as planned")
    }
    let mut world = World::new();
    world.insert_resource(Leaked::default());
    panic_message(|| schedule(fail).run(&mut world).unwrap());
    let leaked = world.resource::<Leaked>().unwrap().0.unwrap();
    for _ in 0..3 {
        assert_ne!(world.spawn(()), leaked);
    }
}

#[test]
fn an_exclusive_system_may_keep_state_and_use_values_of_its_thread() {
    fn count(
        world: &mut World,
        all: &mut QueryState<&'static A, Changed<T>>,
        mut runs: Local<u32>,
        mut seen: NonSendMut<Rc<u32>>,
    ) {
        *runs += 1;
        world.spawn((A(*runs), T(0)));
        *Rc::get_mut(&mut seen).unwrap() += u32::try_from(all.on(world).count()).unwrap();
    }
    let mut world = World::new();
    let mut non_send = NonSendResources::new();
    non_send.insert(Rc::new(0_u32));
    let mut schedule = schedule((count, |all: Query<&A>| assert_ne!(all.count(), 0)));
    for _ in 0..3 {
        schedule.run_with(&mut world, &mut non_send).unwrap();
    }
    assert_eq!(
        **non_send.get::<Rc<u32>>().unwrap(),
        3,
        "each run saw one more"
    );
}

#[test]
fn the_whole_world_leaves_room_for_nothing_else_in_it() {
    fn resource(_: &mut World, _: Res<Counter>) {}
    fn relation(_: Sources<ChildOf>, _: &mut World) {}
    fn commands(_: &mut World, _: Commands) {}
    fn query(_: Query<Entity>, _: &mut World) {}
    fn nested(_: ParamSet<(&mut World, Local<u8>)>, _: &World) {}
    macro_rules! assert_rejected {
        ($($system:ident)*) => {
            $(
                let mut world = World::new();
                world.insert_resource(Counter(0));
                let message = panic_message(|| world.run_system($system).unwrap());
                assert!(message.contains("the whole world"), "{message}");
            )*
        };
    }
    assert_rejected!(resource relation commands query nested);
}

#[test]
fn a_system_that_touches_nothing_runs_next_to_an_exclusive_one() {
    static RUNS: AtomicU32 = AtomicU32::new(0);
    fn idle() {
        RUNS.fetch_add(1, Ordering::Relaxed);
    }
    fn whole(world: &mut World) {
        world.spawn(A(0));
        RUNS.fetch_add(1, Ordering::Relaxed);
    }
    fn of_its_own(mut runs: Local<u32>) {
        *runs += 1;
        RUNS.fetch_add(1, Ordering::Relaxed);
    }
    schedule((idle, whole, of_its_own))
        .run(&mut World::new())
        .unwrap();
    assert_eq!(RUNS.load(Ordering::Relaxed), 3);
}

#[test]
fn a_condition_does_not_change_the_order_of_systems() {
    #[derive(Debug, PartialEq)]
    struct Physics;
    impl SystemSet for Physics {}
    fn yes(log: Res<Log>) -> bool {
        log.0.is_empty()
    }
    let mut schedule = schedule((one.in_set(Physics), two));
    schedule.run_set_if(Physics, yes);
    let mut world = World::new();
    world.insert_resource(Log::default());
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, ["one", "two"]);
}

#[test]
fn conditions_of_a_set_guard_the_conditions_in_it() {
    #[derive(Debug, PartialEq)]
    struct Play;
    impl SystemSet for Play {}
    fn is_zero(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    let exists = condition::resource_exists::<Counter>;
    let own = one.in_set(Play).run_if(is_zero);
    let mut before = Schedule::new();
    before.run_set_if(Play, exists).add(own);
    let own = one.in_set(Play).run_if(is_zero);
    let mut after = schedule(own);
    after.run_set_if(Play, exists);
    let mut twice = schedule(one.in_set(Play));
    twice.run_set_if(Play, exists).run_set_if(Play, is_zero);
    for schedule in [&mut before, &mut after, &mut twice] {
        let mut world = World::new();
        world.insert_resource(Log::default());
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Log>().unwrap().0, [""; 0]);
        world.insert_resource(Counter(0));
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Log>().unwrap().0, ["one"]);
    }
}

#[test]
fn a_param_set_does_not_change_the_world_under_its_other_parameters() {
    fn commands(_: ParamSet<(&mut World, Commands)>) {}
    type Inner<'w, 's> = ParamSet<'w, 's, (Sources<'static, ChildOf>, Local<'static, u8>)>;
    fn nested(_: ParamSet<(Inner, &mut World)>) {}
    let message = panic_message(|| World::new().run_system(commands).unwrap());
    assert!(message.contains("relies on the world"), "{message}");
    let message = panic_message(|| World::new().run_system(nested).unwrap());
    assert!(message.contains("relies on the world"), "{message}");
}

/// A schedule that a command runs keeps its promises like any other.
#[test]
fn schedules_and_systems_work_inside_commands() {
    fn spawn(mut commands: Commands) {
        commands.spawn(A(1));
    }
    fn check(all: Query<&A>, mut counter: ResMut<Counter>) {
        counter.0 += all.single().unwrap().0;
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    world
        .run_system(|mut commands: Commands| {
            commands.queue(|world| {
                schedule((spawn, check).chain()).run(world).unwrap();
                world
                    .run_system(|mut commands: Commands| commands.insert_resource(Log::default()))
                    .unwrap();
                assert!(world.resource::<Log>().is_some());
            });
        })
        .unwrap();
    assert_eq!(world.resource(), Some(&Counter(1)));
}

#[test]
fn every_system_and_condition_can_be_wrapped() {
    fn fail() -> Result<(), &'static str> {
        Err("as planned")
    }
    fn yes() -> bool {
        true
    }
    let names = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let noted = std::sync::Arc::clone(&names);
    let mut schedule = schedule((one, two.run_if(yes), three, fail).chain());
    schedule.around(move |name, run| {
        if !name.ends_with("three") {
            run();
            run();
        }
        noted
            .lock()
            .unwrap()
            .push(name.rsplit("::").next().unwrap());
    });
    let mut world = World::new();
    world.insert_resource(Log::default());
    let error = schedule.run(&mut world).unwrap_err();
    assert_eq!(error.failures.len(), 1);
    assert_eq!(
        world.resource::<Log>().unwrap().0,
        ["one", "two"],
        "once each"
    );
    names.lock().unwrap().sort_unstable();
    assert_eq!(
        *names.lock().unwrap(),
        ["fail", "one", "three", "two", "yes"]
    );
}

#[test]
fn a_condition_that_is_not_asked_says_no() {
    fn yes() -> bool {
        true
    }
    let skip = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let skips = std::sync::Arc::clone(&skip);
    let mut schedule = schedule(one.run_if(yes));
    schedule.around(move |name, run| {
        if !(name.ends_with("yes") && skips.load(Ordering::Relaxed)) {
            run();
        }
    });
    let mut world = World::new();
    world.insert_resource(Log::default());
    schedule.run(&mut world).unwrap();
    skip.store(true, Ordering::Relaxed);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Log>().unwrap().0, ["one"]);
}

#[test]
fn a_panic_that_is_hidden_still_counts_as_a_failure() {
    fn explode(mut commands: Commands) {
        commands.spawn(A(0));
        panic!("boom");
    }
    let mut schedule = schedule((explode, one.after(explode), two));
    schedule.around(|_, run| {
        for _ in 0..2 {
            let _ = catch_unwind(AssertUnwindSafe(&mut *run));
        }
    });
    let mut world = World::new();
    world.insert_resource(Log::default());
    let error = schedule.run(&mut world).unwrap_err();
    assert!(error.to_string().contains("panicked"), "{error}");
    assert_eq!(world.resource::<Log>().unwrap().0, ["two"]);
    assert_eq!(world.len(), 0);
}

#[test]
fn conditions_can_be_combined() {
    fn is_zero(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    fn has_player(_: Single<&A, With<Tag>>) -> bool {
        true
    }
    fn writes(mut counter: ResMut<Counter>) -> bool {
        counter.0 += 1;
        true
    }
    let exists = condition::resource_exists::<Counter>;
    let mut either = schedule((
        one.run_if(condition::not(is_zero)),
        two.run_if(condition::or(has_player, is_zero)),
        three.run_if(condition::or(is_zero, condition::not(exists))),
        four.run_if(condition::not(has_player)),
    ));
    let mut world = World::new();
    let mut run = |world: &mut World| {
        world.insert_resource(Log::default());
        either.run(world).unwrap();
        world.remove_resource::<Log>().unwrap().0
    };
    world.insert_resource(Counter(0));
    assert_eq!(run(&mut world), ["two", "three"]);
    world.insert_resource(Counter(1));
    assert_eq!(run(&mut world), ["one"]);
    world.spawn((A(0), Tag));
    assert_eq!(run(&mut world), ["one", "two"]);

    let mut schedule = schedule(one.run_if(condition::or(is_zero, writes)));
    let message = panic_message(|| schedule.run(&mut world).unwrap());
    assert!(message.contains("may only read"), "{message}");
}

#[test]
fn conditions_of_an_empty_set_are_not_asked() {
    #[derive(Debug, PartialEq)]
    struct Nobody;
    impl SystemSet for Nobody {}
    fn is_zero(counter: Res<Counter>) -> bool {
        counter.0 == 0
    }
    let mut schedule = Schedule::new();
    schedule.run_set_if(Nobody, is_zero);
    schedule.run(&mut World::new()).unwrap();
}

#[test]
fn readers_can_look_before_they_read() {
    fn check(mut events: EventReader<u8>, mut counter: ResMut<Counter>) {
        assert_eq!(events.is_empty(), counter.0 != 0);
        if counter.0 == 0 {
            assert_eq!(events.len(), 3);
            assert_eq!(events.read().next(), Some(&1));
            assert_eq!(events.len(), 2);
            events.clear();
        }
        assert!(events.is_empty() && events.read().next().is_none());
        counter.0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    let mut schedule = schedule(check);
    schedule.implicit_order(&mut world);
    (1..=3_u8).for_each(|event| world.send_event(event));
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
}

#[test]
fn a_world_replaced_by_a_command_is_noticed() {
    let mut world = World::new();
    let message = panic_message(|| {
        world
            .run_system(|mut commands: Commands| {
                commands.queue(|world| *world = World::new());
                commands.spawn(A(0));
            })
            .unwrap();
    });
    assert!(message.contains("replaced the world"), "{message}");
    assert_eq!(world.len(), 0, "nothing meant for the old one");
}

/// Neither falls behind because the other said yes, or could not be asked.
#[test]
fn both_halves_of_an_or_keep_up() {
    fn is_hurt(player: Single<Ref<T>, With<Tag>>) -> bool {
        player.is_changed()
    }
    let never = || condition::on_event::<u64>;
    let mut schedule = schedule((
        one.run_if(condition::or(
            condition::on_event::<u8>,
            condition::on_event::<u16>,
        )),
        two.run_if(condition::or(is_hurt, never())),
        three.run_if(condition::not(condition::or(is_hurt, never()))),
        four.run_if(condition::not(condition::or(never(), is_hurt))),
    ));
    let mut world = World::new();
    let mut run = |world: &mut World| {
        world.insert_resource(Log::default());
        schedule.run(world).unwrap();
        world.remove_resource::<Log>().unwrap().0
    };
    // Without a player nobody can tell, whichever way it is put.
    assert_eq!(run(&mut world), [""; 0]);
    world.send_event(1_u8);
    world.send_event(1_u16);
    assert_eq!(run(&mut world), ["one"]);
    assert_eq!(run(&mut world), [""; 0], "both were read");
    let player = world.spawn((T(1), Tag));
    assert_eq!(
        run(&mut world),
        ["two"],
        "new, although others were asked before"
    );
    assert_eq!(run(&mut world), ["three", "four"]);
    world.get_mut::<T>(player).unwrap().0 = 2;
    assert_eq!(run(&mut world), ["two"]);
}

#[test]
fn a_combined_condition_says_which_part_failed() {
    fn no() -> bool {
        false
    }
    fn high_score(score: Res<Counter>) -> bool {
        score.0 > 100
    }
    let mut schedule = schedule(one.run_if(condition::or(no, condition::not(high_score))));
    let error = schedule.run(&mut World::new()).unwrap_err().to_string();
    let (_, reason) = error.split_once(" failed: ").unwrap();
    assert!(reason.contains("high_score"), "{error}");
}

#[test]
fn conditions_of_an_empty_set_do_not_get_in_the_way() {
    #[derive(Debug, PartialEq)]
    struct Nobody;
    impl SystemSet for Nobody {}
    fn anything(_: &World) -> bool {
        true
    }
    fn write(_: Query<&mut A>) {}
    let mut schedule = schedule(write);
    schedule.run_set_if(Nobody, anything);
    let mut world = World::new();
    assert_eq!(schedule.implicit_order(&mut world), []);
    assert!(!schedule.describe(&mut world).contains("anything"));
}

#[test]
fn losing_a_target_is_told_from_dying_and_from_getting_another() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Orphans(Vec<Entity>);
    fn find(all: Query<Entity>, links: Sources<ChildOf>, mut orphans: ResMut<Orphans>) {
        orphans.0 = all
            .iter()
            .filter(|&entity| links.lost_target(entity))
            .collect();
        assert!(orphans.0.is_empty() || links.any_lost_target());
    }
    let mut world = World::new();
    world.insert_resource(Orphans::default());
    let parent = world.spawn(());
    let children = world.spawn_batch((0..3).map(|_| ChildOf(parent)));
    let mut schedule = schedule(find);
    schedule.run(&mut world).unwrap();
    world.remove::<ChildOf>(children[0]);
    world.insert(children[1], ChildOf(children[0]));
    world.remove::<ChildOf>(children[2]);
    world.despawn(children[2]);
    let new = world.spawn(());
    schedule.run(&mut world).unwrap();
    assert_eq!(
        world.resource::<Orphans>().unwrap().0,
        [children[0]],
        "not {new:?}"
    );
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Orphans::default()));
}

#[test]
fn half_an_or_that_fails_matters_only_without_a_yes() {
    fn high_score(score: Res<Counter>) -> bool {
        score.0 > 100
    }
    fn say(answer: bool) -> impl Fn() -> bool + Send + Sync + 'static {
        move || answer
    }
    let run = |schedule: &mut Schedule| {
        let mut world = World::new();
        world.insert_resource(Log::default());
        let result = schedule.run(&mut world);
        (result.is_ok(), world.resource::<Log>().unwrap().0.len())
    };
    let first = |answer| schedule(one.run_if(condition::or(high_score, say(answer))));
    let second = |answer| schedule(one.run_if(condition::or(say(answer), high_score)));
    for mut with_yes in [first(true), second(true)] {
        assert_eq!(run(&mut with_yes), (true, 1));
    }
    for mut without in [first(false), second(false)] {
        assert_eq!(run(&mut without), (false, 0));
    }
}

/// Saying `after` before or after `run_if` makes no difference.
#[test]
fn a_condition_is_asked_even_if_what_it_waits_for_fails() {
    fn prepare(mut counter: ResMut<Counter>) -> Result<(), &'static str> {
        counter.0 += 1;
        if counter.0 == 1 {
            Err("not yet")
        } else {
            Ok(())
        }
    }
    let on_ping = || condition::on_event::<u8>;
    let mut early = schedule((one.run_if(on_ping()).after(prepare), prepare));
    let mut late = schedule((one.after(prepare).run_if(on_ping()), prepare));
    for schedule in [&mut early, &mut late] {
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.insert_resource(Log::default());
        world.send_event(1_u8);
        schedule.run(&mut world).unwrap_err();
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Log>().unwrap().0, [""; 0], "read in vain");
    }
}

#[test]
fn an_error_prints_as_a_sentence() {
    fn needs(_: Res<Counter>) {}
    let error = schedule(needs).run(&mut World::new()).unwrap_err();
    assert_eq!(format!("{error:?}"), error.to_string());
    assert!(format!("{:?}", error.failures[0]).starts_with("system `"));
}

#[test]
fn with_several_matches_a_single_is_skipped_and_named() {
    fn plain(_: Single<&A>) {}
    fn optional(single: Option<Single<&A>>) -> bool {
        single.is_some()
    }
    let mut world = World::new();
    assert!(!world.run_system(optional).unwrap());
    world.spawn_batch([A(1), A(2)]);
    let error = world.run_system(plain).unwrap_err().to_string();
    assert!(!error.contains("Option"), "{error}");
    let error = world.run_system(optional).unwrap_err().to_string();
    assert!(error.contains("Option"), "{error}");
}

/// A condition goes after what the systems it guards go after, unless that would
/// change which of two others goes first.
#[test]
fn a_condition_of_several_systems_does_not_reorder_others() {
    fn idle() {}
    let order = |is_guarded: bool, single_threaded: bool| {
        let mut schedule = Schedule::new();
        schedule.single_threaded(single_threaded);
        let pair = (one, idle.after(two));
        schedule.add(if is_guarded {
            pair.run_if(|| true)
        } else {
            pair.into_systems()
        });
        schedule.add(two);
        let mut world = World::new();
        world.insert_resource(Log::default());
        schedule.run(&mut world).unwrap();
        world.remove_resource::<Log>().unwrap().0
    };
    let expected = order(false, true);
    assert_eq!(expected.len(), 2);
    for single_threaded in [true, false] {
        assert_eq!(order(true, single_threaded), expected);
    }
}

#[test]
fn an_exclusive_system_that_failed_sees_the_changes_again() {
    #[derive(Component)]
    #[component(tracked)]
    struct Saved;
    #[derive(Resource, Default)]
    struct Seen(Vec<usize>);
    fn save(
        world: &mut World,
        changed: &mut QueryState<Entity, Changed<Saved>>,
    ) -> Result<(), &'static str> {
        let count = changed.on(world).count();
        let seen = &mut world.resource_mut::<Seen>().unwrap().0;
        seen.push(count);
        if seen.len() == 1 {
            Err("disk full")
        } else {
            Ok(())
        }
    }
    let mut world = World::new();
    world.insert_resource(Seen::default());
    world.spawn(Saved);
    let mut schedule = schedule(save);
    schedule.run(&mut world).unwrap_err();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Seen>().unwrap().0, [1, 1, 0]);
}

/// Rows know when they changed by themselves, wherever they are.
#[test]
fn exact_filters_do_not_conflict_with_writers_of_other_entities() {
    #[derive(Component)]
    #[component(sparse)]
    struct Team;
    #[derive(Component)]
    #[component(sparse, tracked)]
    struct InSet(#[expect(dead_code, reason = "keeps it from being a flag")] u8);
    #[derive(Component)]
    #[component(tracked)]
    struct InTable;
    type Others<T> = (Without<Team>, Changed<T>);
    fn sets(_: Query<&mut InSet, With<Team>>, _: Query<&InSet, Others<InSet>>) {}
    fn tables(_: Query<&mut InTable, With<Team>>, _: Query<&InTable, Others<InTable>>) {}
    let mut world = World::new();
    world.run_system(sets).unwrap();
    world.run_system(tables).unwrap();
}

/// Nothing orders `look` with the writers, which only see disabled entities. A
/// block written by both must not end up with the older tick, or `look` would
/// miss an entity that is enabled later.
#[test]
fn a_block_written_by_two_systems_keeps_the_newest_tick() {
    use flux_ecs::Disabled;
    #[derive(Component)]
    #[component(sparse)]
    struct Slow;
    type Hidden<F> = (With<Disabled>, F);
    fn first(mut slow: Query<&mut A, Hidden<With<Slow>>>) {
        // By the time it looks for something to write, `last` is done.
        thread::sleep(Duration::from_millis(5));
        for a in &mut slow {
            a.0 += 1;
        }
    }
    fn look(changed: Query<&A, MaybeChanged<A>>, mut found: ResMut<Counter>) {
        found.0 += u32::try_from(changed.count()).unwrap();
    }
    fn last(mut quick: Query<&mut A, Hidden<Without<Slow>>>) {
        for a in &mut quick {
            a.0 += 1;
        }
    }
    for single_threaded in [true, false] {
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.spawn((A(0), Disabled, Slow));
        let quick = world.spawn((A(0), Disabled));
        let mut schedule = schedule((first, look, last));
        schedule.single_threaded(single_threaded);
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Counter>().unwrap().0, 0);
        world.remove::<Disabled>(quick);
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Counter>().unwrap().0, 1);
    }
}

#[test]
fn a_condition_that_holds_changes_nothing() {
    fn spawn(mut commands: Commands) {
        commands.spawn(A(0));
    }
    fn count(all: Query<&A>, mut found: ResMut<Counter>) {
        found.0 = u32::try_from(all.count()).unwrap();
    }
    fn write(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }
    let mut world = World::new();
    world.insert_resource(Counter(9));
    let mut plain = schedule((spawn, count, write));
    let mut guarded = schedule((spawn, count.run_if(|| true), write));
    let implicit = |schedule: &mut Schedule, world: &mut World| {
        let pairs = schedule.implicit_order(world).iter();
        pairs
            .map(|pair| (pair.first, pair.second))
            .collect::<Vec<_>>()
    };
    let expected = implicit(&mut plain, &mut world);
    assert_eq!(expected.len(), 1);
    assert_eq!(implicit(&mut guarded, &mut world), expected);
    guarded.run(&mut world).unwrap();
    assert_eq!(
        world.resource::<Counter>(),
        Some(&Counter(1)),
        "it saw the commands"
    );
}

#[test]
fn a_schedule_prints_its_systems_at_any_time() {
    fn think() {}
    let mut schedule = Schedule::new();
    let names = |schedule: &Schedule| format!("{schedule:?}").matches("think").count();
    schedule.add(think);
    assert_eq!(names(&schedule), 1);
    schedule.run(&mut World::new()).unwrap();
    schedule.add(think);
    assert_eq!(names(&schedule), 2);
}

/// The same for an exact filter, which asks the block before the row.
#[test]
fn an_exact_filter_misses_nothing_next_to_a_slower_writer() {
    #[derive(Component)]
    #[component(sparse)]
    struct Slow;
    #[derive(Component)]
    #[component(tracked)]
    struct Watched(u32);
    fn first(mut slow: Query<&mut Watched, With<Slow>>) {
        // By the time it writes, `last` is done.
        thread::sleep(Duration::from_millis(5));
        for mut watched in &mut slow {
            watched.0 += 1;
        }
    }
    fn look(
        changed: Query<&Watched, (Changed<Watched>, Without<Slow>)>,
        mut found: ResMut<Counter>,
    ) {
        found.0 += u32::try_from(changed.count()).unwrap();
    }
    fn last(mut quick: Query<&mut Watched, Without<Slow>>) {
        for mut watched in &mut quick {
            watched.0 += 1;
        }
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    world.spawn((Watched(0), Slow));
    world.spawn(Watched(0));
    let mut schedule = schedule((first, look, last));
    for runs in 1..4 {
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource::<Counter>().unwrap().0, runs);
    }
}

#[test]
fn plugins_that_share_nothing_share_stages() {
    #[derive(Component)]
    struct Part<const N: usize>;
    fn create<const N: usize>(mut commands: Commands) {
        commands.spawn(Part::<N>);
    }
    fn step<const N: usize>(mut parts: Query<&mut Part<N>>, mut log: Local<usize>) {
        *log += 1;
        assert_eq!(parts.iter_mut().count(), *log);
    }
    let mut schedule = Schedule::new();
    schedule.add((create::<0>, step::<0>).chain());
    schedule.add((create::<1>, step::<1>).chain());
    schedule.add((create::<2>, step::<2>).chain());
    let mut world = World::new();
    let plan = schedule.describe(&mut world);
    assert!(
        plan.contains("stage 2\n") && !plan.contains("stage 3\n"),
        "{plan}"
    );
    for _ in 0..3 {
        schedule.run(&mut world).unwrap();
    }
}

#[test]
fn a_single_threaded_schedule_keeps_to_its_thread() {
    fn everywhere(mut all: Query<&mut A>, home: Res<Home>) {
        let home = home.0;
        all.par_for_each(|a| {
            assert_eq!(thread::current().id(), home);
            a.0 += 1;
        });
    }
    #[derive(Resource)]
    struct Home(thread::ThreadId);
    let mut world = World::new();
    world.insert_resource(Home(thread::current().id()));
    let count = if cfg!(miri) { 100 } else { 10_000 };
    world.spawn_batch((0..count).map(|_| A(0)));
    let mut schedule = schedule(everywhere);
    schedule.single_threaded(true);
    schedule.run(&mut world).unwrap();
    assert!(world.query::<&A>().on(&mut world).iter().all(|a| a.0 == 1));
}

/// A condition is a system, too: a writer that was added after it does not
/// overtake it, although it could run in an earlier stage.
#[test]
fn a_writer_added_later_does_not_overtake_a_condition() {
    #[derive(Resource)]
    struct Armed(bool);
    fn prepare(mut commands: Commands) {
        commands.spawn(A(0));
    }
    fn fire(mut shots: ResMut<Counter>) {
        shots.0 += 1;
    }
    fn is_armed(armed: Res<Armed>) -> bool {
        armed.0
    }
    fn disarm(mut armed: ResMut<Armed>) {
        armed.0 = false;
    }
    for single_threaded in [true, false] {
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.insert_resource(Armed(true));
        let mut schedule = schedule((prepare, fire.after(prepare).run_if(is_armed), disarm));
        schedule.single_threaded(single_threaded);
        schedule.run(&mut world).unwrap();
        schedule.run(&mut world).unwrap();
        assert_eq!(world.resource(), Some(&Counter(1)));
    }
}

/// Whoever finished takes effect as a whole, so that running again repeats
/// nothing.
#[test]
fn a_panic_costs_nobody_else_anything() {
    #[derive(Component)]
    #[component(tracked)]
    struct Order;
    fn serve(orders: Query<Entity, Changed<Order>>, mut commands: Commands) {
        for _ in &orders {
            commands.spawn(A(1));
        }
    }
    fn answer(mut pings: EventReader<u8>, mut commands: Commands) {
        for _ in pings.read() {
            commands.spawn(A(2));
        }
    }
    fn award(mut score: ResMut<Counter>) {
        score.0 += 1;
    }
    fn stumble(mut runs: Local<u32>, mut commands: Commands) {
        *runs += 1;
        commands.spawn(A(4));
        assert!(*runs != 1, "stumbled");
    }
    fn sabotage(mut runs: Local<u32>, mut commands: Commands) {
        *runs += 1;
        let is_first = *runs == 1;
        commands.queue(move |_| assert!(!is_first, "stumbled"));
        commands.spawn(A(4));
    }
    /// Runs twice, of which the first panics.
    fn check(mut schedule: Schedule, single_threaded: bool) {
        schedule.single_threaded(single_threaded);
        let mut world = World::new();
        world.insert_resource(Counter(0));
        world.spawn(Order);
        world.send_event(1_u8);
        let served = |world: &mut World| {
            let mut served: Vec<_> = world.query::<&A>().on(world).iter().map(|a| a.0).collect();
            served.sort_unstable();
            (served, world.resource::<Counter>().unwrap().0)
        };
        let message = panic_message(|| schedule.run(&mut world).unwrap());
        assert!(message.contains("stumbled"), "{message}");
        assert_eq!(served(&mut world), (vec![1, 2], 1));
        schedule.run(&mut world).unwrap();
        assert_eq!(served(&mut world), (vec![1, 2, 4], 1));
    }
    for single_threaded in [true, false] {
        let award = || award.run_if(condition::on_event::<u8>);
        check(schedule((serve, stumble, answer, award())), single_threaded);
        check(
            schedule((serve, sabotage, answer, award())),
            single_threaded,
        );
    }
}

/// A run that never asks for the reader does not make it forget that an earlier
/// one failed.
#[test]
fn a_failed_run_is_remembered_until_the_set_is_asked() {
    type Reader<'w, 's> = EventReader<'w, 's, u8>;
    fn read(
        mut set: ParamSet<(Reader, EventWriter<u8>)>,
        mut runs: Local<u32>,
    ) -> Result<(), &'static str> {
        *runs += 1;
        match *runs {
            1 => {
                assert_eq!(set.p0().read().count(), 1);
                Err("on purpose")
            }
            2 => Ok(()),
            _ => {
                assert_eq!(set.p0().read().count(), 1);
                Ok(())
            }
        }
    }
    let mut world = World::new();
    world.send_event(1_u8);
    let mut schedule = schedule(read);
    schedule.run(&mut world).unwrap_err();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
}

#[test]
fn a_param_set_can_ask_for_missed_events_twice() {
    fn read(mut set: ParamSet<(EventReader<u8>, Res<Counter>)>, mut runs: Local<u32>) {
        *runs += 1;
        let expected = u64::from(*runs == 2);
        assert_eq!(set.p0().missed(), expected);
        assert_eq!(set.p0().missed(), expected);
    }
    let mut world = World::new();
    world.insert_resource(Counter(0));
    let mut schedule = schedule(read);
    schedule.run(&mut world).unwrap();
    world.send_event(1_u8);
    world.end_frame();
    world.end_frame();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
}

#[test]
fn a_param_set_is_not_there_if_a_part_of_it_is_not() {
    type Camera<'w> = Single<'w, &'static mut A, With<Tag>>;
    fn follow(mut set: ParamSet<(Camera, Query<&A>)>, mut runs: ResMut<Counter>) {
        let nearest = set.p1().iter().map(|a| a.0).min().unwrap();
        set.p0().0 = nearest;
        runs.0 += 1;
    }
    fn needs(_: ParamSet<(Res<Counter>, ResMut<Counter>)>) {}
    let mut world = World::new();
    let error = world.run_system(needs).unwrap_err().to_string();
    assert!(
        error.contains("needs") && error.contains("Counter"),
        "{error}"
    );
    world.insert_resource(Counter(0));
    let mut schedule = schedule(follow);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(0)), "it was skipped");
    world.spawn((A(5), Tag));
    world.spawn(A(3));
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(1)));
}

#[test]
fn a_missing_non_send_value_is_told_from_a_missing_resource() {
    fn draw(_: NonSend<Window>) {}
    struct Window;
    let error = World::new().run_system(draw).unwrap_err().to_string();
    assert!(error.contains("NonSendResources"), "{error}");
}

/// Waiting on a thread of the pool does not take it away from the pool.
#[test]
fn a_schedule_on_the_pool_uses_the_pool() {
    if cfg!(miri) {
        // Rayon breaks the aliasing rules with more than one thread.
        return;
    }
    let pool = rayon_core::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap();
    let both = std::sync::Barrier::new(2);
    let both: &'static std::sync::Barrier = Box::leak(Box::new(both));
    let meet = move || {
        both.wait();
    };
    pool.install(|| {
        schedule((meet, move || meet()))
            .run(&mut World::new())
            .unwrap();
    });
}

#[test]
fn small_helpers_do_what_they_say() {
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Level(u32);
    let mut world = World::new();
    world.init_resource::<Level>();
    world.resource_mut::<Level>().unwrap().0 = 3;
    world.init_resource::<Level>();
    assert_eq!(world.resource(), Some(&Level(3)));
    let is = |world: &mut World, level| {
        world
            .run_system(condition::resource_equals(Level(level)))
            .unwrap()
    };
    assert!(is(&mut world, 3) && !is(&mut world, 4));

    world.insert_resource(Counter(0));
    let mut schedule = Schedule::new();
    schedule.add(
        (|mut runs: ResMut<Counter>| runs.0 += 1).run_if(condition::resource_changed::<Level>),
    );
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    world.resource_mut::<Level>().unwrap().set_changed();
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource(), Some(&Counter(2)));
}

/// What a system did counts, whatever the function around it makes of that.
#[test]
fn a_panic_around_a_system_does_not_undo_it() {
    fn answer(mut pings: EventReader<u8>, mut commands: Commands) {
        for _ in pings.read() {
            commands.spawn(A(2));
        }
    }
    for single_threaded in [true, false] {
        let mut world = World::new();
        world.send_event(1_u8);
        let mut schedule = schedule((answer, || {}));
        let is_first = std::sync::atomic::AtomicBool::new(true);
        schedule
            .single_threaded(single_threaded)
            .around(move |name, run| {
                run();
                assert!(
                    !name.contains("answer") || !is_first.swap(false, Ordering::SeqCst),
                    "noted"
                );
            });
        let message = panic_message(|| schedule.run(&mut world).unwrap());
        assert!(message.contains("noted"), "{message}");
        assert_eq!(world.len(), 1);
        schedule.run(&mut world).unwrap();
        assert_eq!(world.len(), 1);
    }
}

#[test]
fn events_that_were_missed_unasked_are_still_reported() {
    fn sync(mut set: ParamSet<(EventReader<u8>, EventWriter<u8>)>, mut runs: Local<u32>) {
        *runs += 1;
        if *runs == 3 {
            assert_eq!(set.p0().missed(), 1);
        }
    }
    let mut world = World::new();
    let mut schedule = schedule(sync);
    schedule.run(&mut world).unwrap();
    world.send_event(1_u8);
    world.end_frame();
    world.end_frame();
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
}

/// Everything that does not depend on what panicked is done, with threads or
/// without.
#[test]
fn a_panic_in_shared_work_leaves_the_same_behind() {
    fn visit(mut all: Query<&mut A>) {
        all.par_for_each_batched(1, |a| {
            assert!(a.0 != 1 && a.0 != 3, "at {}", a.0);
            a.0 += 10;
        });
    }
    let after = |single_threaded| {
        let mut world = World::new();
        world.spawn_batch((0..5).map(A));
        let mut schedule = schedule(visit);
        schedule.single_threaded(single_threaded);
        let message = panic_message(|| schedule.run(&mut world).unwrap());
        let left: Vec<_> = world
            .query::<&A>()
            .on(&mut world)
            .iter()
            .map(|a| a.0)
            .collect();
        (message, left)
    };
    assert_eq!(after(true), ("at 1".to_owned(), vec![10, 1, 12, 3, 14]));
    assert_eq!(after(false), after(true));
}

#[test]
fn entities_that_wait_for_a_command_do_not_count_yet() {
    fn clear(mut commands: Commands) {
        commands.queue(|world| {
            world.despawn_all();
            assert!(world.is_empty());
            assert_eq!(world.len(), world.entities().count());
        });
    }
    fn spawn(mut commands: Commands) {
        commands.spawn(A(1));
    }
    let mut world = World::new();
    world.spawn(A(0));
    schedule((clear, spawn)).run(&mut world).unwrap();
    assert_eq!(world.len(), 1);
}

/// A payload that panics when it is dropped must not end the process, wherever it
/// comes from.
#[test]
fn a_panic_with_a_nasty_payload_can_be_caught() {
    struct Nasty;
    impl Drop for Nasty {
        fn drop(&mut self) {
            panic!("dropped");
        }
    }
    fn visit(mut all: Query<&A>) {
        all.par_for_each_batched(1, |a| match a.0 {
            0 => panic!("first"),
            _ => std::panic::panic_any(Nasty),
        });
    }
    for single_threaded in [true, false] {
        let mut world = World::new();
        world.spawn_batch((0..20).map(A));
        let mut schedule = schedule(visit);
        schedule.single_threaded(single_threaded);
        assert_eq!(panic_message(|| schedule.run(&mut world).unwrap()), "first");
    }
}
