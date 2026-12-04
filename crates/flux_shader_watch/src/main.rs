//! Watches every shader catalog built into a target directory and, when a
//! catalog's sources change, recompiles it exactly as its build did and
//! publishes the changed modules for a running engine to reload.
//!
//! ```text
//! cargo run -p flux_shader_watch [-- <flux-shaders directory>]
//! ```
//!
//! The directory defaults to `target/debug/flux-shaders`, where every crate
//! that builds a catalog (the engine, a game) leaves its manifest. A compile
//! error is printed and nothing is published; fix the source and it
//! recompiles. A change to the types shaders share with the engine
//! (`flux_shader_types`) cannot be reloaded: restart the application.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use flux_shader_build::ShaderCatalog;
use flux_shader_build::reload::{MANIFEST_FILE, Manifest, publish};

/// How often sources are checked.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The default directory, relative to the workspace root.
const DEFAULT_ROOT: &str = "target/debug/flux-shaders";

/// Every source file of a catalog, with what identifies its contents.
type Fingerprint = Vec<(PathBuf, SystemTime, u64)>;

/// One catalog under watch.
struct Watched {
    manifest: Manifest,
    sources: Fingerprint,
    shared: Fingerprint,
}

fn main() {
    let root = std::env::args()
        .nth(1)
        .map_or_else(|| PathBuf::from(DEFAULT_ROOT), PathBuf::from);
    println!("Watching shader catalogs in {}", root.display());

    let mut watched: HashMap<PathBuf, Watched> = HashMap::new();
    loop {
        for dir in catalog_dirs(&root) {
            match watched.get_mut(&dir) {
                Some(catalog) => check(&dir, catalog),
                None => {
                    if let Some(catalog) = start(&dir) {
                        watched.insert(dir, catalog);
                    }
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Every directory under `root` holding a manifest.
fn catalog_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| dir.join(MANIFEST_FILE).is_file())
        .collect()
}

/// Starts watching the catalog in `dir`: compiles and publishes it once, so
/// the directory holds every current module.
fn start(dir: &Path) -> Option<Watched> {
    let manifest = fs::read_to_string(dir.join(MANIFEST_FILE))
        .map_err(|e| e.to_string())
        .and_then(|text| Manifest::parse(&text).map_err(|e| e.to_string()));
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(e) => {
            eprintln!("{}: unreadable manifest: {e}", dir.display());
            return None;
        }
    };
    println!("Watching {}", manifest.catalog);
    let catalog = Watched {
        sources: sources(&manifest),
        shared: fingerprint(&manifest.shared),
        manifest,
    };
    recompile(dir, &catalog.manifest);
    Some(catalog)
}

/// Recompiles `catalog` if its sources changed since the last check.
fn check(dir: &Path, catalog: &mut Watched) {
    let shared = fingerprint(&catalog.manifest.shared);
    if shared != catalog.shared {
        catalog.shared = shared;
        println!(
            "{}: types shared with the engine changed; restart the application to use them",
            catalog.manifest.catalog
        );
        return;
    }

    let sources = sources(&catalog.manifest);
    if sources != catalog.sources {
        catalog.sources = sources;
        recompile(dir, &catalog.manifest);
    }
}

/// Compiles the catalog `manifest` describes and publishes its changed
/// modules into `dir`. Errors are printed; the published modules stay.
fn recompile(dir: &Path, manifest: &Manifest) {
    let started = Instant::now();
    let published = ShaderCatalog::from_manifest(manifest)
        .and_then(|catalog| catalog.compile())
        .and_then(|modules| publish(dir, &modules));
    match published {
        Ok(0) => println!(
            "{}: compiled in {:.1?}, nothing changed",
            manifest.catalog,
            started.elapsed()
        ),
        Ok(count) => println!(
            "{}: compiled in {:.1?}, published {count} module(s)",
            manifest.catalog,
            started.elapsed()
        ),
        Err(e) => eprintln!("{}: {e}", manifest.catalog),
    }
}

/// The fingerprint of everything `manifest`'s catalog compiles from: its
/// GLSL directories, and its Rust crates' manifests and sources.
fn sources(manifest: &Manifest) -> Fingerprint {
    let mut paths = manifest.glsl_dirs.clone();
    paths.extend(manifest.rust_crates.iter().flat_map(|krate| {
        [
            krate.join("Cargo.toml"),
            krate.join("Cargo.lock"),
            krate.join("src"),
        ]
    }));
    fingerprint(&paths)
}

/// Every file at or under `paths` (directories recursively), with its
/// modification time and size, in a stable order.
fn fingerprint(paths: &[PathBuf]) -> Fingerprint {
    let mut files = Vec::new();
    for path in paths {
        collect(path, &mut files);
    }
    files.sort();
    files
}

fn collect(path: &Path, files: &mut Fingerprint) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        // Build output is not source.
        if path.file_name().is_some_and(|name| name == "target") {
            return;
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.filter_map(Result::ok) {
                collect(&entry.path(), files);
            }
        }
    } else if let Ok(modified) = metadata.modified() {
        files.push((path.to_owned(), modified, metadata.len()));
    }
}
