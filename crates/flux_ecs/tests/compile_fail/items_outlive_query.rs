use flux_ecs::{Component, World};

#[derive(Component)]
struct Health(u32);

fn main() {
    let mut world = World::new();
    let mut state = world.query::<&mut Health>();
    let mut query = state.on(&mut world);
    let first = query.iter_mut().next();
    let second = query.iter_mut().next();
    drop((first, second));
}
