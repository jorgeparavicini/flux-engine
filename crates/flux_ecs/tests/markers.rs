//! Markers without data, which tables keep as bits: 64 rows to a word and 256
//! to a block, so what matters is what happens around those.

use flux_ecs::{
    Added, Changed, Component, Entity, Has, Insert, IntoSystems, MaybeChanged, On, Or, Query,
    QueryData, QueryFilter, Remove, ResMut, Resource, Schedule, With, Without, World,
};
use proptest::prelude::*;
use std::collections::BTreeSet;

#[derive(Component, Copy, Clone, PartialEq, Debug)]
struct Number(usize);

#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(tracked)]
struct Watched(usize);

#[derive(Component)]
struct Elsewhere;

#[derive(Component, Copy, Clone, Default, PartialEq, Debug)]
#[component(sparse)]
struct Red;

#[derive(Component)]
#[component(sparse)]
struct Blue;

/// Sparse too, but with a value and thus in a set.
#[derive(Component)]
#[component(sparse)]
struct Weight(#[expect(dead_code, reason = "makes it more than a flag")] u8);

#[derive(QueryData)]
struct RedNumber {
    number: &'static Number,
    red: &'static Red,
}

fn numbers<F: QueryFilter + 'static>(world: &mut World) -> BTreeSet<usize> {
    let mut query = world.query_filtered::<&Number, F>();
    let query = query.on(world);
    let by_loop: Vec<usize> = query.iter().map(|number| number.0).collect();
    let mut by_fold = Vec::new();
    query.iter().for_each(|number| by_fold.push(number.0));
    assert_eq!(by_loop, by_fold);
    assert_eq!(query.count(), by_loop.len());
    for rows in [1, 63, 64, 100, 1000] {
        let mut query = world.query_filtered::<&Number, F>();
        let split = query
            .on(world)
            .par_filter_map(rows, |number| Some(number.0));
        assert_eq!(split, by_loop, "in parts of {rows}");
    }
    let found: BTreeSet<usize> = by_loop.iter().copied().collect();
    assert_eq!(found.len(), by_loop.len(), "nothing is visited twice");
    found
}

/// What the queries below should find, given who has what.
#[derive(Default, Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "one per component")]
struct Marks {
    red: bool,
    blue: bool,
    heavy: bool,
    elsewhere: bool,
}

#[derive(Debug, Clone)]
enum Op {
    Red(usize, bool),
    Blue(usize, bool),
    Heavy(usize, bool),
    Move(usize, bool),
    Despawn(usize),
    Spawn(usize),
    Shrink,
}

fn op() -> impl Strategy<Value = Op> {
    let at = || 0_usize..1000;
    let to = any::<bool>;
    prop_oneof![
        6 => (at(), to()).prop_map(|(at, to)| Op::Red(at, to)),
        4 => (at(), to()).prop_map(|(at, to)| Op::Blue(at, to)),
        2 => (at(), to()).prop_map(|(at, to)| Op::Heavy(at, to)),
        4 => (at(), to()).prop_map(|(at, to)| Op::Move(at, to)),
        4 => at().prop_map(Op::Despawn),
        1 => (0_usize..130).prop_map(Op::Spawn),
        1 => Just(Op::Shrink),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: if cfg!(miri) { 2 } else { 200 },
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn filters_find_who_is_marked(
        start in 0_usize..400,
        ops in prop::collection::vec(op(), 0..if cfg!(miri) { 20 } else { 200 }),
    ) {
        let mut world = World::new();
        let mut marks: Vec<Option<Marks>> = Vec::new();
        let mut entities: Vec<Entity> = Vec::new();
        for op in std::iter::once(Op::Spawn(start)).chain(ops) {
            /// Adds or removes a component, and notes it if that did something.
            macro_rules! put {
                ($at:expr, $to:expr, $value:expr, $type:ty, $field:ident) => {{
                    if entities.is_empty() { continue; }
                    let at = $at % entities.len();
                    let alive = if $to {
                        world.insert(entities[at], $value)
                    } else {
                        world.remove::<$type>(entities[at])
                    };
                    prop_assert_eq!(alive, marks[at].is_some());
                    if let Some(marks) = &mut marks[at] { marks.$field = $to; }
                }};
            }
            match op {
                Op::Red(at, to) => put!(at, to, Red, Red, red),
                Op::Blue(at, to) => put!(at, to, Blue, Blue, blue),
                Op::Heavy(at, to) => put!(at, to, Weight(1), Weight, heavy),
                Op::Move(at, to) => put!(at, to, Elsewhere, Elsewhere, elsewhere),
                Op::Despawn(at) => if !entities.is_empty() {
                    let at = at % entities.len();
                    prop_assert_eq!(world.despawn(entities[at]), marks[at].take().is_some());
                },
                Op::Spawn(count) => {
                    let new = marks.len()..marks.len() + count;
                    if count % 2 == 0 {
                        entities.extend(world.spawn_batch(new.map(Number)));
                        marks.resize(marks.len() + count, Some(Marks::default()));
                    } else {
                        entities.extend(world.spawn_batch(new.map(|n| (Number(n), Red))));
                        let red = Marks { red: true, ..Marks::default() };
                        marks.resize(marks.len() + count, Some(red));
                    }
                }
                Op::Shrink => world.shrink_to_fit(),
            }
        }

        let having = |test: fn(Marks) -> bool| -> BTreeSet<usize> {
            let marks = marks.iter().enumerate();
            marks.filter(|(_, marks)| marks.is_some_and(test)).map(|(n, _)| n).collect()
        };
        macro_rules! check {
            ($filter:ty, $test:expr) => {
                prop_assert_eq!(numbers::<$filter>(&mut world), having($test));
            };
        }
        check!((), |_| true);
        check!(With<Red>, |m| m.red);
        check!(Without<Red>, |m| !m.red);
        check!((With<Red>, With<Blue>), |m| m.red && m.blue);
        check!((With<Red>, Without<Blue>), |m| m.red && !m.blue);
        check!((Without<Red>, Without<Blue>), |m| !m.red && !m.blue);
        check!(Or<(With<Red>, With<Blue>)>, |m| m.red || m.blue);
        check!(Or<(With<Red>, Without<Blue>)>, |m| m.red || !m.blue);
        check!(Or<(With<Red>, With<Elsewhere>)>, |m| m.red || m.elsewhere);
        check!(Or<(With<Red>, With<Weight>)>, |m| m.red || m.heavy);
        check!((With<Red>, With<Weight>), |m| m.red && m.heavy);
        check!((Without<Red>, With<Weight>), |m| !m.red && m.heavy);
        check!((With<Red>, Without<Elsewhere>), |m| m.red && !m.elsewhere);
        check!((Or<(With<Red>, With<Blue>)>, With<Elsewhere>), |m| (m.red || m.blue) && m.elsewhere);

        for (&entity, marks) in entities.iter().zip(&marks) {
            let red = marks.is_some_and(|marks| marks.red);
            prop_assert_eq!(world.has::<Red>(entity), red);
            prop_assert_eq!(world.query::<&Red>().on(&mut world).get(entity).is_ok(), red);
            let mut derived = world.query::<RedNumber>();
            let number = derived.on(&mut world).get(entity).map(|item| (item.number.0, *item.red)).ok();
            prop_assert_eq!(number.is_some(), red);
        }
        let mut either = world.query::<(&Number, Has<Red>, Option<&Blue>)>();
        for (number, red, blue) in either.on(&mut world).iter() {
            let marks = marks[number.0].expect("it is alive");
            prop_assert_eq!((red, blue.is_some()), (marks.red, marks.blue));
        }
    }
}

#[test]
fn toggling_a_marker_moves_nobody() {
    let mut world = World::new();
    let entities = world.spawn_batch((0..100).map(Number));
    let order = |world: &mut World| -> Vec<usize> {
        let mut query = world.query::<&Number>();
        query.on(world).iter().map(|number| number.0).collect()
    };
    let before = order(&mut world);
    for &entity in &entities[10..90] {
        world.insert(entity, Red);
        world.remove::<Red>(entity);
        assert_eq!(world.take::<Red>(entity), None);
        world.insert(entity, (Red, Blue));
        assert_eq!(world.take::<Red>(entity), Some(Red));
    }
    assert_eq!(order(&mut world), before);
}

#[test]
fn writing_through_a_marker_filter_is_noticed() {
    #[derive(Resource, Default)]
    struct Seen(Vec<(usize, usize)>);
    fn look(
        changed: Query<&Watched, Changed<Watched>>,
        roughly: Query<&Number, MaybeChanged<Number>>,
        mut seen: ResMut<Seen>,
    ) {
        seen.0
            .push((changed.iter().count(), roughly.iter().count()));
    }
    fn bump(mut numbers: Query<(&mut Number, &mut Watched), With<Red>>) {
        for (number, mut watched) in &mut numbers {
            number.0 += 1;
            watched.0 += 1;
        }
    }
    let mut world = World::new();
    let entities = world.spawn_batch((0..1024).map(|n| (Number(n), Watched(n))));
    world.insert_resource(Seen::default());
    let mut schedule = Schedule::new();
    schedule.add((bump, look.after(bump)));
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    world.insert(entities[300], Red);
    schedule.run(&mut world).unwrap();
    let seen = &world.resource::<Seen>().unwrap().0;
    assert_eq!(seen[1..], [(0, 0), (1, 256)]);
}

#[test]
fn a_new_mark_is_noticed_by_block() {
    #[derive(Resource, Default)]
    struct Seen(Vec<usize>);
    let mut world = World::new();
    world.insert_resource(Seen::default());
    let entities = world.spawn_batch((0..1024).map(Number));
    let mut schedule = Schedule::new();
    schedule.add(
        |new: Query<&Number, MaybeChanged<Red>>, mut seen: ResMut<Seen>| {
            seen.0.push(new.iter().count());
        },
    );
    schedule.run(&mut world).unwrap();
    world.insert(entities[1], Red);
    world.insert(entities[1000], Red);
    schedule.run(&mut world).unwrap();
    schedule.run(&mut world).unwrap();
    world.insert(entities[2], Red);
    schedule.run(&mut world).unwrap();
    assert_eq!(world.resource::<Seen>().unwrap().0, [0, 2, 0, 2]);
}

#[test]
fn markers_are_observed_and_required() {
    #[derive(Component)]
    #[component(requires(Red))]
    struct Alarm;
    #[derive(Resource, Default, PartialEq, Debug)]
    struct Log(Vec<&'static str>);
    let mut world = World::new();
    world.insert_resource(Log::default());
    world.observe(|_: On<Insert, Red>, mut log: ResMut<Log>| log.0.push("on"));
    world.observe(|_: On<Remove, Red>, mut log: ResMut<Log>| log.0.push("off"));
    let entity = world.spawn(Alarm);
    assert!(world.has::<Red>(entity));
    world.remove::<Red>(entity);
    assert!(!world.has::<Red>(entity));
    world.insert(entity, Red);
    world.despawn(entity);
    assert_eq!(
        world.resource::<Log>().unwrap().0,
        ["on", "off", "on", "off"]
    );
}

#[test]
fn a_tracked_marker_is_noticed_one_by_one() {
    #[derive(Component)]
    #[component(sparse, tracked)]
    struct Fresh;
    fn new(new: Query<Entity, Added<Fresh>>) -> usize {
        new.iter().count()
    }
    let mut world = World::new();
    let entities = world.spawn_batch((0..300).map(Number));
    world.insert(entities[7], Fresh);
    world.insert(entities[8], Fresh);
    assert_eq!(world.run_system(new).unwrap(), 2);
}

/// There is no value to point at, but there are ticks to record in.
#[test]
fn writing_a_marker_itself_is_recorded() {
    #[derive(Component, Debug, Default)]
    #[component(sparse)]
    #[repr(align(64))]
    struct Aligned;
    #[derive(Resource, Default)]
    struct Seen(Vec<usize>);
    fn look(changed: Query<&Aligned, MaybeChanged<Aligned>>, mut seen: ResMut<Seen>) {
        assert!(
            changed
                .iter()
                .all(|marker| std::ptr::from_ref(marker).addr() % 64 == 0)
        );
        seen.0.push(changed.iter().count());
    }
    let mut world = World::new();
    world.insert_resource(Seen::default());
    let entities = world.spawn_batch((0..600).map(Number));
    for at in [0, 255, 256, 599] {
        world.insert(entities[at], Aligned);
    }
    let mut schedule = Schedule::new();
    schedule.add(look);
    let mut check = |world: &mut World, expected: usize| {
        schedule.run(world).unwrap();
        assert_eq!(world.resource::<Seen>().unwrap().0.last(), Some(&expected));
    };
    check(&mut world, 4);
    check(&mut world, 0);
    *world.get_mut::<Aligned>(entities[256]).unwrap() = Aligned;
    check(&mut world, 1);
    let mut all = world.query::<&mut Aligned>();
    all.on(&mut world)
        .get_mut(entities[255])
        .map(|marker| *marker = Aligned)
        .unwrap();
    check(&mut world, 2);
    let mut optional = world.query::<(Entity, Option<&mut Aligned>)>();
    for (entity, marker) in &mut optional.on(&mut world) {
        if let (true, Some(marker)) = (entity == entities[599], marker) {
            *marker = Aligned;
        }
    }
    check(&mut world, 4);
    // Moving to another table or a smaller one is no change.
    world.insert(entities[599], Elsewhere);
    for &entity in &entities[10..500] {
        world.despawn(entity);
    }
    world.shrink_to_fit();
    check(&mut world, 0);
    for marker in &mut all.on(&mut world) {
        *marker = Aligned;
    }
    check(&mut world, 2);
}
