//! Checks the layers that DESIGN.md describes against the sources.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// From the bottom up. Modules use those of their own layer and below.
const LAYERS: [&[&str]; 8] = [
    &["entity", "entity_map", "hash", "panics", "threads", "tick"],
    &["bundle", "component", "reaction", "relation", "requirement"],
    &["storage"],
    &["structure"],
    &["access", "resource"],
    &["query"],
    &["command", "event", "observer", "system", "world"],
    &["condition", "hierarchy", "schedule"],
];

/// The signature of a hook names the world it will be called with.
const EXCEPTIONS: [(&str, &str); 1] = [("reaction", "world")];

/// The modules that `source` names in paths starting with `crate`.
fn used(source: &str) -> impl Iterator<Item = &str> {
    let code = source.lines().map(|line| line.split("//").next().unwrap());
    code.flat_map(|line| line.split("crate::").skip(1))
        .filter_map(|path| {
            path.split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()
        })
        .map(|name| match name {
            "World" => "world",
            "Entity" => "entity",
            name => name,
        })
}

#[test]
fn modules_only_use_their_own_layer_and_those_below() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let layer_of: HashMap<&str, usize> = LAYERS
        .iter()
        .enumerate()
        .flat_map(|(layer, modules)| modules.iter().map(move |&module| (module, layer)))
        .collect();
    for (&module, &layer) in &layer_of {
        let mut files = vec![source.join(module).with_extension("rs")];
        if let Ok(parts) = fs::read_dir(source.join(module)) {
            files.extend(parts.map(|part| part.unwrap().path()));
        }
        for file in files {
            let text = fs::read_to_string(&file).unwrap();
            for other in used(&text) {
                // Everything else has to be named by the module it is from.
                assert!(
                    other.starts_with(char::is_lowercase),
                    "{} takes `{other}` from the root",
                    file.display()
                );
                let Some(&other_layer) = layer_of.get(other) else {
                    // Macros and re-exports from the root.
                    continue;
                };
                assert!(
                    other_layer <= layer || EXCEPTIONS.contains(&(module, other)),
                    "{} uses `{other}`, which is in a higher layer",
                    file.display()
                );
            }
        }
    }
    let mut folders = vec![source.clone()];
    while let Some(folder) = folders.pop() {
        for path in fs::read_dir(folder)
            .unwrap()
            .map(|file| file.unwrap().path())
        {
            if path.is_dir() {
                folders.push(path);
            } else if !path.ends_with("threads.rs") {
                let text = fs::read_to_string(&path).unwrap();
                assert!(
                    !text.contains("rayon_core"),
                    "{} goes past `threads`",
                    path.display()
                );
            }
        }
    }
    let modules = fs::read_dir(&source).unwrap().map(|file| file.unwrap());
    for file in modules.filter(|file| file.path().is_file()) {
        let name = file
            .path()
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            name == "lib" || layer_of.contains_key(&*name),
            "`{name}` is in no layer"
        );
    }
}
