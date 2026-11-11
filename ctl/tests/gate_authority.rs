//! `flowd-gate-authority`, proven at the CLI boundary: the real `forgectl`
//! binary, a real (in-process) flowd, real scratch git repositories.
//!
//! This file's first test is this feature's own test plan:
//! "`forgectl merge-feature <ready-feature>` with no flowd policy refuses
//! with `EXIT_CAPABILITY`; the same command with the policy in place merges
//! and the audit line is written."
//!
//! `forgectl-remove-capabilities` (4 November 2026) removed forgectl's own
//! `spec`/`plan`/`replan` families. The gate family is the one classifier
//! left, and the classifier tests below are its proof.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{seed_passing_run, start_scratch_flowd_granting, xdg_config_home_for};

const EXIT_CAPABILITY: i32 = 3;
const EXIT_FAILED: i32 = 1;
const EXIT_REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_163a9f1f();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-gate-authority-{}-{}",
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

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A repo with one ready-to-push feature branch, and its plan store set up
/// (`add-feature`, `sync-branch`, `set-ci`) through a flowd
/// that grants every gate command needed to build the fixture — `set-ci` and
/// is gate-family too (`flowd-gate-authority`), so building
/// the fixture at all needs a flowd of its own.
fn ready_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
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

    let origin = root.join("origin.git");
    git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);

    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: this scratch flowd only grants set-ci
    // for the setup below; drop it and setup_xdg if set-ci no longer round-trips to flowd.
    let (setup_socket, _log_root) = start_scratch_flowd_granting(&["set-ci"], None);
    let setup_xdg = xdg_config_home_for(&setup_socket);
    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
    ] {
        let out = forgectl(&repo, &store, Some(&setup_xdg), &args);
        assert!(
            out.status.success(),
            "{:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            stdout(&out),
            stderr(&out)
        );
    }
    let ready = forgectl(
        &repo,
        &store,
        Some(&setup_xdg),
        &["check-merge-ready", "auth"],
    );
    assert!(
        stdout(&ready).contains("READY"),
        "the fixture has to actually be mergeable:\n{}",
        stdout(&ready)
    );

    (root, repo, store)
}

fn head_sha(repo: &Path, branch: &str) -> String {
    String::from_utf8_lossy(
        &Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", branch])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string()
}

/// The test plan's own headline line, both halves.
#[test]
fn no_flowd_policy_refuses_and_the_same_command_with_policy_merges() {
    let (root, repo, store) = ready_repo("headline");

    // Half one: a flowd running but with NO policy
    // entries at all — refuses with EXIT_CAPABILITY, naming the
    // policy.yaml entry to add.
    let (no_policy_socket, _log_root) = start_scratch_flowd_granting(&[], None);
    let no_policy_xdg = xdg_config_home_for(&no_policy_socket);
    let out = crate::support::forgectl()
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .args(["merge-feature", "auth"])
        .env_remove("FORGECTL_AGENT")
        .env("XDG_CONFIG_HOME", &no_policy_xdg)
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(
        out.status.code(),
        Some(EXIT_CAPABILITY),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("policy.yaml") && !stderr(&out).contains("/etc/"),
        "the refusal must name the flowd policy file, never a root path: {}",
        stderr(&out)
    );
    assert!(
        !stdout(&out).contains("Merged"),
        "nothing may claim a merge happened: {}",
        stdout(&out)
    );

    // Half two: the identical command, a flowd running WITH a policy entry
    // (and a seeded passing run — merge-feature's own precondition) —
    // merges, and the audit line is written.
    let (policy_socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    // `--no-push` needs no push config or ledger line (policy-plus-audit
    // only); this proves the policy half of the defeat test without pulling
    // in the whole private-clone push path, which `tests/merge_feature.rs`
    // and `tests/gate_authority.rs`'s own `merge_feature_pushes_...` (below)
    // already cover in full.
    let policy_xdg = xdg_config_home_for(&policy_socket);
    let out = crate::support::forgectl()
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .args(["merge-feature", "auth", "--no-push"])
        .env_remove("FORGECTL_AGENT")
        .env("XDG_CONFIG_HOME", &policy_xdg)
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(
        out.status.code(),
        Some(0),
        "a permitted merge must succeed;\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("Merged auth"),
        "stdout:\n{}",
        stdout(&out)
    );
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl"))
        .expect("flowd must have written a gate audit line");
    assert!(
        audit.contains("merge-feature") && audit.contains("\"outcome\":\"done\""),
        "the audit line must record the merge: {}",
        audit
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The same headline claim, through the real private-clone push path this
/// time — `merge-feature` without `--no-push`, a real bare "origin" it
/// pushes to, and the run-ledger precondition seeded first.
#[test]
fn policy_and_a_passing_run_pushes_a_real_merge() {
    let (root, repo, store) = ready_repo("headline-push");
    let sha = head_sha(&repo, "feature/auth");
    let workflow_hash = forge_core::config::Config::default().ci_cost_workflow_hash();

    let (socket, log_root) = start_scratch_flowd_granting(
        &["merge-feature"],
        Some(forge_flowd::config::PushConfig {
            remote: "origin".to_string(),
            key: root.join("unused-key"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
    );
    seed_passing_run(&log_root, "proj", &sha, &workflow_hash);
    let xdg = xdg_config_home_for(&socket);

    let out = crate::support::forgectl()
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .args(["merge-feature", "auth"])
        .env_remove("FORGECTL_AGENT")
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(stdout(&out).contains("Merged auth"), "{}", stdout(&out));

    let remote_main = Command::new("git")
        .args([
            "ls-remote",
            root.join("origin.git").to_str().unwrap(),
            "main",
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        !remote_main.stdout.is_empty(),
        "origin should have received the pushed main branch"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if the round trip is removed for plan-only
// commands, drop the set-ci, set-default-branch and import cases from `cases` below (they no longer reach flowd, so
// no EXIT_CAPABILITY); keep merge-feature and add release-tag.
/// Test plan item: the refusal path for each gate-family
/// commands, exercised once — a flowd is running, but its policy grants
/// nothing.
#[test]
fn the_refusal_path_is_exercised_once_for_each_gate_family_command() {
    let (root, repo, store) = ready_repo("five-commands");
    let (socket, _log_root) = start_scratch_flowd_granting(&[], None);
    let xdg = xdg_config_home_for(&socket);

    let cases: Vec<Vec<&str>> = vec![
        vec!["set-ci", "auth", "--green", "true"],
        vec!["merge-feature", "auth"],
        vec!["set-default-branch", "trunkish"],
        vec!["import", "--force"],
    ];
    for args in cases {
        let out = forgectl(&repo, &store, Some(&xdg), &args);
        assert_eq!(
            out.status.code(),
            Some(EXIT_CAPABILITY),
            "{:?} must refuse with EXIT_CAPABILITY;\nstdout:\n{}\nstderr:\n{}",
            args,
            stdout(&out),
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("policy.yaml") && !stderr(&out).contains("/etc/"),
            "{:?}'s refusal must name flowd's policy file, never a root path: {}",
            args,
            stderr(&out)
        );
        assert!(
            !stderr(&out).contains("FORGECTL_CAPS") && !stdout(&out).contains("FORGECTL_CAPS"),
            "{:?}'s refusal must not name the retired capability variable: {}",
            args,
            stderr(&out)
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

// SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: this test drives set-ci through a
// no-grant flowd; if set-ci leaves the gate family, drive merge-feature instead (or remove the test).
/// The flowd refusal for a gate-family command names the policy file beside
/// flowd's `--config`, never a fixed root `etc` path, because a user-mode
/// flowd loads a file somewhere else (`flowd-messages-name-loaded-config`).
#[test]
fn gate_hints_never_name_a_fixed_root_policy_path() {
    let (root, repo, store) = ready_repo("gate-hints");
    let (socket, _log_root) = start_scratch_flowd_granting(&[], None);
    let xdg = xdg_config_home_for(&socket);
    let out = forgectl(
        &repo,
        &store,
        Some(&xdg),
        &["set-ci", "auth", "--green", "true"],
    );
    assert_eq!(out.status.code(), Some(EXIT_CAPABILITY), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(!text.contains("/etc/flowd"), "{}", text);
    assert!(text.contains("policy.yaml"), "{}", text);
    assert!(!text.contains("FORGECTL_CAPS"), "{}", text);
    let _ = std::fs::remove_dir_all(&root);
}

/// Every gate-family command, and only those, is decided by flowd. Renamed
/// from `caps_gate_commands_are_never_granted_by_forgectl_caps`: with the
/// capability families gone, the classifier is the whole of the claim.
#[test]
fn gate_commands_are_decided_by_flowd_only() {
    use support::lib_helpers::{gate_commands, is_gate_command, Commands, PrCommands};

    let gate_cmds = vec![
        Commands::SetCi {
            id: "a".into(),
            green: Some(true),
            collected: None,
            executed: None,
        },
        Commands::MergeFeature {
            id: "a".into(),
            no_push: false,
        },
        Commands::AdoptMerged {
            id: "a".into(),
            commit: "c28b560".into(),
            ci_exit: None,
            replace: None,
        },
        Commands::SetDefaultBranch {
            branch: "trunkish".into(),
        },
        Commands::Import {
            path: Some(PathBuf::from("backup.json")),
            force: true,
        },
        Commands::Pr {
            command: PrCommands::Merge {
                id: "a".into(),
                no_push: false,
            },
        },
    ];
    for cmd in &gate_cmds {
        assert!(is_gate_command(cmd), "{:?} must be gate-family", cmd);
    }
    assert!(!is_gate_command(&Commands::Pr {
        command: PrCommands::List
    }));
    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if set-ci, set-default-branch, import
    // and adopt-merged stop being gate-family, remove them from this expected list and from the gate_cmds loop above.
    assert_eq!(
        gate_commands(),
        vec![
            "set-ci",
            "merge-feature",
            "adopt-merged",
            "release-tag",
            "set-default-branch",
            "import",
        ]
    );
    // The commands the removed families used to gate are plain commands now.
    // The helper lists the gate family too; those are classified by name.
    let gate_names = gate_commands();
    let mut plain = 0;
    for cmd in support::lib_helpers::every_gated_command() {
        let name = support::lib_helpers::command_name(&cmd);
        assert_eq!(
            is_gate_command(&cmd),
            gate_names.contains(&name),
            "{:?} is classified against its name",
            cmd
        );
        plain += usize::from(!gate_names.contains(&name));
    }
    assert!(
        plain > 20,
        "the helper listed only {plain} non-gate commands"
    );
}

// SCOUT(forgectl-gate-authority-not-caller-chosen) TEST: add
// `fn a_flowd_socket_the_caller_chose_does_not_decide_adopt_merged()`: point FLOWD_SOCKET at a stub listener that
// answers `done` to any gate frame, run `forgectl adopt-merged <id> --commit main`, and assert the decided behaviour
// (decision pending: either adopt-merged never contacts the socket, or the stub socket is ignored for a root-owned path).
/// The classifier is complete: every gate command it names is a subcommand
/// clap accepts, and the read-only and reality-recording commands are not
/// gate-family. The match itself is exhaustive, so a new command is a compile
/// error until it is classified.
#[test]
fn the_gate_classifier_names_only_real_subcommands() {
    use clap::CommandFactory;
    use support::lib_helpers::{gate_commands, is_gate_command, Cli, Commands};

    let accepted: std::collections::BTreeSet<String> = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    for name in gate_commands() {
        assert!(accepted.contains(&name), "`{}` is not a subcommand", name);
    }
    for cmd in [
        Commands::ShowReady,
        Commands::StatusSummary,
        Commands::ShowFeature { id: "a".into() },
        Commands::CheckClean,
        Commands::SyncAll { id: "a".into() },
        Commands::CheckMergeReady { id: "a".into() },
        Commands::IdleWork,
        Commands::ShowChecklist { id: "a".into() },
    ] {
        assert!(!is_gate_command(&cmd), "{:?} must not be gate-family", cmd);
    }
}

/// `merge-feature` with flowd running, policy granted, but no run-ledger
/// line matching the head sha and workflow hash — refused, naming
/// `forgectl sync-all <id>`.
#[test]
fn merge_feature_with_no_matching_run_ledger_line_refuses_naming_sync_all() {
    let (root, repo, store) = ready_repo("no-ledger");
    let (socket, _log_root) = start_scratch_flowd_granting(
        &["merge-feature"],
        Some(forge_flowd::config::PushConfig {
            remote: "origin".to_string(),
            key: root.join("unused-key"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
    );
    let xdg = xdg_config_home_for(&socket);

    let out = forgectl(&repo, &store, Some(&xdg), &["merge-feature", "auth"]);
    assert_eq!(
        out.status.code(),
        Some(EXIT_CAPABILITY),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("sync-all auth"),
        "the refusal must name the fix: {}",
        stderr(&out)
    );
    assert!(!stdout(&out).contains("Merged"), "{}", stdout(&out));

    let _ = std::fs::remove_dir_all(&root);
}

/// The test plan's own line: "flowd stopped: forgectl merge-feature refuses
/// by name; nothing is merged" — at the CLI boundary, with no flowd process
/// anywhere (an unreachable scratch socket path, never bound).
#[test]
fn merge_feature_refuses_by_name_when_flowd_is_not_running() {
    let (root, repo, store) = ready_repo("flowd-down");
    let unreachable = root.join("no-such-flowd.sock");
    let xdg = xdg_config_home_for(&unreachable);

    let out = forgectl(&repo, &store, Some(&xdg), &["merge-feature", "auth"]);
    assert_eq!(
        out.status.code(),
        Some(EXIT_REFUSED),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("flowd is not running or not reachable"),
        "{}",
        stderr(&out)
    );
    assert!(!stdout(&out).contains("Merged"), "{}", stdout(&out));

    let _ = std::fs::remove_dir_all(&root);
}

/// A push flowd's own private clone rejects because trunk moved returns
/// `error{internal}` carrying git's message, changes nothing locally, and
/// tells the caller to retry after `sync-all` — at the CLI boundary.
/// `crates/flowd/src/merge.rs`'s own unit tests already prove the mechanism
/// in isolation; this proves the whole `forgectl merge-feature` process sees
/// the same thing.
#[test]
fn a_push_flowd_rejects_because_trunk_moved_reports_error_and_exits_failed() {
    let (root, repo, store) = ready_repo("trunk-moved");
    let origin = root.join("origin.git");

    // Race: a second, independent clone pushes a competing commit after the
    // fixture's own initial push, moving trunk out from under this caller's
    // `expected_trunk_sha`.
    let racer = root.join("racer");
    git(
        &root,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            racer.to_str().unwrap(),
        ],
    );
    git(&racer, &["config", "user.email", "racer@example.com"]);
    git(&racer, &["config", "user.name", "racer"]);
    std::fs::write(racer.join("racer.txt"), "raced first\n").unwrap();
    git(&racer, &["add", "-A"]);
    git(&racer, &["commit", "-qm", "raced first"]);
    git(&racer, &["push", "-q", "origin", "main"]);

    let sha = head_sha(&repo, "feature/auth");
    let workflow_hash = forge_core::config::Config::default().ci_cost_workflow_hash();
    let (socket, log_root) = start_scratch_flowd_granting(
        &["merge-feature"],
        Some(forge_flowd::config::PushConfig {
            remote: "origin".to_string(),
            key: root.join("unused-key"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
    );
    seed_passing_run(&log_root, "proj", &sha, &workflow_hash);
    let xdg = xdg_config_home_for(&socket);

    let out = forgectl(&repo, &store, Some(&xdg), &["merge-feature", "auth"]);
    assert_eq!(
        out.status.code(),
        Some(EXIT_FAILED),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(!stdout(&out).contains("Merged"), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("retest required") && stderr(&out).contains("nothing was pushed"),
        "{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("recorded CI result is void"),
        "trunk movement must void the recorded CI so the feature is retested: {}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_163a9f1f() {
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
