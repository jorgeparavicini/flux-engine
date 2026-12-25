//! Queries, filters and change detection.

use flux_ecs::{
    Added, Changed, Component, Entity, Has, MaybeChanged, Mut, Or, Query, QueryData, QueryError,
    QueryFilter, QueryState, SingleError, With, Without, World,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;

#[derive(Component, Copy, Clone, PartialEq, Debug)]
struct A(u32);
#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(tracked)]
struct T(u32);
#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(sparse, tracked)]
struct S(u32);
#[derive(Component)]
struct Tag;

fn seen<F: QueryFilter>(world: &mut World, state: &mut QueryState<Entity, F>) -> Vec<Entity> {
    let mut entities: Vec<Entity> = state.on(world).iter().collect();
    entities.sort_unstable();
    entities
}

#[test]
fn added_and_changed_name_exactly_the_entities_concerned() {
    let mut world = World::new();
    let many = world.spawn_batch((0..600).map(|n| (T(n), A(n))));
    let mut added = world.query_filtered::<Entity, Added<T>>();
    let mut changed = world.query_filtered::<Entity, Changed<T>>();
    assert_eq!(seen(&mut world, &mut added).len(), 600);
    assert_eq!(seen(&mut world, &mut changed).len(), 600);

    let new = world.spawn((T(0), A(0)));
    assert_eq!(seen(&mut world, &mut added), [new], "not its neighbours");

    // Moving the newest row into an old block, or an entity to another
    // table, is no news about their values.
    world.despawn(many[3]);
    world.insert(many[4], Tag);
    assert_eq!(seen(&mut world, &mut added), []);

    assert_eq!(seen(&mut world, &mut changed), [new]);
    world.get_mut::<T>(many[500]).unwrap().0 += 1;
    let _untouched = world.get_mut::<T>(many[501]).unwrap();
    world.insert(many[4], T(9));
    assert_eq!(seen(&mut world, &mut changed), [many[4], many[500]]);
}

#[test]
fn a_change_travels_with_an_entity_that_moves() {
    let mut world = World::new();
    let entities = world.spawn_batch((0..600).map(|n| (T(n), A(n), S(n))));
    let mut changed = world.query_filtered::<Entity, Changed<T>>();
    let mut sparse = world.query_filtered::<Entity, Changed<S>>();
    let mut maybe = world.query_filtered::<Entity, MaybeChanged<A>>();
    seen(&mut world, &mut changed);
    seen(&mut world, &mut sparse);
    seen(&mut world, &mut maybe);

    let last = entities[599];
    world.get_mut::<T>(last).unwrap().0 = 0;
    world.get_mut::<S>(last).unwrap().0 = 0;
    world.get_mut::<A>(last).unwrap().0 = 0;
    world.despawn(entities[0]); // the last row takes its place
    world.insert(last, Tag); // and then moves away
    assert_eq!(seen(&mut world, &mut changed), [last]);
    assert_eq!(seen(&mut world, &mut sparse), [last]);
    assert!(seen(&mut world, &mut maybe).contains(&last));
    assert_eq!(seen(&mut world, &mut maybe), []);
}

#[test]
fn mutable_access_counts_as_a_change_only_when_used() {
    let mut world = World::new();
    world.spawn_batch((0..3).map(|n| (T(n), A(n))));
    let mut changed = world.query_filtered::<&T, Changed<T>>();
    let mut writer = world.query::<&mut T>();
    changed.on(&mut world);

    for mut t in &mut writer.on(&mut world) {
        assert!(!t.set_if_neq(T(t.0)));
        if t.0 == 1 {
            t.0 = 10;
        }
    }
    let found: Vec<u32> = changed.on(&mut world).iter().map(|t| t.0).collect();
    assert_eq!(found, [10]);
}

#[test]
fn a_reader_does_not_see_its_own_writes_again() {
    let mut world = World::new();
    world.spawn(T(0));
    let mut state = world.query_filtered::<&mut T, Changed<T>>();
    let mut runs = 0;
    for _ in 0..3 {
        for mut t in &mut state.on(&mut world) {
            t.0 += 1;
            runs += 1;
        }
    }
    assert_eq!(runs, 1);
}

#[test]
fn every_way_of_visiting_applies_the_same_filters() {
    fn check<F: QueryFilter>(world: &mut World, expected: usize) {
        fn state<F: QueryFilter>(world: &mut World) -> QueryState<(Entity, &'static A), F> {
            world.query_filtered()
        }
        let one_by_one = state::<F>(world).on(world).iter().map(|(e, _)| e).collect();
        let mut folded = Vec::new();
        state::<F>(world)
            .on(world)
            .iter()
            .for_each(|(e, _)| folded.push(e));
        let parallel = Mutex::new(Vec::new());
        state::<F>(world)
            .on(world)
            .par_for_each_batched(7, |(e, _)| parallel.lock().unwrap().push(e));
        for mut found in [one_by_one, folded, parallel.into_inner().unwrap()] {
            found.sort_unstable();
            found.dedup();
            assert_eq!(found.len(), expected, "{}", std::any::type_name::<F>());
        }
    }

    let mut world = World::new();
    let n = if cfg!(miri) { 300 } else { 3000 };
    let entities = world.spawn_batch((0..n).map(|n| (A(n), T(n))));
    for (position, &entity) in entities.iter().enumerate() {
        if position % 3 == 0 {
            world.insert(entity, S(0));
        }
        if position % 5 == 0 {
            world.insert(entity, Tag);
        }
    }
    let n = entities.len();
    check::<()>(&mut world, n);
    check::<With<S>>(&mut world, n / 3);
    check::<Without<S>>(&mut world, n - n / 3);
    check::<(With<S>, With<Tag>)>(&mut world, n / 15);
    check::<(Without<S>, Without<Tag>)>(&mut world, n - n / 3 - n / 5 + n / 15);
    check::<Or<(With<S>, With<Tag>)>>(&mut world, n / 3 + n / 5 - n / 15);
    check::<Or<(Changed<S>, With<Tag>)>>(&mut world, n / 3 + n / 5 - n / 15);
    check::<Changed<T>>(&mut world, n);
}

#[test]
fn filters_reject_in_parallel_what_they_reject_in_order() {
    let mut world = World::new();
    let entities = world.spawn_batch((0..2000).map(T));
    let mut state = world.query_filtered::<&mut T, Changed<T>>();
    state.on(&mut world).par_for_each(|_| {});
    world.get_mut::<T>(entities[77]).unwrap().0 = 0;
    let visited = Mutex::new(0);
    let visit = |_: Mut<'_, T>| *visited.lock().unwrap() += 1;
    state.on(&mut world).par_for_each(visit);
    assert_eq!(*visited.lock().unwrap(), 1);
}

#[test]
fn parallel_writes_reach_every_match_and_only_those() {
    let mut world = World::new();
    let n = if cfg!(miri) { 600 } else { 20_000 };
    let entities = world.spawn_batch((0..n).map(|n| (A(n), T(n))));
    for &entity in entities.iter().step_by(2) {
        world.insert(entity, S(0));
    }
    let mut state = world.query_filtered::<(&mut A, &mut T), With<S>>();
    state.on(&mut world).par_for_each_batched(3, |(a, mut t)| {
        a.0 += 1;
        t.0 += 1;
    });
    for (n, &entity) in (0..).zip(&entities) {
        let expected = n + (n + 1) % 2;
        assert_eq!(world.get::<A>(entity), Some(&A(expected)));
        assert_eq!(world.get::<T>(entity), Some(&T(expected)));
    }
}

#[test]
fn lookups_say_why_they_fail() {
    let mut world = World::new();
    let both = world.spawn((A(1), S(1)));
    let one = world.spawn(A(2));
    let dead = world.spawn(A(3));
    world.despawn(dead);
    let mut state = world.query::<(&mut A, &S)>();
    let mut query = state.on(&mut world);
    query.get_mut(both).unwrap().0.0 = 10;
    assert_eq!(query.get(both).unwrap().0, &A(10));
    assert_eq!(query.get(one), Err(QueryError::NoMatch(one)));
    assert_eq!(query.get(dead), Err(QueryError::NoSuchEntity(dead)));
}

#[test]
fn several_entities_can_be_borrowed_at_once_but_not_one_twice() {
    let mut world = World::new();
    let [x, y] = [A(1), A(2)].map(|a| world.spawn(a));
    let mut state = world.query::<&mut A>();
    let mut query = state.on(&mut world);
    let [a, b] = query.get_many_mut([x, y]).unwrap();
    std::mem::swap(a, b);
    assert!(query.get_many_mut([x, x]).is_err());
    assert_eq!((query.get(x), query.get(y)), (Ok(&A(2)), Ok(&A(1))));
}

#[test]
fn single_insists_on_one() {
    let mut world = World::new();
    let mut state = world.query::<&A>();
    assert_eq!(state.read(&world).single(), Err(SingleError::NoMatch));
    world.spawn(A(1));
    assert_eq!(state.read(&world).single(), Ok(&A(1)));
    world.spawn((A(2), Tag));
    assert_eq!(
        state.read(&world).single(),
        Err(SingleError::SeveralMatches)
    );
}

#[test]
fn slices_cover_every_row() {
    let mut world = World::new();
    world.spawn_batch((0..1000).map(|n| (A(n), Tag)));
    world.spawn_batch((0..10).map(A));
    let mut state = world.query::<(Entity, &mut A)>();
    let mut rows = 0;
    for (entities, values) in state.on(&mut world).chunks_mut() {
        assert_eq!(entities.len(), values.len());
        for a in &mut *values {
            a.0 = 1;
        }
        rows += values.len();
    }
    assert_eq!(rows, 1010);
    let sum: u32 = world.query::<&A>().read(&world).iter().map(|a| a.0).sum();
    assert_eq!(sum, 1010);
}

#[test]
fn a_query_refuses_another_world() {
    let mut first = World::new();
    first.spawn(A(1));
    let mut state = first.query::<&mut A>();
    assert_eq!(state.on(&mut first).count(), 1);
    let mut other = World::new();
    assert!(catch_unwind(AssertUnwindSafe(|| state.on(&mut other).count())).is_err());
    assert_eq!(state.on(&mut first).count(), 1);

    // Nor does it note down when that was, by a clock that is ahead.
    let mut changed = first.query_filtered::<&A, MaybeChanged<A>>();
    assert_eq!(changed.on(&mut first).count(), 1);
    let mut any = other.query::<&A>();
    for _ in 0..100 {
        any.on(&mut other);
    }
    assert!(catch_unwind(AssertUnwindSafe(|| changed.on(&mut other).count())).is_err());
    first.spawn(A(2));
    assert_eq!(changed.on(&mut first).count(), 2);
}

#[test]
fn components_added_to_the_world_later_are_found() {
    let mut world = World::new();
    let mut state = world.query_filtered::<&A, Without<Tag>>();
    assert!(state.on(&mut world).is_empty());
    world.spawn((A(1), T(1)));
    world.spawn((A(2), Tag));
    assert_eq!(state.on(&mut world).single(), Ok(&A(1)));
}

#[test]
fn queries_can_be_nested_when_they_only_read() {
    let mut world = World::new();
    world.spawn_batch((1..=3).map(A));
    let products = world.run_system(|numbers: Query<&A>| {
        let pairs = numbers
            .iter()
            .flat_map(|a| numbers.iter().map(move |b| a.0 * b.0));
        pairs.sum::<u32>()
    });
    assert_eq!(products.unwrap(), 36);
}

#[test]
fn a_prepared_lookup_finds_what_get_finds() {
    let mut world = World::new();
    let entities = world.spawn_batch((0..50).map(A));
    for &entity in entities.iter().step_by(3) {
        world.insert(entity, S(1));
    }
    world.despawn(entities[0]);
    world.insert(entities[1], Tag);
    let mut state = world.query_filtered::<(&A, Option<&S>), Without<Tag>>();
    let query = state.read(&world);
    let lookup = query.lookup();
    for &entity in &entities {
        assert_eq!(lookup.get(entity), query.get(entity));
    }
}

#[test]
fn parallel_results_come_in_visiting_order() {
    let mut world = World::new();
    let n = if cfg!(miri) { 100 } else { 10_000 };
    let entities = world.spawn_batch((0..n).map(|n| (A(n), T(n))));
    for (position, &entity) in entities.iter().enumerate() {
        if position % 7 == 0 {
            world.insert(entity, S(0));
        }
        if position % 2 == 0 {
            world.insert(entity, Tag);
        }
    }
    let mut all = world.query::<&mut A>();
    let mut few = world.query_filtered::<&mut A, With<S>>();
    let map = |a: &mut A| (!a.0.is_multiple_of(5)).then_some(a.0);
    let expected: Vec<u32> = all.on(&mut world).iter_mut().filter_map(map).collect();
    assert_eq!(all.on(&mut world).par_filter_map(13, map), expected);
    let expected: Vec<u32> = few.on(&mut world).iter_mut().filter_map(map).collect();
    assert_eq!(few.on(&mut world).par_filter_map(3, map), expected);
}

#[test]
fn shrinking_changes_nothing_but_memory() {
    let mut world = World::new();
    let entities = world.spawn_batch((0..100).map(|n| (A(n), S(n))));
    for &entity in &entities[3..] {
        world.despawn(entity);
    }
    world.shrink_to_fit();
    world.insert(entities[0], Tag);
    world.insert(entities[2], Tag);
    world.shrink_to_fit();
    world.spawn((A(100), S(100)));
    let mut state = world.query::<(&A, &S)>();
    let mut found: Vec<_> = state
        .on(&mut world)
        .iter()
        .map(|(a, s)| (a.0, s.0))
        .collect();
    found.sort_unstable();
    assert_eq!(found, [(0, 0), (1, 1), (2, 2), (100, 100)]);
}

#[test]
fn derived_query_data_has_names() {
    #[derive(QueryData)]
    struct Unit {
        entity: Entity,
        health: &'static mut T,
        shield: Option<&'static S>,
        armour: (&'static A, Has<Tag>),
    }

    let mut world = World::new();
    let bare = world.spawn((T(10), A(1)));
    let shielded = world.spawn((T(10), A(2), S(5), Tag));
    world.spawn(T(10));
    let mut units = world.query::<Unit>();
    for mut unit in &mut units.on(&mut world) {
        let (armour, is_tagged) = unit.armour;
        assert_eq!(is_tagged, unit.entity == shielded);
        unit.health.0 -= 5 - unit.shield.map_or(0, |shield| shield.0) + armour.0;
    }
    let units = units.on(&mut world);
    let healths = [bare, shielded].map(|entity| units.get(entity).unwrap().health.0);
    assert_eq!(healths, [4, 8]);
}

#[test]
fn iterators_know_how_much_is_left() {
    let mut world = World::new();
    world.spawn_batch((0..300).map(|n| (A(n), Tag)));
    world.spawn_batch((0..5).map(A));
    let mut all = world.query::<&A>();
    let query = all.on(&mut world);
    assert_eq!(query.count(), 305);
    let mut iter = query.iter();
    for left in (0..305).rev() {
        iter.next().unwrap();
        assert_eq!(iter.size_hint(), (left, Some(left)));
        assert_eq!(iter.clone().count(), left);
    }
    assert_eq!(iter.next(), None);
}

#[test]
fn alternatives_that_whole_tables_decide_yield_slices() {
    let mut world = World::new();
    world.spawn_batch((0..3).map(|n| (A(n), Tag)));
    world.spawn_batch((0..2).map(|n| (A(n), T(n))));
    world.spawn(A(9));
    let mut either = world.query_filtered::<&A, Or<(With<Tag>, With<T>)>>();
    let query = either.on(&mut world);
    assert_eq!(query.iter().size_hint(), (5, Some(5)));
    let slices: Vec<usize> = query.chunks().map(<[A]>::len).collect();
    assert_eq!(slices, [3, 2]);
}

#[test]
fn parts_of_a_block_do_not_wake_each_other() {
    let mut world = World::new();
    world.spawn_batch((0..700).map(A));
    let mut writer = world.query_filtered::<&mut A, MaybeChanged<A>>();
    let mut reader = world.query_filtered::<&A, MaybeChanged<A>>();
    assert_eq!(writer.on(&mut world).count(), 700);
    assert_eq!(reader.on(&mut world).count(), 700);
    let seen = Mutex::new(0);
    for _ in 0..3 {
        let mut query = writer.on(&mut world);
        query.par_for_each_batched(100, |_| *seen.lock().unwrap() += 1);
    }
    assert_eq!(*seen.lock().unwrap(), 0, "nothing changed");
    assert_eq!(reader.on(&mut world).count(), 0, "and nothing was marked");
}

#[test]
fn a_disabled_entity_is_found_only_by_name() {
    use flux_ecs::{Disabled, EvenDisabled};
    #[derive(Component)]
    struct Bullet(#[expect(dead_code, reason = "a value to fetch")] u32);
    #[derive(Component)]
    #[component(sparse)]
    struct Hot(#[expect(dead_code, reason = "a value to fetch")] u32);
    let mut world = World::new();
    let active = world.spawn((Bullet(1), Hot(1)));
    let pooled = world.spawn((Bullet(2), Hot(2), Disabled));
    macro_rules! find {
        ($data:ty, $filter:ty) => {{
            let mut query = world.query_filtered::<(Entity, $data), $filter>();
            let query = query.on(&mut world);
            let found: Vec<Entity> = query.iter().map(|(entity, _)| entity).collect();
            for entity in [active, pooled] {
                assert_eq!(query.get(entity).is_ok(), found.contains(&entity));
            }
            found
        }};
    }
    assert_eq!(find!(&Bullet, ()), [active]);
    assert_eq!(find!(Has<Hot>, With<Bullet>), [active]);
    assert_eq!(find!(&Hot, ()), [active]);
    assert_eq!(find!(&Bullet, Without<Disabled>), [active]);
    assert_eq!(find!(&Bullet, With<Disabled>), [pooled]);
    assert_eq!(find!((&Bullet, &Disabled), ()), [pooled]);
    assert_eq!(find!((&Bullet, Has<Disabled>), ()).len(), 2);
    assert_eq!(find!((&Bullet, Option<&Disabled>), ()).len(), 2);
    assert_eq!(find!(&Bullet, EvenDisabled).len(), 2);
    assert_eq!(find!(&Bullet, Or<(With<Hot>, EvenDisabled)>).len(), 2);
    assert_eq!(world.entities().count(), 2);
    world.remove::<Disabled>(pooled);
    assert_eq!(find!(&Bullet, ()).len(), 2);
}

#[test]
fn every_pair_is_visited_once() {
    #[derive(Component)]
    #[component(sparse, tracked)]
    struct Rare(u32);
    #[derive(Component)]
    #[component(sparse)]
    struct Flag;
    #[derive(Component)]
    #[component(sparse)]
    struct Weight(u32);
    let mut world = World::new();
    let mut expected = Vec::new();
    for n in 0..150 {
        let entity = world.spawn((A(n), Weight(n)));
        if n % 3 == 0 {
            world.insert(entity, Tag);
        }
        if n % 2 == 0 {
            world.insert(entity, Flag);
            expected.push(n);
        }
    }
    let pairs = |all: &[u32]| {
        let mut pairs = Vec::new();
        for (at, &a) in all.iter().enumerate() {
            pairs.extend(all[at + 1..].iter().map(|&b| (a.min(b), a.max(b))));
        }
        pairs.sort_unstable();
        pairs
    };
    let mut marked = world.query_filtered::<&mut A, With<Flag>>();
    let mut visited = Vec::new();
    marked.on(&mut world).for_each_pair(|a, b| {
        visited.push((a.0.min(b.0), a.0.max(b.0)));
        std::mem::swap(a, b);
        std::mem::swap(a, b);
    });
    visited.sort_unstable();
    assert_eq!(visited, pairs(&expected));

    let all: Vec<u32> = (0..150).collect();
    let mut visited = Vec::new();
    let mut weights = world.query::<&mut Weight>();
    weights.on(&mut world).for_each_pair(|a, b| {
        visited.push((a.0.min(b.0), a.0.max(b.0)));
    });
    visited.sort_unstable();
    assert_eq!(visited, pairs(&all));

    // Few enough for the query to follow the set.
    let few: Vec<u32> = (0..150).step_by(15).collect();
    let entities: Vec<Entity> = world.entities().collect();
    let mut numbers = Vec::new();
    for &at in &few {
        let entity = entities[at as usize];
        let number = world.get::<A>(entity).unwrap().0;
        world.insert(entity, Rare(number));
        numbers.push(number);
    }
    numbers.sort_unstable();
    let mut visited = Vec::new();
    let mut rare = world.query_filtered::<(&mut Rare, &mut A), Changed<Rare>>();
    rare.on(&mut world).for_each_pair(|(mut a, _), (mut b, _)| {
        visited.push((a.0.min(b.0), a.0.max(b.0)));
        let (left, right) = (a.0, b.0);
        (a.0, b.0) = (left, right);
    });
    visited.sort_unstable();
    assert_eq!(visited, pairs(&numbers));
}

#[test]
fn an_entity_without_a_partner_is_not_changed() {
    let mut world = World::new();
    world.spawn(A(1));
    let mut changed = world.query_filtered::<&A, MaybeChanged<A>>();
    assert_eq!(changed.on(&mut world).count(), 1);
    let mut all = world.query::<&mut A>();
    all.on(&mut world)
        .for_each_pair(|_, _| unreachable!("there is no other"));
    assert_eq!(changed.on(&mut world).count(), 0);
}

#[test]
fn asking_for_several_in_vain_changes_none() {
    let mut world = World::new();
    let alive = world.spawn(A(1));
    let dead = world.spawn(A(2));
    world.despawn(dead);
    let mut changed = world.query_filtered::<&A, MaybeChanged<A>>();
    assert_eq!(changed.on(&mut world).count(), 1);
    let mut all = world.query::<&mut A>();
    let result = all.on(&mut world).get_many_mut([alive, dead]).map(drop);
    assert_eq!(result, Err(QueryError::NoSuchEntity(dead)));
    assert_eq!(changed.on(&mut world).count(), 0);
}
