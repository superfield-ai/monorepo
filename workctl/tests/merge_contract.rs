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
//! --workspace` — which is also what builds the `fctl` binary it drives.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `fctl` belongs to another package, so `CARGO_BIN_EXE` does not cover it.
/// It sits beside this test binary in the target directory.
fn fctl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("fctl");
    assert!(
        path.exists(),
        "fctl not found at {} — build the workspace first",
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
fn merge_feature(store: &Path, feature_id: &str) -> Output {
    Command::new(fctl())
        .args(["merge-feature", feature_id, "--db"])
        .arg(store)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the fctl binary must be runnable")
}

/// The harness's own test for "did it merge?", copied here so the two cannot
/// drift apart silently.
fn announces_a_merge(stdout: &str, feature_id: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with("Merged ") && line.contains(feature_id))
}

#[test]
fn the_forge_refuses_a_feature_that_is_not_ready_in_a_way_the_harness_can_see() {
    let root = scratch("not-ready");
    let store = root.join("proj.plan");

    let added = Command::new(fctl())
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "auth", "users cannot log in", "feature/auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the fctl binary must be runnable");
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
    let asked = Command::new(fctl())
        .arg("--db")
        .arg(&store)
        .args(["check-merge-ready", "auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the fctl binary must be runnable");
    assert!(
        String::from_utf8_lossy(&asked.stdout).contains("NOT ready"),
        "the refusal must not have changed anything"
    );

    let _ = std::fs::remove_dir_all(&root);
}
