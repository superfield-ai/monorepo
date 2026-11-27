// `forge-core-build-script-watches-real-paths`: this crate's real build script,
// copied into a scratch workspace laid out like the monorepo and built by cargo
// inside a git worktree, where `.git` is a file.

use std::path::{Path, PathBuf};
use std::process::Command;

const PACKAGE: &str = "ctl/crates/core";

fn run(dir: &Path, program: &str, args: &[&str]) -> (String, String) {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env_remove("FORGE_GIT_COMMIT_OVERRIDE")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap_or_else(|e| panic!("failed to run {program}: {e}"));
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        text(&out.stderr)
    );
    (text(&out.stdout), text(&out.stderr))
}

fn git(dir: &Path, args: &[&str]) -> String {
    run(dir, "git", args).0
}

fn commit(dir: &Path, msg: &str) {
    git(dir, &["commit", "-q", "--allow-empty", "-m", msg]);
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Scratch {
    dir: tempfile::TempDir,
    worktree: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        git(&main, &["config", "user.email", "t@example.invalid"]);
        git(&main, &["config", "user.name", "t"]);
        write(
            &main,
            "Cargo.toml",
            &format!("[workspace]\nmembers = [\"{PACKAGE}\"]\nresolver = \"2\"\n"),
        );
        write(
            &main,
            &format!("{PACKAGE}/Cargo.toml"),
            "[package]\nname = \"stamped\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        for (rel, text) in [
            (
                "src/main.rs",
                "fn main() { println!(\"{}\", env!(\"FORGE_GIT_COMMIT\")); }\n",
            ),
            ("build.rs", include_str!("../build.rs")),
            ("build/flowd_inputs.rs", include_str!("flowd_inputs.rs")),
            ("build/git_watch.rs", include_str!("git_watch.rs")),
        ] {
            write(&main, &format!("{PACKAGE}/{rel}"), text);
        }
        // Committed, so a build does not leave the tree dirty.
        run(&main, env!("CARGO"), &["generate-lockfile", "--offline"]);
        git(&main, &["add", "-A"]);
        commit(&main, "init");
        let worktree = dir.path().join("worktree");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "feature/x", "../worktree"],
        );
        assert!(worktree.join(".git").is_file());
        Scratch { dir, worktree }
    }

    /// Builds, and returns cargo's verbose log.
    fn build(&self) -> String {
        let target = self.dir.path().join("target");
        let args = ["build", "--offline", "-v", "--target-dir"];
        let args = [&args[..], &[target.to_str().unwrap()]].concat();
        run(&self.worktree, env!("CARGO"), &args).1
    }

    fn assert_stamp_is_head(&self) {
        let binary = self.dir.path().join("target/debug/stamped");
        assert_eq!(
            run(&self.worktree, binary.to_str().unwrap(), &[]).0,
            git(&self.worktree, &["rev-parse", "--short", "HEAD"])
        );
    }

    fn assert_second_build_is_fresh(&self) {
        let log = self.build();
        assert!(log.contains("Fresh stamped "), "rebuilt:\n{log}");
        assert!(!log.contains("build-script-build`"), "rerun:\n{log}");
    }

    /// Builds after a change to `HEAD`, then again with no change.
    fn assert_follows_head(&self) {
        self.build();
        self.assert_stamp_is_head();
        self.assert_second_build_is_fresh();
        self.assert_stamp_is_head();
    }
}

#[test]
fn in_a_worktree_a_second_build_is_fresh_and_every_new_commit_moves_the_stamp() {
    let s = Scratch::new();
    s.assert_follows_head();

    commit(&s.worktree, "loose ref");
    s.assert_follows_head();

    // Packed: the branch has no loose ref file until the next commit.
    git(&s.worktree, &["pack-refs", "--all", "--prune"]);
    s.assert_follows_head();
    commit(&s.worktree, "after packing");
    s.assert_follows_head();

    git(&s.worktree, &["checkout", "-q", "--detach"]);
    s.assert_follows_head();
    commit(&s.worktree, "detached");
    s.assert_follows_head();
}

#[test]
fn outside_a_checkout_only_the_lock_is_watched() {
    let dir = tempfile::tempdir().unwrap();
    // A `.git` file whose target cannot be seen, as in a confined CI container.
    write(dir.path(), ".git", "gitdir: /nonexistent/gitdir\n");
    let package = dir.path().join(PACKAGE);
    std::fs::create_dir_all(&package).unwrap();
    assert_eq!(
        crate::git_watch::watched_paths(&package)
            .iter()
            .filter(|p| p.starts_with(dir.path()))
            .count(),
        0
    );
    write(dir.path(), "Cargo.lock", "");
    assert_eq!(
        crate::git_watch::watched_paths(&package),
        vec![dir.path().join("Cargo.lock")]
    );
}
