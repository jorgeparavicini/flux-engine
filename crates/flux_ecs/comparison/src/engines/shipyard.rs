use crate::{Data, Engine, Position, Stunned, Velocity, body, integrate_row};
use shipyard::{EntityId, Get, IntoIter, View, ViewMut, World};

#[derive(shipyard::Component)]
struct Selected;

/// Sparse sets rather than archetypes: cheap structural change, costlier
/// multi-component iteration.
pub struct Shipyard;

impl Engine for Shipyard {
    const NAME: &'static str = "shipyard";
    type World = World;
    type Entity = EntityId;
    type Moving = ();
    type Fragmented = ();
    type Reading = ();

    fn world() -> World {
        World::new()
    }

    fn spawn_each(world: &mut World, count: usize) -> Vec<EntityId> {
        (0..count).map(|_| world.add_entity(body())).collect()
    }

    fn spawn_bulk(world: &mut World, count: usize) {
        world.bulk_add_entity((0..count).map(|_| body()));
    }

    fn spawn_fragments(world: &mut World, count: usize) {
        macro_rules! spawn {
            ($($fragment:ident),+) => {
                $(world.bulk_add_entity((0..count).map(|_| (crate::$fragment(0.0), Data(1.0))));)+
            };
        }
        for_each_fragment!(spawn);
    }

    fn despawn_each(world: &mut World, entities: &[EntityId]) {
        for &entity in entities {
            world.delete_entity(entity);
        }
    }

    fn moving(_world: &mut World) {}

    fn integrate(world: &mut World, (): &mut ()) {
        world.run(
            |mut positions: ViewMut<Position>, velocities: View<Velocity>| {
                (&mut positions, &velocities)
                    .iter()
                    .for_each(|(position, velocity)| integrate_row(position, velocity));
            },
        );
    }

    fn integrate_in_loop(world: &mut World, (): &mut ()) {
        world.run(
            |mut positions: ViewMut<Position>, velocities: View<Velocity>| {
                for (position, velocity) in (&mut positions, &velocities).iter() {
                    integrate_row(position, velocity);
                }
            },
        );
    }

    fn fragmented(_world: &mut World) {}

    fn double(world: &mut World, (): &mut ()) {
        world.run(|mut data: ViewMut<Data>| {
            (&mut data).iter().for_each(|data| data.0 *= 2.0);
        });
    }

    fn add_each(world: &mut World, entities: &[EntityId]) {
        for &entity in entities {
            world.add_component(entity, (Stunned(1.0),));
        }
    }

    fn remove_each(world: &mut World, entities: &[EntityId]) {
        for &entity in entities {
            world.remove::<(Stunned,)>(entity);
        }
    }

    fn toggle_each(world: &mut World, entities: &[EntityId]) {
        for &entity in entities {
            world.add_component(entity, (Selected,));
        }
        for &entity in entities {
            world.remove::<(Selected,)>(entity);
        }
    }

    fn reading(_world: &mut World) -> Self::Reading {}

    fn lookup(world: &mut World, (): &mut (), entities: &[EntityId]) -> f32 {
        world.run(|positions: View<Position>| {
            entities
                .iter()
                .filter_map(|&entity| (&positions).get(entity).ok())
                .map(|position| position.0[0])
                .sum()
        })
    }
}
