// `ctl-build-scripts-and-flowd-fingerprint-real-paths`: the build scripts and
// flowd's input fingerprint use paths that exist in the monorepo. Every case
// runs in a scratch repository, so the state of this checkout cannot decide it.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

#[path = "../../core/build/flowd_inputs.rs"]
mod flowd_inputs;

use std::path::{Path, PathBuf};
use std::process::Command;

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
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", msg]);
}

fn init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main", "."]);
    git(dir, &["config", "user.email", "t@example.invalid"]);
    git(dir, &["config", "user.name", "t"]);
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The monorepo's root.
fn monorepo() -> PathBuf {
    flowd_inputs::workspace_root(Path::new(
        &*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak(),
    ))
    .unwrap()
}

/// A committed copy of the monorepo's real `Cargo.lock`, root manifest and
/// every manifest under it that a member entry can name.
fn monorepo_copy(into: &Path) {
    let root = monorepo();
    init(into);
    let read = |rel: &str| std::fs::read_to_string(root.join(rel)).unwrap();
    let manifest = read("Cargo.toml");
    write(into, "Cargo.toml", &manifest);
    write(into, "Cargo.lock", &read("Cargo.lock"));
    // Read from disk rather than through the code under test.
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type().unwrap().is_dir() {
                if name == "Cargo.toml" && dir != root {
                    let rel = entry.path().strip_prefix(&root).unwrap().to_owned();
                    let rel = rel.to_str().unwrap();
                    write(into, rel, &read(rel));
                }
            } else if !name.starts_with('.') && name != "target" && name != "node_modules" {
                stack.push(entry.path());
            }
        }
    }
    commit(into, "copy");
}

/// `lock` with the checksum of the registry package `name` replaced.
fn with_other_checksum(lock: &str, name: &str) -> String {
    let at = lock
        .find(&format!("name = \"{name}\"\n"))
        .unwrap_or_else(|| panic!("{name} is not in Cargo.lock"));
    let start = at + lock[at..].find("checksum = \"").unwrap() + "checksum = \"".len();
    let end = start + lock[start..].find('"').unwrap();
    format!("{}{}{}", &lock[..start], "0".repeat(64), &lock[end..])
}

#[test]
fn in_the_monorepo_the_fingerprint_is_stated_and_changes_when_cargo_lock_changes() {
    assert!(monorepo().join("ctl/crates/flowd").is_dir());
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    monorepo_copy(&repo);
    let stated = || flowd_inputs::flowd_inputs(&repo).unwrap();
    let before = stated().expect("a clean monorepo checkout states it");
    assert!(!before.is_empty());

    let lock = std::fs::read_to_string(repo.join("Cargo.lock")).unwrap();
    // `ring` is a direct dependency of flowd.
    write(&repo, "Cargo.lock", &with_other_checksum(&lock, "ring"));
    commit(&repo, "bump ring");
    let after = stated().expect("still stated");
    assert_ne!(after, before);

    write(&repo, "Cargo.lock", &lock);
    commit(&repo, "back");
    assert_eq!(stated(), Some(before));
}

#[test]
fn a_missing_lockfile_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    monorepo_copy(&repo);
    std::fs::remove_file(repo.join("Cargo.lock")).unwrap();
    let refusal = flowd_inputs::flowd_inputs(&repo).unwrap_err();
    let path = repo.join("Cargo.lock");
    assert!(refusal.contains(path.to_str().unwrap()), "{refusal}");
}

/// A scratch workspace with real build scripts of this repository, laid out
/// like the monorepo, checked out as a git worktree, where `.git` is a file.
struct Scratch {
    dir: tempfile::TempDir,
    worktree: PathBuf,
}

impl Scratch {
    /// `packages` is (directory, package name, build script).
    fn new(packages: &[(&str, &str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        init(&main);
        let members: Vec<String> = packages
            .iter()
            .map(|(at, ..)| format!("\"{at}\""))
            .collect();
        write(
            &main,
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [{}]\nresolver = \"2\"\n",
                members.join(", ")
            ),
        );
        write(
            &main,
            "ctl/crates/core/build/git_watch.rs",
            include_str!("../../core/build/git_watch.rs"),
        );
        write(
            &main,
            "ctl/crates/core/build/flowd_inputs.rs",
            include_str!("../../core/build/flowd_inputs.rs"),
        );
        for (at, name, script) in packages {
            write(
                &main,
                &format!("{at}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
            );
            write(&main, &format!("{at}/build.rs"), script);
            write(&main, &format!("{at}/src/main.rs"), "fn main() {}\n");
        }
        // Committed, so a build does not leave the tree dirty.
        run(&main, env!("CARGO"), &["generate-lockfile", "--offline"]);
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

    fn binary_output(&self, name: &str) -> String {
        let binary = self.dir.path().join("target/debug").join(name);
        run(&self.worktree, binary.to_str().unwrap(), &[]).0
    }
}

#[test]
fn a_second_build_of_oci_and_rustc_cache_is_fresh_and_a_commit_moves_the_stamp() {
    let packages = [
        (
            "ctl/crates/oci",
            "stamped-oci",
            include_str!("../../oci/build.rs"),
        ),
        (
            "ctl/crates/rustc-cache",
            "stamped-cache",
            include_str!("../../rustc-cache/build.rs"),
        ),
    ];
    let s = Scratch::new(&packages);
    for (at, ..) in packages {
        write(
            &s.worktree,
            &format!("{at}/src/main.rs"),
            "fn main() { println!(\"{}\", env!(\"FORGE_GIT_COMMIT\")); }\n",
        );
    }
    commit(&s.worktree, "print the stamp");
    for round in ["first", "after a commit"] {
        s.build();
        let log = s.build();
        let head = git(&s.worktree, &["rev-parse", "--short", "HEAD"]);
        for (_, name, _) in packages {
            assert!(
                log.contains(&format!("Fresh {name} ")),
                "{round}: {name} rebuilt:\n{log}"
            );
            assert_eq!(s.binary_output(name), head, "{round}: {name}");
        }
        assert!(!log.contains("build-script-build`"), "{round}:\n{log}");
        commit(&s.worktree, "move HEAD");
    }
}

#[test]
fn forge_cores_build_script_bakes_a_fingerprint_in_a_monorepo_layout() {
    let s = Scratch::new(&[(
        "ctl/crates/core",
        "forge-flowd",
        include_str!("../../core/build.rs"),
    )]);
    write(
        &s.worktree,
        "ctl/crates/core/src/main.rs",
        "fn main() { println!(\"{}\", env!(\"FORGE_FLOWD_INPUTS\")); }\n",
    );
    commit(&s.worktree, "print the fingerprint");
    s.build();
    let stated = s.binary_output("forge-flowd");
    assert_eq!(
        Ok(Some(stated.clone())),
        flowd_inputs::flowd_inputs(&s.worktree)
    );
    assert_eq!(stated.len(), 40, "{stated:?}");
    let log = s.build();
    assert!(log.contains("Fresh forge-flowd "), "rebuilt:\n{log}");
}
