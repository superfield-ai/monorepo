//! `migrate-groups --preview` at binary scale: temp plan stores shaped like
//! the migration fixtures the spec asks for, the exit code the operator
//! scripts on, and the one property no unit test can prove — that the
//! command leaves every byte of the store, and its git history, exactly as
//! it found them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-migrate-groups-{}-{}",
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

fn run(dir: &Path, store: &Path, args: &[&str]) -> Output {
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
            store.parent().expect("store sits in scratch").join("state"),
        )
        .output()
        .expect("the forgectl binary must be runnable")
}

fn ok(dir: &Path, store: &Path, args: &[&str]) -> String {
    let out = run(dir, store, args);
    assert!(
        out.status.success(),
        "`forgectl {}` failed: {}\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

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

fn group(repo: &Path, store: &Path, id: &str) {
    ok(repo, store, &["add-group", id, "--name", id, "--goal", "g"]);
}

fn feature(repo: &Path, store: &Path, id: &str, group: &str, risk: &str) {
    ok(
        repo,
        store,
        &[
            "add-feature",
            id,
            "problem",
            &format!("feature/{}", id),
            "--risk",
            risk,
            "--acceptance-criteria",
            "c",
            "--test-plan",
            "t",
        ],
    );
    ok(repo, store, &["group-add-feature", group, id]);
}

/// Two phases, the second gated on the first.
fn linear(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let (root, repo, store) = repo_and_store(name);
    group(&repo, &store, "p1");
    group(&repo, &store, "p2");
    feature(&repo, &store, "a", "p1", "3");
    feature(&repo, &store, "b", "p1", "1");
    feature(&repo, &store, "c", "p2", "2");
    feature(&repo, &store, "d", "p2", "2");
    ok(
        &repo,
        &store,
        &["set-group-depends", "p2", "--depends-on", "p1"],
    );
    (root, repo, store)
}

/// Every file under `store` (the checkout, `.git` included) with its bytes,
/// plus the plan branch's head — the whole observable state of the store.
fn digest(store: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(store, &mut out);
    out
}

#[test]
fn a_linear_phase_plan_previews_with_zero_divergence_and_exit_zero() {
    let (_root, repo, store) = linear("linear");
    let out = run(&repo, &store, &["migrate-groups", "--preview"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text);
    assert!(text.contains("DIVERGENCES (0)"), "{}", text);
    assert!(
        text.contains("RESULT: no unacknowledged divergence"),
        "{}",
        text
    );
    // The legacy order is read off the selector: p1 by risk, then p2 by id.
    assert!(
        text.contains("      10  b\n      20  a\n      30  c\n      40  d"),
        "{}",
        text
    );
    assert!(
        text.contains("migrated-p1 [all-complete]") && text.contains("waited on by c, d"),
        "{}",
        text
    );
    assert!(
        text.contains("GROUP DEPENDENCIES RETIRED: p2 -> p1"),
        "{}",
        text
    );
}

#[test]
fn a_diamond_previews_with_zero_divergence() {
    let (_root, repo, store) = repo_and_store("diamond");
    group(&repo, &store, "p1");
    for id in ["a", "b", "c", "d"] {
        feature(&repo, &store, id, "p1", "1");
    }
    ok(&repo, &store, &["add-dependency", "b", "--depends-on", "a"]);
    ok(&repo, &store, &["add-dependency", "c", "--depends-on", "a"]);
    ok(&repo, &store, &["add-dependency", "d", "--depends-on", "b"]);
    ok(&repo, &store, &["add-dependency", "d", "--depends-on", "c"]);
    let text = ok(&repo, &store, &["migrate-groups", "--preview"]);
    assert!(text.contains("DIVERGENCES (0)"), "{}", text);
    assert!(text.contains("PROPOSED BARRIERS (0)"), "{}", text);
    assert!(text.contains("step 1 (after completing a):"), "{}", text);
}

#[test]
fn a_bumped_feature_previews_with_zero_divergence_and_keeps_its_bump() {
    let (_root, repo, store) = linear("bumped");
    ok(&repo, &store, &["bump-now", "a"]);
    let text = ok(&repo, &store, &["migrate-groups", "--preview"]);
    assert!(text.contains("DIVERGENCES (0)"), "{}", text);
    assert!(text.contains("BUMPED NOW: a"), "{}", text);
    assert!(text.contains("order  old=new: a, b"), "{}", text);
    // The rank records the plan beneath the bump, not the bump.
    assert!(text.contains("      10  b\n      20  a"), "{}", text);
}

#[test]
fn an_any_complete_gate_becomes_a_legacy_barrier_that_needs_a_resolution() {
    let (root, repo, store) = linear("any-gate");
    ok(
        &repo,
        &store,
        &["set-group-completion", "p1", "--completion", "any"],
    );
    let out = run(&repo, &store, &["migrate-groups", "--preview"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(6), "{}", text);
    assert!(
        text.contains("legacy-gate-p1 [legacy:p1=any-complete]"),
        "{}",
        text
    );
    assert!(
        !text.contains("migrated-p1"),
        "never translated to all-complete:\n{}",
        text
    );
    assert!(
        text.contains("legacy-gate:p2->p1 [REQUIRES RESOLUTION]"),
        "{}",
        text
    );
    assert!(text.contains("DIVERGENCES (0)"), "{}", text);

    let resolutions = root.join("migration.yaml");
    std::fs::write(
        &resolutions,
        "resolutions:\n  \"legacy-gate:p2->p1\": \"p2 waits on b alone; barrier to be hand-written\"\n",
    )
    .unwrap();
    let text = ok(
        &repo,
        &store,
        &[
            "migrate-groups",
            "--preview",
            "--resolutions",
            resolutions.to_str().unwrap(),
        ],
    );
    assert!(text.contains("[resolved: p2 waits on b alone"), "{}", text);
}

#[test]
fn a_multi_parent_feature_is_diagnosed_and_a_recorded_resolution_clears_it() {
    let (root, repo, store) = linear("multi-parent");
    group(&repo, &store, "p0");
    ok(&repo, &store, &["group-add-feature", "p0", "c"]);
    let out = run(&repo, &store, &["migrate-groups", "--preview"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(6), "{}", text);
    assert!(text.contains("c listed by p0, p2"), "{}", text);
    assert!(
        text.contains("multi-parent:c [REQUIRES RESOLUTION]"),
        "{}",
        text
    );

    let resolutions = root.join("migration.yaml");
    std::fs::write(
        &resolutions,
        "resolutions:\n  \"multi-parent:c\": \"c is phase-2 work; keep the p1 barrier\"\n",
    )
    .unwrap();
    let out = run(
        &repo,
        &store,
        &[
            "migrate-groups",
            "--preview",
            "--resolutions",
            resolutions.to_str().unwrap(),
        ],
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text);
    assert!(!text.contains("UNACKNOWLEDGED"), "{}", text);
}

#[test]
fn the_preview_never_writes_to_the_store_and_write_plan_lands_outside_it() {
    let (root, repo, store) = linear("read-only");
    group(&repo, &store, "p0");
    ok(&repo, &store, &["group-add-feature", "p0", "c"]);
    ok(&repo, &store, &["bump-now", "a"]);
    let before = digest(&store);

    let plan_file = root.join("proposal.yaml");
    let out = run(
        &repo,
        &store,
        &[
            "migrate-groups",
            "--preview",
            "--write-plan",
            plan_file.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(6));
    let written = std::fs::read_to_string(&plan_file).unwrap();
    assert!(written.contains("migrated-p1"), "{}", written);
    assert!(written.contains("multi-parent:c"), "{}", written);
    assert!(written.contains("source_commit"), "{}", written);
    assert_eq!(digest(&store), before, "the store changed under a preview");

    let inside = store.join("proposal.yaml");
    let out = run(
        &repo,
        &store,
        &[
            "migrate-groups",
            "--preview",
            "--write-plan",
            inside.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("is inside the plan store"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!inside.exists());
    assert_eq!(digest(&store), before);

    let out = run(&repo, &store, &["migrate-groups"]);
    assert_eq!(out.status.code(), Some(6));
    assert_eq!(digest(&store), before);
}

#[test]
fn at_reads_an_older_plan_commit_without_touching_the_checkout() {
    let (_root, repo, store) = linear("at-commit");
    let older = {
        let out = Command::new("git")
            .args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // The checkout moves on: `d` now outranks everything.
    ok(&repo, &store, &["set-priority-rank", "d", "--rank", "-5"]);
    let before = digest(&store);

    let text = ok(
        &repo,
        &store,
        &["migrate-groups", "--preview", "--at", &older],
    );
    assert!(
        text.contains(&format!("Plan read at commit {}", older)),
        "{}",
        text
    );
    assert!(
        text.contains("      10  b\n      20  a\n      30  c\n      40  d"),
        "{}",
        text
    );

    let now = ok(&repo, &store, &["migrate-groups", "--preview"]);
    assert!(
        now.contains("      10  d\n      20  b\n      30  a\n      40  c"),
        "{}",
        now
    );
    assert_eq!(digest(&store), before);

    let out = run(
        &repo,
        &store,
        &["migrate-groups", "--preview", "--at", "no-such-rev"],
    );
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stdout).contains("cannot resolve plan commit"));
}
