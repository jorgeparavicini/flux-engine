//! Random operations on a real world and on an obviously correct model of
//! one. After every operation the two must look the same.

use flux_ecs::{Changed, ChildOf, Component, Entity, Has, Query, With, Without, World};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Component, Copy, Clone, PartialEq, Debug)]
struct Plain(u32);

#[derive(Component, Clone, PartialEq, Debug)]
#[component(tracked)]
struct Owned(String);

#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(sparse)]
struct Fleeting(u64);

#[derive(Component)]
#[component(sparse)]
struct Marker;

/// Unlinked when the target dies, unlike [`ChildOf`].
#[derive(Component, Copy, Clone, PartialEq, Debug)]
#[component(relation)]
struct Follows(Entity);

#[derive(Clone, Default, PartialEq, Debug)]
struct Expected {
    plain: Option<u32>,
    owned: Option<String>,
    fleeting: Option<u64>,
    marker: bool,
    parent: Option<Entity>,
    follows: Option<Entity>,
}

/// Entities are named by position in the list of all ever spawned, so dead
/// ones keep turning up.
#[derive(Debug, Clone)]
enum Op {
    Spawn(u32),
    SpawnBatch(u32, usize),
    SpawnChild(usize),
    Despawn(usize),
    InsertPlain(usize, u32),
    InsertBoth(usize, u32),
    InsertSparse(usize, u64),
    ReplaceMany(usize, u32),
    RemovePlain(usize),
    RemoveBoth(usize),
    TakeOwned(usize),
    Follow(usize, usize),
    Adopt(usize, usize),
    Unfollow(usize),
    Write(usize, u32),
}

fn op() -> impl Strategy<Value = Op> {
    let at = 0usize..64;
    prop_oneof![
        3 => any::<u32>().prop_map(Op::Spawn),
        1 => (any::<u32>(), 0usize..5).prop_map(|(v, n)| Op::SpawnBatch(v, n)),
        2 => at.clone().prop_map(Op::SpawnChild),
        3 => at.clone().prop_map(Op::Despawn),
        2 => (at.clone(), any::<u32>()).prop_map(|(i, v)| Op::InsertPlain(i, v)),
        2 => (at.clone(), any::<u32>()).prop_map(|(i, v)| Op::InsertBoth(i, v)),
        2 => (at.clone(), any::<u64>()).prop_map(|(i, v)| Op::InsertSparse(i, v)),
        1 => (at.clone(), any::<u32>()).prop_map(|(i, v)| Op::ReplaceMany(i, v)),
        2 => at.clone().prop_map(Op::RemovePlain),
        2 => at.clone().prop_map(Op::RemoveBoth),
        1 => at.clone().prop_map(Op::TakeOwned),
        2 => (at.clone(), at.clone()).prop_map(|(i, j)| Op::Follow(i, j)),
        2 => (at.clone(), at.clone()).prop_map(|(i, j)| Op::Adopt(i, j)),
        1 => at.clone().prop_map(Op::Unfollow),
        2 => (at, any::<u32>()).prop_map(|(i, v)| Op::Write(i, v)),
    ]
}

#[derive(Default)]
struct Model {
    world: World,
    expected: BTreeMap<Entity, Expected>,
    log: Vec<Entity>,
    /// The entities whose `Owned` was written since the last look.
    written: BTreeSet<Entity>,
}

impl Model {
    fn pick(&self, at: usize) -> Option<Entity> {
        (!self.log.is_empty()).then(|| self.log[at % self.log.len()])
    }

    fn born(&mut self, entity: Entity, expected: Expected) {
        assert!(
            !self.log.contains(&entity),
            "{entity:?} was handed out twice"
        );
        self.log.push(entity);
        self.expected.insert(entity, expected);
    }

    /// What must happen to everything that refers to a dying entity.
    fn die(&mut self, entity: Entity) {
        if self.expected.remove(&entity).is_none() {
            return;
        }
        let children: Vec<Entity> = self
            .expected
            .iter()
            .filter(|(_, expected)| expected.parent == Some(entity))
            .map(|(&child, _)| child)
            .collect();
        for child in children {
            self.die(child);
        }
        for expected in self.expected.values_mut() {
            if expected.follows == Some(entity) {
                expected.follows = None;
            }
        }
    }

    #[expect(clippy::too_many_lines, reason = "one arm per operation")]
    fn apply(&mut self, op: Op) {
        match op {
            Op::Spawn(v) => {
                let entity = self.world.spawn((Plain(v), Owned(v.to_string())));
                self.written.insert(entity);
                self.born(
                    entity,
                    Expected {
                        plain: Some(v),
                        owned: Some(v.to_string()),
                        ..Expected::default()
                    },
                );
            }
            Op::SpawnBatch(v, n) => {
                for entity in self.world.spawn_batch((0..n).map(|_| (Marker, Plain(v)))) {
                    self.born(
                        entity,
                        Expected {
                            plain: Some(v),
                            marker: true,
                            ..Expected::default()
                        },
                    );
                }
            }
            Op::SpawnChild(i) => {
                let Some(parent) = self.pick(i) else { return };
                let entity = self.world.spawn((ChildOf(parent), Fleeting(1)));
                let alive = self.expected.contains_key(&parent);
                self.log.push(entity);
                assert_eq!(self.world.is_alive(entity), alive, "orphans do not live");
                if alive {
                    self.log.pop();
                    self.born(
                        entity,
                        Expected {
                            parent: Some(parent),
                            fleeting: Some(1),
                            ..Expected::default()
                        },
                    );
                }
            }
            Op::Despawn(i) => {
                let Some(entity) = self.pick(i) else { return };
                let alive = self.expected.contains_key(&entity);
                assert_eq!(self.world.despawn(entity), alive);
                self.die(entity);
            }
            Op::InsertPlain(i, v) => self.change(
                i,
                |world, entity| world.insert(entity, Plain(v)),
                |e| e.plain = Some(v),
            ),
            Op::InsertBoth(i, v) => {
                self.written.extend(self.pick(i));
                self.change(
                    i,
                    |world, entity| world.insert(entity, (Owned(v.to_string()), Marker)),
                    |e| {
                        e.owned = Some(v.to_string());
                        e.marker = true;
                    },
                );
            }
            Op::InsertSparse(i, v) => self.change(
                i,
                |world, entity| world.insert(entity, Fleeting(v)),
                |e| e.fleeting = Some(v),
            ),
            Op::ReplaceMany(i, v) => {
                self.written.extend(self.pick(i));
                self.change(
                    i,
                    |world, entity| {
                        world.insert(
                            entity,
                            ((Plain(v), Owned(format!("{v}!"))), Fleeting(v.into())),
                        )
                    },
                    |e| {
                        e.plain = Some(v);
                        e.owned = Some(format!("{v}!"));
                        e.fleeting = Some(v.into());
                    },
                );
            }
            Op::RemovePlain(i) => {
                self.change(i, flux_ecs::World::remove::<Plain>, |e| e.plain = None);
            }
            Op::RemoveBoth(i) => self.change(
                i,
                flux_ecs::World::remove::<(Owned, Fleeting, Marker)>,
                |e| {
                    e.owned = None;
                    e.fleeting = None;
                    e.marker = false;
                },
            ),
            Op::TakeOwned(i) => {
                let Some(entity) = self.pick(i) else { return };
                let taken = self.world.take::<Owned>(entity).map(|owned| owned.0);
                let expected = self.expected.get_mut(&entity);
                assert_eq!(taken, expected.and_then(|e| e.owned.take()));
            }
            Op::Follow(i, j) => {
                let Some(target) = self.pick(j) else { return };
                let source = self.pick(i);
                let valid = self.expected.contains_key(&target) && source != Some(target);
                self.change(
                    i,
                    |world, entity| world.insert(entity, Follows(target)),
                    |e| e.follows = valid.then_some(target),
                );
            }
            Op::Adopt(i, j) => {
                let (Some(child), Some(parent)) = (self.pick(i), self.pick(j)) else {
                    return;
                };
                let alive = self.expected.contains_key(&parent);
                self.change(
                    i,
                    |world, entity| world.insert(entity, ChildOf(parent)),
                    |e| e.parent = (child != parent).then_some(parent),
                );
                if !alive && child != parent {
                    self.die(child);
                }
            }
            Op::Unfollow(i) => self.change(i, flux_ecs::World::remove::<(Follows, ChildOf)>, |e| {
                e.follows = None;
                e.parent = None;
            }),
            Op::Write(i, v) => {
                let Some(entity) = self.pick(i) else { return };
                if let Some(mut owned) = self.world.get_mut::<Owned>(entity) {
                    owned.0 = v.to_string();
                    self.written.insert(entity);
                    let expected = self.expected.get_mut(&entity).expect("alive");
                    expected.owned = Some(v.to_string());
                }
            }
        }
    }

    fn change(
        &mut self,
        at: usize,
        real: impl FnOnce(&mut World, Entity) -> bool,
        model: impl FnOnce(&mut Expected),
    ) {
        let Some(entity) = self.pick(at) else { return };
        let expected = self.expected.get_mut(&entity);
        let alive = expected.is_some();
        if let Some(expected) = expected {
            model(expected);
        }
        assert_eq!(real(&mut self.world, entity), alive);
    }

    fn check(&mut self) {
        assert_eq!(self.world.len(), self.expected.len());
        for &entity in &self.log {
            let expected = self.expected.get(&entity);
            assert_eq!(self.world.is_alive(entity), expected.is_some());
            let nothing = Expected::default();
            let expected = expected.unwrap_or(&nothing);
            assert_eq!(self.look(entity), *expected, "{entity:?}");
        }
        self.check_links();
        self.check_queries();
    }

    fn look(&self, entity: Entity) -> Expected {
        let world = &self.world;
        Expected {
            plain: world.get::<Plain>(entity).map(|c| c.0),
            owned: world.get::<Owned>(entity).map(|c| c.0.clone()),
            fleeting: world.get::<Fleeting>(entity).map(|c| c.0),
            marker: world.has::<Marker>(entity),
            parent: world.get::<ChildOf>(entity).map(|c| c.0),
            follows: world.get::<Follows>(entity).map(|c| c.0),
        }
    }

    fn check_links(&self) {
        for &target in &self.log {
            let mut children = self.world.sources::<ChildOf>(target).to_vec();
            let mut followers = self.world.sources::<Follows>(target).to_vec();
            children.sort_unstable();
            followers.sort_unstable();
            assert_eq!(children, self.having(|e| e.parent == Some(target)));
            assert_eq!(followers, self.having(|e| e.follows == Some(target)));
        }
    }

    fn having(&self, test: impl Fn(&Expected) -> bool) -> Vec<Entity> {
        let matching = self.expected.iter().filter(|(_, expected)| test(expected));
        matching.map(|(&entity, _)| entity).collect()
    }

    /// Every way of visiting a query's matches finds the same ones.
    fn check_queries(&mut self) {
        macro_rules! check {
            ($data:ty, $filter:ty, $test:expr) => {{
                let mut state = self.world.query_filtered::<(Entity, $data), $filter>();
                let mut query = state.on(&mut self.world);
                let mut found: Vec<Entity> = query.iter().map(|(entity, _)| entity).collect();
                let mut folded = Vec::new();
                query.iter_mut().for_each(|(entity, _)| folded.push(entity));
                assert_eq!(found, folded);
                let looked_up = self.log.iter().filter(|&&entity| query.contains(entity));
                let mut looked_up: Vec<Entity> = looked_up.copied().collect();
                found.sort_unstable();
                looked_up.sort_unstable();
                assert_eq!(found, looked_up);
                let test: fn(&Expected) -> bool = $test;
                assert_eq!(found, self.having(test), stringify!($data, $filter));
            }};
        }
        check!(&Plain, (), |e| e.plain.is_some());
        check!((&Plain, &Fleeting), (), |e| e.plain.is_some()
            && e.fleeting.is_some());
        check!(&Owned, (With<Marker>, Without<Plain>), |e| {
            e.owned.is_some() && e.marker && e.plain.is_none()
        });
        check!(Option<&Fleeting>, Without<Marker>, |e| !e.marker);
        check!(&Follows, flux_ecs::Or<(With<Plain>, With<Marker>)>, |e| {
            e.follows.is_some() && (e.plain.is_some() || e.marker)
        });

        let presence =
            |query: Query<(Entity, Has<Plain>, Has<Fleeting>)>| query.iter().collect::<Vec<_>>();
        for (entity, plain, fleeting) in self.world.run_system(presence).unwrap() {
            let expected = &self.expected[&entity];
            assert_eq!(plain, expected.plain.is_some());
            assert_eq!(fleeting, expected.fleeting.is_some());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 300 }))]
    #[test]
    fn a_world_behaves_like_its_model(ops in prop::collection::vec(op(), 1..if cfg!(miri) { 25 } else { 150 })) {
        let mut model = Model::default();
        for op in ops {
            model.apply(op);
            model.check();
        }
    }

    /// `Changed` reports exactly the entities written since the last look, no
    /// matter how they moved about in between.
    #[test]
    fn exact_change_detection_is_exact(
        ops in prop::collection::vec((op(), any::<bool>()), 1..if cfg!(miri) { 15 } else { 100 }),
    ) {
        let mut model = Model::default();
        let mut changed = model.world.query_filtered::<(Entity, &Owned), Changed<Owned>>();
        for (op, look) in ops {
            model.apply(op);
            if look {
                let query = changed.on(&mut model.world);
                let found: BTreeSet<Entity> = query.iter().map(|(entity, _)| entity).collect();
                let has_value = |e: &Entity| model.expected.get(e).is_some_and(|e| e.owned.is_some());
                let written = std::mem::take(&mut model.written);
                let expected: BTreeSet<Entity> = written.into_iter().filter(has_value).collect();
                prop_assert_eq!(found, expected);
            }
        }
    }
}
