//! `workspace-release-build`: one command builds forgectl, workctl and flowd,
//! and a check names whichever release binary differs from trunk.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn head() -> String {
    // Same source as the script: inside the CI container git cannot reach the
    // gitdir, so the override carries the sha (see crates/core/build.rs).
    if let Ok(o) = std::env::var("FORGE_GIT_COMMIT_OVERRIDE") {
        if !o.is_empty() {
            return o
                .trim_end_matches("-dirty")
                .trim_end_matches("-unknown")
                .to_string();
        }
    }
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(root())
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A fake binary whose `--version` prints a banner stamped with `stamp`.
fn fake(dir: &Path, name: &str, stamp: &str) {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(
        &p,
        format!("#!/bin/sh\necho \"{name} 0.1.0 ({stamp}) · by superfield.co\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn check(dir: &Path) -> (bool, String) {
    let out = Command::new(root().join("scripts/check-release.sh"))
        .arg(dir)
        .output()
        .expect("scripts/check-release.sh must exist and run");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
    )
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("release-set-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn default_members_cover_all_three_binaries() {
    let toml = read("Cargo.toml");
    let line = toml
        .lines()
        .find(|l| l.starts_with("default-members"))
        .expect("Cargo.toml needs default-members");
    assert!(line.contains("\".\"") && line.contains("workctl") && line.contains("crates/flowd"));
}

#[test]
fn cargo_alias_builds_the_three_packages_in_release() {
    let cfg = read(".cargo/config.toml");
    let line = cfg
        .lines()
        .find(|l| l.starts_with("release-all"))
        .expect("alias release-all");
    for p in ["--release", "-p forgectl", "-p workctl", "-p forge-flowd"] {
        assert!(line.contains(p), "{line} lacks {p}");
    }
}

#[test]
fn check_passes_when_all_three_match_trunk() {
    let d = scratch("ok");
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&d, b, &head());
    }
    let (ok, out) = check(&d);
    assert!(ok, "{out}");
    assert!(!out.contains("STALE"), "{out}");
}

#[test]
fn check_names_exactly_the_stale_binary() {
    let d = scratch("stale");
    fake(&d, "forgectl", &head());
    fake(&d, "workctl", "0000000");
    fake(&d, "flowd", &head());
    let (ok, out) = check(&d);
    assert!(!ok, "{out}");
    assert!(out.contains("STALE   workctl"), "{out}");
    assert!(
        !out.contains("STALE   forgectl") && !out.contains("STALE   flowd"),
        "{out}"
    );
}

#[test]
fn check_treats_dirty_and_missing_as_stale() {
    let d = scratch("dirty");
    fake(&d, "forgectl", &format!("{}-dirty", head()));
    fake(&d, "workctl", &head());
    // flowd absent
    let (ok, out) = check(&d);
    assert!(!ok, "{out}");
    assert!(
        out.contains("STALE   forgectl") && out.contains("STALE   flowd"),
        "{out}"
    );
    assert!(!out.contains("STALE   workctl"), "{out}");
}

#[test]
fn agents_md_says_when_to_promote_workctl_and_flowd() {
    let a = read("AGENTS.md");
    assert!(a.contains("cargo release-all"));
    assert!(a.contains("scripts/check-release.sh"));
    assert!(a.contains("workctl") && a.contains("flowd"));
    assert!(a.contains("### Promoting workctl and flowd"));
}
