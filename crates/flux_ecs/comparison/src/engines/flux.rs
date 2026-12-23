use crate::{Data, Engine, Position, Stunned, Velocity, body, integrate_row};
use flux_ecs::{Entity, QueryState, World};

pub struct Flux;

impl Engine for Flux {
    const NAME: &'static str = "flux";
    type World = World;
    type Entity = Entity;
    type Moving = QueryState<(&'static mut Position, &'static Velocity)>;
    type Fragmented = QueryState<&'static mut Data>;

    fn world() -> World {
        World::new()
    }

    fn spawn_each(world: &mut World, count: usize) -> Vec<Entity> {
        (0..count).map(|_| world.spawn(body())).collect()
    }

    fn spawn_bulk(world: &mut World, count: usize) {
        for _ in 0..count {
            world.spawn(body());
        }
    }

    fn spawn_fragments(world: &mut World, count: usize) {
        macro_rules! spawn {
            ($($fragment:ident),+) => {
                $(for _ in 0..count {
                    world.spawn((crate::$fragment(0.0), Data(1.0)));
                })+
            };
        }
        for_each_fragment!(spawn);
    }

    fn despawn_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.despawn(entity);
        }
    }

    fn moving(_world: &mut World) -> Self::Moving {
        QueryState::new()
    }

    fn integrate(world: &mut World, query: &mut Self::Moving) {
        world
            .query(query)
            .for_each(|(position, velocity)| integrate_row(position, velocity));
    }

    fn fragmented(_world: &mut World) -> Self::Fragmented {
        QueryState::new()
    }

    fn double(world: &mut World, query: &mut Self::Fragmented) {
        world.query(query).for_each(|data| data.0 *= 2.0);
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

    fn lookup(world: &mut World, entities: &[Entity]) -> f32 {
        entities
            .iter()
            .filter_map(|&entity| world.get::<Position>(entity))
            .map(|position| position.0[0])
            .sum()
    }
}
