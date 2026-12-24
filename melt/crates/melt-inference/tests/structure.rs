//! The bought crate stays behind its seam: only the adapter module names it, the module is compiled only with the
//! `bought-adapter` feature, the feature is off by default, and rig-core is an optional dependency without its
//! default features. With the feature off this test file itself builds, which is the feature-off build.

use std::fs;
use std::path::{Path, PathBuf};

const CRATE_PATH: &str = "rig_core";
const ADAPTER: &str = "src/bought.rs";

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// True when `ident` appears in `text` as a whole identifier, not inside a longer one.
fn names(text: &str, ident: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(ident).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + ident.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

#[test]
fn only_the_adapter_module_names_the_bought_crate() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    rust_files(&root.join("tests"), &mut files);
    let mut naming: Vec<String> = files
        .iter()
        .filter(|f| names(&fs::read_to_string(f).unwrap(), CRATE_PATH))
        .map(|f| f.strip_prefix(root).unwrap().display().to_string())
        .filter(|f| f != "tests/structure.rs")
        .collect();
    naming.sort();
    assert_eq!(naming, [ADAPTER]);
}

#[test]
fn the_adapter_module_is_gated_on_the_feature() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let lines: Vec<&str> = lib.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|l| *l == "pub mod bought;")
        .expect("lib.rs declares the adapter module");
    assert_eq!(lines[at - 1], "#[cfg(feature = \"bought-adapter\")]");
}

#[test]
fn the_feature_is_off_by_default_and_rig_core_is_optional_without_defaults() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let dep = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("rig-core"))
        .expect("rig-core is declared");
    assert!(dep.contains("optional = true"), "{dep}");
    assert!(dep.contains("default-features = false"), "{dep}");
    assert!(dep.contains("\"=0.46.0\""), "{dep}");
    assert!(
        manifest.contains("bought-adapter = [\"dep:rig-core\"]"),
        "the feature enables only the crate"
    );
    assert!(
        !manifest.contains("default = ["),
        "no default feature turns it on"
    );
}
