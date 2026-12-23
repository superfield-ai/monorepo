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
//!
//! `expected_sha` prefers `FORGE_GIT_COMMIT_OVERRIDE` when it is set, falling
//! back to a live `git` shell-out otherwise. The override exists because a
//! confined CI container cannot run this test's `git rev-parse` at all: its
//! bind-mounted worktree carries a `.git` file pointing at a gitdir on the
//! host the container cannot see (`fatal: not a git repository`), and
//! `crates/core/build.rs`'s own live `git` call inside that same container
//! fails identically — before this fix, a CI-built binary silently stamped
//! `unknown` rather than a real sha, and this test could not even run to
//! notice, since its own `git` shell-out crashed first. The override does
//! not weaken the check: `forge_workflow::run_ci` / `forge_ci::exec::ci_exec`
//! compute it with the *same* `git rev-parse --short` / `git status
//! --porcelain` pair, just run on the host where the repository is actually
//! reachable, before the container starts (`forge_git::git_describe_short_in`
//! / `git_rev_parse_short_in`) — so this is still comparing the binary's
//! self-reported version against an independently derived value, never
//! against `forge_core::GIT_COMMIT` itself. Outside a container with the
//! override set (plain `cargo test`), this still runs `git` live, so nothing
//! changes for a host run or a developer's own machine.

use std::path::PathBuf;
use std::process::Command;

/// `workctl` belongs to another package, so `CARGO_BIN_EXE_workctl` is not
/// set for this test binary. It sits beside this test binary in the target
/// directory, same as `forgectl` does for `workctl`'s own tests
/// (`workctl/tests/merge_contract.rs`).
///
/// The binary is rebuilt on every first use in this process, never trusted
/// because it exists. A per-checkout CI target cache outlives a commit, so a
/// workctl built at the first commit of a branch is still on disk at the
/// second, and `build.rs` does not always rerun for it. `cargo build` is a
/// no-op when the binary is current and relinks it when it is not. The result
/// is then compared against the sha the binary reports. A mismatch forces one
/// more build after `cargo clean -p workctl`, and fails if the sha is still
/// wrong.
fn workctl() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT.get_or_init(build_current_workctl).clone()
}

fn build_current_workctl() -> PathBuf {
    let forgectl = PathBuf::from(&*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak());
    let mut path = forgectl.clone();
    path.set_file_name(format!("workctl{}", std::env::consts::EXE_SUFFIX));
    let is_release = forgectl.to_string_lossy().contains("/release/")
        || forgectl.to_string_lossy().contains("\\release\\");

    let build = || {
        let mut args = vec!["build", "-p", "workctl", "--bin", "workctl"];
        if is_release {
            args.push("--release");
        }
        let status = Command::new(env!("CARGO"))
            .current_dir(repo_dir())
            .args(&args)
            .status()
            .expect("failed to run cargo build");
        assert!(status.success(), "cargo {:?} failed", args);
    };

    build();
    let expected = expected_sha();
    if path.exists() && !version_output(&path).contains(&expected) {
        // Built at another commit and cargo judged it fresh. Removing only the
        // uplifted file would let cargo relink the same stale artifact from
        // deps/, so clean the package first.
        let mut clean = vec!["clean", "-p", "workctl"];
        if is_release {
            clean.push("--release");
        }
        let status = Command::new(env!("CARGO"))
            .current_dir(repo_dir())
            .args(&clean)
            .status()
            .expect("failed to run cargo clean");
        assert!(status.success(), "cargo {:?} failed", clean);
        build();
    }
    assert!(
        path.exists(),
        "workctl not found at {} — build the workspace first",
        path.display()
    );
    path
}

/// The sha `build.rs` should have stamped, computed independently rather
/// than via `forge_core::GIT_COMMIT` — reading the crate's own constant would
/// only prove the constant agrees with itself, not that the binary on disk
/// matches the actual repository.
///
/// `FORGE_GIT_COMMIT_OVERRIDE`, when set, is itself independently derived —
/// see the module doc comment — so preferring it here does not fall back to
/// trusting the binary's own claim; it only moves *where* the live `git`
/// check ran, from inside this process (which a confined CI container
/// cannot do) to the host that started the container.
fn expected_sha() -> String {
    if let Ok(over) = std::env::var("FORGE_GIT_COMMIT_OVERRIDE") {
        if !over.is_empty() {
            return over;
        }
    }
    let sha = run_git(&["rev-parse", "--short", "HEAD"]);
    let dirty = !run_git(&["status", "--porcelain"]).is_empty();
    if dirty {
        format!("{sha}-dirty")
    } else {
        sha
    }
}

/// The checkout this test binary was built from. Every child this file
/// starts runs here, never in the process cwd: other tests of the `binary`
/// target `set_current_dir` into scratch repositories (`in_dir`,
/// `in_clean_trunk`), and cwd is process-wide, so a `git rev-parse` that
/// inherited it read a scratch repo's HEAD whenever the scheduler
/// interleaved the two (`tests-flaky-under-load`).
fn repo_dir() -> &'static std::path::Path {
    std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn run_git(args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_dir())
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
        .current_dir(repo_dir())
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
    let output = version_output(std::path::Path::new(
        &*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak(),
    ));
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
    let forgectl_out = version_output(std::path::Path::new(
        &*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak(),
    ));
    let workctl_out = version_output(&workctl());
    let sha = expected_sha();
    assert!(
        forgectl_out.contains(&sha) && workctl_out.contains(&sha),
        "forgectl --version = {forgectl_out:?}, workctl --version = {workctl_out:?}, \
         expected both to contain {sha:?}"
    );
}
