//! `contextctl` lives in the shared `crates/` directory, and a product worker may link it. Built
//! with `default-features = false` it must link no clap, no libc, no async runtime and no ctl
//! crate, and it must spawn no process. Everything a product does not link is behind the
//! `harness` feature: clap, both binaries, the `coding` and `workctl` modules and the readers of a
//! git revision and a working tree.
//!
//! Each check is a function over its input (a dependency list, a tree, a source text, a list of
//! paths), so a unit test can hand it a bad input and watch it refuse by name. The tests that read
//! the real crate then call the same functions. Removing a guard makes its defeat test fail.
//! No network: `--offline`, and the tree comes from the lockfile already there.
//!
//! This file compiles and runs with the feature off:
//! `cargo test -p contextctl --no-default-features --lib --test boundary`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The only crates this crate may name in `[dependencies]`. clap is optional and behind `harness`.
const ALLOWED_DIRECT: &[&str] = &["serde", "serde_json", "sha2", "similar", "clap"];

/// Crates that must not appear anywhere in the normal-dependency tree with the feature off.
const FORBIDDEN: &[&str] = &[
    "clap",
    "libc",
    "nix",
    "rustix",
    "tokio",
    "reqwest",
    "hyper",
    "tonic",
    "rusqlite",
    "workctl",
    "forgectl",
    "forge-core",
    "forge-git",
    "forge-ci",
    "forge-workflow",
    "forge-agent",
    "forge-sandbox",
    "forge-eval",
    "forge-flowd",
    "forge-flowd-protocol",
    "forge-flowd-client",
    "forge-flowd-authority",
    "forge-flowd-proto-grpc",
    "forge-test-skip",
];

/// The source files and directories (relative to `src/`) that exist only with the `harness`
/// feature. They may spawn a process.
const HARNESS_ONLY: &[&str] = &[
    "main.rs",
    "cli_channel.rs",
    "bin",
    "coding",
    "workctl.rs",
    "source_harness.rs",
];

/// The modules `lib.rs` must declare behind `#[cfg(feature = "harness")]`.
const GATED_MODULES: &[&str] = &["coding", "workctl", "source_harness"];

/// Files the moved tests and docs read, relative to the repository root. Each must resolve.
const MOVED_READS: &[&str] = &[
    "ctl/examples/company/reference.json",
    "ctl/examples/support/reference.json",
    "ctl/docs/contextctl/architecture.md",
    "ctl/docs/contextctl/continuation-coding-evaluation-real-run.md",
    "ctl/crates/flowd/tests/protected_install_support/mod.rs",
    "ctl/tests/ci_e2e_case_record.rs",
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
            "contextctl gained a dependency outside the allowlist: {extra:?}"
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
        Err(format!(
            "contextctl without the harness feature depends on forbidden crates: {hits:?}"
        ))
    }
}

/// The names under `[dependencies]` of a manifest text.
fn manifest_dependencies(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_deps = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_deps = line == "[dependencies]";
            continue;
        }
        if in_deps && !line.is_empty() && !line.starts_with('#') {
            if let Some((name, _)) = line.split_once('=') {
                names.push(name.trim().to_string());
            }
        }
    }
    names
}

/// A `[dependencies]` entry for libc is refused.
fn libc_entry_refusal(manifest: &str) -> Result<(), String> {
    if manifest_dependencies(manifest).iter().any(|n| n == "libc") {
        Err(
            "contextctl's [dependencies] hold a libc entry: the namespace lock is File::try_lock"
                .into(),
        )
    } else {
        Ok(())
    }
}

/// The namespace lock must be the standard library's, not a missing or hand-rolled one.
fn lock_refusal(store_source: &str) -> Result<(), String> {
    if store_source.contains(".try_lock()") {
        Ok(())
    } else {
        Err("the store's lock_exclusive does not call File::try_lock".into())
    }
}

/// One source text outside the harness-only files. It may not spawn a process. `std::process::id`
/// (the transaction id) spawns nothing and is allowed.
fn process_refusal(file: &str, text: &str) -> Result<(), String> {
    for (number, line) in text.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        let mut stripped = line.replace("std::process::id(", "");
        stripped = stripped.replace(concat!("Command", "::new"), "<spawn>");
        let names_process = stripped.contains("std::process");
        if names_process || stripped.contains("<spawn>") {
            return Err(format!(
                "{file}:{} spawns or names a process outside the harness-only files: {}",
                number + 1,
                line.trim()
            ));
        }
    }
    Ok(())
}

/// `lib.rs` must put `#[cfg(feature = "harness")]` on the line before each gated module.
fn gating_refusal(lib_source: &str) -> Result<(), String> {
    let lines: Vec<&str> = lib_source.lines().map(str::trim).collect();
    for module in GATED_MODULES {
        let at = lines
            .iter()
            .position(|l| l.ends_with(&format!("mod {module};")))
            .ok_or_else(|| format!("lib.rs does not declare the module {module}"))?;
        if at == 0 || lines[at - 1] != "#[cfg(feature = \"harness\")]" {
            return Err(format!(
                "lib.rs declares {module} without #[cfg(feature = \"harness\")]"
            ));
        }
    }
    Ok(())
}

/// Every path must resolve under `root`. A missing one is refused by name, never skipped.
fn unresolved_paths(root: &Path, paths: &[&str]) -> Result<(), String> {
    let missing: Vec<&&str> = paths.iter().filter(|p| !root.join(p).is_file()).collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "paths the moved crate reads do not resolve: {missing:?}"
        ))
    }
}

fn manifest_dir() -> &'static Path {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn repo_root() -> PathBuf {
    manifest_dir()
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

/// `cargo tree` for this package with the feature off.
fn tree(extra: &[&str]) -> Vec<String> {
    let out = Command::new(cargo())
        .current_dir(manifest_dir())
        .args([
            "tree",
            "--offline",
            "--package",
            "contextctl",
            "--no-default-features",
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
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_harness_only(src: &Path, file: &Path) -> bool {
    let rel = file.strip_prefix(src).expect("under src");
    let first = rel.components().next().expect("component");
    HARNESS_ONLY.contains(&first.as_os_str().to_string_lossy().as_ref())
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
    let pkg = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "contextctl")
        .expect("contextctl is a workspace package");
    assert_eq!(
        PathBuf::from(pkg["manifest_path"].as_str().unwrap()),
        root.join("crates/contextctl/Cargo.toml")
    );
    let old = root.join("ct").join("l/crates/contextctl");
    assert!(!old.exists(), "{} still exists", old.display());
}

#[test]
fn only_allowlisted_direct_dependencies() {
    let mut direct: Vec<String> = tree(&["--depth", "1"]).into_iter().skip(1).collect();
    direct.sort();
    direct.dedup();
    assert!(!direct.is_empty(), "cargo tree listed no dependencies");
    direct_dependency_refusal(&direct).unwrap();
    let manifest = std::fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    direct_dependency_refusal(&manifest_dependencies(&manifest)).unwrap();
}

#[test]
fn no_clap_libc_runtime_or_ctl_crate_in_the_library_only_tree() {
    let all = tree(&[]);
    assert_eq!(all.first().map(String::as_str), Some("contextctl"));
    tree_refusal(&all).unwrap();
}

#[test]
fn the_dependencies_hold_no_libc_entry_and_the_lock_is_the_standard_one() {
    let manifest = std::fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    libc_entry_refusal(&manifest).unwrap();
    let store = std::fs::read_to_string(manifest_dir().join("src/store/mod.rs")).unwrap();
    lock_refusal(&store).unwrap();
}

#[test]
fn no_process_is_spawned_outside_the_harness_gated_files() {
    let src = manifest_dir().join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    let mut checked = 0;
    for file in files {
        if file.extension().is_none_or(|e| e != "rs") || is_harness_only(&src, &file) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("source text");
        let rel = file.strip_prefix(manifest_dir()).unwrap_or(&file);
        process_refusal(&rel.display().to_string(), &text).unwrap();
        checked += 1;
    }
    assert!(checked > 20, "the scan reached only {checked} files");
}

#[test]
fn the_harness_only_files_are_gated_in_lib_rs() {
    let lib = std::fs::read_to_string(manifest_dir().join("src/lib.rs")).unwrap();
    gating_refusal(&lib).unwrap();
    let src = manifest_dir().join("src");
    for name in HARNESS_ONLY {
        assert!(
            src.join(name).exists(),
            "harness-only entry {name} does not exist: the scan list is stale"
        );
    }
}

#[test]
fn every_path_the_moved_tests_and_docs_read_resolves() {
    unresolved_paths(&repo_root(), MOVED_READS).unwrap();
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
fn defeat_a_tree_holding_libc_and_forge_core_is_refused_by_name() {
    let base = ["contextctl".to_string(), "serde".to_string()];
    for bad in ["libc", "forge-core", "clap", "tokio", "workctl"] {
        let mut all = base.to_vec();
        all.push(bad.to_string());
        let refusal = tree_refusal(&all).unwrap_err();
        assert!(refusal.contains(bad), "{bad}: {refusal}");
    }
    assert!(tree_refusal(&base).is_ok());
}

#[test]
fn defeat_a_libc_dependency_entry_is_refused() {
    let bad = "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\nlibc = \"0.2\"\n";
    assert!(libc_entry_refusal(bad).unwrap_err().contains("libc"));
    // A dev-dependency on it is not a link of the library.
    let dev = "[dependencies]\nserde = \"1\"\n\n[dev-dependencies]\nlibc = \"0.2\"\n";
    assert!(libc_entry_refusal(dev).is_ok());
}

#[test]
fn defeat_a_store_without_try_lock_is_refused() {
    let refusal = lock_refusal("fn lock_exclusive() { /* no lock */ }").unwrap_err();
    assert!(refusal.contains("try_lock"), "{refusal}");
    assert!(lock_refusal("if file.try_lock().is_err() {}").is_ok());
}

#[test]
fn defeat_a_source_with_a_git_command_is_refused() {
    let text = [
        "fn run() {\n    let _ = ",
        "Command",
        "::new(\"git\");\n}\n",
    ]
    .concat();
    let refusal = process_refusal("src/x.rs", &text).unwrap_err();
    assert!(refusal.contains("src/x.rs:2"), "{refusal}");
    let named = "use std::process::Stdio;\n";
    assert!(process_refusal("src/y.rs", named).is_err());
    // The transaction id reads the process id and spawns nothing.
    assert!(process_refusal("src/z.rs", "let id = std::process::id();\n").is_ok());
    assert!(process_refusal("src/z.rs", "// std::process is not used here\n").is_ok());
}

#[test]
fn defeat_a_lib_rs_that_does_not_gate_a_module_is_refused() {
    let ungated = "#[cfg(feature = \"harness\")]\npub mod coding;\npub mod workctl;\n\
                   #[cfg(feature = \"harness\")]\nmod source_harness;\n";
    let refusal = gating_refusal(ungated).unwrap_err();
    assert!(refusal.contains("workctl"), "{refusal}");
    let missing = "#[cfg(feature = \"harness\")]\npub mod coding;\n";
    assert!(gating_refusal(missing).unwrap_err().contains("workctl"));
}

#[test]
fn defeat_a_path_that_does_not_resolve_is_refused_not_skipped() {
    let refusal =
        unresolved_paths(&repo_root(), &["ctl/examples/nowhere/reference.json"]).unwrap_err();
    assert!(refusal.contains("nowhere"), "{refusal}");
}
