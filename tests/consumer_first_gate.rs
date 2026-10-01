//! `consumer-first-gate`: the first-gate path of a brand-new consumer
//! repository, through the real binary with no flowd configured anywhere.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-consumer-first-{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`{script}`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// An empty consumer repository: one commit, no `.forgectl.yaml`, and an
/// empty operator config, so no flowd is named by any layer.
fn consumer(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t \
         && echo hi > README.md && git add -A && git commit -qm init",
    );
    repo
}

fn forgectl(dir: &Path, root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(root.join("store"))
        .args(args)
        .current_dir(dir)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_CI_COMMAND")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_string()
}

#[test]
fn bootstrap_ci_lands_a_marked_commit_once() {
    let root = scratch("bootstrap");
    let repo = consumer(&root);
    let out = forgectl(&repo, &root, &["bootstrap-ci", "cargo test"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let body = sh(&repo, "git log -1 --format=%B");
    assert!(
        body.contains("Forgectl-Bootstrap: first-ci-config"),
        "{body}"
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert!(file.contains("cargo test"), "{file}");

    // Trunk now has a CI definition: a second bootstrap must be refused.
    let again = forgectl(&repo, &root, &["bootstrap-ci", "other"]);
    assert!(!again.status.success());
    assert!(
        text(&again.stderr).contains("already has a CI command"),
        "{}",
        text(&again.stderr)
    );
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "2");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bootstrap_ci_refuses_off_trunk() {
    let root = scratch("bootstrap-off");
    let repo = consumer(&root);
    sh(&repo, "git checkout -qb side");
    let out = forgectl(&repo, &root, &["bootstrap-ci", "true"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("check out 'main'"),
        "{}",
        text(&out.stderr)
    );
    assert!(!repo.join(".forgectl.yaml").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_default_branch_needs_no_flowd_on_a_node_that_names_none() {
    let root = scratch("trunk");
    let repo = consumer(&root);
    let out = forgectl(&repo, &root, &["set-default-branch", "trunkish"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let file = std::fs::read_to_string(repo.join(".forgectl.yaml")).unwrap();
    assert!(file.contains("trunkish"), "{file}");
    let _ = std::fs::remove_dir_all(&root);
}
