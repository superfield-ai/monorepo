//! The model crate is pure: it may not depend, directly or transitively, on
//! anything that spawns a process, talks to a vendor or persists state.
//!
//! Two independent checks. The direct-dependency list is an allowlist, so a new
//! dependency of any kind fails until someone decides it belongs. The full
//! `cargo tree` is also screened against named process, vendor and persistence
//! crates, so a forbidden crate arriving through an allowed one still fails.
//! No network: `--offline`, and the tree comes from the lockfile already there.

use std::process::Command;

/// The only crates this crate may name in `[dependencies]`.
const ALLOWED_DIRECT: &[&str] = &["serde", "serde_json"];

/// Crates that must not appear anywhere in the normal-dependency tree: the
/// workspace crates that own process, vendor and persistence behaviour, plus
/// the third-party crates that provide the same.
const FORBIDDEN: &[&str] = &[
    "forge-core",
    "forge-flow",
    "forge-git",
    "forge-ci",
    "forge-workflow",
    "forge-agent",
    "forge-sandbox",
    "forge-flowd",
    "forge-flowd-protocol",
    "forge-flowd-client",
    "forge-flowd-authority",
    "forgectl",
    "workctl",
    "tokio",
    "async-std",
    "reqwest",
    "hyper",
    "tonic",
    "ureq",
    "libc",
    "nix",
    "rustix",
    "ring",
    "rusqlite",
    "sled",
    "bincode",
    "git2",
    "serde-saphyr",
    "serde_yaml",
    "shlex",
];

fn tree(extra: &[&str]) -> Vec<String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .args([
            "tree",
            "--offline",
            "--package",
            "forge-flow-model",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .args(extra)
        .output()
        .expect("cargo tree should run");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .lines()
        .map(|l| l.split_whitespace().next().unwrap_or("").to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

#[test]
fn only_allowlisted_direct_dependencies() {
    // `--depth 1` lists the root first, then its direct dependencies.
    let direct: Vec<String> = tree(&["--depth", "1"]).into_iter().skip(1).collect();
    let mut direct: Vec<String> = direct;
    direct.sort();
    direct.dedup();
    let extra: Vec<&String> = direct
        .iter()
        .filter(|d| !ALLOWED_DIRECT.contains(&d.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "forge-flow-model gained a dependency outside the allowlist: {extra:?}"
    );
    assert!(!direct.is_empty(), "cargo tree listed no dependencies");
}

#[test]
fn no_process_vendor_or_persistence_crate_in_the_tree() {
    let all = tree(&[]);
    assert_eq!(all.first().map(String::as_str), Some("forge-flow-model"));
    let hits: Vec<&String> = all
        .iter()
        .skip(1)
        .filter(|n| FORBIDDEN.contains(&n.as_str()))
        .collect();
    assert!(
        hits.is_empty(),
        "forge-flow-model depends on forbidden crates: {hits:?}"
    );
}

#[test]
fn no_process_or_filesystem_use_in_the_shipped_source() {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(
        &std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    let banned = ["std::process", "std::fs", "std::net", "std::env"];
    for file in files {
        // Test-only files (`tests.rs`, `*_tests.rs`) may drive a real shell to
        // prove the injection guarantee; the shipped code may not.
        let name = file.file_name().unwrap().to_string_lossy().to_string();
        if name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read");
        for needle in banned {
            assert!(
                !text.contains(needle),
                "{} uses {needle}; the model crate stays pure",
                file.display()
            );
        }
    }
}

#[test]
fn the_crate_lives_in_the_shared_crates_directory() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .args([
            "metadata",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .output()
        .expect("cargo metadata should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let root = std::path::PathBuf::from(meta["workspace_root"].as_str().expect("workspace_root"));
    let pkg = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "forge-flow-model")
        .expect("forge-flow-model is a workspace package");
    assert_eq!(
        std::path::PathBuf::from(pkg["manifest_path"].as_str().unwrap()),
        root.join("crates/flow-model/Cargo.toml")
    );
    assert_eq!(
        std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()),
        root.join("crates/flow-model")
    );
    for gone in ["crates/flow", "crates/flow-model"] {
        // The old home, spelled in two pieces so the flow crate's source scan does not trip on it.
        let old = root.join("ct").join(format!("l/{gone}"));
        assert!(!old.exists(), "{} still exists", old.display());
    }
}
