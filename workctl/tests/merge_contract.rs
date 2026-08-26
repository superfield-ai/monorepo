//! The contract `workctl` relies on when it asks the forge to merge, checked
//! across a real process boundary.
//!
//! `workctl`'s loop does not decide readiness — it asks `forgectl
//! merge-feature` and believes the answer. It used to believe a *zero exit*,
//! and a forge that refused printed its reason on stdout and exited 0, so
//! `"auth: NOT ready — checks-not-green"` came back as success: the loop
//! reloaded the plan as though a merge had landed, cleaned up the worktree,
//! and re-offered the feature on the next iteration. The unit tests beside
//! `merge_feature` in `workctl/src/main.rs` pin what the harness does with
//! each shape of answer; this pins that the real forge actually produces the
//! shape the harness is now looking for.
//!
//! Unlike `e2e_opencode.rs` this needs no Docker, no agent image and no
//! network, so it is **not** `#[ignore]`d and runs in `cargo test
//! --workspace` — which is also what builds the `forgectl` binary it drives.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover it.
/// It sits beside this test binary in the target directory.
fn forgectl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("forgectl");
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "workctl-merge-contract-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Exactly the argv `workctl::merge_feature` builds, so what this measures is
/// what the harness will actually see.
///
/// `FORGECTL_CAPS=gate` is granted rather than left unset: since
/// `gate-sha-binding`, `merge-feature` needs the `gate` capability, and this
/// file tests the merge *contract* — the exit-code and stdout shape a real
/// merge or a real refusal produces — not the capability gate itself, which
/// `caps_*` tests in `src/lib.rs` already cover.
fn merge_feature(store: &Path, feature_id: &str) -> Output {
    Command::new(forgectl())
        .args(["merge-feature", feature_id, "--db"])
        .arg(store)
        .env("FORGECTL_CAPS", "gate")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable")
}

/// The harness's own test for "did it merge?", copied here so the two cannot
/// drift apart silently.
fn announces_a_merge(stdout: &str, feature_id: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with("Merged ") && line.contains(feature_id))
}

/// Run `forgectl --db <store> <args…>` from `dir`, so the git-facing commands see
/// the repository this test built rather than the one it is running inside.
///
/// `spec,plan,gate` rather than the unset default: this fixture also runs
/// `set-criteria` (needs `spec`) and `set-ci`/`set-review` (need `gate` since
/// `gate-sha-binding`) down the same helper, and the default grant alone
/// covers neither the `spec` half (fine) nor the `gate` half (not fine).
fn forgectl_in(dir: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(forgectl())
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_CAPS", "spec,plan,gate")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable")
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed:\n{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The other direction, and the one no running test covered: a real merge, by
/// the real binary, must satisfy the predicate the harness now gates on.
///
/// `announces_a_merge` couples `workctl` to a prose string across a process
/// boundary — `merge-feature` prints `Merged <id> (<branch>) into <trunk>.` and
/// anything else is turned into "give up on this id". Every other test of that
/// coupling feeds a hand-typed copy of the line to a fake forge, so rewording
/// the `println!` would have turned every genuine merge into a skipped
/// feature with nothing red anywhere. This drives the real thing end to end.
#[test]
fn the_forge_announces_a_real_merge_in_the_shape_the_harness_looks_for() {
    let root = scratch("real-merge");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = repo.join("proj.plan");

    git(&repo, &["init", "-q", "-b", "main", "."]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    // A branch with a commit of its own, which is what makes it mergeable.
    git(&repo, &["checkout", "-q", "-b", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "auth"]);
    git(&repo, &["checkout", "-q", "main"]);

    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        // Observes the branch: records its SHA, that it is not a draft, and
        // that it merges cleanly.
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
        vec!["set-review", "auth", "pass"],
    ] {
        let out = forgectl_in(&repo, &store, &args);
        assert!(
            out.status.success(),
            "{:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let ready = forgectl_in(&repo, &store, &["check-merge-ready", "auth"]);
    assert!(
        String::from_utf8_lossy(&ready.stdout).contains("READY"),
        "the fixture has to actually be mergeable:\n{}",
        String::from_utf8_lossy(&ready.stdout)
    );

    // Exactly the argv `workctl::merge_feature` builds.
    let out = forgectl_in(&repo, &store, &["merge-feature", "auth"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "a merge that happened must exit 0;\nstdout:\n{}\nstderr:\n{}",
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        announces_a_merge(&stdout, "auth"),
        "the harness gates on this exact shape, and would skip a merged \
         feature as failed without it:\n{}",
        stdout
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_forge_refuses_a_feature_that_is_not_ready_in_a_way_the_harness_can_see() {
    let root = scratch("not-ready");
    let store = root.join("proj.plan");

    let added = Command::new(forgectl())
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "auth", "users cannot log in", "feature/auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        added.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&added.stderr)
    );

    let out = merge_feature(&store, "auth");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    // Two independent guards, and the harness checks both: the status is the
    // contract, and the stdout check is what protects a `--forge` pointed at
    // an older build that still exits 0 on a refusal.
    assert!(
        !out.status.success(),
        "the status is what the harness checks first;\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    assert!(
        !announces_a_merge(&stdout, "auth"),
        "and nothing in its output may claim a merge:\n{}",
        stdout
    );
    assert!(
        stderr.contains("NOT ready"),
        "the reason has to be on the stream the harness reports:\n{}",
        stderr
    );

    // The feature is still there, unmerged, and the plan says so.
    let asked = Command::new(forgectl())
        .arg("--db")
        .arg(&store)
        .args(["check-merge-ready", "auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        String::from_utf8_lossy(&asked.stdout).contains("NOT ready"),
        "the refusal must not have changed anything"
    );

    let _ = std::fs::remove_dir_all(&root);
}
