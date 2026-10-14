//! `workspace-release-build`: one command builds forgectl, workctl and flowd,
//! and a check names whichever release binary differs from trunk.
//! `rustc-cache-provided-by-forgectl` adds the static forge-rustc-cache
//! wrapper to the set, and `scripts/install-release.sh` installs it next to
//! forgectl.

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
    for b in ["forgectl", "workctl", "flowd", "forge-rustc-cache"] {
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
    fake(&d, "forge-rustc-cache", &head());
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
    fake(&d, "forge-rustc-cache", &head());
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

#[test]
fn check_names_a_stale_or_missing_wrapper() {
    let d = scratch("wrapper");
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&d, b, &head());
    }
    let (ok, out) = check(&d);
    assert!(
        !ok && out.contains("STALE   forge-rustc-cache: missing"),
        "{out}"
    );
    fake(&d, "forge-rustc-cache", "0000000");
    let (ok, out) = check(&d);
    assert!(!ok && out.contains("STALE   forge-rustc-cache"), "{out}");
}

#[test]
fn cargo_alias_builds_the_wrapper_static() {
    let cfg = read(".cargo/config.toml");
    let line = cfg
        .lines()
        .find(|l| l.starts_with("release-rustc-cache"))
        .expect("alias release-rustc-cache");
    for p in [
        "\"--release\"",
        "\"forge-rustc-cache\"",
        "x86_64-unknown-linux-gnu",
        "+crt-static",
    ] {
        assert!(line.contains(p), "{line} lacks {p}");
    }
}

/// A static wrapper, built the way the alias builds it but in debug and in
/// a target directory of its own, stamped with trunk's sha so the release
/// check accepts it.
fn static_wrapper() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let target = root().join("target/rustc-cache-static-release-set");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .current_dir(root())
            .args([
                "build",
                "--locked",
                "--offline",
                "-p",
                "forge-rustc-cache",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--config",
                "target.x86_64-unknown-linux-gnu.rustflags=['-C', 'target-feature=+crt-static']",
                "--target-dir",
            ])
            .arg(&target)
            .env("FORGE_GIT_COMMIT_OVERRIDE", head())
            .env_remove("RUSTC_WRAPPER")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        target.join("x86_64-unknown-linux-gnu/debug")
    })
    .clone()
}

fn install(home: &Path, rel: &Path, wrel: &Path) -> (bool, String) {
    let out = Command::new(root().join("scripts/install-release.sh"))
        .env("HOME", home)
        .env("FORGE_RELEASE_DIR", rel)
        .env("FORGE_RUSTC_CACHE_RELEASE_DIR", wrel)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn install_puts_the_static_wrapper_next_to_forgectl() {
    let d = scratch("install");
    let rel = d.join("rel");
    std::fs::create_dir_all(&rel).unwrap();
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&rel, b, &head());
    }
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out) = install(&home, &rel, &static_wrapper());
    assert!(ok, "{out}");
    let bin = home.join(".local/bin");
    for b in ["forgectl", "workctl", "flowd", "forge-rustc-cache"] {
        assert!(bin.join(b).is_file(), "{b} not installed: {out}");
    }
    let v = Command::new(bin.join("forge-rustc-cache"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&v.stdout).starts_with("forge-rustc-cache "),
        "{v:?}"
    );
}

#[test]
fn install_refuses_a_wrapper_that_is_not_static() {
    let d = scratch("install-dynamic");
    for b in ["forgectl", "workctl", "flowd", "forge-rustc-cache"] {
        fake(&d, b, &head());
    }
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out) = install(&home, &d, &d);
    assert!(!ok, "{out}");
    assert!(out.contains("not statically linked"), "{out}");
    assert!(!home.join(".local/bin/forge-rustc-cache").exists(), "{out}");
}
