//! The build side of shader hot reload.
//!
//! Every catalog built from a build script gets a *reload directory*,
//! `target/<profile>/flux-shaders/<crate>/`, holding:
//! - `manifest`: what the catalog compiles from, for `flux_shader_watch`
//! - one SPIR-V module per shader (`forward.fragment.spv`,
//!   `rust.fullscreen.vertex.spv`), written by the watcher when the
//!   shader's source changes
//! - `generation`: a counter the watcher bumps after writing modules
//!
//! The generated catalog names the directory (`RELOAD_DIR`) and each
//! shader's module file (`RELOAD_FILES`), so the engine reads exactly what
//! the watcher writes.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::Error;

/// The manifest's file name in a reload directory.
pub const MANIFEST_FILE: &str = "manifest";
/// The generation counter's file name in a reload directory.
pub const GENERATION_FILE: &str = "generation";
/// The manifest's first line: its format and version.
const MANIFEST_HEADER: &str = "flux-shader-manifest 1";

/// One compiled shader module, as hot reload publishes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// Its file name in the reload directory ([`module_file`]).
    pub file: String,
    /// The SPIR-V words.
    pub spirv: Vec<u32>,
}

/// The module file of the catalog shader `name` (as the catalog names it:
/// `forward`, `rust::fullscreen`) in `stage` (`Vertex`):
/// `forward.vertex.spv`, `rust.fullscreen.vertex.spv`.
#[must_use]
pub fn module_file(name: &str, stage: &str) -> String {
    format!(
        "{}.{}.spv",
        name.replace("::", "."),
        stage.to_ascii_lowercase()
    )
}

/// The reload directory of the crate `package` whose build script runs with
/// `out_dir`: `<profile dir>/flux-shaders/<package>`, beside the profile's
/// `build/`. `None` when `out_dir` is not under a `build/` directory.
#[must_use]
pub fn reload_dir(out_dir: &Path, package: &str) -> Option<PathBuf> {
    // `<target>[/<triple>]/<profile>/build/<package>-<hash>/out`.
    let build = out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))?;
    Some(build.parent()?.join("flux-shaders").join(package))
}

/// What one catalog compiles from: everything `flux_shader_watch` needs to
/// recompile it. Paths are absolute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// The crate the catalog belongs to.
    pub catalog: String,
    pub glsl_dirs: Vec<PathBuf>,
    pub rust_crates: Vec<PathBuf>,
    /// Source the engine itself was compiled against (`flux_shader_types`):
    /// a change there needs a restart, not a reload.
    pub shared: Vec<PathBuf>,
}

impl Manifest {
    /// The manifest as text: a header line, then one `<key> <value>` line
    /// per entry.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = format!("{MANIFEST_HEADER}\ncatalog {}\n", self.catalog);
        for (key, paths) in [
            ("glsl", &self.glsl_dirs),
            ("rust", &self.rust_crates),
            ("shared", &self.shared),
        ] {
            for path in paths {
                let _ = writeln!(text, "{key} {}", path.display());
            }
        }
        text
    }

    /// Reads a manifest written by [`Self::to_text`].
    ///
    /// # Errors
    ///
    /// When the header is not this format's, or a line is not a known key.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut lines = text.lines();
        if lines.next() != Some(MANIFEST_HEADER) {
            return Err(format!("not a manifest: expected `{MANIFEST_HEADER}` first").into());
        }
        let mut manifest = Self::default();
        for line in lines.filter(|line| !line.is_empty()) {
            let (key, value) = line
                .split_once(' ')
                .ok_or_else(|| format!("manifest line `{line}` has no value"))?;
            match key {
                "catalog" => value.clone_into(&mut manifest.catalog),
                "glsl" => manifest.glsl_dirs.push(value.into()),
                "rust" => manifest.rust_crates.push(value.into()),
                "shared" => manifest.shared.push(value.into()),
                _ => return Err(format!("unknown manifest key `{key}`").into()),
            }
        }
        Ok(manifest)
    }
}

/// Writes `modules` into the reload directory `dir` and bumps its
/// generation, so a watching engine picks them up.
///
/// Only modules whose bytes differ from the file already there are written
/// (little-endian, as SPIR-V files are); when none do, nothing is, and the
/// generation stays. Returns how many were written.
///
/// The generation is bumped after every module is in place, so a reader
/// that sees it finds each of its modules complete. A missing or unreadable
/// generation counts as 0.
///
/// # Errors
///
/// When the directory or a file cannot be written.
pub fn publish(dir: &Path, modules: &[Module]) -> Result<usize, Error> {
    let named = |path: &Path, e: io::Error| Error::from(format!("{}: {e}", path.display()));
    fs::create_dir_all(dir).map_err(|e| named(dir, e))?;

    let mut written = 0;
    for module in modules {
        let path = dir.join(&module.file);
        let bytes: Vec<u8> = module.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
        if fs::read(&path).is_ok_and(|existing| existing == bytes) {
            continue;
        }
        write_atomically(&path, &bytes).map_err(|e| named(&path, e))?;
        written += 1;
    }

    if written > 0 {
        let path = dir.join(GENERATION_FILE);
        let generation = fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(0);
        write_atomically(&path, (generation + 1).to_string().as_bytes())
            .map_err(|e| named(&path, e))?;
    }
    Ok(written)
}

/// Writes `bytes` to `path` so that readers see the old file or all of
/// `bytes`, never a part: through a sibling temporary file, renamed over
/// `path` (atomic on one file system, replacing on every platform).
///
/// # Errors
///
/// When the temporary file cannot be written or renamed.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory of its own under the system temp directory,
    /// removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("flux-shader-reload-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn module(file: &str, spirv: &[u32]) -> Module {
        Module {
            file: file.to_owned(),
            spirv: spirv.to_vec(),
        }
    }

    fn generation(dir: &Path) -> Option<String> {
        fs::read_to_string(dir.join(GENERATION_FILE)).ok()
    }

    // ── names and places ───────────────────────────────────────────────────

    #[test]
    fn module_files_are_named_after_the_shader_and_stage() {
        assert_eq!(module_file("forward", "Fragment"), "forward.fragment.spv");
        assert_eq!(
            module_file("rust::fullscreen", "Vertex"),
            "rust.fullscreen.vertex.spv"
        );
    }

    #[test]
    fn the_reload_directory_sits_beside_the_profiles_build_directory() {
        assert_eq!(
            reload_dir(Path::new("/t/debug/build/game-0123/out"), "game"),
            Some(PathBuf::from("/t/debug/flux-shaders/game"))
        );
        assert_eq!(
            reload_dir(
                Path::new("/t/x86_64-pc-windows-msvc/release/build/game-0123/out"),
                "game"
            ),
            Some(PathBuf::from(
                "/t/x86_64-pc-windows-msvc/release/flux-shaders/game"
            ))
        );
        assert_eq!(reload_dir(Path::new("/elsewhere/out"), "game"), None);
    }

    // ── the manifest ───────────────────────────────────────────────────────

    #[test]
    fn a_manifest_round_trips_through_text() {
        let manifest = Manifest {
            catalog: "game".to_owned(),
            glsl_dirs: vec!["/src/game/shaders".into(), "/src/game/post fx".into()],
            rust_crates: vec!["/src/game/shaders-rust".into()],
            shared: vec!["/src/flux/crates/flux_shader_types".into()],
        };
        assert_eq!(Manifest::parse(&manifest.to_text()), Ok(manifest));
    }

    #[test]
    fn a_foreign_or_unknown_manifest_is_refused() {
        assert!(Manifest::parse("hello\ncatalog game\n").is_err());
        assert!(Manifest::parse(&format!("{MANIFEST_HEADER}\nhlsl /src\n")).is_err());
        assert!(Manifest::parse(&format!("{MANIFEST_HEADER}\ncatalog\n")).is_err());
    }

    // ── publishing ─────────────────────────────────────────────────────────

    #[test]
    fn publishing_writes_little_endian_modules_and_bumps_the_generation() {
        let dir = TempDir::new("first");
        let written = publish(
            &dir.0,
            &[
                module("a.vertex.spv", &[0x0723_0203, 1]),
                module("b.fragment.spv", &[7]),
            ],
        )
        .expect("publish");

        assert_eq!(written, 2);
        assert_eq!(
            fs::read(dir.0.join("a.vertex.spv")).expect("module"),
            [0x03, 0x02, 0x23, 0x07, 1, 0, 0, 0]
        );
        assert_eq!(generation(&dir.0).as_deref(), Some("1"));
    }

    #[test]
    fn unchanged_modules_are_neither_written_nor_counted() {
        let dir = TempDir::new("unchanged");
        let modules = [
            module("a.vertex.spv", &[1, 2]),
            module("b.fragment.spv", &[3]),
        ];
        publish(&dir.0, &modules).expect("first");

        assert_eq!(publish(&dir.0, &modules).expect("again"), 0);
        assert_eq!(generation(&dir.0).as_deref(), Some("1"), "nothing new");

        let changed = [
            module("a.vertex.spv", &[1, 2]),
            module("b.fragment.spv", &[4]),
        ];
        assert_eq!(publish(&dir.0, &changed).expect("changed"), 1);
        assert_eq!(generation(&dir.0).as_deref(), Some("2"));
    }

    #[test]
    fn an_unreadable_generation_starts_over() {
        let dir = TempDir::new("garbage");
        fs::create_dir_all(&dir.0).expect("dir");
        fs::write(dir.0.join(GENERATION_FILE), "not a number").expect("garbage");
        publish(&dir.0, &[module("a.vertex.spv", &[1])]).expect("publish");
        assert_eq!(generation(&dir.0).as_deref(), Some("1"));
    }

    #[test]
    fn publishing_leaves_no_temporary_files() {
        let dir = TempDir::new("tidy");
        publish(&dir.0, &[module("a.vertex.spv", &[1])]).expect("publish");
        let mut files: Vec<_> = fs::read_dir(&dir.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        files.sort();
        assert_eq!(files, ["a.vertex.spv", GENERATION_FILE]);
    }
}
