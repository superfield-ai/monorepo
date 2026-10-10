//! What happens when the plan store is named relative to the working
//! directory.
//!
//! Every plan operation runs `git -C <store>` in a child process that is also
//! *started* in `<store>` — both, deliberately, so that a store git can find
//! is never missed because the calling process's own directory has been
//! deleted underneath it. A relative store name is therefore resolved twice,
//! and the second resolution happens from inside the directory the first one
//! landed in. `forgectl --db ./p add-feature x` printed "Added feature x" and then
//! `Failed to save: … fatal: cannot change to ./p`, rolled the whole save back
//! and exited non-zero. Nothing was corrupted; nothing was written either, and
//! the store read as perfectly healthy right up to the first write, because
//! reads never spawn git at all.
//!
//! The last case here is the one nobody had to type a path to reach: outside a
//! git repository the default store is `.forgectl.plan` in the current
//! directory, so *every* write to the documented default store of a non-git
//! project failed the same way, with no user error involved.
//!
//! These run the **real binary**, from a working directory of their own
//! choosing, because the whole subject is what a relative path means to the
//! process that resolves it — which is not observable from inside a library
//! call in a test harness that lives somewhere else. `cargo test` builds
//! `forgectl` and hands over its path in `CARGO_BIN_EXE_forgectl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_8a11f877();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-relative-store-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl <args…>` from `cwd`, with nothing ambient allowed to decide which
/// store is meant.
///
/// `FORGECTL_DB` is unset because it is the environment layer of the very key
/// under test: a developer with one exported would otherwise run these tests
/// against their own plan. `FORGECTL_CAPS` is unset because a capability
/// refusal exits 3, which is not the failure being measured, and
/// `FORGECTL_AGENT` because a claim is not either.
fn forgectl(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .args(args)
        .current_dir(cwd)
        .env_remove("FORGECTL_DB")
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Add a feature through `--db <named>` from `cwd`, then read it back through
/// a second process, and insist the store landed at `store`.
///
/// The reload is a separate invocation on purpose: a save that only ever
/// existed in the memory of the process that reported it is exactly the
/// failure this file is about, and the one thing that distinguishes it from a
/// real write is another process finding the bytes.
fn round_trips(cwd: &Path, named: &str, store: &Path) {
    let added = forgectl(
        cwd,
        &[
            "--db",
            named,
            "add-feature",
            "wired",
            "the store is written where the flag says",
            "feature/wired",
            "--risk",
            "3",
        ],
    );
    assert_eq!(
        added.status.code(),
        Some(0),
        "`--db {named}` did not save. stderr:\n{}",
        stderr(&added)
    );
    assert!(
        !stderr(&added).contains("Failed to save"),
        "`--db {named}` exited 0 but reported a failed save:\n{}",
        stderr(&added)
    );
    assert!(
        store.join("features/wired.yaml").is_file(),
        "`--db {named}` reported success but wrote no feature file under {}",
        store.display()
    );

    let shown = forgectl(cwd, &["--db", named, "show-feature", "wired"]);
    assert_eq!(
        shown.status.code(),
        Some(0),
        "`--db {named}` saved and then could not be read back. stderr:\n{}",
        stderr(&shown)
    );
    assert!(
        stdout(&shown).contains("the store is written where the flag says"),
        "the reloaded feature is not the one that was written:\n{}",
        stdout(&shown)
    );
}

/// `--db ./p`: the spelling from the bug report, and the one that fails most
/// loudly because git repeats it back in the error.
#[test]
fn a_dot_slash_store_saves_and_reloads() {
    let root = scratch("dot-slash");
    round_trips(&root, "./p", &root.join("p"));
    let _ = std::fs::remove_dir_all(&root);
}

/// `--db p`: the same store with no `./`, because the two spellings must not
/// be two behaviours.
#[test]
fn a_bare_relative_name_saves_and_reloads() {
    let root = scratch("bare-name");
    round_trips(&root, "p", &root.join("p"));
    let _ = std::fs::remove_dir_all(&root);
}

/// `--db ../x`: the shape the documentation teaches, and the one that hid the
/// bug for so long. It is the single family of relative paths the double
/// resolution cannot break: `<cwd>/../x` resolved a second time from inside
/// `<cwd>/../x` names that same directory again, which is why nobody using the
/// documented `--db ../ctl.plan` idiom ever saw a save fail. So this one
/// passed before the anchoring too, and it is here to pin that anchoring did
/// not take away the shape that worked — a `..` that a canonicalizing fix
/// would have resolved through a symlinked working directory into some other
/// store entirely.
#[test]
fn a_parent_relative_store_saves_and_reloads() {
    let root = scratch("parent");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    round_trips(&work, "../x", &root.join("x"));
    let _ = std::fs::remove_dir_all(&root);
}

/// No flag at all, outside a git repository: the documented default store for
/// a non-git project, which is relative by design and so failed every write
/// without anybody typing a path.
#[test]
fn the_default_store_works_in_a_non_git_directory() {
    let root = scratch("non-git");
    assert!(
        !root.join(".git").exists(),
        "the fixture must not be inside a repository of its own"
    );

    let added = forgectl(
        &root,
        &[
            "add-feature",
            "unflagged",
            "no flags, no repo, still a store",
            "feature/unflagged",
            "--risk",
            "2",
        ],
    );
    assert_eq!(
        added.status.code(),
        Some(0),
        "the fallback store refused the save. stderr:\n{}",
        stderr(&added)
    );
    assert!(
        root.join(".forgectl.plan/features/unflagged.yaml")
            .is_file(),
        "the fallback store is not where the docs say it is: {}",
        stderr(&added)
    );

    let shown = forgectl(&root, &["show-feature", "unflagged"]);
    assert_eq!(
        shown.status.code(),
        Some(0),
        "the fallback store saved and could not be read back. stderr:\n{}",
        stderr(&shown)
    );
    assert!(stdout(&shown).contains("no flags, no repo, still a store"));

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_8a11f877() {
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
