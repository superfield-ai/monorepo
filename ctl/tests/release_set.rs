//! `workspace-release-build`: one command builds forgectl, workctl and flowd,
//! and a check names whichever release binary differs from trunk.
//! `rustc-cache-provided-by-forgectl` adds the static forge-rustc-cache
//! wrapper to the set, and `scripts/install-release.sh` installs it next to
//! forgectl.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The Cargo workspace root. ctl is a member of the monorepo workspace at
/// `ctl/`, and Cargo reads `[workspace]` and `.cargo/config.toml` only there.
fn workspace_root() -> PathBuf {
    root()
        .ancestors()
        .find(|dir| {
            std::fs::read_to_string(dir.join("Cargo.toml"))
                .is_ok_and(|t| t.lines().any(|l| l.trim() == "[workspace]"))
        })
        .expect("a Cargo.toml with [workspace] above ctl")
        .to_path_buf()
}

fn read_workspace(rel: &str) -> String {
    std::fs::read_to_string(workspace_root().join(rel))
        .unwrap_or_else(|e| panic!("{rel} at the workspace root: {e}"))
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
    let p = dir.join(name);
    crate::support::write_executable_atomic(
        &p,
        format!("#!/bin/sh\necho \"{name} 0.1.0 ({stamp}) · by superfield.co\"\n").as_bytes(),
    );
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

/// The three binaries' packages are workspace members, so `cargo release-all`
/// reaches them from the workspace root.
#[test]
fn workspace_members_cover_all_three_binaries() {
    let toml = read_workspace("Cargo.toml");
    let prefix = root()
        .strip_prefix(workspace_root())
        .expect("ctl is under the workspace root")
        .to_string_lossy()
        .into_owned();
    let member = |rel: &str| {
        let path = if prefix.is_empty() {
            rel.to_string()
        } else if rel == "." {
            prefix.clone()
        } else {
            format!("{prefix}/{rel}")
        };
        format!("\"{path}\"")
    };
    for rel in [".", "workctl", "crates/flowd"] {
        assert!(
            toml.contains(&member(rel)),
            "the workspace Cargo.toml does not list {}",
            member(rel)
        );
    }
}

#[test]
fn cargo_alias_builds_the_three_packages_in_release() {
    let cfg = read_workspace(".cargo/config.toml");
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

/// `ctl-release-scripts-ignore-target-dir`: with no argument and no
/// `CARGO_TARGET_DIR`, the check looks where cargo built, which is the
/// workspace config's `build.target-dir` (`target/cli`), not `target/`.
#[test]
fn check_default_dir_follows_the_workspace_target_dir_config() {
    let cfg = read_workspace(".cargo/config.toml");
    let configured = cfg
        .lines()
        .find_map(|l| l.trim().strip_prefix("target-dir = "))
        .map(|v| v.trim_matches('"').to_string())
        .expect("the workspace config sets build.target-dir");
    // A scratch workspace of our own, so the answer never depends on whether the
    // real tree already holds release binaries. It carries the real config's
    // `build.target-dir` line and a copy of the script, and nothing is built in it.
    let ws = scratch("wsdir");
    std::fs::create_dir_all(ws.join(".cargo")).unwrap();
    std::fs::create_dir_all(ws.join("ctl/scripts")).unwrap();
    std::fs::create_dir_all(ws.join("ctl/src")).unwrap();
    std::fs::write(
        ws.join(".cargo/config.toml"),
        format!("[build]\ntarget-dir = \"{configured}\"\n"),
    )
    .unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ctl\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("ctl/Cargo.toml"),
        "[package]\nname = \"scratch-ctl\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(ws.join("ctl/src/lib.rs"), "").unwrap();
    std::fs::copy(
        root().join("scripts/check-release.sh"),
        ws.join("ctl/scripts/check-release.sh"),
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(ws.join("ctl/scripts/check-release.sh"))
        .env_remove("CARGO_TARGET_DIR")
        .env("FORGE_GIT_COMMIT_OVERRIDE", "0000000")
        .output()
        .expect("scripts/check-release.sh must run");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let want = ws
        .canonicalize()
        .unwrap()
        .join(&configured)
        .join("release/forgectl");
    assert!(
        text.contains(want.to_str().unwrap()),
        "expected the default dir to be {} in:\n{text}",
        want.display()
    );
}

/// `CARGO_TARGET_DIR` still wins over the workspace config, as it does for cargo.
#[test]
fn check_default_dir_honours_cargo_target_dir() {
    let d = scratch("envdir");
    let rel = d.join("release");
    let wrel = d.join("x86_64-unknown-linux-gnu/release");
    std::fs::create_dir_all(&rel).unwrap();
    std::fs::create_dir_all(&wrel).unwrap();
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&rel, b, &head());
    }
    fake(&wrel, "forge-rustc-cache", &head());
    let out = Command::new(root().join("scripts/check-release.sh"))
        .env("CARGO_TARGET_DIR", &d)
        .output()
        .expect("scripts/check-release.sh must run");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(!text.contains("STALE"), "{text}");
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
fn agents_md_says_how_to_install_and_restart_flowd() {
    let a = read("AGENTS.md");
    assert!(a.contains("cargo release-all"));
    assert!(a.contains("scripts/check-release.sh"));
    assert!(a.contains("scripts/install-release.sh"));
    assert!(a.contains("workctl") && a.contains("flowd"));
    assert!(a.contains("### Restarting flowd"));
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
    let cfg = read_workspace(".cargo/config.toml");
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
                "-p",
                "forge-oci",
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

fn is_root() -> bool {
    let out = Command::new("id").arg("-u").output().expect("id -u runs");
    String::from_utf8_lossy(&out.stdout).trim() == "0"
}

/// The unprivileged uid the script runs as when this test runs as root
/// (ctl's CI container keeps root: `FORGE_CI_KEEP_ROOT=1`).
const UNPRIVILEGED: &str = "65534";

fn run_install(home: &Path, rel: &Path, wrel: &Path, drop_to: Option<&str>) -> (bool, String) {
    let script = root().join("scripts/install-release.sh");
    let mut cmd = match drop_to {
        Some(uid) => {
            let mut c = Command::new("setpriv");
            c.args([
                &format!("--reuid={uid}"),
                &format!("--regid={uid}"),
                "--clear-groups",
            ])
            .arg(&script);
            c
        }
        None => Command::new(&script),
    };
    let out = cmd
        .env("HOME", home)
        .env("FORGE_RELEASE_DIR", rel)
        .env("FORGE_RUSTC_CACHE_RELEASE_DIR", wrel)
        // An unprivileged uid may not be allowed to run git on this checkout
        // (`safe.directory`); the script's check takes the sha from here.
        .env("FORGE_GIT_COMMIT_OVERRIDE", head())
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", script.display()));
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// Run the script as a normal user would. As root: first prove the script
/// refuses root by name, then hand the fixture `scratch` tree to an
/// unprivileged uid and run it under `setpriv`. No way to drop privileges
/// fails the test; it never passes by skipping.
fn install(scratch: &Path, home: &Path, rel: &Path, wrel: &Path) -> (bool, String) {
    if !is_root() {
        return run_install(home, rel, wrel, None);
    }
    let (ok, out) = run_install(home, rel, wrel, None);
    assert!(
        !ok && out.contains("refusing to install as root"),
        "root was not refused: {out}"
    );
    assert!(
        Command::new("setpriv")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success()),
        "running as root and `setpriv` is unavailable: cannot run install-release.sh as an \
         unprivileged user, so this test cannot cover the install"
    );
    let chown = Command::new("chown")
        .args(["-R", &format!("{UNPRIVILEGED}:{UNPRIVILEGED}")])
        .arg(scratch)
        .status()
        .unwrap();
    assert!(
        chown.success(),
        "cannot chown {} to {UNPRIVILEGED}",
        scratch.display()
    );
    run_install(home, rel, wrel, Some(UNPRIVILEGED))
}

#[test]
fn install_puts_the_static_wrapper_next_to_forgectl() {
    let d = scratch("install");
    let rel = d.join("rel");
    std::fs::create_dir_all(&rel).unwrap();
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&rel, b, &head());
    }
    // A copy inside the fixture, so an unprivileged uid can own it too.
    let wrel = d.join("wrel");
    std::fs::create_dir_all(&wrel).unwrap();
    std::fs::copy(
        static_wrapper().join("forge-rustc-cache"),
        wrel.join("forge-rustc-cache"),
    )
    .unwrap();
    for b in ["forge-oci-serve", "forge-egress-relay"] {
        std::fs::copy(static_wrapper().join(b), wrel.join(b)).unwrap();
    }
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out) = install(&d, &home, &rel, &wrel);
    assert!(ok, "{out}");
    let bin = home.join(".local/bin");
    for b in [
        "forgectl",
        "workctl",
        "flowd",
        "forge-rustc-cache",
        "forge-oci-serve",
        "forge-egress-relay",
    ] {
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
    let (ok, out) = install(&d, &home, &d, &d);
    assert!(!ok, "{out}");
    assert!(out.contains("not statically linked"), "{out}");
    assert!(!home.join(".local/bin/forge-rustc-cache").exists(), "{out}");
}

/// `ci-node-oci-registry`: forge-oci-serve is optional, but a dynamic one is
/// refused like a dynamic wrapper, since it runs in a job image whose libc
/// differs.
#[test]
fn install_refuses_a_registry_server_that_is_not_static() {
    let d = scratch("install-oci-dynamic");
    let rel = d.join("rel");
    std::fs::create_dir_all(&rel).unwrap();
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&rel, b, &head());
    }
    let wrel = d.join("wrel");
    std::fs::create_dir_all(&wrel).unwrap();
    std::fs::copy(
        static_wrapper().join("forge-rustc-cache"),
        wrel.join("forge-rustc-cache"),
    )
    .unwrap();
    fake(&wrel, "forge-oci-serve", &head());
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out) = install(&d, &home, &rel, &wrel);
    assert!(!ok, "{out}");
    assert!(
        out.contains("forge-oci-serve: it is not statically linked"),
        "{out}"
    );
}

/// `docker-proxy-granted-egress-via-flowd-proxy`: forge-egress-relay runs in
/// a job image too, so a dynamic one is refused the same way.
#[test]
fn install_refuses_an_egress_relay_that_is_not_static() {
    let d = scratch("install-relay-dynamic");
    let rel = d.join("rel");
    std::fs::create_dir_all(&rel).unwrap();
    for b in ["forgectl", "workctl", "flowd"] {
        fake(&rel, b, &head());
    }
    let wrel = d.join("wrel");
    std::fs::create_dir_all(&wrel).unwrap();
    std::fs::copy(
        static_wrapper().join("forge-rustc-cache"),
        wrel.join("forge-rustc-cache"),
    )
    .unwrap();
    fake(&wrel, "forge-egress-relay", &head());
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out) = install(&d, &home, &rel, &wrel);
    assert!(!ok, "{out}");
    assert!(
        out.contains("forge-egress-relay: it is not statically linked"),
        "{out}"
    );
    assert!(
        !home.join(".local/bin/forge-egress-relay").exists(),
        "{out}"
    );
}
