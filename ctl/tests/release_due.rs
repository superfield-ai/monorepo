//! `forgectl-no-release-due-for-groups`: a completed plan group needs no
//! release tag (owner decision, 15 December 2026, `docs/engineering-strategy.md`).
//! The real `forgectl` binary on a scratch plan whose one group a
//! `merge-feature --no-push` completes, with no `<group>/v*` tag anywhere:
//! neither the merge nor `show`/`show-plan` (text or `--json`) names a due
//! tag. `release-tag` is gone (`forgectl-groups-are-not-releases`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-release-due-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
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

fn forgectl(dir: &Path, store: &Path, xdg: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT");
    if let Some(xdg) = xdg {
        cmd.env("XDG_CONFIG_HOME", xdg);
    } else {
        cmd.env_remove("XDG_CONFIG_HOME");
    }
    cmd.output().expect("the forgectl binary must be runnable")
}

fn said(out: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(dir: &Path, store: &Path, args: &[&str]) -> String {
    let out = forgectl(dir, store, None, args);
    assert!(out.status.success(), "{:?} failed:\n{}", args, said(&out));
    said(&out)
}

/// A repo whose plan has one group, `web`, holding one ready feature,
/// `auth`, merged here with `merge-feature --no-push`: that merge completes
/// the group, and no tag exists. Returns the root, the repo, the store, and
/// everything the merge printed.
fn completed_untagged_group(name: &str) -> (PathBuf, PathBuf, PathBuf, String) {
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = repo.join("proj.plan");

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["checkout", "-q", "-b", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "auth"]);
    git(&repo, &["checkout", "-q", "main"]);

    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        vec!["add-group", "web", "--name", "Web", "--goal", "the web app"],
        vec!["group-add-feature", "web", "auth"],
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
    ] {
        ok(&repo, &store, &args);
    }

    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    let xdg = xdg_config_home_for(&socket);
    let merge = forgectl(
        &repo,
        &store,
        Some(&xdg),
        &["merge-feature", "auth", "--no-push"],
    );
    let merge_said = said(&merge);
    assert!(merge.status.success(), "the merge must land:\n{merge_said}");
    assert!(merge_said.contains("Merged auth"), "{merge_said}");

    // The scenario is real: the group is complete and nothing tagged it.
    let plan: serde_json::Value =
        serde_json::from_slice(&forgectl(&repo, &store, None, &["show-plan", "--json"]).stdout)
            .expect("show-plan --json prints JSON");
    assert_eq!(
        plan["summary"]["groups_complete"], 1,
        "the merge must complete group web: {plan}"
    );
    let tags = Command::new("git")
        .current_dir(&repo)
        .args(["tag", "--list", "web/v*"])
        .output()
        .unwrap();
    assert!(tags.stdout.is_empty(), "no web/v* tag may exist");

    (root, repo, store, merge_said)
}

#[test]
fn merge_feature_that_completes_a_group_prints_no_release_line() {
    let (root, _repo, _store, merge_said) = completed_untagged_group("merge");
    assert!(
        !merge_said.contains("release:") && !merge_said.contains("release-tag"),
        "a completed group needs no tag, so the merge names none:\n{merge_said}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn show_and_show_plan_print_no_release_due_line() {
    let (root, repo, store, _) = completed_untagged_group("text");
    for args in [
        vec!["show"],
        vec!["show", "--ready"],
        vec!["show", "--full"],
        vec!["show", "--all"],
        vec!["show-plan"],
    ] {
        let out = ok(&repo, &store, &args);
        assert!(
            !out.contains("RELEASE DUE") && !out.contains("release-tag"),
            "{args:?} must name no due release tag:\n{out}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn show_json_and_show_plan_json_carry_no_release_due_list() {
    let (root, repo, store, _) = completed_untagged_group("json");
    for args in [
        vec!["show", "--json"],
        vec!["show", "--full", "--json"],
        vec!["show-plan", "--json"],
    ] {
        let out = forgectl(&repo, &store, None, &args);
        assert!(out.status.success(), "{args:?}:\n{}", said(&out));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let json: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{args:?} must print JSON ({e}):\n{text}"));
        assert!(
            json.get("release_due").is_none(),
            "{args:?} must carry no release_due list:\n{text}"
        );
        assert!(
            !text.contains("release-tag"),
            "{args:?} must carry no release-tag command:\n{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
