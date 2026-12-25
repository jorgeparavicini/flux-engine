# flux_ecs

The entity component system of the Flux engine.

```rust
use flux_ecs::{Commands, Component, Entity, IntoSystems, Query, Res, Resource, Schedule, World};

#[derive(Component)]
struct Position(f32);
#[derive(Component)]
struct Velocity(f32);
#[derive(Resource)]
struct Time { delta: f32 }

fn integrate(time: Res<Time>, mut bodies: Query<(&mut Position, &Velocity)>) {
    for (position, velocity) in &mut bodies {
        position.0 += velocity.0 * time.delta;
    }
}

fn despawn_far(bodies: Query<(Entity, &Position)>, mut commands: Commands) {
    for (entity, position) in &bodies {
        if position.0 > 100.0 {
            commands.entity(entity).despawn();
        }
    }
}

let mut world = World::new();
world.insert_resource(Time { delta: 0.5 });
world.spawn_batch((0..100).map(|n| (Position(0.0), Velocity(n as f32))));

let mut schedule = Schedule::new();
schedule.add((integrate, despawn_far).chain());
schedule.run(&mut world)?;
# Ok::<(), flux_ecs::ScheduleError>(())
```

Something happened, and someone else should know? Send an event for systems to
read, or a signal for observers to act on at once:

```rust
use flux_ecs::{Component, EventReader, EventWriter, On, Query, Schedule, Signal, World};

#[derive(Component)]
struct Health(u32);

/// Dealt with on the spot by whoever observes it.
struct Hit(u32);
impl Signal for Hit {}

/// Waits for systems to read it, until the frame after next.
struct Scream;

fn listen(mut screams: EventReader<Scream>) {
    println!("{} screams", screams.read().count());
}

let mut world = World::new();
world.observe(|on: On<Hit>, mut healths: Query<&mut Health>, mut screams: EventWriter<Scream>| {
    if let Some(Ok(health)) = on.target().map(|target| healths.get_mut(target)) {
        health.0 = health.0.saturating_sub(on.signal().0);
        screams.send(Scream);
    }
});
let player = world.spawn(Health(10));

let mut frame = Schedule::new();
frame.add(listen);
for _ in 0..3 {
    world.signal_at(player, Hit(3));
    frame.run(&mut world)?;
    // Without this, events are kept forever. With fixed steps, call it only
    // once every schedule that has them has run since the last call.
    world.end_frame();
}
assert_eq!(world.get::<Health>(player).unwrap().0, 1);
# Ok::<(), flux_ecs::ScheduleError>(())
```

`cargo run -p flux_ecs --example asteroids` is a small game without graphics
that shows how the pieces fit together.

## What to expect

- **The outcome never depends on threads.** Systems run in parallel where
  nobody can tell, entity ids included.
- **Ordering is explicit or reported.** `Schedule::implicit_order` lists the
  pairs of systems that only the order of setup code keeps apart.
- **A system sees everything done by those it goes after**, commands included.
  There are no sync points to place.
- **A failing system cancels what was told to go after it**, not the frame. When
  it runs again it misses no change, nor any event that is still there.
- **Storage to suit.** Tables for speed; `#[component(sparse)]` for what comes
  and goes. Sparse markers are single bits: toggling one moves nothing, and
  queries test 64 entities at once.
- **Change detection you can choose.** `#[component(tracked)]` is exact per
  entity; everything else is tracked per 256 rows for next to nothing.
- **Required components.** `#[component(requires(Velocity, Health = Health(100)))]`
  completes an entity in the same step.
- **Relations** such as `ChildOf(parent)` are components with an index and a
  policy for when the target dies.
- **Mistakes are compile errors** where that is possible: a query that aliases
  itself, `Changed` on an untracked component, writing a relation in place.

## What it does not do

- No components defined at run time, and no reflection. `World::components`
  yields every value as `dyn Any`, which is enough for a read-only
  inspector or a save file.
- One target per relation and source; no wildcard queries over relations.
- It needs the nightly compiler that the engine pins.

[DESIGN.md](DESIGN.md) explains how it works and what was traded for what.
[comparison](comparison) measures it against bevy, hecs, shipyard and flecs.
