use crate::{Data, Engine, Position, Rotation, Stunned, Transform, Velocity, body, integrate_row};
use flecs_ecs::prelude::*;
use std::sync::LazyLock;

#[derive(Component)]
pub struct Selected;

type Columns = (Vec<Transform>, Vec<Position>, Vec<Rotation>, Vec<Velocity>);

/// Bulk creation wants columns, which are made in advance.
static COLUMNS: LazyLock<Columns> =
    LazyLock::new(|| (0..crate::MOST_ENTITIES).map(|_| body()).collect());

/// The C library through its official Rust bindings. Its sparse storage is not
/// used: attaching components that way measured slower than moving entities.
pub struct Flecs;

impl Engine for Flecs {
    const NAME: &'static str = "flecs";
    type World = World;
    type Entity = Entity;
    type Moving = Query<(&'static mut Position, &'static Velocity)>;
    type Fragmented = Query<&'static mut Data>;
    type Selected = Query<(&'static mut Position, &'static Velocity)>;
    type Unselected = Query<(&'static mut Position, &'static Velocity)>;
    type Reading = ();

    fn world() -> World {
        let world = World::new();
        world
            .component::<Selected>()
            .add_trait::<flecs::CanToggle>();
        world
    }

    /// Faster than deferring, per entity or as a whole.
    fn spawn_each(world: &mut World, count: usize) -> Vec<Entity> {
        (0..count)
            .map(|_| {
                let (transform, position, rotation, velocity) = body();
                world
                    .entity()
                    .set(transform)
                    .set(position)
                    .set(rotation)
                    .set(velocity)
                    .id()
            })
            .collect()
    }

    fn spawn_bulk(world: &mut World, count: usize) {
        let (transforms, positions, rotations, velocities) = &*COLUMNS;
        world
            .entity_bulk(u32::try_from(count).expect("a benchmark's worth"))
            .set(&transforms[..count])
            .set(&positions[..count])
            .set(&rotations[..count])
            .set(&velocities[..count])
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
        world
            .query::<(&mut Position, &Velocity)>()
            .set_cached()
            .build()
    }

    fn integrate(_world: &mut World, query: &mut Self::Moving) {
        query.each(|(position, velocity)| integrate_row(position, velocity));
    }

    fn integrate_in_loop(world: &mut World, query: &mut Self::Moving) {
        // Its queries only take callbacks.
        Self::integrate(world, query);
    }

    fn fragmented(world: &mut World) -> Self::Fragmented {
        world.query::<&mut Data>().set_cached().build()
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

    /// Only what an entity has can be enabled.
    fn make_selectable(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            let entity = world.entity_from_id(entity).add(Selected::id());
            entity.disable(Selected::id());
        }
    }

    fn select(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).enable(Selected::id());
        }
    }

    fn deselect(world: &mut World, entities: &[Entity]) {
        for &entity in entities {
            world.entity_from_id(entity).disable(Selected::id());
        }
    }

    fn selected(world: &mut World) -> Self::Selected {
        world
            .query::<(&mut Position, &Velocity)>()
            .with(Selected::id())
            .set_cached()
            .build()
    }

    fn integrate_selected(_world: &mut World, query: &mut Self::Selected) -> usize {
        let mut count = 0;
        query.each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
    }

    fn unselected(world: &mut World) -> Self::Unselected {
        world
            .query::<(&mut Position, &Velocity)>()
            .without(Selected::id())
            .set_cached()
            .build()
    }

    fn integrate_unselected(_world: &mut World, query: &mut Self::Unselected) -> usize {
        let mut count = 0;
        query.each(|(position, velocity)| {
            integrate_row(position, velocity);
            count += 1;
        });
        count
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
