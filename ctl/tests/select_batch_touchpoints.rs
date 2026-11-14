//! What `select-batch` and `tick` print about the touchpoints of a wave.
//!
//! Owner decisions of 12 November 2026 (`ctl/docs/decisions.md`): forgectl
//! stores and reports, and integrators enforce. The selector no longer drops a
//! candidate whose declaration meets another pick's or is empty; it picks it
//! and reports it. The rule is `dag::select_batch_with_skips`' and
//! `dag::wave_report`'s and is unit-tested in `crates/core/src/dag_tests`.
//! What only exists at binary scale is the line the reader actually gets: an
//! `OVERLAP <id> <with>: <paths>` line naming both features and the shared
//! path, or an `UNDECLARED <id>` line, so an integrator applying its own file
//! policy does not have to compare `show-feature` output by hand.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_8f7c7d66();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-select-batch-touchpoints-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("failed to run shell");
    assert!(
        out.status.success(),
        "`{}` failed: {}",
        script,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// One `forgectl` invocation, with the ambient environment cleared.
fn forgectl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let out = crate::support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env(
            "FORGECTL_STATE_DIR",
            store
                .parent()
                .expect("store sits in the scratch root")
                .join("state"),
        )
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        out.status.success(),
        "`forgectl {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The same invocation without the success assertion, for `tick`.
///
/// `tick` folds its `sync-all` phase into its own exit status, and in a fixture
/// with no `ci_command` and no feature branches every gate fails to run — so a
/// tick here exits 1 while still printing the selection this file is about.
/// Asserting success would test the fixture, not the report.
fn forgectl_any_status(dir: &Path, store: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env(
            "FORGECTL_STATE_DIR",
            store
                .parent()
                .expect("store sits in the scratch root")
                .join("state"),
        )
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository with one commit, and a plan store beside it — outside the
/// tree, so the store's own files are not untracked paths the dirty-trunk
/// check then reports on.
fn repo_and_store(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    let store = root.join("work.plan");
    (root, repo, store)
}

/// Add a specced, grouped feature declaring `touchpoints`, in a group of its
/// own.
fn feature(repo: &Path, store: &Path, id: &str, group: &str, touchpoints: &str) {
    forgectl(
        repo,
        store,
        &["add-group", group, "--name", group, "--goal", "g"],
    );
    forgectl(
        repo,
        store,
        &[
            "add-feature",
            id,
            "problem",
            &format!("feature/{}", id),
            "--touchpoints",
            touchpoints,
            "--acceptance-criteria",
            "c",
            "--test-plan",
            "t",
        ],
    );
    forgectl(repo, store, &["group-add-feature", group, id]);
    // Groups order nothing since `workctl-dev-queue-from-forgectl-scores`:
    // the rank keeps `primary` at the head of forgectl's listing.
    if id == "primary" {
        forgectl(repo, store, &["set-priority-rank", id, "--rank", "-1"]);
    }
}

/// The concrete case from the August 2026 problem statement: two ready
/// features that both edit `src/lib.rs`. Since 12 November 2026 forgectl
/// offers both and names the overlap; holding one back is the integrator's
/// call.
///
/// Two phases, so a pass cannot mean the report is printed regardless:
/// phase one requires the overlap named with the shared path; phase two moves
/// `collider` to a file of its own and requires no OVERLAP line at all.
#[test]
fn select_batch_picks_an_overlapping_candidate_and_names_the_shared_path() {
    let (root, repo, store) = repo_and_store("shared-path");
    feature(&repo, &store, "primary", "p1", "src/lib.rs");
    feature(&repo, &store, "collider", "p2", "src/lib.rs");
    feature(&repo, &store, "clear", "p3", "docs/x.md");

    let before = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        before.contains("PRIMARY primary"),
        "plan order still owns the primary pick; got:\n{}",
        before
    );
    assert!(
        before.contains("SPEC collider") && before.contains("SPEC clear"),
        "an overlap is reported, not refused; got:\n{}",
        before
    );
    assert!(
        before.contains("OVERLAP primary collider: src/lib.rs")
            && before.contains("OVERLAP collider primary: src/lib.rs"),
        "the report has to name both features and the shared path; got:\n{}",
        before
    );
    assert!(
        !before.contains("SKIP"),
        "nothing is dropped; got:\n{}",
        before
    );

    // Phase two: same fixture, same command, one declaration changed.
    forgectl(
        &repo,
        &store,
        &["set-touchpoints", "collider", "src/other.rs"],
    );
    let after = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(after.contains("SPEC collider"), "got:\n{}", after);
    assert!(
        !after.contains("OVERLAP"),
        "with the overlap gone nothing is reported; got:\n{}",
        after
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A candidate nobody declared files for is picked, and the report says its
/// declaration is empty rather than leaving the reader to assume it is
/// disjoint.
#[test]
fn select_batch_reports_a_pick_that_declares_no_files() {
    let (root, repo, store) = repo_and_store("blind");
    feature(&repo, &store, "primary", "p1", "src/lib.rs");
    feature(&repo, &store, "blind", "p2", "docs/x.md");
    // `set-touchpoints <id>` with no paths is how a declaration is cleared;
    // `add-feature` leaves the same empty list when `--touchpoints` is omitted.
    forgectl(&repo, &store, &["set-touchpoints", "blind"]);

    let out = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        out.contains("SPEC blind"),
        "an undeclared candidate is picked; got:\n{}",
        out
    );
    assert!(
        out.contains("UNDECLARED blind"),
        "and the report names the empty declaration; got:\n{}",
        out
    );
    assert!(!out.contains("SKIP"), "nothing is dropped; got:\n{}", out);

    let _ = std::fs::remove_dir_all(root);
}

/// `tick` reports the overlap too, not only `select-batch`.
///
/// `tick` is the surface `auto-loop` drives. It builds its own report from
/// `select_batch_with_skips` rather than calling `select-batch`, so a report
/// present in one and absent in the other is a thing the code can do.
///
/// Two phases again: phase one requires the overlap named, phase two moves the
/// candidate off the shared file and requires no OVERLAP line.
#[test]
fn tick_prints_the_overlap_line_for_a_pick_that_shares_a_file() {
    let (root, repo, store) = repo_and_store("tick-skip");
    feature(&repo, &store, "primary", "p1", "src/lib.rs");
    feature(&repo, &store, "collider", "p2", "src/lib.rs");

    let before = stdout(&forgectl_any_status(
        &repo,
        &store,
        &["tick", "--allow-dirty"],
    ));
    assert!(
        before.contains("PRIMARY primary") && before.contains("SPEC collider"),
        "the tick offers both; got:\n{}",
        before
    );
    assert!(
        before.contains("OVERLAP collider primary: src/lib.rs"),
        "a tick has to report the overlap in the same words select-batch uses; got:\n{}",
        before
    );

    // Phase two: one declaration changed, nothing else.
    forgectl(
        &repo,
        &store,
        &["set-touchpoints", "collider", "src/other.rs"],
    );
    let after = stdout(&forgectl_any_status(
        &repo,
        &store,
        &["tick", "--allow-dirty"],
    ));
    assert!(after.contains("SPEC collider"), "got:\n{}", after);
    assert!(
        !after.contains("OVERLAP"),
        "and prints no report when nothing overlaps; got:\n{}",
        after
    );

    let _ = std::fs::remove_dir_all(root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_8f7c7d66() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
