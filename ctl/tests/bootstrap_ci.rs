//! `bootstrap-ci-lands-script-and-trunk`: `bootstrap-ci --include` commits the
//! CI script with the first config, records the trunk it ran on, refuses a
//! path it cannot commit, and warns when the command names a script trunk
//! lacks. Every case drives the real binary in a scratch repository.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-bootstrap-ci-{}-{}-{}",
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

/// A fresh consumer repository on `main`: one commit, no `.forgectl.yaml`.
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

/// The CI script a consumer writes before its first bootstrap, untracked.
fn write_script(repo: &Path) {
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::write(repo.join("scripts/ci-gates.sh"), "#!/bin/sh\nexit 0\n").unwrap();
}

fn forgectl(dir: &Path, root: &Path, args: &[&str]) -> Output {
    support::forgectl()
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

/// The `trunk` value a rendered `.forgectl.yaml` holds, quotes taken off.
fn trunk_key(file: &str) -> Option<String> {
    file.lines().find_map(|l| {
        l.strip_prefix("trunk:")
            .map(|v| v.trim().trim_matches(|c| c == '\'' || c == '"').to_string())
    })
}

#[test]
fn include_lands_the_script_and_the_trunk_in_one_bootstrap_commit() {
    let root = scratch("include");
    let repo = consumer(&root);
    write_script(&repo);
    let out = forgectl(
        &repo,
        &root,
        &[
            "bootstrap-ci",
            "--include",
            "scripts/ci-gates.sh",
            "bash scripts/ci-gates.sh ci",
        ],
    );
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    // One commit on top of init, holding both files.
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "2");
    let files = sh(&repo, "git show --name-only --format= HEAD");
    let mut files: Vec<&str> = files.lines().collect();
    files.sort();
    assert_eq!(files, [".forgectl.yaml", "scripts/ci-gates.sh"]);
    let body = sh(&repo, "git log -1 --format=%B");
    assert!(
        body.contains("Forgectl-Bootstrap: first-ci-config"),
        "{body}"
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert_eq!(trunk_key(&file).as_deref(), Some("main"), "{file}");
    assert!(file.contains("bash scripts/ci-gates.sh ci"), "{file}");
    // Nothing is left behind, and the script is included: no warning.
    assert_eq!(
        sh(&repo, "git status --porcelain --untracked-files=all"),
        ""
    );
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_include_is_refused_and_nothing_is_committed() {
    let root = scratch("missing");
    let repo = consumer(&root);
    let out = forgectl(
        &repo,
        &root,
        &["bootstrap-ci", "--include", "scripts/nope.sh", "true"],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("does not exist"),
        "{}",
        text(&out.stderr)
    );
    assert!(!repo.join(".forgectl.yaml").exists());
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "1");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_include_outside_the_repository_is_refused_and_nothing_is_committed() {
    let root = scratch("outside");
    let repo = consumer(&root);
    std::fs::write(root.join("outside.sh"), "exit 0\n").unwrap();
    let out = forgectl(
        &repo,
        &root,
        &["bootstrap-ci", "--include", "../outside.sh", "true"],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("outside the repository"),
        "{}",
        text(&out.stderr)
    );
    assert!(!repo.join(".forgectl.yaml").exists());
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "1");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_untracked_file_not_included_still_makes_the_checkout_dirty() {
    let root = scratch("dirty");
    let repo = consumer(&root);
    write_script(&repo);
    std::fs::write(repo.join("stray.txt"), "x\n").unwrap();
    let out = forgectl(
        &repo,
        &root,
        &[
            "bootstrap-ci",
            "--include",
            "scripts/ci-gates.sh",
            "bash scripts/ci-gates.sh",
        ],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("clean trunk checkout"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "1");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_command_naming_an_absent_script_warns() {
    let root = scratch("warn");
    let repo = consumer(&root);
    let out = forgectl(&repo, &root, &["bootstrap-ci", "bash scripts/absent.sh ci"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let err = text(&out.stderr);
    assert!(
        err.contains("warning") && err.contains("'scripts/absent.sh'"),
        "{err}"
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert_eq!(trunk_key(&file).as_deref(), Some("main"), "{file}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_command_naming_a_script_already_on_trunk_does_not_warn() {
    let root = scratch("nowarn");
    let repo = consumer(&root);
    write_script(&repo);
    sh(&repo, "git add -A && git commit -qm script");
    let out = forgectl(
        &repo,
        &root,
        &["bootstrap-ci", "bash ./scripts/ci-gates.sh"],
    );
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
}
