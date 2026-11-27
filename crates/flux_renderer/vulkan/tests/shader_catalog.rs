//! The typed shader handles generated at build time. Naming a shader that
//! does not exist fails to compile, which is the point of this file.

use flux_renderer_vulkan::{ShaderStage, shaders};

#[test]
fn typed_handles_name_each_stage_of_a_module() {
    assert_eq!(shaders::forward::VERTEX.name, "forward");
    assert_eq!(shaders::forward::VERTEX.stage, ShaderStage::Vertex);
    assert_eq!(shaders::forward::FRAGMENT.name, "forward");
    assert_eq!(shaders::forward::FRAGMENT.stage, ShaderStage::Fragment);
}

#[cfg(feature = "rust-shaders")]
#[test]
fn rust_shaders_live_under_rust_named_by_their_entry_point() {
    let vertex = &shaders::rust::fullscreen::VERTEX;
    assert_eq!(vertex.name, "rust::fullscreen");
    assert_eq!(vertex.stage, ShaderStage::Vertex);
    assert_eq!(vertex.entry_point, c"fullscreen::vertex");

    let fragment = &shaders::rust::solid_color::FRAGMENT;
    assert_eq!(fragment.name, "rust::solid_color");
    assert_eq!(fragment.stage, ShaderStage::Fragment);
    assert_eq!(fragment.entry_point, c"solid_color::fragment");
}

#[test]
fn every_typed_handle_is_in_the_catalog() {
    let glsl = [&shaders::forward::VERTEX, &shaders::forward::FRAGMENT];
    #[cfg(feature = "rust-shaders")]
    let rust = [
        &shaders::rust::fullscreen::VERTEX,
        &shaders::rust::solid_color::FRAGMENT,
    ];
    #[cfg(not(feature = "rust-shaders"))]
    let rust = [];
    for handle in glsl.into_iter().chain(rust) {
        assert!(
            shaders::ALL
                .iter()
                .any(|listed| std::ptr::eq(*listed, handle)),
            "{} {:?} is missing from ALL",
            handle.name,
            handle.stage
        );
    }
}
