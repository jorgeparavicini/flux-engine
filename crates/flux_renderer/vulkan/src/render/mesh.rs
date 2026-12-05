use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::memory::allocator::MemoryUsage;
use crate::memory::gpu_memory::GpuMemory;
use crate::resource::gpu_buffer::GpuBuffer;
use crate::resource::upload::{StagingRing, Uploader};
use ash::vk;
use flux_ecs::{Commands, Entity, Query, Single};
use flux_renderer_api::mesh::Mesh;
use log::debug;

/// The renderer's mesh input: [`Mesh`] made concrete so it can live on an
/// entity.
#[derive(flux_ecs::Component)]
pub struct MeshComponent(pub Mesh);

/// A mesh's GPU-side buffers, living on the same entity as its
/// [`MeshComponent`]; despawning the entity frees them.
#[derive(flux_ecs::Component)]
pub struct VulkanMesh {
    pub vertex_buffer: GpuBuffer,
    pub vertex_count: u32,
    pub indices: Option<IndexBuffer>,
}

pub struct IndexBuffer {
    pub buffer: GpuBuffer,
    pub count: u32,
}

/// Uploads every mesh in one transfer batch. Startup-shaped: the staging
/// space comes from frame slot 0, which the first frame recycles.
pub fn upload_meshes(
    device: Single<&RenderDevice>,
    mut memory: Single<&mut GpuMemory>,
    mut staging: Single<&mut StagingRing>,
    mut uploader: Single<&mut Uploader>,
    meshes: Query<(Entity, &MeshComponent)>,
    mut commands: Commands,
) -> Result<(), RendererError> {
    debug!("Uploading meshes");

    uploader.begin()?;

    let mut gpu_meshes = Vec::new();
    let mut result = Ok(());
    meshes.for_each(|(entity, mesh)| {
        if result.is_ok() {
            match upload_mesh(&device, &mut memory, &mut staging, &mut uploader, &mesh.0) {
                Ok(gpu_mesh) => gpu_meshes.push((entity, gpu_mesh)),
                Err(e) => result = Err(e),
            }
        }
    });
    result?;

    uploader.submit_and_wait()?;

    for (entity, gpu_mesh) in gpu_meshes {
        commands.insert(entity, gpu_mesh);
    }

    Ok(())
}

fn upload_mesh(
    device: &RenderDevice,
    memory: &mut GpuMemory,
    staging: &mut StagingRing,
    uploader: &mut Uploader,
    mesh: &Mesh,
) -> Result<VulkanMesh, RendererError> {
    let vertex_bytes: &[u8] = bytemuck::cast_slice(&mesh.vertices);
    // The shader pulls vertices through the buffer's device address, so it
    // is a storage buffer, not a vertex buffer.
    let vertex_buffer = upload_buffer(
        device,
        memory,
        staging,
        uploader,
        vertex_bytes,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        "mesh vertex buffer",
    )?;

    let indices = match mesh.indices.as_deref() {
        Some(indices) if !indices.is_empty() => {
            let index_bytes: &[u8] = bytemuck::cast_slice(indices);
            let buffer = upload_buffer(
                device,
                memory,
                staging,
                uploader,
                index_bytes,
                vk::BufferUsageFlags::INDEX_BUFFER,
                "mesh index buffer",
            )?;
            Some(IndexBuffer {
                buffer,
                count: u32::try_from(indices.len())
                    .expect("index buffers hold at most u32::MAX indices"),
            })
        }
        _ => None,
    };

    Ok(VulkanMesh {
        vertex_buffer,
        vertex_count: u32::try_from(mesh.vertices.len())
            .expect("draws address at most u32::MAX vertices"),
        indices,
    })
}

/// Creates a GPU-only buffer and records the copy of `bytes` into it.
fn upload_buffer(
    device: &RenderDevice,
    memory: &mut GpuMemory,
    staging: &mut StagingRing,
    uploader: &mut Uploader,
    bytes: &[u8],
    usage: vk::BufferUsageFlags,
    name: &str,
) -> Result<GpuBuffer, RendererError> {
    let slice = staging.stage(0, bytes).ok_or(RendererError::StagingFull {
        requested: bytes.len() as u64,
    })?;

    let buffer = GpuBuffer::new(
        device,
        memory,
        bytes.len() as u64,
        usage | vk::BufferUsageFlags::TRANSFER_DST,
        MemoryUsage::GpuOnly,
        name,
    )?;
    uploader.copy_buffer(slice, buffer.raw(), 0);

    Ok(buffer)
}
