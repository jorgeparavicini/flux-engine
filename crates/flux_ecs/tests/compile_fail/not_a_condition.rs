use flux_ecs::IntoSystems;

fn walk() {}
fn run() {}

fn main() {
    let _ = walk.run_if(run);
}
