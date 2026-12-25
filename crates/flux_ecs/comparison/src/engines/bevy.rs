use crate::{
    Data, Engine, Position, Rotation, Scheduled, Stunned, TracksChanges, Transform, Velocity, body,
    integrate_row,
};
use bevy_ecs::prelude::{
    Commands, Component, Entity, IntoScheduleConfigs, Query, QueryState, Schedule, With, Without,
    World,
};
use bevy_ecs::query::Changed;
use bevy_ecs::schedule::SingleThreadedExecutor;
use bevy_ecs::system::SystemState;
use bevy_tasks::{ComputeTaskPool, TaskPool};

#[derive(Component)]
#[component(storage = "SparseSet")]
pub struct Selected;

#[derive(Component)]
#[component(storage = "SparseSet")]
pub struct Burning(pub f32);

#[derive(Component)]
pub struct Tracked(pub f32);

pub struct Bevy;

impl Engine for Bevy {
    const NAME: &'static str = "bevy";
    type World = World;
    type Entity = Entity;
    type Moving = QueryState<(&'static mut Position, &'static Velocity)>;
    type Fragmented = QueryState<&'static mut Data>;
    type Selected = QueryState<(&'static mut Position, &'static Velocity), With<Selected>>;
    type Unselected = QueryState<(&'static mut Position, &'static Velocity), Without<Selected>>;
    type Reading = QueryState<&'static Position>;

    fn world() -> World {
        World::new()
    }

    fn spawn_each(world: &mut World, count: usize) -> Vec<Entity> {
        (0..count).map(|_| world.spawn(body()).id()).collect()
    }

    fn spawn_bulk(world: &mut World, count: usize) {
        world.spawn_batch((0..count).map(|_| body()));
    }

    fn spawn_fragments(world: &mut World, count: usize) {
        macro_rules! spawn {
            ($($fragment:ident),+) => {
                $(world.spawn_batch((0..count).map(|_| (crate::$fragment(0.0), Data(1.0))));)+
            };
        }
        for_each_fragment!(spawn);
    }

    fn despawn_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.despawn(entity);
        }
    }

    fn moving(world: &mut World) -> Self::Moving {
        world.query()
    }

    fn integrate(world: &mut World, query: &mut Self::Moving) {
        query
            .iter_mut(world)
            .for_each(|(mut position, velocity)| integrate_row(&mut position, velocity));
    }

    fn integrate_in_loop(world: &mut World, query: &mut Self::Moving) {
        for (mut position, velocity) in query.iter_mut(world) {
            integrate_row(&mut position, velocity);
        }
    }

    fn fragmented(world: &mut World) -> Self::Fragmented {
        world.query()
    }

    fn double(world: &mut World, query: &mut Self::Fragmented) {
        query.iter_mut(world).for_each(|mut data| data.0 *= 2.0);
    }

    fn add_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).insert(Stunned(1.0));
        }
    }

    fn remove_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).remove::<Stunned>();
        }
    }

    fn attach_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).insert(Burning(1.0));
        }
    }

    fn detach_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).remove::<Burning>();
        }
    }

    fn select(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).insert(Selected);
        }
    }

    fn deselect(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_mut(entity).remove::<Selected>();
        }
    }

    fn selected(world: &mut World) -> Self::Selected {
        world.query_filtered()
    }

    fn integrate_selected(world: &mut World, query: &mut Self::Selected) -> usize {
        let mut count = 0;
        query.iter_mut(world).for_each(|(mut position, velocity)| {
            integrate_row(&mut position, velocity);
            count += 1;
        });
        count
    }

    fn unselected(world: &mut World) -> Self::Unselected {
        world.query_filtered()
    }

    fn integrate_unselected(world: &mut World, query: &mut Self::Unselected) -> usize {
        let mut count = 0;
        query.iter_mut(world).for_each(|(mut position, velocity)| {
            integrate_row(&mut position, velocity);
            count += 1;
        });
        count
    }

    fn reading(world: &mut World) -> Self::Reading {
        world.query()
    }

    fn lookup(world: &mut World, reading: &mut Self::Reading, entities: &[Entity]) -> f32 {
        let positions = reading.query(world);
        entities
            .iter()
            .filter_map(|&entity| positions.get(entity).ok())
            .map(|position| position.0[0])
            .sum()
    }
}

macro_rules! systems {
    ($($name:ident: $write:ty, $read:ty;)+) => {
        $(fn $name(mut query: Query<(&mut $write, &$read)>) {
            for (write, read) in &mut query {
                std::hint::black_box((&write.0[0], &read.0[0]));
            }
        })+
    };
}
systems! {
    a: Transform, Velocity;
    b: Position, Rotation;
    c: Transform, Velocity;
    d: Position, Rotation;
    e: Transform, Velocity;
    f: Position, Rotation;
    g: Transform, Velocity;
    h: Position, Rotation;
}

impl Scheduled for Bevy {
    type Schedule = Schedule;

    fn schedule(world: &mut World, single_threaded: bool) -> Schedule {
        ComputeTaskPool::get_or_init(TaskPool::default);
        world.spawn(body());
        let mut schedule = Schedule::default();
        // The order flux gives conflicting systems without being told.
        schedule.add_systems(((a, c, e, g).chain(), (b, d, f, h).chain()));
        if single_threaded {
            schedule.set_executor(SingleThreadedExecutor::new());
        }
        schedule
    }

    fn churn(world: &mut World) -> Schedule {
        fn replace(bodies: Query<Entity, With<Velocity>>, mut commands: Commands) {
            for body in &bodies {
                commands.entity(body).despawn();
                commands.spawn(crate::body());
            }
        }
        Self::spawn_bulk(world, 1_000);
        let mut schedule = Schedule::default();
        schedule.add_systems(replace);
        schedule.set_executor(SingleThreadedExecutor::new());
        schedule
    }

    fn run(world: &mut World, schedule: &mut Schedule) {
        schedule.run(world);
    }
}

impl TracksChanges for Bevy {
    type Changed = SystemState<Query<'static, 'static, &'static Tracked, Changed<Tracked>>>;

    fn spawn_tracked(world: &mut World, count: usize) -> Vec<Entity> {
        world
            .spawn_batch((0..count).map(|_| Tracked(0.0)))
            .collect()
    }

    fn write_tracked(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.get_mut::<Tracked>(entity).expect("tracked").0 += 1.0;
        }
    }

    fn changed(world: &mut World) -> Self::Changed {
        SystemState::new(world)
    }

    fn visit_changed(world: &mut World, query: &mut Self::Changed) -> usize {
        let changed = query.get(world).expect("nothing is missing");
        changed.iter().count()
    }
}
