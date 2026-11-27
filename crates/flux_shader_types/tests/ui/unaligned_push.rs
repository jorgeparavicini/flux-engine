// 6 bytes: push constants are written in whole 4-byte words.
#[repr(C)]
struct Halves {
    halves: [u16; 3],
}

const _: () = flux_shader_types::assert_push_constants::<Halves>();

fn main() {}
