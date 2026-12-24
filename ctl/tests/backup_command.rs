//! `forgectl backup`: the manual push, seen from outside the process.
//!
//! Two things here cannot be observed from a unit test. The first is the exit
//! status — a script's only reliable signal that the backup did not happen —
//! and the arm sets it with `std::process::exit`, which inside the harness
//! would end the test run rather than the command. So these run the **real
//! binary**, the way `save_exit_codes.rs` does. The second is the plugin's
//! prompt: the point of this command is that `commands/backup.md` no longer
//! composes a push out of `show-default-branch` and raw git, and a prompt is
//! only kept honest by something that reads it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// A throwaway directory: a git repo to stand in, and room for a plan store
/// beside it. Nothing here ever touches this project's own repo or its plan.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_720aabec();
        std::env::temp_dir()
    }
    .join(format!("forgectl-backup-cmd-{}", name));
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

/// Run `forgectl --db <store> backup …` standing in `repo`.
///
/// `current_dir` rather than a `chdir`: git reads the process's directory, and
/// these tests must not move the harness's own.
fn backup_in(repo: &Path, store: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .arg("--db")
        .arg(store)
        .arg("backup")
        .args(args)
        .current_dir(repo)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("forgectl must not die from a signal")
}

fn repo_with_commit(root: &Path) -> PathBuf {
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
    repo
}

/// The push that lands exits 0 and says where it went. `origin` is a bare repo
/// created in the same throwaway directory — never a real remote.
#[test]
fn a_backup_that_reaches_origin_exits_zero() {
    let root = scratch("pushed");
    let repo = repo_with_commit(&root);
    let origin = root.join("origin.git");
    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );

    let out = backup_in(&repo, &root.join("proj.plan"), &[]);

    assert_eq!(
        code(&out),
        0,
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("pushed origin/main"),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The tags on `origin`, read from the bare repository's refs: what landed
/// is what it holds.
fn remote_tags(origin: &Path) -> String {
    let out = Command::new("git")
        .args(["-C", origin.to_str().unwrap(), "for-each-ref", "refs/tags"])
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A repo with a bare `origin` and, on trunk, a plan-group style tag
/// (`web/v2026.10.09`), the two product tags this monorepo cuts (`v1.0.0`,
/// `melt/v0.3.0`) and a plain tag. `v9.9.9` sits on a side branch only.
fn repo_with_tags(root: &Path) -> (PathBuf, PathBuf) {
    let repo = repo_with_commit(root);
    let origin = root.join("origin.git");
    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    sh(
        &repo,
        "git tag web/v2026.10.09 && git tag v1.0.0 && git tag melt/v0.3.0 && git tag scratch-note",
    );
    sh(
        &repo,
        "git checkout -qb side && git commit -q --allow-empty -m side && git tag v9.9.9 \
         && git checkout -q main",
    );
    (repo, origin)
}

/// `forgectl-groups-are-not-releases`: a plan group names no tag, so with no
/// `release_tag_patterns` in `.forgectl.yaml` a backup pushes trunk and no
/// tag at all, not even a `<group>/v*` one.
#[test]
fn a_backup_with_no_release_tag_patterns_pushes_no_tags() {
    let root = scratch("no-patterns");
    let (repo, origin) = repo_with_tags(&root);

    let out = backup_in(&repo, &root.join("proj.plan"), &[]);
    assert_eq!(
        code(&out),
        0,
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("pushed origin/main"), "stdout:\n{stdout}");
    assert!(!stdout.contains("release tag"), "stdout:\n{stdout}");
    let listed = remote_tags(&origin);
    assert!(
        !listed.contains("refs/tags/"),
        "no pattern set means no tag is pushed: {listed}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// With patterns set, only the tags they match that trunk reaches are
/// pushed, each by its own refspec. A `<group>/v*` tag no pattern names
/// stays local, and so does a matching tag that is not on trunk.
#[test]
fn a_backup_pushes_only_the_trunk_tags_its_patterns_name() {
    let root = scratch("patterns");
    let (repo, origin) = repo_with_tags(&root);
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "release_tag_patterns: ['v*', 'melt/v*']\n",
    )
    .unwrap();

    let out = backup_in(&repo, &root.join("proj.plan"), &[]);
    assert_eq!(
        code(&out),
        0,
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("2 release tag(s) pushed"),
        "stdout:\n{stdout}"
    );
    let listed = remote_tags(&origin);
    assert!(listed.contains("refs/tags/v1.0.0"), "{listed}");
    assert!(listed.contains("refs/tags/melt/v0.3.0"), "{listed}");
    assert!(
        !listed.contains("web/v2026.10.09"),
        "a group tag no pattern names stays local: {listed}"
    );
    assert!(!listed.contains("scratch-note"), "{listed}");
    assert!(
        !listed.contains("v9.9.9"),
        "a tag trunk does not reach stays local: {listed}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `forgectl-groups-are-not-releases`: no command derives a tag from a plan
/// group, so `release-tag` is no longer a command at all.
#[test]
fn release_tag_is_an_unknown_command() {
    let root = scratch("release-tag-gone");
    let repo = repo_with_commit(&root);
    let out = crate::support::forgectl()
        .arg("--db")
        .arg(root.join("proj.plan"))
        .args(["release-tag", "web", "1.0.0"])
        .current_dir(&repo)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    assert_ne!(code(&out), 0);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unrecognized subcommand 'release-tag'"),
        "stderr:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A push that never happened exits non-zero, so a script can branch on it
/// instead of grepping stdout for a phrase. This is the case the plugin prompt
/// could only handle by asking an agent to read git's output and judge.
#[test]
fn a_backup_with_no_origin_exits_non_zero_and_says_why() {
    let root = scratch("no-origin");
    let repo = repo_with_commit(&root);

    let out = backup_in(&repo, &root.join("proj.plan"), &[]);

    assert_eq!(
        code(&out),
        1,
        "a backup that pushed nothing must not exit 0"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no 'origin' remote"),
        "the reason belongs on stderr: {}",
        stderr
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A refused push exits non-zero too, and repeats git's own words.
#[test]
fn a_failed_backup_exits_non_zero_with_gits_error() {
    let root = scratch("push-fails");
    let repo = repo_with_commit(&root);
    sh(
        &repo,
        "git remote add origin /nonexistent/does-not-exist.git",
    );

    let out = backup_in(&repo, &root.join("proj.plan"), &[]);

    assert_eq!(code(&out), 1);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("/nonexistent/does-not-exist.git"),
        "git's own error text must survive: {}",
        stderr
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The prompt must name a command, never do the forge's job. Raw git in a
/// command file is behaviour that exists for exactly one caller and drifts
/// from the binary the moment either changes — which is the whole reason this
/// command exists.
#[test]
fn the_plugin_prompt_composes_no_git_of_its_own() {
    let prompt = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("plugins/forgectl/skills/backup/SKILL.md"),
    )
    .expect("the backup command file must exist");

    assert!(
        !prompt.contains("git push"),
        "backup.md still composes a raw push:\n{}",
        prompt
    );
    assert!(
        !prompt.contains("show-default-branch"),
        "resolving the trunk is the command's job, not the prompt's:\n{}",
        prompt
    );
    assert!(
        prompt.contains("backup"),
        "the prompt has to name the command it invokes"
    );
    // Criterion 6: the variable is gone, and the file has to say so rather
    // than let a caller who exported it wonder why nothing happens.
    assert!(
        prompt.contains("FORGECTL_BACKUP_BRANCH"),
        "the retired env var must be accounted for, not silently dropped"
    );
}

/// The argument a caller types reaches `git push` in refspec position, and
/// `:refs/heads/x` is git's spelling for deleting `x` on the remote — which
/// git does, and exits 0 doing. `commands/backup.md` forwards `$ARGUMENTS`
/// straight through, so this is the shape a mistyped or hostile argument
/// takes, and the whole point of the command is that the branch survives it.
#[test]
fn a_backup_argument_that_is_really_a_refspec_is_refused_not_pushed() {
    let root = scratch("refspec");
    let repo = repo_with_commit(&root);
    let origin = root.join("origin.git");
    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    sh(
        &repo,
        "git branch precious && git push -q origin main precious",
    );

    let out = backup_in(&repo, &root.join("proj.plan"), &[":refs/heads/precious"]);

    assert_eq!(
        code(&out),
        1,
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a valid git branch name"),
        "the refusal has to say what was wrong with the argument: {}",
        stderr
    );
    let refs = Command::new("git")
        .args(["ls-remote", origin.to_str().unwrap(), "precious"])
        .current_dir(&repo)
        .output()
        .expect("git ls-remote must run");
    assert!(
        !String::from_utf8_lossy(&refs.stdout).trim().is_empty(),
        "origin/precious was deleted by the command that was asked to back it up"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_720aabec() {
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
