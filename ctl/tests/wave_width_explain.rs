//! `show-plan`'s READY NOW header and `select-batch --explain` both answer
//! "why is my wave narrower than the ready count" — the question
//! `wave-width-invisible`'s problem statement found only by reading `dag.rs`
//! directly. The rule computing the wave and the skip reasons is unit-tested
//! in `crates/core/src/dag.rs` (`select_batch_explain`); what only exists at
//! binary scale is that `show-plan` reports the same width `select-batch`
//! actually returns, and that `--explain` and the plain output both read off
//! it rather than a second guess.
//!
//! Since the owner decisions of 12 November 2026 (`ctl/docs/decisions.md`)
//! depends_on is the only ordering: plan groups and touchpoints never narrow a
//! wave. What can still leave a ready feature out is a claim, the spin guard,
//! a barrier, or the wave already holding `max_speculative + 1`. Touchpoint
//! overlaps are reported on the picks instead.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_d9e2415e();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-wave-width-explain-{}-{}",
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

/// Add a specced, grouped feature declaring `touchpoints`. `new_group`
/// creates `group` first; pass `false` to add a second feature to a group an
/// earlier call already created.
fn feature(repo: &Path, store: &Path, id: &str, group: &str, touchpoints: &str, new_group: bool) {
    if new_group {
        forgectl(
            repo,
            store,
            &["add-group", group, "--name", group, "--goal", "g"],
        );
    }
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

/// Several ready features in groups of their own. `show-plan`'s header has to
/// report both numbers — ready count and actual wave width — and the width
/// has to be what `select-batch` just returned, not an estimate of it.
#[test]
fn show_plan_header_reports_the_same_wave_width_select_batch_returns() {
    let (root, repo, store) = repo_and_store("header");
    feature(&repo, &store, "primary", "p1", "src/a.rs", true);
    feature(&repo, &store, "second", "p2", "src/b.rs", true);
    feature(&repo, &store, "third", "p3", "src/c.rs", true);
    feature(&repo, &store, "fourth", "p4", "src/d.rs", true);

    let batch = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    let wave_width = batch
        .lines()
        .filter(|l| l.contains("PRIMARY") || l.contains("SPEC"))
        .count();
    assert_eq!(
        wave_width, 3,
        "select-batch's default max_speculative is 2, and nothing orders these four; got:\n{}",
        batch
    );

    let plan = stdout(&forgectl(&repo, &store, &["show-plan"]));
    assert!(
        plan.contains("READY NOW (4 ready, wave of 3)"),
        "the header has to name both the ready count and the actual wave width select-batch just returned; got:\n{}",
        plan
    );

    let _ = std::fs::remove_dir_all(root);
}

/// When the wave is down to one and more than one feature was ready, the
/// plain (non `--explain`) output names the single dominant cause in one
/// line — enough to answer "why" without the full breakdown.
#[test]
fn plain_select_batch_names_the_dominant_cause_when_the_wave_narrows_to_one() {
    let (root, repo, store) = repo_and_store("dominant");
    feature(&repo, &store, "primary", "p1", "src/a.rs", true);
    for i in 0..3 {
        let id = format!("later{}", i);
        feature(&repo, &store, &id, &format!("p{}", i + 2), "src/x.rs", true);
    }

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--max-speculative", "0"],
    ));
    assert!(
        out.contains("Wave is 1 of 4 ready: most (3) are max_speculative already filled"),
        "the plain output should name the dominant cause without needing --explain; got:\n{}",
        out
    );
    assert!(
        !out.contains("EXPLAIN"),
        "the plain output is one line, not the full breakdown; got:\n{}",
        out
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `--explain` lists every ready feature the wave left out, by name and by
/// the real reason, each one named individually rather than only counted.
#[test]
fn explain_lists_every_ready_feature_left_out_and_why() {
    let (root, repo, store) = repo_and_store("explain-list");
    feature(&repo, &store, "primary", "p1", "src/a.rs", true);
    feature(&repo, &store, "second", "p2", "src/b.rs", true);
    feature(&repo, &store, "third", "p3", "src/c.rs", true);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &[
            "select-batch",
            "--allow-dirty",
            "--explain",
            "--max-speculative",
            "0",
        ],
    ));
    assert!(out.contains("EXPLAIN"), "got:\n{}", out);
    for id in ["second", "third"] {
        assert!(
            out.contains(&format!(
                "{}: max_speculative was already filled before plan order reached it",
                id
            )),
            "each left-out candidate is named individually; got:\n{}",
            out
        );
    }

    let _ = std::fs::remove_dir_all(root);
}

/// A sibling in the primary's own group is picked beside it: a plan group is
/// not an ordering, depends_on is. Nothing explains it away as "same group".
#[test]
fn a_sibling_in_the_primarys_group_is_picked() {
    let (root, repo, store) = repo_and_store("same-group");
    feature(&repo, &store, "primary", "shared", "src/a.rs", true);
    feature(&repo, &store, "sibling", "shared", "src/b.rs", false);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--explain"],
    ));
    assert!(out.contains("SPEC sibling"), "got:\n{}", out);
    assert!(!out.contains("same group"), "got:\n{}", out);
    assert!(
        out.contains("EXPLAIN: nothing else was ready."),
        "got:\n{}",
        out
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A candidate whose declared touchpoints collide with the primary's is picked
/// and reported, never explained as left out: the plain OVERLAP line names the
/// collision, and the EXPLAIN section has nothing to say about it.
#[test]
fn explain_reports_a_touchpoint_overlap_on_the_picks_not_as_a_skip() {
    let (root, repo, store) = repo_and_store("touchpoint-conflict");
    feature(&repo, &store, "primary", "p1", "src/a.rs", true);
    feature(&repo, &store, "conflict", "p2", "src/a.rs", true);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--explain"],
    ));
    assert!(out.contains("SPEC conflict"), "got:\n{}", out);
    assert!(
        out.lines()
            .any(|l| l == "  OVERLAP conflict primary: src/a.rs"),
        "the report names the same collision from the candidate's side; got:\n{}",
        out
    );
    assert!(
        out.contains("EXPLAIN: nothing else was ready."),
        "an overlap is not a reason to leave a feature out; got:\n{}",
        out
    );
    assert!(!out.contains("SKIP"), "got:\n{}", out);

    let _ = std::fs::remove_dir_all(root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_d9e2415e() {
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
