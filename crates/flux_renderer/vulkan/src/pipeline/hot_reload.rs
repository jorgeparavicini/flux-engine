//! The engine side of shader hot reload: noticing modules
//! `flux_shader_watch` published, and swapping them in.
//!
//! A catalog built by `flux_shader_build` names its reload directory
//! (`RELOAD_DIR`) and the module file of each of its shaders
//! (`RELOAD_FILES`). The watcher writes changed modules there and then bumps
//! the directory's `generation` file; the [`ShaderReloader`] checks that one
//! file a few times a second and, when it changed, reads the modules and
//! hands over those whose code differs from what is running.
//!
//! The engine's own catalog is watched when the `hot-reload` feature is on;
//! a crate with its own catalog adds it with [`ShaderReloader::watch`].

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use flux_ecs::{Commands, Single};
use log::{info, warn};

use crate::device::logical::RenderDevice;
use crate::memory::gpu_memory::GpuMemory;
use crate::pipeline::registry::GraphicsPipelines;
use crate::pipeline::shader::{ShaderSource, shaders};

/// The file a watcher bumps after publishing modules.
pub const GENERATION_FILE: &str = "generation";

/// How often the reloader looks for published modules by default.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(250);

/// One catalog's reload directory, and each of its shaders' module file in
/// it, as the generated catalog lists them.
type ReloadFiles = &'static [(&'static ShaderSource, &'static str)];

/// One watched catalog.
#[derive(Debug)]
struct Watched {
    dir: PathBuf,
    files: ReloadFiles,
    /// The `generation` file's contents when last read; `None` before the
    /// watcher first published.
    generation: Option<String>,
    /// Code loaded from a module file, per shader: what it runs now. Shaders
    /// not in here run their compiled-in code.
    current: HashMap<&'static ShaderSource, Vec<u32>>,
}

/// Finds shader modules published for hot reload.
#[derive(Debug, flux_ecs::Component)]
pub struct ShaderReloader {
    catalogs: Vec<Watched>,
    interval: Duration,
    next_check: Option<Instant>,
}

impl Default for ShaderReloader {
    fn default() -> Self {
        Self::new(DEFAULT_INTERVAL)
    }
}

impl ShaderReloader {
    /// A reloader watching nothing yet, checking at most every `interval`.
    #[must_use]
    pub const fn new(interval: Duration) -> Self {
        Self {
            catalogs: Vec::new(),
            interval,
            next_check: None,
        }
    }

    /// Watches a catalog: its `RELOAD_DIR` and `RELOAD_FILES`. A catalog
    /// without a reload directory (`None`, not built by a build script)
    /// cannot be watched and is skipped.
    pub fn watch(&mut self, dir: Option<&str>, files: ReloadFiles) {
        if let Some(dir) = dir {
            self.catalogs.push(Watched {
                dir: dir.into(),
                files,
                generation: None,
                current: HashMap::new(),
            });
        }
    }

    /// Whether a check is due at `now`; if so, the next one is an interval
    /// later.
    pub fn due(&mut self, now: Instant) -> bool {
        if self.next_check.is_some_and(|next| now < next) {
            return false;
        }
        self.next_check = Some(now + self.interval);
        true
    }

    /// Every shader whose published module holds code other than what it
    /// runs, with that code, in catalog order. Only catalogs whose
    /// generation changed since the last poll are read.
    ///
    /// Code equal to what a shader runs is no change: the watcher
    /// republishes unchanged code after a restart, for one. Reading is
    /// checked, not trusted: the registry still refuses code that is not a
    /// module for that shader.
    pub fn poll(&mut self) -> Vec<(&'static ShaderSource, Vec<u32>)> {
        let mut changes = Vec::new();
        for catalog in &mut self.catalogs {
            // Unreadable: nothing published yet.
            let Ok(generation) = fs::read_to_string(catalog.dir.join(GENERATION_FILE)) else {
                continue;
            };
            if catalog.generation.as_ref() == Some(&generation) {
                continue;
            }
            catalog.generation = Some(generation);

            for &(shader, file) in catalog.files {
                let path = catalog.dir.join(file);
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let (words, rest) = bytes.as_chunks::<4>();
                if !rest.is_empty() {
                    warn!(
                        "Hot reload: skipping {}: {} bytes is not whole SPIR-V words",
                        path.display(),
                        bytes.len()
                    );
                    continue;
                }
                let code: Vec<u32> = words.iter().copied().map(u32::from_le_bytes).collect();
                let running = catalog
                    .current
                    .get(shader)
                    .map_or(shader.spirv, Vec::as_slice);
                if code != running {
                    catalog.current.insert(shader, code.clone());
                    changes.push((shader, code));
                }
            }
        }
        changes
    }
}

/// Creates the [`ShaderReloader`] singleton, watching the engine's catalog.
pub fn create_shader_reloader(mut commands: Commands) {
    let mut reloader = ShaderReloader::default();
    reloader.watch(shaders::RELOAD_DIR, shaders::RELOAD_FILES);
    match shaders::RELOAD_DIR {
        Some(dir) => info!("Hot reload: watching {dir} (run `cargo run -p flux_shader_watch`)"),
        None => warn!("Hot reload: the engine's catalog has no reload directory"),
    }
    commands.insert_singleton(reloader);
}

/// Swaps in every published module that changed, once a check is due.
/// Between frames: the replaced pipelines are retired, not destroyed.
pub fn reload_shaders(
    device: Single<&RenderDevice>,
    mut reloader: Single<&mut ShaderReloader>,
    mut pipelines: Single<&mut GraphicsPipelines>,
    memory: Single<&GpuMemory>,
) {
    if !reloader.due(Instant::now()) {
        return;
    }
    let retirer = memory.retirer();
    for (shader, code) in reloader.poll() {
        // The registry logs what it rebuilt and what failed.
        if let Err(rejection) = pipelines.reload(&device, &retirer, shader, code) {
            warn!(
                "Ignoring the published {} {:?} module: {rejection}",
                shader.name, shader.stage
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory of its own under the system temp directory,
    /// removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("flux-hot-reload-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> Option<&str> {
            self.0.to_str()
        }

        /// Publishes `words` as `file` and sets the generation, as the
        /// watcher does.
        fn publish(&self, file: &str, words: &[u32], generation: u64) {
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            fs::write(self.0.join(file), bytes).expect("module");
            fs::write(self.0.join(GENERATION_FILE), generation.to_string()).expect("generation");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static FILES: ReloadFiles = &[
        (&shaders::solid_color::FRAGMENT, "solid_color.fragment.spv"),
        (&shaders::fullscreen::VERTEX, "fullscreen.vertex.spv"),
    ];

    fn reloader(dir: &TempDir) -> ShaderReloader {
        let mut reloader = ShaderReloader::default();
        reloader.watch(dir.path(), FILES);
        reloader
    }

    /// Some code that is not `solid_color`'s compiled-in code.
    fn edited() -> Vec<u32> {
        shaders::forward::FRAGMENT.spirv.to_vec()
    }

    // ── due ────────────────────────────────────────────────────────────────

    #[test]
    fn checks_are_due_once_per_interval() {
        let mut reloader = ShaderReloader::new(Duration::from_millis(100));
        let start = Instant::now();
        assert!(reloader.due(start), "the first check is due at once");
        assert!(!reloader.due(start + Duration::from_millis(50)));
        assert!(reloader.due(start + Duration::from_millis(100)));
        assert!(!reloader.due(start + Duration::from_millis(150)));
    }

    #[test]
    fn a_catalog_without_a_reload_directory_is_not_watched() {
        let mut reloader = ShaderReloader::default();
        reloader.watch(None, FILES);
        assert_eq!(reloader.poll(), Vec::new());
    }

    // ── poll ───────────────────────────────────────────────────────────────

    #[test]
    fn nothing_is_read_before_the_watcher_publishes() {
        let dir = TempDir::new("unpublished");
        let module: Vec<u8> = edited().iter().flat_map(|w| w.to_le_bytes()).collect();
        fs::write(dir.0.join("solid_color.fragment.spv"), module).expect("module");
        assert_eq!(reloader(&dir).poll(), Vec::new(), "no generation yet");
    }

    #[test]
    fn a_changed_module_is_returned_once() {
        let dir = TempDir::new("changed");
        let mut reloader = reloader(&dir);
        dir.publish("solid_color.fragment.spv", &edited(), 1);

        let changes = reloader.poll();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, &shaders::solid_color::FRAGMENT);
        assert_eq!(changes[0].1, edited());

        assert_eq!(
            reloader.poll(),
            Vec::new(),
            "same generation: nothing to read"
        );
    }

    #[test]
    fn republished_code_the_shader_already_runs_is_no_change() {
        let dir = TempDir::new("same");
        let mut reloader = reloader(&dir);
        // The watcher's first publish after a restart: the code built in.
        dir.publish(
            "solid_color.fragment.spv",
            shaders::solid_color::FRAGMENT.spirv,
            1,
        );
        assert_eq!(reloader.poll(), Vec::new());

        dir.publish("solid_color.fragment.spv", &edited(), 2);
        assert_eq!(reloader.poll().len(), 1);
        dir.publish("solid_color.fragment.spv", &edited(), 3);
        assert_eq!(reloader.poll(), Vec::new(), "runs that code already");
    }

    #[test]
    fn going_back_to_the_compiled_in_code_is_a_change() {
        let dir = TempDir::new("back");
        let mut reloader = reloader(&dir);
        dir.publish("solid_color.fragment.spv", &edited(), 1);
        reloader.poll();

        dir.publish(
            "solid_color.fragment.spv",
            shaders::solid_color::FRAGMENT.spirv,
            2,
        );
        let changes = reloader.poll();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].1, shaders::solid_color::FRAGMENT.spirv);
    }

    #[test]
    fn every_changed_module_of_a_generation_is_read() {
        let dir = TempDir::new("several");
        let mut reloader = reloader(&dir);
        dir.publish("solid_color.fragment.spv", &edited(), 1);
        dir.publish("fullscreen.vertex.spv", shaders::forward::VERTEX.spirv, 1);

        let changed: Vec<_> = reloader
            .poll()
            .into_iter()
            .map(|(shader, _)| shader)
            .collect();
        assert_eq!(
            changed,
            [
                &shaders::solid_color::FRAGMENT,
                &shaders::fullscreen::VERTEX
            ]
        );
    }

    #[test]
    fn a_module_of_partial_words_is_skipped() {
        let dir = TempDir::new("partial");
        let mut reloader = reloader(&dir);
        fs::write(dir.0.join("solid_color.fragment.spv"), [1, 2, 3]).expect("module");
        fs::write(dir.0.join(GENERATION_FILE), "1").expect("generation");
        assert_eq!(reloader.poll(), Vec::new());
    }
}
