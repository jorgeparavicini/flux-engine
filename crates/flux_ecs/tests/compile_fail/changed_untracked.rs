use flux_ecs::{Changed, Component, Query};

#[derive(Component)]
struct Health(u32);

fn react(_: Query<&Health, Changed<Health>>) {}

fn main() {
    flux_ecs::World::new().run_system(react).unwrap();
}
