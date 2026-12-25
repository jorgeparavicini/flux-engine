use flux_ecs::Local;

struct State(u32);

fn count(_: Local<State>) {}

fn main() {}
