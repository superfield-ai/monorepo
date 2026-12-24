//! `forge-flow` is a neutral crate: it lives in the shared `crates/` directory, and a product
//! worker may link it. So it may not depend on the harness, on a crate that spawns a process or
//! talks to a vendor, or on persistence. It may not spawn a process itself. It may not read a
//! path inside the ctl product directory. The needles are built with `concat!`, so this file does
//! not trip its own scan.
//!
//! Each check is a function over its input (a dependency list, a tree, a source text), so a unit
//! test can hand it a bad input and watch it refuse by name. The tests that read the real crate
//! then call the same functions. Removing a guard makes its defeat test fail.
//! No network: `--offline`, and the tree comes from the lockfile already there.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The only crates this crate may name in `[dependencies]`.
const ALLOWED_DIRECT: &[&str] = &["forge-flow-model", "serde", "serde_json", "serde-saphyr"];

/// Crates that must not appear anywhere in the normal-dependency tree.
const FORBIDDEN: &[&str] = &[
    "forge-core",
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
    "reqwest",
    "hyper",
    "tonic",
    "libc",
    "nix",
    "rustix",
    "rusqlite",
];

/// A direct dependency outside the allowlist is refused, by name.
fn direct_dependency_refusal(direct: &[String]) -> Result<(), String> {
    let extra: Vec<&String> = direct
        .iter()
        .filter(|d| !ALLOWED_DIRECT.contains(&d.as_str()))
        .collect();
    if extra.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "forge-flow gained a dependency outside the allowlist: {extra:?}"
        ))
    }
}

/// A forbidden crate anywhere in the tree is refused, by name. The first line is the root.
fn tree_refusal(all: &[String]) -> Result<(), String> {
    let hits: Vec<&String> = all
        .iter()
        .skip(1)
        .filter(|n| FORBIDDEN.contains(&n.as_str()))
        .collect();
    if hits.is_empty() {
        Ok(())
    } else {
        Err(format!("forge-flow depends on forbidden crates: {hits:?}"))
    }
}

const CTL_DIR: &str = concat!("ct", "l/");
const CTL_HOP: &str = concat!("..", "/ctl");

/// Whether a line holds a path into the ctl directory: its name and a slash that no letter,
/// digit, `_` or `-` precedes (so `forgectl` and `workctl` paths are not), or a hop up and into it.
fn names_a_ctl_path(line: &str) -> bool {
    if line.contains(CTL_HOP) {
        return true;
    }
    line.match_indices(CTL_DIR).any(|(at, _)| {
        line[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    })
}

/// One source text. `shipped` files may not name `std::process`. Every file may not name a ctl path.
fn source_refusal(file: &str, text: &str, shipped: bool) -> Result<(), String> {
    for (number, line) in text.lines().enumerate() {
        if shipped && line.contains("std::process") {
            return Err(format!(
                "{file}:{} names std::process: {}",
                number + 1,
                line.trim()
            ));
        }
        if names_a_ctl_path(line) {
            return Err(format!(
                "{file}:{} holds a path into the ctl directory: {}",
                number + 1,
                line.trim()
            ));
        }
    }
    Ok(())
}

fn manifest_dir() -> &'static Path {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

fn tree(extra: &[&str]) -> Vec<String> {
    let out = Command::new(cargo())
        .current_dir(manifest_dir())
        .args([
            "tree",
            "--offline",
            "--package",
            "forge-flow",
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

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_test_only(path: &Path) -> bool {
    let name = path.file_name().unwrap().to_string_lossy();
    name == "tests.rs" || name.ends_with("_tests.rs")
}

#[test]
fn the_crate_lives_in_the_shared_crates_directory() {
    let out = Command::new(cargo())
        .current_dir(manifest_dir())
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
    let root = PathBuf::from(meta["workspace_root"].as_str().expect("workspace_root"));
    let manifest_of = |name: &str| {
        let pkg = meta["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not a workspace package"));
        PathBuf::from(pkg["manifest_path"].as_str().unwrap())
    };
    assert_eq!(
        manifest_of("forge-flow"),
        root.join("crates/flow/Cargo.toml")
    );
    assert_eq!(
        manifest_of("forge-flow-model"),
        root.join("crates/flow-model/Cargo.toml")
    );
    assert_eq!(manifest_dir(), root.join("crates/flow"));
    for gone in ["crates/flow", "crates/flow-model"] {
        let old = root.join("ct").join(format!("l/{gone}"));
        assert!(!old.exists(), "{} still exists", old.display());
    }
}

#[test]
fn only_allowlisted_direct_dependencies() {
    let mut direct: Vec<String> = tree(&["--depth", "1"]).into_iter().skip(1).collect();
    direct.sort();
    direct.dedup();
    assert!(!direct.is_empty(), "cargo tree listed no dependencies");
    direct_dependency_refusal(&direct).unwrap();
}

#[test]
fn no_harness_process_or_persistence_crate_in_the_tree() {
    let all = tree(&[]);
    assert_eq!(all.first().map(String::as_str), Some("forge-flow"));
    tree_refusal(&all).unwrap();
}

#[test]
fn no_process_spawn_and_no_ctl_path_in_the_source() {
    let mut checked = 0;
    for (crate_dir, has_src_rule) in [("", true), ("../flow-model", false)] {
        let root = manifest_dir().join(crate_dir);
        let mut files = Vec::new();
        walk(&root, &mut files);
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue; // not text
            };
            let rel = file.strip_prefix(manifest_dir()).unwrap_or(&file);
            let in_src = file.starts_with(root.join("src"));
            let shipped = has_src_rule && in_src && !is_test_only(&file);
            source_refusal(&rel.display().to_string(), &text, shipped).unwrap();
            checked += 1;
        }
    }
    assert!(checked > 20, "the scan reached only {checked} files");
}

// ---- Defeat: each guard refuses a bad input by name. ----

#[test]
fn defeat_a_direct_dependency_on_forge_core_is_refused() {
    let direct = ["forge-core".to_string(), "serde".to_string()];
    let refusal = direct_dependency_refusal(&direct).unwrap_err();
    assert!(refusal.contains("forge-core"), "{refusal}");
    assert!(direct_dependency_refusal(&["serde".to_string()]).is_ok());
}

#[test]
fn defeat_a_tree_holding_forge_flowd_is_refused() {
    let all = [
        "forge-flow".to_string(),
        "serde".to_string(),
        "forge-flowd".to_string(),
    ];
    let refusal = tree_refusal(&all).unwrap_err();
    assert!(refusal.contains("forge-flowd"), "{refusal}");
    assert!(tree_refusal(&["forge-flow".to_string(), "serde".to_string()]).is_ok());
}

#[test]
fn defeat_a_source_naming_std_process_command_is_refused() {
    let text = "fn run() {\n    let _ = std::process::Command::new(\"ls\");\n}\n";
    let refusal = source_refusal("src/x.rs", text, true).unwrap_err();
    assert!(refusal.contains("std::process"), "{refusal}");
    // A test-only file may name it.
    assert!(source_refusal("src/x_tests.rs", text, false).is_ok());
}

#[test]
fn defeat_a_source_holding_a_ctl_path_is_refused_even_in_a_test_only_file() {
    let text = ["let p = Path::new(\"", "../../", "ct", "l/flows\");"].concat();
    let refusal = source_refusal("src/convert_tests.rs", &text, false).unwrap_err();
    assert!(refusal.contains("path into the ctl"), "{refusal}");
    let bare = ["//! see ", "ct", "l/docs/x.md"].concat();
    assert!(source_refusal("src/lib.rs", &bare, true).is_err());
    // Names that merely end in ctl are not paths into it.
    assert!(source_refusal("src/lib.rs", "workctl/src and forgectl/flowd", true).is_ok());
}
