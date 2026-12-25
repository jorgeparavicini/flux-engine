use crate::{
    Data, Engine, Position, Rotation, Scheduled, Stunned, TracksChanges, Transform, Velocity, body,
    integrate_row,
};
use flux_ecs::{
    Changed, Commands, Component, Entity, Query, QueryState, Schedule, With, Without, World,
};

#[derive(Component)]
#[component(sparse)]
pub struct Selected;

#[derive(Component)]
#[component(sparse)]
pub struct Burning(pub f32);

#[derive(Component)]
#[component(tracked)]
pub struct Tracked(pub f32);

pub struct Flux;

impl Engine for Flux {
    const NAME: &'static str = "flux";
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
        (0..count).map(|_| world.spawn(body())).collect()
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
            .on(world)
            .iter_mut()
            .for_each(|(position, velocity)| integrate_row(position, velocity));
    }

    fn integrate_in_loop(world: &mut World, query: &mut Self::Moving) {
        for (position, velocity) in &mut query.on(world) {
            integrate_row(position, velocity);
        }
    }

    fn fragmented(world: &mut World) -> Self::Fragmented {
        world.query()
    }

    fn double(world: &mut World, query: &mut Self::Fragmented) {
        query.on(world).iter_mut().for_each(|data| data.0 *= 2.0);
    }

    fn add_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.insert(entity, Stunned(1.0));
        }
    }

    fn remove_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.remove::<Stunned>(entity);
        }
    }

    fn attach_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.insert(entity, Burning(1.0));
        }
    }

    fn detach_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.remove::<Burning>(entity);
        }
    }

    fn select(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.insert(entity, Selected);
        }
    }

    fn deselect(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.remove::<Selected>(entity);
        }
    }

    fn selected(world: &mut World) -> Self::Selected {
        world.query_filtered()
    }

    fn integrate_selected(world: &mut World, query: &mut Self::Selected) -> usize {
        let mut count = 0;
        query.on(world).iter_mut().for_each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
    }

    fn unselected(world: &mut World) -> Self::Unselected {
        world.query_filtered()
    }

    fn integrate_unselected(world: &mut World, query: &mut Self::Unselected) -> usize {
        let mut count = 0;
        query.on(world).iter_mut().for_each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
    }

    fn reading(world: &mut World) -> Self::Reading {
        world.query()
    }

    fn lookup(world: &mut World, reading: &mut Self::Reading, entities: &[Entity]) -> f32 {
        let positions = reading.read(world);
        let positions = positions.lookup();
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

impl Scheduled for Flux {
    type Schedule = Schedule;

    fn schedule(world: &mut World, single_threaded: bool) -> Schedule {
        world.spawn(body());
        let mut schedule = Schedule::new();
        schedule.add((a, b, c, d, e, f, g, h));
        schedule.single_threaded(single_threaded);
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
        let mut schedule = Schedule::new();
        schedule.add(replace);
        schedule
    }

    fn run(world: &mut World, schedule: &mut Schedule) {
        schedule.run(world).expect("no system fails");
    }
}

impl TracksChanges for Flux {
    type Changed = QueryState<&'static Tracked, Changed<Tracked>>;

    fn spawn_tracked(world: &mut World, count: usize) -> Vec<Entity> {
        world.spawn_batch((0..count).map(|_| Tracked(0.0)))
    }

    fn write_tracked(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.get_mut::<Tracked>(entity).expect("tracked").0 += 1.0;
        }
    }

    fn changed(world: &mut World) -> Self::Changed {
        world.query_filtered()
    }

    fn visit_changed(world: &mut World, query: &mut Self::Changed) -> usize {
        query.on(world).iter().count()
    }
}
