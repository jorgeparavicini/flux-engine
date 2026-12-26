use flux_ecs::{IntoSystems, condition};

fn walk() {}
fn paused(_: u32) -> bool {
    true
}

fn main() {
    let _ = walk.run_if(paused);
    let _ = condition::not(paused);
}
