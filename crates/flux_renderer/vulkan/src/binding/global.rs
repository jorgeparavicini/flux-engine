//! The global bindless table and the one pipeline layout every pipeline
//! shares.
//!
//! Shaders reach textures and samplers by `u32` index into two arrays of one
//! descriptor set, bound once per command buffer at [`GLOBAL_SET`]. Buffers
//! are reached through device addresses instead, and per-draw data (table
//! indices, buffer addresses) travels in a push-constant block of at most
//! [`PUSH_CONSTANT_BYTES`], visible to every stage. In GLSL:
//!
//! ```glsl
//! layout(set = 0, binding = 0) uniform texture2D textures[];
//! layout(set = 0, binding = 1) uniform sampler samplers[];
//!
//! texture(sampler2D(textures[nonuniformEXT(t)], samplers[s]), uv)
//! ```

use ash::vk;
use bytemuck::Pod;

use crate::binding::slots::DeferredSlots;
use crate::device::capabilities::DescriptorLimits;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;
use crate::present::presenter::FRAMES_IN_FLIGHT;

/// The descriptor set index of the global table in every pipeline layout.
pub const GLOBAL_SET: u32 = 0;
/// The binding of the sampled-image array within [`GLOBAL_SET`].
pub const TEXTURE_BINDING: u32 = 0;
/// The binding of the sampler array within [`GLOBAL_SET`].
pub const SAMPLER_BINDING: u32 = 1;

/// Texture slots requested; devices with lower limits get their limit.
pub const MAX_TEXTURES: u32 = 16_384;
/// Sampler slots requested; devices with lower limits get their limit.
/// Samplers are few and shared, so this is generous.
pub const MAX_SAMPLERS: u32 = 256;

/// The push-constant block every pipeline declares: 128 bytes, the size
/// Vulkan guarantees on every device.
pub const PUSH_CONSTANT_BYTES: u32 = 128;
const _: () = assert!(
    PUSH_CONSTANT_BYTES <= 128 && PUSH_CONSTANT_BYTES.is_multiple_of(4),
    "the block must fit every device's maxPushConstantsSize and be word-sized"
);
/// The stages that see the push-constant block and the global table: all
/// of them, so one layout serves graphics and compute alike.
pub const SHARED_STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::ALL;

/// A texture's index in the global table, as shaders receive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextureSlot(u32);

impl TextureSlot {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// A sampler's index in the global table, as shaders receive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SamplerSlot(u32);

impl SamplerSlot {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// How many texture and sampler slots the table holds on a device: the
/// requested sizes, clamped to what the device allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSizes {
    pub textures: u32,
    pub samplers: u32,
}

impl TableSizes {
    #[must_use]
    pub fn for_limits(limits: DescriptorLimits) -> Self {
        Self {
            textures: MAX_TEXTURES.min(limits.sampled_images),
            samplers: MAX_SAMPLERS.min(limits.samplers),
        }
    }
}

/// The global descriptor table and the shared pipeline layout.
///
/// Lives as long as the device; it is destroyed at shutdown after the
/// device idles, so `Drop` destroys immediately.
#[derive(flux_ecs::Component)]
pub struct GlobalDescriptors {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    textures: DeferredSlots,
    samplers: DeferredSlots,
}

impl GlobalDescriptors {
    /// Creates the table sized by [`TableSizes::for_limits`] and the shared
    /// pipeline layout.
    ///
    /// # Errors
    ///
    /// Fails when any of the Vulkan objects cannot be created.
    pub fn new(device: &RenderDevice) -> Result<Self, RendererError> {
        let sizes = TableSizes::for_limits(device.capabilities.descriptor_limits);

        // Built up one handle at a time: if a step fails, dropping the
        // partial table destroys what exists, and destroying the still-null
        // handles is a no-op. Nothing has reached the GPU yet.
        let mut table = Self {
            device: device.raw_clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            textures: DeferredSlots::new(sizes.textures, FRAMES_IN_FLIGHT),
            samplers: DeferredSlots::new(sizes.samplers, FRAMES_IN_FLIGHT),
        };

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(TEXTURE_BINDING)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(sizes.textures)
                .stage_flags(SHARED_STAGES),
            vk::DescriptorSetLayoutBinding::default()
                .binding(SAMPLER_BINDING)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(sizes.samplers)
                .stage_flags(SHARED_STAGES),
        ];
        // Slots may be empty, and may be written while frames that use other
        // slots are in flight.
        let binding_flags = [vk::DescriptorBindingFlags::PARTIALLY_BOUND
            | vk::DescriptorBindingFlags::UPDATE_AFTER_BIND
            | vk::DescriptorBindingFlags::UPDATE_UNUSED_WHILE_PENDING;
            2];
        let mut binding_flags_info =
            vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&binding_flags);
        let layout_info = vk::DescriptorSetLayoutCreateInfo::default()
            .flags(vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL)
            .bindings(&bindings)
            .push_next(&mut binding_flags_info);
        table.set_layout = unsafe { device.create_descriptor_set_layout(&layout_info, None) }?;
        device
            .debug_utils
            .set_name(table.set_layout, "global descriptor set layout");

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(sizes.textures),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(sizes.samplers),
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .flags(vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND)
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        table.pool = unsafe { device.create_descriptor_pool(&pool_info, None) }?;
        device
            .debug_utils
            .set_name(table.pool, "global descriptor pool");

        let set_layouts = [table.set_layout];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(table.pool)
            .set_layouts(&set_layouts);
        table.set = unsafe { device.allocate_descriptor_sets(&allocate_info) }?[0];
        device
            .debug_utils
            .set_name(table.set, "global descriptor set");

        let push_constant_ranges = Self::push_constant_ranges();
        let pipeline_layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push_constant_ranges);
        table.pipeline_layout =
            unsafe { device.create_pipeline_layout(&pipeline_layout_info, None) }?;
        device
            .debug_utils
            .set_name(table.pipeline_layout, "shared pipeline layout");

        Ok(table)
    }

    /// Puts `view` in a free texture slot. The image must be in `layout`
    /// whenever a shader samples it.
    ///
    /// # Errors
    ///
    /// Fails when every texture slot is in use.
    pub fn add_texture(
        &mut self,
        view: vk::ImageView,
        layout: vk::ImageLayout,
    ) -> Result<TextureSlot, RendererError> {
        let slot = self
            .textures
            .allocate()
            .ok_or_else(|| RendererError::DescriptorTableFull {
                table: "texture",
                capacity: self.textures.capacity(),
            })?;
        self.write(
            TEXTURE_BINDING,
            vk::DescriptorType::SAMPLED_IMAGE,
            slot,
            vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(layout),
        );
        Ok(TextureSlot(slot))
    }

    /// Puts `sampler` in a free sampler slot.
    ///
    /// # Errors
    ///
    /// Fails when every sampler slot is in use.
    pub fn add_sampler(&mut self, sampler: vk::Sampler) -> Result<SamplerSlot, RendererError> {
        let slot = self
            .samplers
            .allocate()
            .ok_or_else(|| RendererError::DescriptorTableFull {
                table: "sampler",
                capacity: self.samplers.capacity(),
            })?;
        self.write(
            SAMPLER_BINDING,
            vk::DescriptorType::SAMPLER,
            slot,
            vk::DescriptorImageInfo::default().sampler(sampler),
        );
        Ok(SamplerSlot(slot))
    }

    /// Writes one image or sampler descriptor into `slot` of `binding`.
    fn write(
        &self,
        binding: u32,
        descriptor_type: vk::DescriptorType,
        slot: u32,
        info: vk::DescriptorImageInfo,
    ) {
        let infos = [info];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(binding)
            .dst_array_element(slot)
            .descriptor_type(descriptor_type)
            .image_info(&infos);
        unsafe { self.device.update_descriptor_sets(&[write], &[]) };
    }

    /// Frees `slot` once every frame that could sample it has finished. The
    /// slot keeps its old descriptor until reused, which partially bound
    /// tables allow as long as no shader reads it.
    pub fn remove_texture(&mut self, slot: TextureSlot) {
        self.textures.retire(slot.index());
    }

    /// Frees `slot` once every frame that could use it has finished.
    pub fn remove_sampler(&mut self, slot: SamplerSlot) {
        self.samplers.retire(slot.index());
    }

    /// Frame tick, after `frame_slot`'s fence wait: makes the slots that
    /// wait released available again.
    pub fn advance(&mut self, frame_slot: usize) {
        self.textures.advance(frame_slot);
        self.samplers.advance(frame_slot);
    }

    /// Binds the table at [`GLOBAL_SET`] for `bind_point`. Once per command
    /// buffer and bind point is enough: every pipeline shares the layout.
    pub fn bind(&self, cmd: vk::CommandBuffer, bind_point: vk::PipelineBindPoint) {
        unsafe {
            self.device.cmd_bind_descriptor_sets(
                cmd,
                bind_point,
                self.pipeline_layout,
                GLOBAL_SET,
                &[self.set],
                &[],
            );
        }
    }

    /// Records `data` as the push-constant block for the following draws or
    /// dispatches.
    ///
    /// # Panics
    ///
    /// Panics when `T` is larger than [`PUSH_CONSTANT_BYTES`]; per-draw data
    /// that does not fit belongs in a buffer reached by device address.
    pub fn push<T: Pod>(&self, cmd: vk::CommandBuffer, data: &T) {
        let bytes = bytemuck::bytes_of(data);
        assert!(
            bytes.len() <= PUSH_CONSTANT_BYTES as usize,
            "{} bytes of push constants exceed the {PUSH_CONSTANT_BYTES}-byte block",
            bytes.len()
        );
        unsafe {
            self.device
                .cmd_push_constants(cmd, self.pipeline_layout, SHARED_STAGES, 0, bytes);
        }
    }

    /// The layout every pipeline is created with.
    #[must_use]
    pub const fn pipeline_layout(&self) -> vk::PipelineLayout {
        self.pipeline_layout
    }

    /// The set layouts of [`Self::pipeline_layout`], indexed by set number.
    /// Shader objects, which have no pipeline layout, are created with
    /// these directly.
    #[must_use]
    pub const fn set_layouts(&self) -> [vk::DescriptorSetLayout; 1] {
        [self.set_layout]
    }

    /// The push-constant ranges of [`Self::pipeline_layout`]: one block of
    /// [`PUSH_CONSTANT_BYTES`] visible to every stage.
    pub fn push_constant_ranges() -> [vk::PushConstantRange; 1] {
        [vk::PushConstantRange::default()
            .stage_flags(SHARED_STAGES)
            .offset(0)
            .size(PUSH_CONSTANT_BYTES)]
    }

    /// Texture slots in use, including removed ones still waiting on the GPU.
    #[must_use]
    pub fn textures_in_use(&self) -> u32 {
        self.textures.live()
    }

    /// Sampler slots in use, including removed ones still waiting on the GPU.
    #[must_use]
    pub fn samplers_in_use(&self) -> u32 {
        self.samplers.live()
    }

    #[must_use]
    pub const fn sizes(&self) -> TableSizes {
        TableSizes {
            textures: self.textures.capacity(),
            samplers: self.samplers.capacity(),
        }
    }
}

impl Drop for GlobalDescriptors {
    /// Destroying the pool frees the set with it.
    fn drop(&mut self) {
        unsafe {
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(sampled_images: u32, samplers: u32) -> DescriptorLimits {
        DescriptorLimits {
            sampled_images,
            samplers,
            push_constant_bytes: PUSH_CONSTANT_BYTES,
        }
    }

    #[test]
    fn generous_devices_get_the_requested_sizes() {
        // MoltenVK on Apple silicon: a million images, 1024 samplers.
        assert_eq!(
            TableSizes::for_limits(limits(1_000_000, 1024)),
            TableSizes {
                textures: MAX_TEXTURES,
                samplers: MAX_SAMPLERS,
            }
        );
    }

    #[test]
    fn tight_devices_get_their_limits() {
        assert_eq!(
            TableSizes::for_limits(limits(500, 16)),
            TableSizes {
                textures: 500,
                samplers: 16,
            }
        );
    }
}
