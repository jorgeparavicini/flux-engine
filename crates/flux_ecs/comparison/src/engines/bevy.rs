use crate::{Data, Engine, Position, Stunned, Velocity, body, integrate_row};
use bevy_ecs::prelude::{Entity, QueryState, World};

pub struct Bevy;

impl Engine for Bevy {
    const NAME: &'static str = "bevy";
    type World = World;
    type Entity = Entity;
    type Moving = QueryState<(&'static mut Position, &'static Velocity)>;
    type Fragmented = QueryState<&'static mut Data>;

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

    fn lookup(world: &mut World, entities: &[Entity]) -> f32 {
        entities
            .iter()
            .filter_map(|&entity| world.get::<Position>(entity))
            .map(|position| position.0[0])
            .sum()
    }
}
