//! What a device can do, and what the renderer chooses to use.
//!
//! Feature information flows one way through three shapes:
//!
//! 1. [`DeviceFeatures`]: what the hardware supports. Measured during
//!    device selection, never edited afterwards.
//! 2. [`CapabilityGates`]: what the renderer will actually use. A feature's
//!    gate is open when the device supports it and it was not force-disabled
//!    (see [`parse_disabled`]). Code that can take a fast path branches on
//!    the gate, never on the raw feature.
//! 3. `EnabledFeatures` (device creation): what is requested from the
//!    driver: floor features plus every open gate.
//!
//! Floor features have no gate: the renderer has no fallback path for them,
//! so unsuitable devices are rejected during selection instead. The floor is
//! dynamic rendering, the Vulkan memory model (declared by every Rust
//! shader), and everything bindless binding needs: buffer device addresses
//! (read with scalar block layout, so `vec3` data packs tightly) and the
//! descriptor-indexing features of one global, update-after-bind, partially
//! bound texture and sampler table.

use crate::device::selection::QueueFamilyIndices;
use ash::vk;
use log::warn;

/// What a physical device actually provides, measured at selection time.
#[derive(Debug, Clone)]
pub struct DeviceCapabilities {
    pub name: String,
    pub device_type: vk::PhysicalDeviceType,
    /// The version actually usable on this device: the minimum of the
    /// device's apiVersion and the version the instance requested.
    pub api_version: u32,
    pub features: DeviceFeatures,
    pub portability_subset: bool,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub queues: QueueFamilyIndices,
    pub max_sampler_anisotropy: f32,
    pub descriptor_limits: DescriptorLimits,
    pub identity: DeviceIdentity,
}

/// Which device and driver this is: what a pipeline cache was compiled for.
/// A cache from a device or driver with any other identity is useless to
/// this one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub vendor_id: u32,
    pub device_id: u32,
    /// Vendor-specific encoding; compared, never interpreted.
    pub driver_version: u32,
    /// Changes whenever the driver's cache format or compiler changes.
    pub pipeline_cache_uuid: [u8; vk::UUID_SIZE],
}

impl DeviceIdentity {
    #[must_use]
    pub const fn of(properties: &vk::PhysicalDeviceProperties) -> Self {
        Self {
            vendor_id: properties.vendor_id,
            device_id: properties.device_id,
            driver_version: properties.driver_version,
            pipeline_cache_uuid: properties.pipeline_cache_uuid,
        }
    }
}

/// How large the bindless tables and the push-constant block may be on this
/// device.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorLimits {
    /// Sampled images one update-after-bind set may hold, visible to one
    /// stage: the lower of the per-set and per-stage limits.
    pub sampled_images: u32,
    /// Samplers one update-after-bind set may hold, visible to one stage:
    /// the lower of the per-set and per-stage limits.
    pub samplers: u32,
    /// Bytes of push constants a pipeline layout may declare (at least 128).
    pub push_constant_bytes: u32,
}

/// The optional features a physical device supports, measured once during
/// selection. Support alone does not mean the renderer uses a feature; that
/// decision lives in [`CapabilityGates`].
#[derive(Debug, Default, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a capability record is a set of flags"
)]
pub struct DeviceFeatures {
    pub dynamic_rendering: bool,
    pub synchronization2: bool,
    pub timeline_semaphore: bool,
    pub buffer_device_address: bool,
    /// C-like packing in shader buffers: `vec3` takes 12 bytes, not 16.
    pub scalar_block_layout: bool,
    /// Unsized descriptor arrays (`sampler2D textures[]`).
    pub runtime_descriptor_array: bool,
    /// Table slots may be empty as long as shaders do not read them.
    pub descriptor_binding_partially_bound: bool,
    /// Image and sampler descriptors may be written while the set is bound.
    pub descriptor_binding_sampled_image_update_after_bind: bool,
    /// Unused slots may be written while frames using the set are in flight.
    pub descriptor_binding_update_unused_while_pending: bool,
    /// Shaders may index the table with per-draw or per-pixel values.
    pub shader_sampled_image_array_non_uniform_indexing: bool,
    /// Shaders may declare the Vulkan memory model, which rust-gpu does for
    /// every module it compiles.
    pub vulkan_memory_model: bool,
    pub sampler_anisotropy: bool,
    /// `VK_EXT_shader_object`: shaders bound without pipelines, with every
    /// state set at record time. Native on current desktop drivers and in
    /// Mesa; on `MoltenVK` only through the SDK's emulation layer.
    pub shader_object: bool,
}

impl DeviceFeatures {
    /// The floor features this device lacks, by Vulkan feature name, in a
    /// fixed order. Empty for a device the renderer can run on.
    #[must_use]
    pub fn missing_floor(&self) -> Vec<&'static str> {
        [
            (self.dynamic_rendering, "dynamicRendering"),
            (self.buffer_device_address, "bufferDeviceAddress"),
            (self.scalar_block_layout, "scalarBlockLayout"),
            (self.vulkan_memory_model, "vulkanMemoryModel"),
            (self.runtime_descriptor_array, "runtimeDescriptorArray"),
            (
                self.descriptor_binding_partially_bound,
                "descriptorBindingPartiallyBound",
            ),
            (
                self.descriptor_binding_sampled_image_update_after_bind,
                "descriptorBindingSampledImageUpdateAfterBind",
            ),
            (
                self.descriptor_binding_update_unused_while_pending,
                "descriptorBindingUpdateUnusedWhilePending",
            ),
            (
                self.shader_sampled_image_array_non_uniform_indexing,
                "shaderSampledImageArrayNonUniformIndexing",
            ),
        ]
        .into_iter()
        .filter_map(|(supported, name)| (!supported).then_some(name))
        .collect()
    }
}

/// The renderer's per-device decisions: a gate is open when the feature is
/// supported and was not force-disabled. Fast-path code branches on these;
/// each closed gate has a working fallback.
#[derive(Debug, Default, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a capability record is a set of flags"
)]
pub struct CapabilityGates {
    pub synchronization2: bool,
    pub timeline_semaphore: bool,
    /// Graphics shaders bind as shader objects instead of pipelines.
    pub shader_object: bool,
}

/// Parses the `FLUX_DISABLED_CAPABILITIES` environment variable: a
/// comma-separated list of gate names (the field names of
/// [`CapabilityGates`], e.g. `"timeline_semaphore, synchronization2"`).
pub fn parse_disabled(capabilities: &str) -> Vec<String> {
    capabilities
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

/// Opens a gate for every supported feature, then closes the ones named in
/// `disabled`. Unknown names are reported and ignored, so a typo in an
/// override is visible instead of silently doing nothing.
pub fn resolve_gates(features: DeviceFeatures, disabled: &[String]) -> CapabilityGates {
    let mut gates = CapabilityGates {
        synchronization2: features.synchronization2,
        timeline_semaphore: features.timeline_semaphore,
        shader_object: features.shader_object,
    };
    for name in disabled {
        // The single place a gate name in the override vocabulary is tied to
        // its field; extend this match when adding a gate.
        let gate = match name.as_str() {
            "synchronization2" => &mut gates.synchronization2,
            "timeline_semaphore" => &mut gates.timeline_semaphore,
            "shader_object" => &mut gates.shader_object,
            _ => {
                warn!("unknown capability {name:?} in FLUX_DISABLED_CAPABILITIES; ignoring");
                continue;
            }
        };
        *gate = false;
    }
    gates
}

/// Renders the record as a human-readable multi-line summary for the startup
/// log. Each gate shows one of three states: on, unsupported, or forced off.
pub fn report(capabilities: &DeviceCapabilities, gates: CapabilityGates) -> String {
    use crate::device::instance::format_version;
    use std::fmt::Write;

    const fn gate_state(supported: bool, gate: bool) -> &'static str {
        match (supported, gate) {
            (true, true) => "on",
            (true, false) => "forced off",
            (false, _) => "unsupported",
        }
    }

    let f = &capabilities.features;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Selected device: {} ({:?})",
        capabilities.name, capabilities.device_type
    );
    let _ = writeln!(
        out,
        "  effective Vulkan version: {}",
        format_version(capabilities.api_version)
    );
    let _ = writeln!(
        out,
        "  queues: graphics {}, present {}, transfer {}",
        capabilities.queues.graphics, capabilities.queues.present, capabilities.queues.transfer
    );
    let _ = writeln!(
        out,
        "  portability subset: {}",
        capabilities.portability_subset
    );
    let device_local: u64 = capabilities
        .memory
        .memory_heaps_as_slice()
        .iter()
        .filter(|heap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
        .map(|heap| heap.size)
        .sum();
    let _ = writeln!(
        out,
        "  device-local memory: {} MiB",
        device_local / (1024 * 1024)
    );
    let limits = capabilities.descriptor_limits;
    let _ = writeln!(
        out,
        "  limits: {} sampled images, {} samplers, {} push-constant bytes, max sampler anisotropy {}",
        limits.sampled_images,
        limits.samplers,
        limits.push_constant_bytes,
        capabilities.max_sampler_anisotropy
    );
    let _ = writeln!(
        out,
        "  sampler anisotropy: {}",
        if capabilities.features.sampler_anisotropy {
            "supported"
        } else {
            "unsupported"
        }
    );
    let _ = writeln!(
        out,
        "  floor: dynamic rendering, buffer device address, bindless descriptors"
    );
    let _ = writeln!(
        out,
        "  synchronization2: {}",
        gate_state(f.synchronization2, gates.synchronization2)
    );
    let _ = writeln!(
        out,
        "  timeline semaphores: {}",
        gate_state(f.timeline_semaphore, gates.timeline_semaphore)
    );
    let _ = write!(
        out,
        "  shader objects: {}",
        gate_state(f.shader_object, gates.shader_object)
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_features() -> DeviceFeatures {
        DeviceFeatures {
            dynamic_rendering: true,
            synchronization2: true,
            timeline_semaphore: true,
            buffer_device_address: true,
            scalar_block_layout: true,
            runtime_descriptor_array: true,
            descriptor_binding_partially_bound: true,
            descriptor_binding_sampled_image_update_after_bind: true,
            descriptor_binding_update_unused_while_pending: true,
            shader_sampled_image_array_non_uniform_indexing: true,
            vulkan_memory_model: true,
            sampler_anisotropy: true,
            shader_object: true,
        }
    }

    // ── missing_floor: what selection rejects a device for ─────────────────

    #[test]
    fn a_device_with_every_floor_feature_misses_nothing() {
        assert_eq!(all_features().missing_floor(), Vec::<&str>::new());
    }

    #[test]
    fn each_missing_floor_feature_is_named() {
        let mut features = all_features();
        features.buffer_device_address = false;
        features.descriptor_binding_partially_bound = false;
        assert_eq!(
            features.missing_floor(),
            vec!["bufferDeviceAddress", "descriptorBindingPartiallyBound"]
        );
    }

    #[test]
    fn gated_and_optional_features_are_not_floor() {
        let mut features = all_features();
        features.synchronization2 = false;
        features.timeline_semaphore = false;
        features.sampler_anisotropy = false;
        features.shader_object = false;
        assert_eq!(features.missing_floor(), Vec::<&str>::new());
    }

    // ── parse_disabled: the FLUX_DISABLED_CAPABILITIES env var format ──────

    #[test]
    fn parse_disabled_splits_on_commas_and_trims_whitespace() {
        assert_eq!(
            parse_disabled(" timeline_semaphore,  synchronization2 "),
            vec![
                "timeline_semaphore".to_owned(),
                "synchronization2".to_owned()
            ]
        );
    }

    #[test]
    fn parse_disabled_yields_nothing_for_empty_or_blank_input() {
        assert_eq!(parse_disabled(""), Vec::<String>::new());
        assert_eq!(parse_disabled("  , ,, "), Vec::<String>::new());
    }

    // ── resolve_gates: gate = supported ∧ not force-disabled ───────────────

    #[test]
    fn gates_mirror_features_when_nothing_is_disabled() {
        let gates = resolve_gates(all_features(), &[]);
        assert!(gates.synchronization2);
        assert!(gates.timeline_semaphore);
        assert!(gates.shader_object);

        let gates = resolve_gates(DeviceFeatures::default(), &[]);
        assert!(!gates.synchronization2);
        assert!(!gates.timeline_semaphore);
        assert!(!gates.shader_object);
    }

    #[test]
    fn force_disabling_turns_a_supported_gate_off() {
        let disabled = vec!["timeline_semaphore".to_owned()];
        let gates = resolve_gates(all_features(), &disabled);
        assert!(!gates.timeline_semaphore, "the disabled gate is off");
        assert!(gates.synchronization2, "other gates are untouched");
    }

    #[test]
    fn force_disabling_an_unsupported_gate_is_harmless() {
        let disabled = vec!["timeline_semaphore".to_owned()];
        let gates = resolve_gates(DeviceFeatures::default(), &disabled);
        assert!(!gates.timeline_semaphore);
    }

    #[test]
    fn unknown_capability_names_change_nothing() {
        let disabled = vec!["definitely_not_a_capability".to_owned()];
        let gates = resolve_gates(all_features(), &disabled);
        assert!(gates.synchronization2 && gates.timeline_semaphore && gates.shader_object);
    }

    #[test]
    fn the_shader_object_gate_can_be_forced_off() {
        // How CI runs the device tests on the pipeline backend.
        let disabled = parse_disabled("shader_object");
        let gates = resolve_gates(all_features(), &disabled);
        assert!(!gates.shader_object);
        assert!(gates.synchronization2 && gates.timeline_semaphore);
    }
}
