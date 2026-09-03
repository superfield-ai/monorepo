//! Pins that `forgectl` and `workctl` actually print the git commit they were
//! *built* from, not a stale one left over from an earlier compile.
//!
//! `forge-core`'s `build.rs` only reruns on `.git/HEAD` / `.git/refs`
//! changes, and the stamped `FORGE_GIT_COMMIT` is baked into the binary at
//! compile time — nothing forces it to be refreshed just because the
//! `--version` flag is exercised. A binary built stale would silently keep
//! reporting an old sha forever, and nothing short of a human comparing
//! `--version` output against `git log` would notice. This computes the
//! expected sha independently (a fresh `git rev-parse` / `git status`, not a
//! read of `forge_core::GIT_COMMIT`) and checks both binaries' actual
//! `--version` output against it, across a real process boundary.
//!
//! `--version` rather than the startup banner: both are `version_static` /
//! `version_line` built from the same `FORGE_GIT_COMMIT`, but `--version`
//! needs no plan store, no env setup, and exits 0 deterministically — the
//! banner is exercised elsewhere (`build_identity_tests` in
//! `crates/core/src/lib.rs`) at the unit level.

use std::path::PathBuf;
use std::process::Command;

/// `workctl` belongs to another package, so `CARGO_BIN_EXE_workctl` is not
/// set for this test binary. It sits beside this test binary in the target
/// directory, same as `forgectl` does for `workctl`'s own tests
/// (`workctl/tests/merge_contract.rs`).
fn workctl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("workctl");
    assert!(
        path.exists(),
        "workctl not found at {} — build the workspace first",
        path.display()
    );
    path
}

/// The sha `build.rs` should have stamped, computed fresh rather than via
/// `forge_core::GIT_COMMIT` — reading the crate's own constant would only
/// prove the constant agrees with itself, not that the binary on disk
/// matches the actual repository.
fn expected_sha() -> String {
    let sha = run_git(&["rev-parse", "--short", "HEAD"]);
    let dirty = !run_git(&["status", "--porcelain"]).is_empty();
    if dirty {
        format!("{sha}-dirty")
    } else {
        sha
    }
}

fn run_git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("git output is utf8")
        .trim()
        .to_string()
}

/// Runs `bin --version` and returns stdout — clap's `version` output goes to
/// stdout, unlike the startup banner (which is stderr-only, see
/// `forge_core::print_version_banner`).
fn version_output(bin: &std::path::Path) -> String {
    let out = Command::new(bin)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
    assert!(
        out.status.success(),
        "{} --version exited non-zero: {}",
        bin.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("--version output is utf8")
}

#[test]
fn forgectl_version_reports_the_actual_head_sha() {
    let expected = expected_sha();
    let output = version_output(std::path::Path::new(env!("CARGO_BIN_EXE_forgectl")));
    assert!(
        output.contains(&expected),
        "forgectl --version = {output:?}, expected it to contain {expected:?} \
         (git rev-parse --short HEAD, with -dirty if the tree has uncommitted \
         changes) — a mismatch means the binary was built stale, or the \
         FORGE_GIT_COMMIT stamping mechanism in crates/core/build.rs is broken"
    );
}

#[test]
fn workctl_version_reports_the_actual_head_sha() {
    let expected = expected_sha();
    let output = version_output(&workctl());
    assert!(
        output.contains(&expected),
        "workctl --version = {output:?}, expected it to contain {expected:?} \
         (git rev-parse --short HEAD, with -dirty if the tree has uncommitted \
         changes) — a mismatch means the binary was built stale, or the \
         FORGE_GIT_COMMIT stamping mechanism in crates/core/build.rs is broken"
    );
}

/// Both binaries share one build script (`forge-core`'s), so their reported
/// shas should never disagree with each other even before checking either
/// against git — if they do, the two binaries were built at different times
/// against different commits, which is exactly the kind of staleness this
/// file exists to catch.
#[test]
fn forgectl_and_workctl_report_the_same_sha() {
    let forgectl_out = version_output(std::path::Path::new(env!("CARGO_BIN_EXE_forgectl")));
    let workctl_out = version_output(&workctl());
    let sha = expected_sha();
    assert!(
        forgectl_out.contains(&sha) && workctl_out.contains(&sha),
        "forgectl --version = {forgectl_out:?}, workctl --version = {workctl_out:?}, \
         expected both to contain {sha:?}"
    );
}
