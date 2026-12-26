//! A game of asteroids that plays itself, without graphics: spawning,
//! movement, collisions, scores and a clean end.
//!
//! `cargo run -p flux_ecs --example asteroids`

use flux_ecs::{
    Add, ChildOf, Commands, Component, Entity, EventReader, EventWriter, Has, IntoSystems, On,
    Query, QueryData, Res, ResMut, Resource, Schedule, ScheduleError, Single, SystemSet, With,
    World, condition,
};

#[derive(Component, Clone, Copy)]
struct Position([f32; 2]);

#[derive(Component)]
struct Velocity([f32; 2]);

#[derive(Component)]
struct Radius(f32);

#[derive(Component)]
struct Ship;

/// How often it can still split.
#[derive(Component)]
struct Asteroid(u32);

/// A child of every asteroid; it goes when the asteroid does.
#[derive(Component)]
struct Dust;

/// Comes and goes, so it is kept out of the ship's table.
#[derive(Component)]
#[component(sparse)]
struct Shield {
    seconds: f32,
}

#[derive(Resource)]
struct Time {
    delta: f32,
}

#[derive(Resource, Default)]
struct Score(u32);

/// Exists once the ship was hit.
#[derive(Resource)]
struct GameOver;

/// The ship ran into an asteroid.
struct Collision {
    asteroid: Entity,
}

#[derive(Debug, PartialEq)]
enum Phase {
    Simulate,
    React,
}
impl SystemSet for Phase {}

#[derive(QueryData)]
struct Body {
    position: &'static mut Position,
    velocity: &'static Velocity,
}

/// A plugin is a function.
fn asteroids(world: &mut World, schedule: &mut Schedule) {
    world.insert_resource(Time { delta: 0.1 });
    world.insert_resource(Score::default());
    world.observe(give_dust);

    world.spawn((
        Ship,
        Position([0.0; 2]),
        Radius(1.0),
        Shield { seconds: 11.5 },
    ));
    world.spawn_batch((0..60_u8).map(|n| {
        let angle = f32::from(n);
        let distance = 10.0 + f32::from(n);
        let (sin, cos) = angle.sin_cos();
        (
            Asteroid(2),
            Position([cos * distance, sin * distance]),
            Velocity([-cos, -sin]),
            Radius(1.0),
        )
    }));

    schedule
        .add((integrate, find_collisions).chain().in_set(Phase::Simulate))
        .add((drain_shield, split_asteroids).in_set(Phase::React))
        .add(end_game.after(split_asteroids))
        .order_sets(Phase::Simulate, Phase::React);
}

fn give_dust(on: On<Add, Asteroid>, mut commands: Commands) {
    for &asteroid in on.entities() {
        commands.spawn((Dust, ChildOf(asteroid)));
    }
}

fn integrate(time: Res<Time>, mut bodies: Query<Body>) {
    bodies.par_for_each(|body| {
        for (position, velocity) in body.position.0.iter_mut().zip(body.velocity.0) {
            *position = velocity.mul_add(time.delta, *position);
        }
    });
}

fn find_collisions(
    ship: Single<(&Position, &Radius), With<Ship>>,
    asteroids: Query<(Entity, &Position, &Radius), With<Asteroid>>,
    mut collisions: EventWriter<Collision>,
) {
    let (ship, ship_radius) = *ship;
    for (asteroid, position, radius) in &asteroids {
        let offset = [position.0[0] - ship.0[0], position.0[1] - ship.0[1]];
        if offset[0].hypot(offset[1]) < radius.0 + ship_radius.0 {
            collisions.send(Collision { asteroid });
        }
    }
}

fn drain_shield(
    time: Res<Time>,
    mut shields: Query<(Entity, &mut Shield)>,
    mut commands: Commands,
) {
    for (entity, shield) in &mut shields {
        shield.seconds -= time.delta;
        if shield.seconds <= 0.0 {
            commands.entity(entity).remove::<Shield>();
        }
    }
}

fn split_asteroids(
    mut collisions: EventReader<Collision>,
    asteroids: Query<(&Asteroid, &Position, &Velocity, &Radius)>,
    mut score: ResMut<Score>,
    mut commands: Commands,
) {
    for Collision { asteroid } in collisions.read() {
        let Ok((Asteroid(splits), position, velocity, radius)) = asteroids.get(*asteroid) else {
            continue;
        };
        score.0 += 1;
        commands.entity(*asteroid).despawn();
        let [x, y] = velocity.0;
        for turned in [[-y, x], [y, -x]].into_iter().filter(|_| *splits > 0) {
            commands.spawn((
                Asteroid(splits - 1),
                *position,
                Velocity(turned),
                Radius(radius.0 / 2.0),
            ));
        }
    }
}

fn end_game(
    mut collisions: EventReader<Collision>,
    ship: Single<(Entity, Has<Shield>), With<Ship>>,
    mut commands: Commands,
) {
    let (ship, is_shielded) = *ship;
    // Read either way, or hits on the shield would count once it is gone.
    let is_hit = collisions.read().count() > 0;
    if is_hit && !is_shielded {
        commands.entity(ship).despawn();
        commands.insert_resource(GameOver);
    }
}

fn announce(score: Res<Score>, asteroids: Query<&Asteroid>, dust: Query<&Dust>) {
    println!(
        "The ship is gone after {} hits; {} asteroids fly on.",
        score.0,
        asteroids.count()
    );
    assert_eq!(asteroids.count(), dust.count(), "no asteroid without dust");
}

fn main() -> Result<(), ScheduleError> {
    let mut world = World::new();
    let mut schedule = Schedule::new();
    asteroids(&mut world, &mut schedule);
    schedule.add(
        announce
            .after(end_game)
            .run_if(condition::resource_exists::<GameOver>),
    );

    while world.resource::<GameOver>().is_none() {
        schedule.run(&mut world)?;
        world.end_frame();
    }
    Ok(())
}
