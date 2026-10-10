//! `sparse-group-worktrees`: `ensure-worktree` checks out only the feature's
//! group paths plus the project's `sparse.shared` paths. These run the real
//! binary against a throwaway monorepo, so a command that ignores the group
//! paths, the shared list or `--full` leaves the wrong files on disk.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("forgectl-sgw-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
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

fn forgectl(root: &Path, repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(root.join("store"))
        .args(args)
        .current_dir(repo)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run(root: &Path, repo: &Path, args: &[&str]) -> String {
    let out = forgectl(root, repo, args);
    assert!(out.status.success(), "{:?} failed: {}", args, text(&out));
    text(&out)
}

/// A one-workspace monorepo: crates `a` and `b` (a depends on `shared`), docs
/// for each, and a project file naming the shared paths. Groups `ga` and `gb`
/// own `crates/a` + `docs/a` and `crates/b` + `docs/b`. Feature `fa` touches
/// inside ga, `fx` is in ga but touches `crates/b/src`.
fn monorepo(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        r#"git init -qb main && git config user.email t@t.t && git config user.name t
mkdir -p crates/a/src crates/b/src crates/shared/src docs/a docs/b
printf '[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n' > Cargo.toml
printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nshared = { path = "../shared" }\n' > crates/a/Cargo.toml
printf '[package]\nname = "b"\nversion = "0.1.0"\nedition = "2021"\n' > crates/b/Cargo.toml
printf '[package]\nname = "shared"\nversion = "0.1.0"\nedition = "2021"\n' > crates/shared/Cargo.toml
echo 'pub fn one() -> u32 { 1 }' > crates/shared/src/lib.rs
echo 'pub fn two() -> u32 { shared::one() + 1 }' > crates/a/src/lib.rs
echo 'pub fn b() {}' > crates/b/src/lib.rs
echo a > docs/a/a.md; echo b > docs/b/b.md
printf 'sparse:\n  shared:\n    - Cargo.toml\n    - crates/shared\n' > .forgectl.yaml
git add -A && git commit -qm init"#,
    );
    for (g, f, tp, paths) in [
        ("ga", "fa", "crates/a/src", ["crates/a", "docs/a"]),
        ("gb", "fb", "crates/b/src", ["crates/b", "docs/b"]),
    ] {
        run(&root, &repo, &["add-group", g, "--name", g, "--goal", "g"]);
        run(
            &root,
            &repo,
            &["add-feature", f, "a problem", &format!("feature/{}", f)],
        );
        run(&root, &repo, &["set-touchpoints", f, tp]);
        run(&root, &repo, &["group-add-feature", g, f]);
        run(&root, &repo, &["set-group-paths", g, paths[0], paths[1]]);
    }
    run(&root, &repo, &["add-feature", "fx", "strays", "feature/fx"]);
    run(
        &root,
        &repo,
        &["set-touchpoints", "fx", "crates/a/src", "crates/b/src"],
    );
    run(&root, &repo, &["group-add-feature", "ga", "fx"]);
    (root, repo)
}

fn wt(root: &Path, id: &str) -> PathBuf {
    root.join("tmp/superfield-worktrees/repo")
        .join(format!("wt-{}", id))
}

#[test]
fn each_group_gets_only_its_own_paths_plus_the_shared_ones() {
    let (root, repo) = monorepo("two");
    run(&root, &repo, &["ensure-worktree", "fa"]);
    run(&root, &repo, &["ensure-worktree", "fb"]);
    let (a, b) = (wt(&root, "fa"), wt(&root, "fb"));

    assert!(a.join("crates/a/src/lib.rs").exists());
    assert!(a.join("docs/a/a.md").exists());
    assert!(
        !a.join("crates/b").exists(),
        "another group's crate is absent"
    );
    assert!(!a.join("docs/b").exists());
    // Shared paths are present in both.
    assert!(a.join("Cargo.toml").exists() && b.join("Cargo.toml").exists());
    assert!(a.join("crates/shared/src/lib.rs").exists());
    assert!(b.join("crates/shared/Cargo.toml").exists());

    assert!(b.join("crates/b/src/lib.rs").exists());
    assert!(!b.join("crates/a").exists());
    assert!(!b.join("docs/a").exists());

    // The sparse tree is a clean checkout, not a tree with deletions.
    assert_eq!(sh(&a, "git status --porcelain"), "");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn touchpoints_outside_the_sparse_set_fail_naming_the_paths() {
    let (root, repo) = monorepo("outside");
    let out = forgectl(&root, &repo, &["ensure-worktree", "fx"]);
    assert!(!out.status.success(), "{}", text(&out));
    let msg = text(&out);
    assert!(msg.contains("crates/b/src"), "{}", msg);
    assert!(
        !msg.contains("touchpoints outside the sparse set: crates/a/src"),
        "{}",
        msg
    );
    assert!(!wt(&root, "fx").exists(), "no worktree is left behind");

    // --full is the way out.
    run(&root, &repo, &["ensure-worktree", "fx", "--full"]);
    assert!(wt(&root, "fx").join("crates/b/src/lib.rs").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn full_restores_the_whole_tree_new_and_existing() {
    let (root, repo) = monorepo("full");
    run(&root, &repo, &["ensure-worktree", "fa", "--full"]);
    let a = wt(&root, "fa");
    assert!(a.join("crates/b/src/lib.rs").exists() && a.join("docs/b/b.md").exists());

    run(&root, &repo, &["ensure-worktree", "fb"]);
    let b = wt(&root, "fb");
    assert!(!b.join("crates/a").exists());
    run(&root, &repo, &["ensure-worktree", "fb", "--full"]);
    assert!(
        b.join("crates/a/src/lib.rs").exists(),
        "existing sparse tree widened"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn removing_the_worktree_removes_the_sparse_state() {
    let (root, repo) = monorepo("remove");
    run(&root, &repo, &["ensure-worktree", "fa"]);
    let a = wt(&root, "fa");
    let admin = PathBuf::from(sh(&a, "git rev-parse --absolute-git-dir"));
    assert!(
        admin.join("info/sparse-checkout").exists(),
        "sparse state exists while it lives"
    );
    sh(
        &repo,
        &format!("git worktree remove --force {}", a.display()),
    );
    assert!(
        !admin.exists(),
        "its admin dir, sparse patterns included, is gone"
    );
    // A new worktree for the same feature starts from the rules again.
    run(&root, &repo, &["ensure-worktree", "fa"]);
    assert!(!a.join("crates/b").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_build_in_the_sparse_tree_succeeds_when_shared_paths_cover_dependents() {
    let (root, repo) = monorepo("build");
    run(&root, &repo, &["ensure-worktree", "fa"]);
    let a = wt(&root, "fa");
    assert!(!a.join("crates/b").exists());
    let out = Command::new("cargo")
        .args(["build", "--offline", "-p", "a"])
        .current_dir(&a)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_group_without_paths_still_gets_the_whole_tree() {
    let (root, repo) = monorepo("nopaths");
    run(&root, &repo, &["set-group-paths", "gb"]);
    run(&root, &repo, &["ensure-worktree", "fb"]);
    assert!(wt(&root, "fb").join("crates/a/src/lib.rs").exists());
    let _ = std::fs::remove_dir_all(&root);
}
