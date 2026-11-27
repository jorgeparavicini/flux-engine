//! Compiles the engine's shaders into the catalog `pipeline::shader::shaders`
//! includes: the GLSL in `shaders/`, and with the `rust-shaders` feature the
//! Rust shader crate (`<repo>/shaders/flux_shaders`).

fn main() -> Result<(), flux_shader_build::Error> {
    let catalog = flux_shader_build::ShaderCatalog::new()
        .engine_path("crate")
        .glsl_dir("shaders");
    #[cfg(feature = "rust-shaders")]
    let catalog = catalog.rust_crate("../../../shaders/flux_shaders");
    catalog.build()
}
