use flux_ecs::{Component, MaybeChanged, Or, With, World};

#[derive(Component)]
struct Health(u32);
#[derive(Component)]
struct Player;

fn main() {
    World::new().query_filtered::<&mut Health, Or<(With<Player>, MaybeChanged<Health>)>>();
}
