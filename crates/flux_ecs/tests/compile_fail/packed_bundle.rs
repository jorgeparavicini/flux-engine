use flux_ecs::{Bundle, Component};

#[derive(Component)]
struct Small(u8);
#[derive(Component)]
struct Big(u64);

#[derive(Bundle)]
#[repr(C, packed)]
struct Both {
    small: Small,
    big: Big,
}

fn main() {}
