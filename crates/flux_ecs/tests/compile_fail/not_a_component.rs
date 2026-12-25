use flux_ecs::Query;

struct Health(u32);

fn react(_: Query<&Health>) {}

fn main() {}
