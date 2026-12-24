use crate::{Data, Engine, Position, Stunned, Velocity, body, integrate_row};
use flecs_ecs::prelude::*;

#[derive(Component)]
struct Selected;

/// The C library through its official Rust bindings.
pub struct Flecs;

impl Engine for Flecs {
    const NAME: &'static str = "flecs";
    type World = World;
    type Entity = Entity;
    type Moving = Query<(&'static mut Position, &'static Velocity)>;
    type Fragmented = Query<&'static mut Data>;
    type Reading = ();

    fn world() -> World {
        let world = World::new();
        world
            .component::<Selected>()
            .add_trait::<flecs::DontFragment>();
        world
    }

    /// Deferred, so that each entity goes straight to its final table.
    fn spawn_each(world: &mut World, count: usize) -> Vec<Entity> {
        (0..count)
            .map(|_| {
                let (transform, position, rotation, velocity) = body();
                world.defer_begin();
                let entity = world
                    .entity()
                    .set(transform)
                    .set(position)
                    .set(rotation)
                    .set(velocity)
                    .id();
                world.defer_end();
                entity
            })
            .collect()
    }

    fn spawn_bulk(world: &mut World, count: usize) {
        let (transform, position, rotation, velocity) = body();
        world
            .entity_bulk(u32::try_from(count).expect("a benchmark's worth"))
            .set(&vec![transform; count])
            .set(&vec![position; count])
            .set(&vec![rotation; count])
            .set(&vec![velocity; count])
            .build();
    }

    fn spawn_fragments(world: &mut World, count: usize) {
        macro_rules! spawn {
            ($($fragment:ident),+) => {
                $(for _ in 0..count {
                    world.entity().set(crate::$fragment(0.0)).set(Data(1.0));
                })+
            };
        }
        for_each_fragment!(spawn);
    }

    fn despawn_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).destruct();
        }
    }

    fn moving(world: &mut World) -> Self::Moving {
        world.new_query()
    }

    fn integrate(_world: &mut World, query: &mut Self::Moving) {
        query.each(|(position, velocity)| integrate_row(position, velocity));
    }

    fn integrate_in_loop(world: &mut World, query: &mut Self::Moving) {
        // Its queries only take callbacks.
        Self::integrate(world, query);
    }

    fn fragmented(world: &mut World) -> Self::Fragmented {
        world.new_query()
    }

    fn double(_world: &mut World, query: &mut Self::Fragmented) {
        query.each(|data| data.0 *= 2.0);
    }

    fn add_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).set(Stunned(1.0));
        }
    }

    fn remove_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).remove(Stunned::id());
        }
    }

    fn toggle_each(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).add(Selected::id());
        }
        for &entity in entities {
            world.entity_from_id(entity).remove(Selected::id());
        }
    }

    fn reading(_world: &mut World) -> Self::Reading {}

    fn lookup(world: &mut World, (): &mut (), entities: &[Entity]) -> f32 {
        entities
            .iter()
            .map(|&entity| {
                world
                    .entity_from_id(entity)
                    .get::<&Position>(|position| position.0[0])
            })
            .sum()
    }
}
