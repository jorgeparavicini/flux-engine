use crate::{Data, Engine, Position, Stunned, Velocity, body, integrate_row};
use hecs::{Entity, PreparedQuery, World};

pub struct Selected;

pub struct Hecs;

impl Engine for Hecs {
    const NAME: &'static str = "hecs";
    type World = World;
    type Entity = Entity;
    type Moving = PreparedQuery<(&'static mut Position, &'static Velocity)>;
    type Fragmented = PreparedQuery<&'static mut Data>;
    type Selected =
        PreparedQuery<hecs::With<(&'static mut Position, &'static Velocity), &'static Selected>>;
    type Unselected =
        PreparedQuery<hecs::Without<(&'static mut Position, &'static Velocity), &'static Selected>>;
    type Reading = ();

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
            world.despawn(entity).expect("entity is alive");
        }
    }

    fn moving(_world: &mut World) -> Self::Moving {
        PreparedQuery::new()
    }

    fn integrate(world: &mut World, query: &mut Self::Moving) {
        query
            .query_mut(world)
            .for_each(|(position, velocity)| integrate_row(position, velocity));
    }

    fn integrate_in_loop(world: &mut World, query: &mut Self::Moving) {
        for (position, velocity) in query.query_mut(world) {
            integrate_row(position, velocity);
        }
    }

    fn fragmented(_world: &mut World) -> Self::Fragmented {
        PreparedQuery::new()
    }

    fn double(world: &mut World, query: &mut Self::Fragmented) {
        query.query_mut(world).for_each(|data| data.0 *= 2.0);
    }

    fn add_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world
                .insert_one(entity, Stunned(1.0))
                .expect("entity is alive");
        }
    }

    fn remove_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world
                .remove_one::<Stunned>(entity)
                .expect("entity is stunned");
        }
    }

    fn select(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.insert_one(entity, Selected).expect("entity is alive");
        }
    }

    fn deselect(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world
                .remove_one::<Selected>(entity)
                .expect("entity is selected");
        }
    }

    fn selected(_world: &mut World) -> Self::Selected {
        PreparedQuery::new()
    }

    fn integrate_selected(world: &mut World, query: &mut Self::Selected) -> usize {
        let mut count = 0;
        query.query_mut(world).for_each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
    }

    fn unselected(_world: &mut World) -> Self::Unselected {
        PreparedQuery::new()
    }

    fn integrate_unselected(world: &mut World, query: &mut Self::Unselected) -> usize {
        let mut count = 0;
        query.query_mut(world).for_each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
    }

    fn reading(_world: &mut World) -> Self::Reading {}

    fn lookup(world: &mut World, (): &mut (), entities: &[Entity]) -> f32 {
        let view = world.view_mut::<&Position>();
        entities
            .iter()
            .filter_map(|&entity| view.get(entity))
            .map(|position| position.0[0])
            .sum()
    }
}
