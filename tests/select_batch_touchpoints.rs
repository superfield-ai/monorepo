//! What `select-batch` prints about a wave it narrowed on touchpoints.
//!
//! The rule itself is `dag::select_batch_with_skips`' and is unit-tested in
//! `crates/core/src/dag.rs`. What only exists at binary scale is the line the
//! reader actually gets: a wave that came back short has to say which
//! candidate it dropped and which path the two features both declared, or the
//! caller sees a short wave and no reason and goes back to comparing
//! `show-feature` output by hand — which is the state
//! `plugins/forgectl/skills/demo-loop/SKILL.md` used to
//! document as the only option.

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

/// The same invocation without the success assertion, for `tick`.
///
/// `tick` folds its `sync-all` phase into its own exit status, and in a fixture
/// with no `ci_command` and no feature branches every gate fails to run — so a
/// tick here exits 1 while still printing the selection this file is about.
/// Asserting success would test the fixture, not the report.
fn forgectl_any_status(dir: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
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

/// Add a specced, grouped feature declaring `touchpoints`, parallel-safe or
/// not. Every feature gets its own group, so nothing in these fixtures is
/// excluded by the same-group rule and touchpoints are the only thing left
/// that can narrow the wave.
fn feature(repo: &Path, store: &Path, id: &str, group: &str, touchpoints: &str, safe: bool) {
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
    if safe {
        forgectl(repo, store, &["set-parallel-safe", id, "--safe", "true"]);
    }
}

/// The concrete case from the problem statement: two ready features that both
/// edit `src/lib.rs`, offered as one wave because nothing compared their
/// declarations.
///
/// Two phases, so a pass cannot mean "there was never anything to schedule".
/// Phase one has `collider` sharing `src/lib.rs` with the primary and requires
/// it out of the wave *and named*; phase two moves it to a file of its own and
/// requires the very same feature back in.
#[test]
fn select_batch_names_the_path_a_dropped_candidate_shares_with_the_primary() {
    let (root, repo, store) = repo_and_store("shared-path");
    feature(&repo, &store, "primary", "p1", "src/lib.rs", false);
    feature(&repo, &store, "collider", "p2", "src/lib.rs", true);
    feature(&repo, &store, "clear", "p3", "docs/x.md", true);

    let before = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        before.contains("PRIMARY primary"),
        "plan order still owns the primary pick; got:\n{}",
        before
    );
    assert!(
        before.contains("SPEC clear"),
        "a candidate with disjoint files still fills a slot; got:\n{}",
        before
    );
    assert!(
        !before.contains("SPEC collider"),
        "collider declares the primary's file and must not be offered; got:\n{}",
        before
    );
    assert!(
        before.contains("SKIP collider: touchpoints overlap primary at src/lib.rs"),
        "the drop has to name the candidate and the shared path; got:\n{}",
        before
    );

    // Phase two: same fixture, same command, one declaration changed.
    forgectl(
        &repo,
        &store,
        &["set-touchpoints", "collider", "src/other.rs"],
    );
    let after = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        after.contains("SPEC collider"),
        "with the overlap gone collider is a speculative pick again; got:\n{}",
        after
    );
    assert!(
        !after.contains("SKIP"),
        "and nothing is dropped any more; got:\n{}",
        after
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A candidate nobody declared files for is dropped, and the line says that is
/// why rather than leaving the reader to guess it was a group or a
/// `parallel_safe` rule.
#[test]
fn select_batch_says_a_candidate_was_dropped_for_declaring_no_files() {
    let (root, repo, store) = repo_and_store("blind");
    feature(&repo, &store, "primary", "p1", "src/lib.rs", false);
    feature(&repo, &store, "blind", "p2", "docs/x.md", true);
    // `set-touchpoints <id>` with no paths is how a declaration is cleared;
    // `add-feature` leaves the same empty list when `--touchpoints` is omitted.
    forgectl(&repo, &store, &["set-touchpoints", "blind"]);

    let out = stdout(&forgectl(&repo, &store, &["select-batch", "--allow-dirty"]));
    assert!(
        !out.contains("SPEC blind"),
        "an undeclared candidate is unschedulable speculatively, not safe; got:\n{}",
        out
    );
    assert!(
        out.contains("SKIP blind: no expected_touchpoints"),
        "and the drop says it was the empty declaration; got:\n{}",
        out
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `tick` reports the narrowing too, not only `select-batch`.
///
/// `tick` is the surface `auto-loop` drives and the one
/// `plugins/forgectl/skills/demo-loop/SKILL.md` and
/// `plugins/forgectl/skills/next/SKILL.md` both promise a `SKIP` line from.
/// It builds its own report from `select_batch_with_skips` rather than calling
/// `select-batch`, so a `SKIP` block present in one and absent in the other is
/// a thing the code can do — and did, until this test.
///
/// Two phases again, so a pass cannot mean nothing was schedulable: phase one
/// requires the overlap named, phase two moves the candidate off the shared
/// file and requires it back in the wave with no `SKIP` at all.
#[test]
fn tick_prints_the_skip_line_for_a_candidate_it_narrowed_out() {
    let (root, repo, store) = repo_and_store("tick-skip");
    feature(&repo, &store, "primary", "p1", "src/lib.rs", false);
    feature(&repo, &store, "collider", "p2", "src/lib.rs", true);

    let before = stdout(&forgectl_any_status(
        &repo,
        &store,
        &["tick", "--allow-dirty"],
    ));
    assert!(
        before.contains("PRIMARY primary"),
        "the tick still reports a primary; got:\n{}",
        before
    );
    assert!(
        !before.contains("SPEC collider"),
        "collider declares the primary's file, so the tick must not offer it; got:\n{}",
        before
    );
    assert!(
        before.contains("SKIP collider: touchpoints overlap primary at src/lib.rs"),
        "a tick that narrows a wave has to say so, in the same words select-batch uses; got:\n{}",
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
    assert!(
        after.contains("SPEC collider"),
        "with the overlap gone the tick offers collider again; got:\n{}",
        after
    );
    assert!(
        !after.contains("SKIP"),
        "and prints no SKIP block when nothing was dropped; got:\n{}",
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
