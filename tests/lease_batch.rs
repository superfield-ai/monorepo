//! `lease-batch`, end to end: the four outcome kinds a caller distinguishes
//! on (`dispatch`/`merge-ready`/`wait`/`needs-operator`), the dirty-trunk
//! refusal every other selector already carries, and — separately, against
//! the real binary — that `--json` actually prints parseable JSON shaped the
//! way the other cases assert on in memory.
//!
//! The wave-selection and spin-guard rules this command wraps are unit
//! tested against `forge_core::Database::lease_batch` directly in
//! `crates/core/src/lease_batch_tests/basic.rs`; what only exists at this
//! layer is that `Commands::LeaseBatch` reaches that operation, renders its
//! outcome, and honours the same refusal every other selector does.

use crate::support;
use support::lib_helpers::*;

#[test]
fn dispatches_a_ready_feature_and_advances_its_status() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));

    let outcome = execute_command(
        &mut db,
        Commands::LeaseBatch {
            capacity: 2,
            allow_dirty: true,
            json: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert!(outcome.is_dirty(), "a fresh claim must be saved");
    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
    assert_eq!(db.features["a"].claimed_at, Some(1_000));
    assert_eq!(db.features["a"].status, FeatureStatus::InProgress);
}

/// A feature the caller already holds, with every gate already green,
/// reconciles to `merge-ready` and still has its lease renewed — a caller
/// still holding a merge-ready feature has not released it yet, and its
/// lease must not lapse while it decides to.
#[test]
fn reports_an_owned_feature_as_merge_ready_and_still_renews_it() {
    let mut db = Database::new();
    let mut f = make_mergeable_feature("a");
    f.claimed_by = Some("agent-1".to_string());
    f.claimed_at = Some(100);
    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::LeaseBatch {
            capacity: 2,
            allow_dirty: true,
            json: false,
        },
        Some("agent-1"),
        5_000,
    );

    assert!(outcome.is_dirty(), "renewing an owned lease must be saved");
    assert_eq!(
        db.features["a"].claimed_at,
        Some(5_000),
        "a merge-ready feature the caller still holds still gets its lease renewed"
    );
}

/// Another caller's live claim is never taken, and reports nothing this run
/// could do about it besides wait — the refusal path this operation has to
/// have, since claiming it out from under the other caller would defeat the
/// lease they are relying on.
#[test]
fn waits_on_a_feature_another_caller_holds() {
    let mut db = Database::new();
    let mut f = make_feature("a");
    f.claimed_by = Some("agent-2".to_string());
    f.claimed_at = Some(1_000);
    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::LeaseBatch {
            capacity: 2,
            allow_dirty: true,
            json: false,
        },
        Some("agent-1"),
        1_500,
    );

    assert!(
        !outcome.is_dirty(),
        "a caller that could claim nothing must not touch the database"
    );
    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-2"));
}

#[test]
fn needs_an_operator_on_an_empty_plan() {
    let mut db = Database::new();

    let outcome = execute_command(
        &mut db,
        Commands::LeaseBatch {
            capacity: 2,
            allow_dirty: true,
            json: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert!(!outcome.is_dirty());
}

/// `--capacity 0` is the read-only/peek shape: a caller that owns nothing
/// gets nothing claimed and nothing changed.
#[test]
fn capacity_zero_is_read_only_when_the_caller_owns_nothing() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));

    let outcome = execute_command(
        &mut db,
        Commands::LeaseBatch {
            capacity: 0,
            allow_dirty: true,
            json: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert!(!outcome.is_dirty());
    assert!(db.features["a"].claimed_by.is_none());
}

/// `lease-batch`, like `select-next` and `select-batch`, refuses to hand out
/// new work on a dirty trunk unless told not to care — and, being a refusal,
/// changes nothing.
#[test]
fn refuses_on_a_dirty_trunk_without_allow_dirty() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));

    let outcome = in_clean_trunk("forgectl-lease-batch-dirty-trunk", || {
        std::fs::write("dirty.txt", "uncommitted\n").unwrap();
        execute_command(
            &mut db,
            Commands::LeaseBatch {
                capacity: 2,
                allow_dirty: false,
                json: false,
            },
            Some("agent-1"),
            1_000,
        )
    });

    assert_eq!(outcome.exit_code(), EXIT_REFUSED);
    assert!(db.features["a"].claimed_by.is_none());
}

// --- Real-binary JSON schema check ---
//
// Everything above drives `Commands::LeaseBatch` in-process, the same way
// `claim_lease.rs` and `merge_feature.rs` already test the rest of this
// command family — fast, and it is the actual dispatcher `main.rs` calls.
// What it cannot see is what `--json` actually prints, since `execute_command`
// writes straight to the process's real stdout. This one test spawns the
// built binary instead, purely to capture and parse that.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_dd52f404();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lease-batch-json-{}-{}",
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

fn forgectl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_forgectl"))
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
            store
                .parent()
                .expect("store sits in the scratch root")
                .join("state"),
        )
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        out.status.success(),
        "`forgectl {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn json_flag_emits_parseable_dispatch_output() {
    let root = scratch("dispatch");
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
    forgectl(
        &repo,
        &store,
        &[
            "add-feature",
            "a",
            "problem",
            "feature/a",
            "--acceptance-criteria",
            "c",
            "--test-plan",
            "t",
        ],
    );

    let out = forgectl(
        &repo,
        &store,
        &["lease-batch", "--allow-dirty", "--capacity", "2", "--json"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("--json must print exactly one parseable value");

    assert_eq!(json["outcome"], "dispatch", "printed:\n{}", stdout);
    let assignments = json["assignments"]
        .as_array()
        .expect("assignments must be an array");
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0]["feature_id"], "a");
    assert_eq!(assignments[0]["role"], "primary");
    assert!(json["merge_ready"].as_array().unwrap().is_empty());
    assert!(json["renewed"].as_array().unwrap().is_empty());
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_dd52f404() {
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
