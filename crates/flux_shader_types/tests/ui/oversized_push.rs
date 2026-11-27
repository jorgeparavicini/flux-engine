// 132 bytes: one word past the push-constant block.
#[repr(C)]
struct TooBig {
    words: [u32; 33],
}

const _: () = flux_shader_types::assert_push_constants::<TooBig>();

fn main() {}
