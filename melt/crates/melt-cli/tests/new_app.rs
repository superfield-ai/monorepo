//! `melt new` run end to end against a git source: the generated app builds with `--locked` and passes `cargo deny`.
//! The melt source is this checkout's committed HEAD, so the test checks the committed melt tree, not uncommitted edits.
//! It needs the network for the crates.io index and `cargo-deny` on PATH, so it is ignored by default:
//! `cargo test -p melt-cli --test new_app -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect("git is required for this test");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("melt-new-app-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Scaffolds `demo` under `dir` from this checkout's HEAD and returns the app root.
fn scaffold(dir: &Path) -> PathBuf {
    let repo = git(&["rev-parse", "--show-toplevel"]);
    let rev = git(&["rev-parse", "HEAD"]);
    let status = Command::new(env!("CARGO_BIN_EXE_melt"))
        .current_dir(dir)
        .args([
            "new",
            "demo",
            "--melt-git",
            &format!("file://{repo}"),
            "--melt-rev",
            &rev,
        ])
        .status()
        .unwrap();
    assert!(status.success(), "melt new failed");
    dir.join("demo")
}

fn cargo(app: &Path, args: &[&str]) -> std::process::Output {
    Command::new("cargo")
        .current_dir(app)
        .args(args)
        .output()
        .unwrap()
}

#[test]
#[ignore = "needs the network and cargo-deny; run with --ignored"]
fn scaffolded_app_builds_locked_and_passes_deny() {
    let dir = scratch("build");
    let app = scaffold(&dir);

    let build = cargo(&app, &["build", "--locked"]);
    assert!(
        build.status.success(),
        "cargo build --locked failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let deny = cargo(&app, &["deny", "check"]);
    assert!(
        deny.status.success(),
        "cargo deny check failed:\n{}{}",
        String::from_utf8_lossy(&deny.stdout),
        String::from_utf8_lossy(&deny.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat run: a dependency that inherits from a workspace the app does not have must fail `--locked`.
#[test]
#[ignore = "needs the network; run with --ignored"]
fn workspace_inheritance_the_app_lacks_fails_the_build() {
    let dir = scratch("defeat");
    let app = scaffold(&dir);
    let core = app.join("crates/core/Cargo.toml");
    let text = std::fs::read_to_string(&core).unwrap();
    let broken = text.replace(
        "[dependencies]\n",
        "[dependencies]\nserde = { workspace = true }\n",
    );
    std::fs::write(&core, broken).unwrap();

    let build = cargo(&app, &["build", "--locked"]);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        !build.status.success(),
        "a workspace-inherited dependency built"
    );
    // A network or index failure also exits non-zero, so the cause must be the inheritance error itself.
    assert!(
        stderr.contains("inheriting `serde` from workspace root manifest"),
        "build failed for another reason:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
