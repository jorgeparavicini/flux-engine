use flux_ecs::Schedule;

fn system(_: u32) {}

fn main() {
    Schedule::new().add(system);
}
