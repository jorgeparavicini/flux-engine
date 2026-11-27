//! This crate's own catalog: its GLSL in `shaders/`, its Rust shader crate
//! in `rust/`.

fn main() -> Result<(), flux_shader_build::Error> {
    flux_shader_build::ShaderCatalog::new()
        .glsl_dir("shaders")
        .rust_crate("rust")
        .build()
}
