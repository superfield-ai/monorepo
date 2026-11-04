//! `bootstrap-ci-lands-script-and-trunk`: `bootstrap-ci --include` commits the
//! CI script with the first config, records the trunk it ran on, refuses a
//! path it cannot commit, and warns when the command names a script trunk
//! lacks, and (`consumer-melt-ci-image`) refuses a config no layer gives an
//! image, unless `--image` supplies one. Every case drives the real binary in a scratch repository.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// A digest-pinned image reference, as a consumer copies it into `ci.image`.
const IMAGE: &str =
    "ghcr.io/example/melt-ci@sha256:0000000000000000000000000000000000000000000000000000000000000001";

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
            "--image",
            IMAGE,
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
    let out = forgectl(
        &repo,
        &root,
        &[
            "bootstrap-ci",
            "--image",
            IMAGE,
            "bash scripts/absent.sh ci",
        ],
    );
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
        &[
            "bootstrap-ci",
            "--image",
            IMAGE,
            "bash ./scripts/ci-gates.sh",
        ],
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

/// The `ci.image` value a rendered `.forgectl.yaml` holds, quotes taken off.
fn ci_image_key(file: &str) -> Option<String> {
    let mut in_ci = false;
    for line in file.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            in_ci = line.trim_end() == "ci:";
            continue;
        }
        if in_ci {
            if let Some(v) = line.trim().strip_prefix("image:") {
                return Some(v.trim().trim_matches(|c| c == '\'' || c == '"').to_string());
            }
        }
    }
    None
}

/// `consumer-melt-ci-image`: with no image named by `--image` or any config
/// layer, the bootstrap refuses by naming `ci.image`, and writes and commits
/// nothing. With `--image` it writes that image to `ci.image`.
#[test]
fn no_image_is_refused_and_image_writes_ci_image() {
    let root = scratch("image");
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
        !out.status.success(),
        "bootstrap-ci with no image succeeded: {}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let err = text(&out.stderr);
    assert!(err.contains("ci.image") && err.contains("--image"), "{err}");
    assert!(
        !repo.join(".forgectl.yaml").exists(),
        "a config was written"
    );
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "1");

    // An empty --image is no image.
    let empty = forgectl(
        &repo,
        &root,
        &[
            "bootstrap-ci",
            "--image",
            " ",
            "bash scripts/ci-gates.sh ci",
        ],
    );
    assert!(!empty.status.success(), "{}", text(&empty.stdout));
    assert!(!repo.join(".forgectl.yaml").exists());

    let out = forgectl(
        &repo,
        &root,
        &[
            "bootstrap-ci",
            "--include",
            "scripts/ci-gates.sh",
            "--image",
            IMAGE,
            "bash scripts/ci-gates.sh ci",
        ],
    );
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert_eq!(ci_image_key(&file).as_deref(), Some(IMAGE), "{file}");
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "2");
    let _ = std::fs::remove_dir_all(&root);
}

/// An operator layer that already sets `sandbox.image` gives run-ci an image,
/// so the bootstrap needs no `--image` and writes no `ci.image` of its own.
#[test]
fn an_operator_sandbox_image_satisfies_the_bootstrap() {
    let root = scratch("operator-image");
    let repo = consumer(&root);
    let config = root.join("config/forgectl");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.yaml"),
        format!("sandbox:\n  image: '{IMAGE}'\n"),
    )
    .unwrap();
    let out = forgectl(&repo, &root, &["bootstrap-ci", "true"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert_ne!(ci_image_key(&file).as_deref(), Some(IMAGE), "{file}");
    let _ = std::fs::remove_dir_all(&root);
}
