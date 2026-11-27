//! A crate's own shaders beside the engine's: its own pipelines, on the
//! engine's one layout.

use external_shaders::shaders;
use flux_renderer_api::settings::{AppInfo, RendererSettings};
use flux_renderer_vulkan::ash::vk;
use flux_renderer_vulkan::{
    GlobalDescriptors, GraphicsPipelineDesc, GraphicsPipelines, PipelineBackend, RenderDevice,
    forward_pipeline_desc, shaders as engine_shaders, take_validation_errors,
};

#[test]
fn names_never_alias_across_catalogs() {
    assert_eq!(
        shaders::forward::VERTEX.name,
        engine_shaders::forward::VERTEX.name
    );
    assert_ne!(
        shaders::forward::VERTEX,
        engine_shaders::forward::VERTEX,
        "same name, different shaders"
    );
}

#[test]
fn own_shaders_get_own_pipelines_on_the_engine_layout() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux external shader tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let table = GlobalDescriptors::new(&device).expect("global descriptors");
        let mut pipelines =
            GraphicsPipelines::new(&device, &table, PipelineBackend::preferred(&device), None)
                .expect("pipeline registry");

        // Identical but for the shaders: the engine's forward pass, and this
        // crate's `forward` (which samples the bindless table).
        let engine_forward =
            forward_pipeline_desc(vk::Format::R8G8B8A8_UNORM, vk::Format::D32_SFLOAT);
        let own_forward = GraphicsPipelineDesc {
            vertex: &shaders::forward::VERTEX,
            fragment: Some(&shaders::forward::FRAGMENT),
            ..engine_forward.clone()
        };
        // GLSL vertex, Rust fragment, both this crate's.
        let tint = GraphicsPipelineDesc {
            name: "tint",
            fragment: Some(&shaders::rust::tint::FRAGMENT),
            ..own_forward.clone()
        };

        let engine_id = pipelines
            .get_or_create(&device, &engine_forward)
            .expect("engine forward");
        let own_id = pipelines
            .get_or_create(&device, &own_forward)
            .expect("own forward");
        let tint_id = pipelines.get_or_create(&device, &tint).expect("tint");

        assert_ne!(engine_id, own_id, "a same-named shader is not the engine's");
        assert_ne!(own_id, tint_id);
        assert_eq!(pipelines.len(), 3);

        drop(pipelines);
        drop(table);
        device.wait_idle();
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}
