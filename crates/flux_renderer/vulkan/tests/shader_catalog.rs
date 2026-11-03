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

#[test]
fn every_typed_handle_is_in_the_catalog() {
    for handle in [&shaders::forward::VERTEX, &shaders::forward::FRAGMENT] {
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
