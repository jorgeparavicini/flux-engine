//! Device tests: run against any installed Vulkan implementation, including
//! lavapipe in CI. No window system is required.

use std::fs;
use std::path::{Path, PathBuf};

use flux_renderer_api::mesh::Vertex;
use flux_renderer_api::settings::{AppInfo, RendererSettings};
use flux_renderer_vulkan::ash::vk;
use flux_renderer_vulkan::{
    Blend, CacheRejection, CacheStart, CodeRejection, ColorTarget, DEFAULT_BLOCK_SIZE, DepthState,
    DynamicState, FRAMES_IN_FLIGHT, ForwardPush, FrameData, GlobalDescriptors, GpuBuffer, GpuImage,
    GpuImageDesc, GpuMemory, GraphicsPipelineDesc, GraphicsPipelines, MemoryUsage,
    PUSH_CONSTANT_BYTES, PipelineBackend, PipelineCache, PipelineId, RenderDevice, ShaderModule,
    ShaderSource, ShaderStage, StagingRing, StagingSlice, Uploader, ViewData,
    forward_pipeline_desc, shaders, take_validation_errors,
};
use glam::Vec3;

/// Records `record` into a one-shot command buffer on the graphics queue,
/// which unlike the uploader's transfer queue can also dispatch compute,
/// submits it and waits.
fn submit_on_graphics(device: &RenderDevice, record: impl FnOnce(vk::CommandBuffer)) {
    unsafe {
        let pool = device
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::TRANSIENT)
                    .queue_family_index(device.graphics.family),
                None,
            )
            .expect("command pool");
        let cmd = device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
            .expect("command buffer")[0];
        let fence = device
            .create_fence(&vk::FenceCreateInfo::default(), None)
            .expect("fence");

        device
            .begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .expect("begin");
        record(cmd);
        device.end_command_buffer(cmd).expect("end");
        let command_buffers = [cmd];
        device
            .queue_submit(
                device.graphics.raw,
                &[vk::SubmitInfo::default().command_buffers(&command_buffers)],
                fence,
            )
            .expect("submit");
        device
            .wait_for_fences(&[fence], true, u64::MAX)
            .expect("fence wait");

        device.destroy_fence(fence, None);
        device.destroy_command_pool(pool, None);
    }
}

/// Clears `target` to opaque black (and `depth`, if given, to 1.0), records
/// `draw` inside a dynamic rendering pass over them, and copies the color
/// result into `readback`, ready for the host to read. Both images must be
/// fresh (undefined layout); `target` needs transfer-source usage, and
/// `readback` must hold all of it.
fn render_and_read_back(
    device: &RenderDevice,
    target: &GpuImage,
    depth: Option<&GpuImage>,
    readback: &GpuBuffer,
    draw: impl FnOnce(vk::CommandBuffer),
) {
    let range = |aspect| {
        vk::ImageSubresourceRange::default()
            .aspect_mask(aspect)
            .level_count(1)
            .layer_count(1)
    };
    let transition = |cmd,
                      (image, aspect): (&GpuImage, vk::ImageAspectFlags),
                      old,
                      new,
                      src: (vk::PipelineStageFlags, vk::AccessFlags),
                      dst: (vk::PipelineStageFlags, vk::AccessFlags)| unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src.0,
            dst.0,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .src_access_mask(src.1)
                .dst_access_mask(dst.1)
                .old_layout(old)
                .new_layout(new)
                .image(image.raw())
                .subresource_range(range(aspect))],
        );
    };

    submit_on_graphics(device, |cmd| unsafe {
        if let Some(depth) = depth {
            transition(
                cmd,
                (depth, vk::ImageAspectFlags::DEPTH),
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL,
                (
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::AccessFlags::empty(),
                ),
                (
                    vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                    vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                        | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                ),
            );
        }
        transition(
            cmd,
            (target, vk::ImageAspectFlags::COLOR),
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            (
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::AccessFlags::empty(),
            ),
            (
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ),
        );

        begin_rendering(device, cmd, target, depth);
        draw(cmd);
        device.cmd_end_rendering(cmd);

        transition(
            cmd,
            (target, vk::ImageAspectFlags::COLOR),
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            (
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ),
            (
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_READ,
            ),
        );
        copy_to_host(device, cmd, target, readback);
    });
}

/// Begins dynamic rendering over all of `target`, cleared to opaque black,
/// and `depth` if given, cleared to 1.0. Both must be in attachment layout.
fn begin_rendering(
    device: &RenderDevice,
    cmd: vk::CommandBuffer,
    target: &GpuImage,
    depth: Option<&GpuImage>,
) {
    let attachments = [vk::RenderingAttachmentInfo::default()
        .image_view(target.view())
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        })];
    let depth_attachment = depth.map(|depth| {
        vk::RenderingAttachmentInfo::default()
            .image_view(depth.view())
            .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .clear_value(vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            })
    });
    let mut rendering = vk::RenderingInfo::default()
        .render_area(vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: target.extent,
        })
        .layer_count(1)
        .color_attachments(&attachments);
    if let Some(depth_attachment) = &depth_attachment {
        rendering = rendering.depth_attachment(depth_attachment);
    }
    unsafe { device.cmd_begin_rendering(cmd, &rendering) };
}

/// Records a copy of `target` (in `TRANSFER_SRC_OPTIMAL`) into `readback`,
/// made visible to host reads.
fn copy_to_host(
    device: &RenderDevice,
    cmd: vk::CommandBuffer,
    target: &GpuImage,
    readback: &GpuBuffer,
) {
    unsafe {
        device.cmd_copy_image_to_buffer(
            cmd,
            target.raw(),
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            readback.raw(),
            &[vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_extent(vk::Extent3D {
                    width: target.extent.width,
                    height: target.extent.height,
                    depth: 1,
                })],
        );
        device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(),
            &[vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)],
            &[],
            &[],
        );
    }
}

/// A fresh color image of `format` and `extent` that can be rendered to and
/// copied out, and a host-readable buffer large enough for a 4-byte-per-pixel
/// copy of it.
fn color_target(
    device: &RenderDevice,
    memory: &mut GpuMemory,
    format: vk::Format,
    extent: vk::Extent2D,
) -> (GpuImage, GpuBuffer) {
    let image = GpuImage::new(
        device,
        memory,
        GpuImageDesc {
            format,
            extent,
            tiling: vk::ImageTiling::OPTIMAL,
            usage: vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
            aspects: vk::ImageAspectFlags::COLOR,
        },
        MemoryUsage::GpuOnly,
        "test render target",
    )
    .expect("render target");
    let readback = GpuBuffer::new(
        device,
        memory,
        u64::from(extent.width) * u64::from(extent.height) * 4,
        vk::BufferUsageFlags::TRANSFER_DST,
        MemoryUsage::Readback,
        "test readback",
    )
    .expect("readback buffer");
    (image, readback)
}

#[test]
fn headless_device_creation_is_validation_clean() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux device tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    let capabilities = &device.capabilities;
    assert_ne!(capabilities.name, "");
    assert!(
        capabilities.api_version >= vk::make_api_version(0, 1, 3, 0),
        "selection enforces the version floor"
    );
    assert!(
        capabilities.features.dynamic_rendering,
        "selection enforces the feature floor"
    );
    assert_eq!(device.graphics.family, capabilities.queues.graphics);

    device.wait_idle();
    drop(device);
    drop(instance);

    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn staged_bytes_round_trip_through_the_gpu() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux upload tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let mut staging = StagingRing::new(&device, &mut memory, 1024).expect("staging ring");
        let mut uploader = Uploader::new(&device).expect("uploader");

        let payload: Vec<u8> = (0..=255).collect();
        let gpu_only = GpuBuffer::new(
            &device,
            &mut memory,
            payload.len() as u64,
            vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::TRANSFER_SRC,
            MemoryUsage::GpuOnly,
            "round trip target",
        )
        .expect("gpu-only buffer");
        let readback = GpuBuffer::new(
            &device,
            &mut memory,
            payload.len() as u64,
            vk::BufferUsageFlags::TRANSFER_DST,
            MemoryUsage::Readback,
            "round trip readback",
        )
        .expect("readback buffer");

        let slice = staging.stage(0, &payload).expect("staged payload");

        uploader.begin().expect("begin");
        uploader.copy_buffer(slice, gpu_only.raw(), 0);
        uploader.submit_and_wait().expect("upload");

        uploader.begin().expect("begin readback");
        uploader.copy_buffer(
            StagingSlice {
                buffer: gpu_only.raw(),
                offset: 0,
                size: payload.len() as u64,
            },
            readback.raw(),
            0,
        );
        uploader.submit_and_wait().expect("copy back");

        let read = readback.read_all();
        assert_eq!(read, payload, "bytes must survive the round trip");

        drop(gpu_only);
        drop(readback);
        drop(staging);
        device.wait_idle();
        memory.drain();
        assert_eq!(memory.allocator.live(), 0, "everything returned");
    }

    device.wait_idle();
    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn small_allocations_share_device_memory() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux pooling tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);

        let small: Vec<_> = (0..16)
            .map(|i| {
                GpuBuffer::new(
                    &device,
                    &mut memory,
                    1024,
                    vk::BufferUsageFlags::VERTEX_BUFFER,
                    MemoryUsage::GpuOnly,
                    &format!("pooled buffer {i}"),
                )
                .expect("small buffer")
            })
            .collect();
        assert_eq!(memory.allocator.live(), 16);
        assert_eq!(
            memory.allocator.device_memory_count(),
            1,
            "sixteen small buffers share one block"
        );
        let pooled = memory.allocator.stats().pooled();
        assert_eq!((pooled.blocks, pooled.allocations), (1, 16));
        assert!(pooled.used >= 16 * 1024, "every buffer is accounted for");

        let large = GpuBuffer::new(
            &device,
            &mut memory,
            DEFAULT_BLOCK_SIZE / 2,
            vk::BufferUsageFlags::VERTEX_BUFFER,
            MemoryUsage::GpuOnly,
            "dedicated buffer",
        )
        .expect("large buffer");
        assert_eq!(
            memory.allocator.device_memory_count(),
            2,
            "a half-block request gets memory of its own"
        );
        let stats = memory.allocator.stats();
        assert_eq!(stats.dedicated_allocations, 1);
        assert!(stats.dedicated_bytes >= DEFAULT_BLOCK_SIZE / 2);
        log::info!("{stats}");

        drop(large);
        drop(small);
        device.wait_idle();
        memory.drain();
        assert_eq!(memory.allocator.live(), 0, "everything returned");
        let stats = memory.allocator.stats();
        assert_eq!(stats.pooled().allocations, 0);
        assert_eq!((stats.dedicated_allocations, stats.dedicated_bytes), (0, 0));
    }

    device.wait_idle();
    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn every_catalog_shader_loads_validation_clean() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux shader tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        assert!(!ShaderSource::all().is_empty(), "the catalog is empty");
        let modules: Vec<_> = ShaderSource::all()
            .iter()
            .map(|source| {
                ShaderModule::new(&device, source, source.spirv).unwrap_or_else(|e| {
                    panic!("{} {:?} failed to load: {e}", source.name, source.stage)
                })
            })
            .collect();
        for module in &modules {
            assert_ne!(module.raw(), vk::ShaderModule::null());
        }
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn the_global_table_takes_textures_and_samplers_validation_clean() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux bindless tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let mut table = GlobalDescriptors::new(&device).expect("global descriptors");

        let limits = device.capabilities.descriptor_limits;
        let sizes = table.sizes();
        assert!(sizes.textures > 0, "the texture table has slots");
        assert!(
            sizes.textures <= limits.sampled_images,
            "and fits the device"
        );
        assert!(sizes.samplers > 0, "the sampler table has slots");
        assert!(sizes.samplers <= limits.samplers, "and fits the device");
        assert!(limits.push_constant_bytes >= PUSH_CONSTANT_BYTES);

        let image = GpuImage::new(
            &device,
            &mut memory,
            GpuImageDesc {
                format: vk::Format::R8G8B8A8_UNORM,
                extent: vk::Extent2D {
                    width: 4,
                    height: 4,
                },
                tiling: vk::ImageTiling::OPTIMAL,
                usage: vk::ImageUsageFlags::SAMPLED,
                aspects: vk::ImageAspectFlags::COLOR,
            },
            MemoryUsage::GpuOnly,
            "bindless test texture",
        )
        .expect("texture");
        let sampler = unsafe { device.create_sampler(&vk::SamplerCreateInfo::default(), None) }
            .expect("sampler");

        let first = table
            .add_texture(image.view(), vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .expect("texture slot");
        let second = table
            .add_texture(image.view(), vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .expect("second texture slot");
        assert_ne!(first, second, "every add gets its own slot");
        let sampler_slot = table.add_sampler(sampler).expect("sampler slot");
        assert_eq!(table.textures_in_use(), 2);
        assert_eq!(table.samplers_in_use(), 1);

        // Binding with most slots empty is what partially bound allows.
        submit_on_graphics(&device, |cmd| {
            table.bind(cmd, vk::PipelineBindPoint::GRAPHICS);
            table.bind(cmd, vk::PipelineBindPoint::COMPUTE);
        });

        table.remove_texture(first);
        table.remove_texture(second);
        table.remove_sampler(sampler_slot);
        for frame_slot in [0, 1, 0, 1] {
            table.advance(frame_slot);
        }
        assert_eq!(table.textures_in_use(), 0, "removed slots come back");
        assert_eq!(table.samplers_in_use(), 0);

        device.wait_idle();
        drop(table);
        unsafe { device.destroy_sampler(sampler, None) };
        drop(image);
        memory.drain();
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

/// The push-constant block `fill_sequence.comp` declares.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct FillSequence {
    target: vk::DeviceAddress,
    count: u32,
    first: u32,
}

#[test]
fn compute_writes_land_through_a_buffer_device_address() {
    const COUNT: u32 = 1000;
    const FIRST: u32 = 7;

    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux device address tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let table = GlobalDescriptors::new(&device).expect("global descriptors");
        let target = GpuBuffer::new(
            &device,
            &mut memory,
            u64::from(COUNT) * 4,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            MemoryUsage::Readback,
            "device address target",
        )
        .expect("target buffer");
        assert_ne!(target.address(), 0, "a bound buffer has an address");

        let shader = ShaderModule::new(
            &device,
            &shaders::fill_sequence::COMPUTE,
            shaders::fill_sequence::COMPUTE.spirv,
        )
        .expect("fill shader");
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(shader.source().stage.flags())
            .module(shader.raw())
            .name(shader.source().entry_point);
        let pipeline = unsafe {
            device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default()
                    .stage(stage)
                    .layout(table.pipeline_layout())],
                None,
            )
        }
        .expect("compute pipeline")[0];

        submit_on_graphics(&device, |cmd| unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            table.bind(cmd, vk::PipelineBindPoint::COMPUTE);
            table.push(
                cmd,
                &FillSequence {
                    target: target.address(),
                    count: COUNT,
                    first: FIRST,
                },
            );
            device.cmd_dispatch(cmd, COUNT.div_ceil(64), 1, 1);
            // Shader writes must be made visible to the host before reading.
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
        });

        let words: Vec<u32> = target
            .read_all()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&word| u32::from_ne_bytes(word))
            .collect();
        let expected: Vec<u32> = (0..COUNT).map(|i| FIRST + i).collect();
        assert_eq!(words, expected, "every word written through the address");

        unsafe { device.destroy_pipeline(pipeline, None) };
        drop(shader);
        drop(target);
        drop(table);
        device.wait_idle();
        memory.drain();
        assert_eq!(memory.allocator.live(), 0, "everything returned");
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn a_described_pipeline_renders_with_dynamic_viewport_and_scissor() {
    const SIZE: u32 = 8;
    const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
    const COLOR: [f32; 4] = [0.2, 0.4, 0.6, 1.0];
    const DRAWN: [u8; 4] = [51, 102, 153, 255];
    const CLEARED: [u8; 4] = [0, 0, 0, 255];

    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux pipeline tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let table = GlobalDescriptors::new(&device).expect("global descriptors");
        // The preferred backend: CI runs this test with the shader_object
        // gate open and forced off, covering both.
        let mut pipelines =
            GraphicsPipelines::new(&device, &table, PipelineBackend::preferred(&device), None)
                .expect("pipeline registry");

        let desc = GraphicsPipelineDesc {
            name: "fullscreen solid color",
            vertex: &shaders::fullscreen::VERTEX,
            fragment: Some(&shaders::solid_color::FRAGMENT),
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            color_targets: vec![ColorTarget {
                format: FORMAT,
                blend: None,
            }],
            depth_format: None,
        };
        let solid = pipelines.get_or_create(&device, &desc).expect("pipeline");
        assert_eq!(
            pipelines
                .get_or_create(&device, &desc.clone())
                .expect("pipeline"),
            solid,
            "an equal description reuses its pipeline"
        );
        let mut blended_desc = desc.clone();
        blended_desc.color_targets[0].blend = Some(Blend::ALPHA);
        let blended = pipelines
            .get_or_create(&device, &blended_desc)
            .expect("blended pipeline");
        assert_ne!(blended, solid);
        assert_eq!(pipelines.len(), 2);

        let (target, readback) = color_target(
            &device,
            &mut memory,
            FORMAT,
            vk::Extent2D {
                width: SIZE,
                height: SIZE,
            },
        );

        // Only the left half: viewport and scissor are dynamic state.
        let mut state = DynamicState::new(vk::Extent2D {
            width: SIZE / 2,
            height: SIZE,
        });
        state.cull_mode = vk::CullModeFlags::NONE;

        render_and_read_back(&device, &target, None, &readback, |cmd| {
            pipelines.bind(cmd, solid, &state);
            table.bind(cmd, vk::PipelineBindPoint::GRAPHICS);
            table.push(cmd, &COLOR);
            unsafe { device.cmd_draw(cmd, 3, 1, 0, 0) };
        });

        let pixels = readback.read_all();
        let (pixels, _) = pixels.as_chunks::<4>();
        for (index, pixel) in pixels.iter().enumerate() {
            let column = u32::try_from(index).expect("an 8x8 image") % SIZE;
            let expected = if column < SIZE / 2 { DRAWN } else { CLEARED };
            assert_eq!(
                *pixel, expected,
                "pixel {index} (column {column}): the left half is drawn, the right half only cleared"
            );
        }
        assert_eq!(pipelines.len(), 2, "rendering built no further pipeline");

        drop(pipelines);
        drop(table);
        drop(target);
        drop(readback);
        device.wait_idle();
        memory.drain();
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn frame_data_has_one_view_buffer_per_frame_slot() {
    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux frame data tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let mut frame_data = FrameData::new(&device, &mut memory).expect("frame data");

        // Keyed on frame slots, never on swapchain images: a presenter
        // rebuild with more images cannot index past the end. Regression
        // for the uniform buffers that were sized to the image count once
        // while their descriptors followed every rebuild.
        assert_eq!(frame_data.slots(), FRAMES_IN_FLIGHT);

        let addresses: Vec<_> = (0..FRAMES_IN_FLIGHT)
            .map(|slot| frame_data.view_address(slot))
            .collect();
        for (slot, &address) in addresses.iter().enumerate() {
            assert_ne!(address, 0, "slot {slot} has an address");
            assert!(
                !addresses[..slot].contains(&address),
                "slot {slot} has its own buffer"
            );
        }

        for slot in 0..FRAMES_IN_FLIGHT {
            let scale = f32::from(u8::try_from(slot + 2).expect("a handful of slots"));
            frame_data.write_view(
                slot,
                &ViewData {
                    view_projection: glam::Mat4::from_scale(glam::Vec3::splat(scale)),
                },
            );
        }
        // Rewriting one slot leaves the others alone.
        frame_data.write_view(
            0,
            &ViewData {
                view_projection: glam::Mat4::IDENTITY,
            },
        );
        assert_eq!(frame_data.view(0).view_projection, glam::Mat4::IDENTITY);
        assert_eq!(
            frame_data.view(1).view_projection,
            glam::Mat4::from_scale(glam::Vec3::splat(3.0))
        );

        drop(frame_data);
        device.wait_idle();
        memory.drain();
        assert_eq!(memory.allocator.live(), 0, "everything returned");
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

/// Renders the forward pipeline on `backend`, with `fragment` as its
/// fragment stage, into an 8x8 image and returns its pixels. Three triangles go through vertex pulling, drawn as the
/// forward pass draws meshes (back-face culling, opaque depth):
///
/// - near (z 0.25), red: the top-left half, below the diagonal
/// - far (z 0.75), green: the whole target, drawn after the red one, so the
///   depth test keeps the red half
/// - nearest (z 0.1), blue: the whole target but wound clockwise, so it is
///   back-facing and culled
fn render_forward(
    device: &RenderDevice,
    backend: PipelineBackend,
    fragment: &'static ShaderSource,
) -> Vec<u8> {
    const SIZE: u32 = 8;
    const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
    const DEPTH_FORMAT: vk::Format = vk::Format::D32_SFLOAT;
    // In framebuffer space (y down) top-left, bottom-left, top-right is
    // counter-clockwise, the front face.
    let triangle = |z: f32, color: Vec3, corners: [[f32; 2]; 3]| {
        corners.map(|[x, y]| Vertex {
            position: Vec3::new(x, y, z),
            color,
        })
    };
    let vertices = [
        triangle(0.25, Vec3::X, [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0]]),
        triangle(0.75, Vec3::Y, [[-1.0, -1.0], [-1.0, 3.0], [3.0, -1.0]]),
        triangle(0.1, Vec3::Z, [[-1.0, -1.0], [3.0, -1.0], [-1.0, 3.0]]),
    ];

    let extent = vk::Extent2D {
        width: SIZE,
        height: SIZE,
    };
    let mut memory = GpuMemory::new(device);
    let table = GlobalDescriptors::new(device).expect("global descriptors");
    let mut pipelines =
        GraphicsPipelines::new(device, &table, backend, None).expect("pipeline registry");
    let desc = GraphicsPipelineDesc {
        fragment: Some(fragment),
        ..forward_pipeline_desc(FORMAT, DEPTH_FORMAT)
    };
    let forward = pipelines
        .get_or_create(device, &desc)
        .expect("forward pipeline");

    let mut vertex_buffer = GpuBuffer::new(
        device,
        &mut memory,
        size_of_val(&vertices) as u64,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        MemoryUsage::CpuToGpu,
        "forward test vertices",
    )
    .expect("vertex buffer");
    vertex_buffer.write(0, bytemuck::cast_slice(&vertices));
    let mut frame_data = FrameData::new(device, &mut memory).expect("frame data");
    frame_data.write_view(
        0,
        &ViewData {
            view_projection: glam::Mat4::IDENTITY,
        },
    );

    let (target, readback) = color_target(device, &mut memory, FORMAT, extent);
    let depth = GpuImage::new(
        device,
        &mut memory,
        GpuImageDesc {
            format: DEPTH_FORMAT,
            extent,
            tiling: vk::ImageTiling::OPTIMAL,
            usage: vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            aspects: vk::ImageAspectFlags::DEPTH,
        },
        MemoryUsage::GpuOnly,
        "forward test depth",
    )
    .expect("depth image");

    let mut state = DynamicState::new(extent);
    state.depth = Some(DepthState::OPAQUE);
    render_and_read_back(device, &target, Some(&depth), &readback, |cmd| {
        pipelines.bind(cmd, forward, &state);
        table.bind(cmd, vk::PipelineBindPoint::GRAPHICS);
        table.push(
            cmd,
            &ForwardPush {
                vertices: vertex_buffer.address(),
                view: frame_data.view_address(0),
            },
        );
        for first in [0, 3, 6] {
            unsafe { device.cmd_draw(cmd, 3, 1, first, 0) };
        }
    });
    let pixels = readback.read_all();

    drop((
        pipelines,
        table,
        vertex_buffer,
        frame_data,
        target,
        readback,
        depth,
    ));
    device.wait_idle();
    memory.drain();
    pixels
}

#[test]
fn the_forward_pass_renders_alike_on_every_available_backend() {
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];

    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux forward tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    let pixels = render_forward(
        &device,
        PipelineBackend::Pipelines,
        &shaders::forward::FRAGMENT,
    );
    let (texels, _) = pixels.as_chunks::<4>();
    for (index, texel) in texels.iter().enumerate() {
        let (column, row) = (index % 8, index / 8);
        // Pixel centers on the diagonal fall to the rasterizer's tie-break
        // rule; every other pixel is decided by depth and culling alone.
        let expected = match (column + row).cmp(&7) {
            std::cmp::Ordering::Less => RED,
            std::cmp::Ordering::Greater => GREEN,
            std::cmp::Ordering::Equal => continue,
        };
        assert_eq!(
            *texel, expected,
            "pixel ({column}, {row}): red where the near triangle wins the depth test, \
             green elsewhere, never the culled blue"
        );
    }

    if device.gates.shader_object {
        let shader_object_pixels = render_forward(
            &device,
            PipelineBackend::ShaderObjects,
            &shaders::forward::FRAGMENT,
        );
        assert!(
            shader_object_pixels == pixels,
            "shader objects render exactly what pipelines render"
        );
    } else {
        eprintln!("shader_object gate closed: compared nothing against the pipeline backend");
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

/// A fresh directory of its own under the system temp directory, removed on
/// drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("flux-device-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Opens a pipeline-backend registry cached at `path`, checks how its cache
/// started, builds the forward pipeline and drops the registry, which saves
/// the cache.
fn build_forward_with_cache(device: &RenderDevice, path: &Path, expected_start: CacheStart) {
    let table = GlobalDescriptors::new(device).expect("global descriptors");
    let mut pipelines = GraphicsPipelines::new(
        device,
        &table,
        PipelineBackend::Pipelines,
        Some(path.to_owned()),
    )
    .expect("pipeline registry");
    let cache = pipelines.cache().expect("the pipeline backend has a cache");
    assert_eq!(cache.start(), expected_start);
    assert_eq!(cache.path(), Some(path));

    pipelines
        .get_or_create(
            device,
            &forward_pipeline_desc(vk::Format::R8G8B8A8_UNORM, vk::Format::D32_SFLOAT),
        )
        .expect("forward pipeline");
}

/// The driver's data saved at `path`, which must be a valid cache file for
/// `device`, holding what this device's driver wrote: its cache header's
/// fixed part (header size, version, vendor and device ids).
///
/// The cache UUID after it is not required: Mesa 26.2's lavapipe declares a
/// 32-byte header and returns 20 bytes, cutting the UUID short. Whatever the
/// driver returns is saved and handed back to it unchanged.
fn saved_driver_data(device: &RenderDevice, path: &Path) -> usize {
    let file = fs::read(path).expect("the cache was saved");
    let data = PipelineCache::decode_file(&file, &device.capabilities.identity)
        .expect("the saved file is valid for this device");
    let Some((fixed, _)) = data.as_chunks::<4>().0.split_first_chunk::<4>() else {
        panic!(
            "the driver's data starts with its header: {} bytes",
            data.len()
        );
    };
    let [header_size, header_version, vendor_id, device_id] = fixed.map(u32::from_ne_bytes);
    let identity = &device.capabilities.identity;
    assert!(
        header_size as usize >= 16 + vk::UUID_SIZE,
        "header size {header_size}"
    );
    assert_eq!(
        i32::try_from(header_version),
        Ok(vk::PipelineCacheHeaderVersion::ONE.as_raw())
    );
    assert_eq!(
        (vendor_id, device_id),
        (identity.vendor_id, identity.device_id),
        "the data is this device's"
    );
    data.len()
}

#[test]
fn a_saved_pipeline_cache_warms_the_next_run() {
    let _ = pretty_env_logger::try_init();
    let dir = TempDir::new("warm-cache");
    let path = dir.0.join("cache").join("pipelines.bin");
    let app = AppInfo {
        name: "flux pipeline cache tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    build_forward_with_cache(&device, &path, CacheStart::Cold);
    let bytes = saved_driver_data(&device, &path);
    build_forward_with_cache(&device, &path, CacheStart::Warm { bytes });
    saved_driver_data(&device, &path);

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

#[test]
fn an_unusable_cache_file_is_ignored_and_replaced() {
    let _ = pretty_env_logger::try_init();
    let dir = TempDir::new("bad-cache");
    let path = dir.0.join("pipelines.bin");
    fs::create_dir_all(&dir.0).expect("temp dir");
    fs::write(&path, [0xab; 100]).expect("garbage file");
    let app = AppInfo {
        name: "flux pipeline cache tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    build_forward_with_cache(
        &device,
        &path,
        CacheStart::Rejected(CacheRejection::NotACacheFile),
    );
    saved_driver_data(&device, &path);

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

/// The pixels of an 8x8 `R8G8B8A8_UNORM` target after drawing the fullscreen
/// triangle with `pipeline` (built for that format, no depth), pushing
/// `color`.
fn fill(
    device: &RenderDevice,
    memory: &mut GpuMemory,
    table: &GlobalDescriptors,
    pipelines: &GraphicsPipelines,
    pipeline: PipelineId,
    color: [f32; 4],
) -> Vec<u8> {
    let extent = vk::Extent2D {
        width: 8,
        height: 8,
    };
    let (target, readback) = color_target(device, memory, vk::Format::R8G8B8A8_UNORM, extent);
    let mut state = DynamicState::new(extent);
    state.cull_mode = vk::CullModeFlags::NONE;
    render_and_read_back(device, &target, None, &readback, |cmd| {
        pipelines.bind(cmd, pipeline, &state);
        table.bind(cmd, vk::PipelineBindPoint::GRAPHICS);
        table.push(cmd, &color);
        unsafe { device.cmd_draw(cmd, 3, 1, 0, 0) };
    });
    readback.read_all()
}

/// A fragment shader writing a constant color, compiled now: code the build
/// never saw, as a hot reload brings.
fn constant_color_fragment(rgba: &str) -> Vec<u32> {
    let source = format!(
        "#version 460\nlayout(location = 0) out vec4 color;\nvoid main() {{ color = vec4({rgba}); }}\n"
    );
    shaderc::Compiler::new()
        .expect("shaderc")
        .compile_into_spirv(
            &source,
            shaderc::ShaderKind::Fragment,
            "reloaded.frag",
            "main",
            None,
        )
        .expect("compiles")
        .as_binary()
        .to_vec()
}

#[test]
fn a_reloaded_shader_rebuilds_its_pipelines_in_place() {
    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];

    let _ = pretty_env_logger::try_init();
    let app = AppInfo {
        name: "flux hot reload tests".to_owned(),
        ..AppInfo::default()
    };
    let (instance, device) =
        RenderDevice::new_headless(&app, &RendererSettings::default()).expect("headless device");

    {
        let mut memory = GpuMemory::new(&device);
        let table = GlobalDescriptors::new(&device).expect("global descriptors");
        let mut pipelines =
            GraphicsPipelines::new(&device, &table, PipelineBackend::preferred(&device), None)
                .expect("pipeline registry");
        let solid = GraphicsPipelineDesc {
            name: "solid color",
            vertex: &shaders::fullscreen::VERTEX,
            fragment: Some(&shaders::solid_color::FRAGMENT),
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            color_targets: vec![ColorTarget {
                format: vk::Format::R8G8B8A8_UNORM,
                blend: None,
            }],
            depth_format: None,
        };
        // Shares the vertex shader only: untouched by a fragment reload.
        let depth_only = GraphicsPipelineDesc {
            name: "depth only",
            fragment: None,
            color_targets: Vec::new(),
            depth_format: Some(vk::Format::D32_SFLOAT),
            ..solid.clone()
        };
        let id = pipelines.get_or_create(&device, &solid).expect("solid");
        pipelines
            .get_or_create(&device, &depth_only)
            .expect("depth only");

        let before = fill(&device, &mut memory, &table, &pipelines, id, RED);
        assert!(
            before
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [255, 0, 0, 255])
        );

        let green = constant_color_fragment("0.0, 1.0, 0.0, 1.0");
        let report = pipelines
            .reload(
                &device,
                &memory.retirer(),
                &shaders::solid_color::FRAGMENT,
                green,
            )
            .expect("fragment code for a fragment shader");
        assert_eq!(report.rebuilt, [id], "only pipelines built from it");
        assert!(report.failed.is_empty(), "{:?}", report.failed);

        // The same id draws the new code; the push is ignored by it.
        let after = fill(&device, &mut memory, &table, &pipelines, id, RED);
        assert!(
            after
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [0, 255, 0, 255]),
            "the reloaded shader runs under the same id"
        );

        // Code for another stage is refused, and nothing changes.
        let refused = pipelines.reload(
            &device,
            &memory.retirer(),
            &shaders::solid_color::FRAGMENT,
            shaders::fullscreen::VERTEX.spirv.to_vec(),
        );
        assert!(matches!(
            refused,
            Err(CodeRejection::WrongStage {
                expected: ShaderStage::Fragment,
                ..
            })
        ));
        assert_eq!(
            fill(&device, &mut memory, &table, &pipelines, id, RED),
            after
        );
        assert_eq!(pipelines.len(), 2, "rebuilt in place, never added");

        // The replaced pipeline was retired; draining destroys it.
        device.wait_idle();
        drop(pipelines);
        drop(table);
        memory.drain();
    }

    drop(device);
    drop(instance);
    let errors = take_validation_errors();
    assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
}

/// GLSL against Rust: the same shaders written in both languages, rendered
/// side by side. Needs the engine's Rust shaders.
#[cfg(feature = "rust-shaders")]
mod rust_shaders {
    use flux_shader_types::SolidColorPush;
    use glam::Vec4;

    use super::*;

    /// The pixels of an 8x8 `R8G8B8A8_UNORM` target filled by the fullscreen
    /// triangle from `vertex`, shaded by `fragment` with `push`.
    fn render_fullscreen(
        device: &RenderDevice,
        vertex: &'static ShaderSource,
        fragment: &'static ShaderSource,
        push: &SolidColorPush,
    ) -> Vec<u8> {
        const SIZE: u32 = 8;
        const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
        let extent = vk::Extent2D {
            width: SIZE,
            height: SIZE,
        };

        let mut memory = GpuMemory::new(device);
        let table = GlobalDescriptors::new(device).expect("global descriptors");
        let mut pipelines =
            GraphicsPipelines::new(device, &table, PipelineBackend::preferred(device), None)
                .expect("pipeline registry");
        let pipeline = pipelines
            .get_or_create(
                device,
                &GraphicsPipelineDesc {
                    name: "fullscreen fill",
                    vertex,
                    fragment: Some(fragment),
                    topology: vk::PrimitiveTopology::TRIANGLE_LIST,
                    color_targets: vec![ColorTarget {
                        format: FORMAT,
                        blend: None,
                    }],
                    depth_format: None,
                },
            )
            .expect("pipeline");
        let (target, readback) = color_target(device, &mut memory, FORMAT, extent);

        let mut state = DynamicState::new(extent);
        state.cull_mode = vk::CullModeFlags::NONE;
        render_and_read_back(device, &target, None, &readback, |cmd| {
            pipelines.bind(cmd, pipeline, &state);
            table.bind(cmd, vk::PipelineBindPoint::GRAPHICS);
            table.push(cmd, push);
            unsafe { device.cmd_draw(cmd, 3, 1, 0, 0) };
        });
        let pixels = readback.read_all();

        drop(pipelines);
        drop(table);
        drop(target);
        drop(readback);
        device.wait_idle();
        memory.drain();
        pixels
    }

    #[test]
    fn rust_and_glsl_shaders_render_alike() {
        const FILLED: [u8; 4] = [51, 102, 153, 255];

        let _ = pretty_env_logger::try_init();
        let app = AppInfo {
            name: "flux shader language tests".to_owned(),
            ..AppInfo::default()
        };
        let (instance, device) = RenderDevice::new_headless(&app, &RendererSettings::default())
            .expect("headless device");
        let push = SolidColorPush {
            color: Vec4::new(0.2, 0.4, 0.6, 1.0),
        };

        let glsl = render_fullscreen(
            &device,
            &shaders::fullscreen::VERTEX,
            &shaders::solid_color::FRAGMENT,
            &push,
        );
        let (pixels, _) = glsl.as_chunks::<4>();
        assert!(
            pixels.iter().all(|pixel| *pixel == FILLED),
            "the GLSL pair fills the whole target: {pixels:?}"
        );

        // Each language's stages also link with the other's: the interface
        // between stages is SPIR-V, whatever it was written in.
        for (label, vertex, fragment) in [
            (
                "Rust",
                &shaders::rust::fullscreen::VERTEX,
                &shaders::rust::solid_color::FRAGMENT,
            ),
            (
                "Rust vertex, GLSL fragment",
                &shaders::rust::fullscreen::VERTEX,
                &shaders::solid_color::FRAGMENT,
            ),
            (
                "GLSL vertex, Rust fragment",
                &shaders::fullscreen::VERTEX,
                &shaders::rust::solid_color::FRAGMENT,
            ),
        ] {
            assert_eq!(
                render_fullscreen(&device, vertex, fragment, &push),
                glsl,
                "{label}: renders exactly what the GLSL pair renders"
            );
        }

        drop(device);
        drop(instance);
        let errors = take_validation_errors();
        assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
    }

    #[test]
    fn the_rust_forward_fragment_renders_like_the_glsl_one() {
        let _ = pretty_env_logger::try_init();
        let app = AppInfo {
            name: "flux forward shader language tests".to_owned(),
            ..AppInfo::default()
        };
        let (instance, device) = RenderDevice::new_headless(&app, &RendererSettings::default())
            .expect("headless device");

        // The GLSL vertex stage's output feeds either fragment stage.
        let backend = PipelineBackend::preferred(&device);
        assert_eq!(
            render_forward(&device, backend, &shaders::rust::forward::FRAGMENT),
            render_forward(&device, backend, &shaders::forward::FRAGMENT),
            "renders exactly what forward.frag renders"
        );

        drop(device);
        drop(instance);
        let errors = take_validation_errors();
        assert!(errors.is_empty(), "validation errors recorded: {errors:#?}");
    }
}
