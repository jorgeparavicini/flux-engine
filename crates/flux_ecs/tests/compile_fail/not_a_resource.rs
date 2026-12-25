use flux_ecs::{Res, ResMut};

struct Time(f32);

fn read(_: Res<Time>) {}
fn write(_: ResMut<Time>) {}

fn main() {}
