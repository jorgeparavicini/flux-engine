use flux_ecs::{ChildOf, World};

fn main() {
    World::new().query::<&mut ChildOf>();
}
