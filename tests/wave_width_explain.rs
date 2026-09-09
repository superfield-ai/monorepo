//! `show-plan`'s READY NOW header and `select-batch --explain` both answer
//! "why is my wave narrower than the ready count" — the question
//! `wave-width-invisible`'s problem statement found only by reading `dag.rs`
//! directly. The rule computing the wave and the skip reasons is unit-tested
//! in `crates/core/src/dag.rs` (`select_batch_explain`); what only exists at
//! binary scale is that `show-plan` reports the same width `select-batch`
//! actually returns, and that `--explain` and the plain output both read off
//! it rather than a second guess.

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

/// One `forgectl` invocation, with the ambient environment cleared. `FORGECTL_CAPS`
/// is granted rather than removed because `set-parallel-safe` needs `replan`,
/// and a capability refusal standing in for the behaviour under test is
/// exactly the false green this file exists to avoid.
fn forgectl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_CAPS", "all")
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

/// Add a specced, grouped feature declaring `touchpoints`, parallel-safe or
/// not. `new_group` creates `group` first; pass `false` to add a second
/// feature to a group an earlier call already created.
fn feature(
    repo: &Path,
    store: &Path,
    id: &str,
    group: &str,
    touchpoints: &str,
    safe: bool,
    new_group: bool,
) {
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
    if safe {
        forgectl(repo, store, &["set-parallel-safe", id, "--safe", "true"]);
    }
}

/// The motivating scenario, at a smaller scale: several ready features, none
/// `parallel_safe` (the default `add-feature` leaves every feature with), so
/// the wave never widens past the primary however many are ready.
///
/// `show-plan`'s header has to report both numbers — ready count and actual
/// wave width — rather than only the first, which is what let an operator
/// read a long READY NOW list as proof of parallelism.
#[test]
fn show_plan_header_reports_the_same_wave_width_select_batch_returns() {
    let (root, repo, store) = repo_and_store("header");
    feature(&repo, &store, "primary", "p1", "src/a.rs", false, true);
    feature(&repo, &store, "second", "p2", "src/b.rs", false, true);
    feature(&repo, &store, "third", "p3", "src/c.rs", false, true);
    feature(&repo, &store, "fourth", "p4", "src/d.rs", false, true);

    let batch = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    let wave_width = batch
        .lines()
        .filter(|l| l.contains("PRIMARY") || l.contains("SPEC"))
        .count();
    assert_eq!(
        wave_width, 1,
        "every feature here is parallel_safe=false, so the wave should be exactly the primary; got:\n{}",
        batch
    );

    let plan = stdout(&forgectl(&repo, &store, &["show-plan"]));
    assert!(
        plan.contains("READY NOW (4 ready, wave of 1)"),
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
    feature(&repo, &store, "primary", "p1", "src/a.rs", false, true);
    for i in 0..3 {
        let id = format!("blocked{}", i);
        feature(
            &repo,
            &store,
            &id,
            &format!("p{}", i + 2),
            "src/x.rs",
            false,
            true,
        );
    }

    let out = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        out.contains("not parallel-safe"),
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
/// the real reason — not parallel-safe here, since nothing in this fixture
/// is, each one of them named individually rather than only counted.
#[test]
fn explain_lists_every_ready_feature_left_out_and_why() {
    let (root, repo, store) = repo_and_store("explain-list");
    feature(&repo, &store, "primary", "p1", "src/a.rs", false, true);
    feature(&repo, &store, "second", "p2", "src/b.rs", false, true);
    feature(&repo, &store, "third", "p3", "src/c.rs", false, true);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--explain"],
    ));
    assert!(out.contains("EXPLAIN"), "got:\n{}", out);
    assert!(
        out.contains("second: not parallel-safe"),
        "each left-out candidate is named individually; got:\n{}",
        out
    );
    assert!(
        out.contains("third: not parallel-safe"),
        "each left-out candidate is named individually; got:\n{}",
        out
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A `parallel_safe` candidate sitting in the primary's own group loses the
/// slot on plan order, not on files — `select_batch_with_skips` says nothing
/// about it, but `--explain` does.
#[test]
fn explain_names_same_group_for_a_parallel_safe_sibling() {
    let (root, repo, store) = repo_and_store("same-group");
    feature(&repo, &store, "primary", "shared", "src/a.rs", false, true);
    feature(&repo, &store, "sibling", "shared", "src/b.rs", true, false);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--explain"],
    ));
    assert!(
        out.contains("sibling: same group as the primary"),
        "a parallel-safe sibling in the primary's own group still needs a named reason; got:\n{}",
        out
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A `parallel_safe` candidate in a *different* group from the primary still
/// loses its slot when its declared touchpoints collide with the primary's —
/// `ExplainReason::Touchpoint`, the one arm of `select_batch_explain` the
/// other tests in this file never take (they all use candidates that are
/// either not parallel-safe or share the primary's group, so none of them
/// reach the touchpoint test at all). The plain `SKIP` line and the
/// `--explain` line have to agree, because `select_batch_explain` wraps the
/// same `SkipReason` the plain line prints in its `ExplainReason::Touchpoint`
/// variant.
#[test]
fn explain_names_touchpoint_for_a_parallel_safe_different_group_conflict() {
    let (root, repo, store) = repo_and_store("touchpoint-conflict");
    feature(&repo, &store, "primary", "p1", "src/a.rs", false, true);
    feature(&repo, &store, "conflict", "p2", "src/a.rs", true, true);

    let out = stdout(&forgectl(
        &repo,
        &store,
        &["select-batch", "--allow-dirty", "--explain"],
    ));
    assert!(
        out.contains("SKIP conflict: touchpoints overlap primary at src/a.rs"),
        "the plain SKIP line names the same collision; got:\n{}",
        out
    );
    assert!(
        out.contains("EXPLAIN"),
        "the wave narrowed on a real ready candidate, so --explain must have something to say; got:\n{}",
        out
    );
    // Checked as a whole line, not `contains`: "SKIP conflict: touchpoints
    // overlap primary at src/a.rs" (asserted above, from the plain output
    // that always prints regardless of --explain) already contains
    // "conflict: touchpoints overlap primary at src/a.rs" as a substring, so
    // a `contains` check here would pass even if the EXPLAIN section printed
    // nothing of its own — e.g. if it fell through to WaveFull instead of
    // wrapping the real Touchpoint reason. Matching the bare "  conflict:
    // ..." line (no "SKIP" before it, the shape `select_batch_explain`'s own
    // section prints) is what actually pins the EXPLAIN section's content.
    assert!(
        out.lines()
            .any(|l| l == "  conflict: touchpoints overlap primary at src/a.rs"),
        "--explain must name the touchpoint collision itself, not fall through to \
         NotParallelSafe/SameGroup/WaveFull for a candidate that is parallel-safe, \
         in a different group, and only loses on files; got:\n{}",
        out
    );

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
