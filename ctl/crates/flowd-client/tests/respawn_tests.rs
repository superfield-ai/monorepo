//! `flowd-respawn-and-start-budget`: with flowd stopped, a forgectl command
//! that needs flowd starts it and succeeds (`docs/technical/daemon.md` §9,
//! "Developer path").
//!
//! The commands are entered through the functions the CLI calls:
//! `forgectl ci-exec` on a job workflow, `forgectl registry sync`,
//! `forgectl ci cancel` and the ledger adoption of `forgectl check-merge-ready`.
//! Each refused, or gave up, on a stopped flowd instead of starting it.
//!
//! The command runs in its own process, because the spawn reads `FLOWD_BIN` and
//! `FLOWD_CONFIG` from the environment. flowd is played by this test binary
//! (`fixture_flowd_process`), reached through a script in a scratch directory,
//! so no installed flowd, no docker and no live socket is touched.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_core::bound::wire::{self, RunStepResponse};
use forge_core::config::{Config, Layer, Resolved};
use forge_core::Database;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Names the scratch directory to a child process of this test binary.
const DIR_ENV: &str = "FLOWD_RESPAWN_TEST_DIR";
/// Tells the command process which command to run.
const COMMAND_ENV: &str = "FLOWD_RESPAWN_TEST_KIND";
/// How long the fixture daemon lives, so a failed test leaves nothing behind.
const FIXTURE_LIFE: Duration = Duration::from_secs(60);

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A scratch node: a git repo, a flowd config naming a scratch socket, and a
/// `flowd` that is a script running this test binary's fixture daemon.
struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    fn new() -> Node {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new().prefix("fr-").tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@example.invalid"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("marker.txt"), "x\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        std::fs::write(
            root.join("config.yaml"),
            format!("socket: {}\n", root.join("flowd.sock").display()),
        )
        .unwrap();
        let script = root.join("flowd");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n{DIR_ENV}='{}' exec '{}' --exact fixture_flowd_process --nocapture\n",
                root.display(),
                std::env::current_exe().unwrap().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Node { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Run `command` in its own process, with `flowd_bin` as `FLOWD_BIN`.
    fn run_command(&self, command: &str, flowd_bin: &Path) -> Output {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "command_process", "--nocapture"])
            .env("FLOWD_RESPAWN_TEST_COMMAND", self.dir.path())
            .env(COMMAND_ENV, command)
            .env("FLOWD_BIN", flowd_bin)
            .env("FLOWD_CONFIG", self.path("config.yaml"))
            .env_remove("FLOWD_PROFILE")
            .env_remove("FLOWD_ENDPOINT")
            .env_remove("FLOWD_SPAWN_TIMEOUT_SECS")
            .output()
            .expect("run the command process")
    }
}

impl Drop for Node {
    /// Stop the fixture daemon this node's command started, and only that one:
    /// its pid file is written by the daemon itself into this scratch dir.
    fn drop(&mut self) {
        let Ok(pid) = std::fs::read_to_string(self.path("pid")) else {
            return;
        };
        let cmdline = std::fs::read(format!("/proc/{}/cmdline", pid.trim())).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains("fixture_flowd_process") {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

/// The fixture daemon. Does nothing unless a [`Node`]'s script started it.
#[test]
fn fixture_flowd_process() {
    let Some(dir) = std::env::var_os(DIR_ENV).map(PathBuf::from) else {
        return;
    };
    let listener = forge_core::bound::claim_unix_socket(&dir.join("flowd.sock")).expect("bind");
    std::fs::write(dir.join("pid"), std::process::id().to_string()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let born = Instant::now();
    while born.elapsed() < FIXTURE_LIFE {
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        stream.set_nonblocking(false).unwrap();
        // A reachability probe connects and closes without sending a frame.
        let Ok(frame) = wire::read_frame(&mut stream) else {
            continue;
        };
        std::fs::write(dir.join("request"), &frame).unwrap();
        let envelope: wire::RequestEnvelope = serde_json::from_slice(&frame).unwrap();
        let _ = wire::write_frame(&mut stream, &answer(&envelope.kind));
    }
}

/// The fixture's answer to one request kind.
fn answer(kind: &str) -> Vec<u8> {
    match kind {
        wire::REGISTRY_SYNC_KIND => serde_json::to_vec(&wire::RegistrySyncResponse::Synced {
            lines: vec!["fixture pin held".to_string()],
            unstocked: 0,
        }),
        wire::CANCEL_RUN_KIND => serde_json::to_vec(&wire::CancelRunResponse::Stopping {
            run_ids: vec!["fixture-run".to_string()],
        }),
        wire::LEDGER_VERDICT_KIND => serde_json::to_vec(&wire::LedgerVerdictResponse {
            kind: wire::LEDGER_VERDICT_KIND.to_string(),
            matched: None,
            newest_for_sha: None,
            all_matched: Vec::new(),
        }),
        _ => serde_json::to_vec(&RunStepResponse::Ran {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            container_bytes: None,
            failed_command: None,
            cache_partitions: Vec::new(),
            sandbox: None,
        }),
    }
    .unwrap()
}

/// The forgectl command. Does nothing unless [`Node::run_command`] started it.
#[test]
fn command_process() {
    let Some(root) = std::env::var_os("FLOWD_RESPAWN_TEST_COMMAND").map(PathBuf::from) else {
        return;
    };
    let said = match std::env::var(COMMAND_ENV).unwrap().as_str() {
        "ci-exec" => ci_exec_jobs(&root),
        "registry-sync" => format!("{:?}", forge_workflow::sync_registry(&database(&root))),
        "ci-cancel" => format!(
            "{:?}",
            forge_workflow::cancel_ci_run(&database(&root), "fixture-run")
        ),
        "ledger-adoption" => {
            let mut db = database(&root);
            db.add_feature(unverified_feature());
            let adoption = forge_workflow::adopt_ledger_verdict(&mut db, "x");
            format!("{:?}", adoption.message)
        }
        other => panic!("unknown command {other}"),
    };
    println!("COMMAND {said}");
}

/// A plan on a node that names the scratch socket.
fn database(root: &Path) -> Database {
    let mut config = Config {
        project_root: Some(root.join("repo")),
        ..Default::default()
    };
    config.flowd_socket = Resolved {
        value: root.join("flowd.sock"),
        layer: Layer::Flag,
    };
    let mut db = Database::new();
    db.set_config(config);
    db
}

/// Feature `x`, whose branch head has no CI verdict.
fn unverified_feature() -> forge_core::Feature {
    let feature = serde_json::json!({
        "id": "x",
        "problem": "p",
        "branch_name": "x",
        "status": "Specced",
        "acceptance_criteria": [],
        "test_plan": [],
        "agent_handoff": "",
        "dependencies": [],
        "kind": "Feature",
        "risk": 1,
        "expected_touchpoints": [],
        "test_surfaces": [],
        "branch_sha": "0123456789abcdef",
        "draft": true,
        "mergeable": false,
        "branch_behind": false,
        "adhoc": false,
        "bumped_now": false,
        "ci_checks_green": false,
        "ci_tests_collected": 0,
        "ci_tests_executed": 0,
        "spec_quality": null,
    });
    serde_json::from_value(feature).expect("a minimal feature")
}

fn ci_exec_jobs(root: &Path) -> String {
    let repo = root.join("repo");
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let text = "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  a:\n    steps:\n      \
                - {id: a1, run: echo a}\n";
    let request = forge_ci::fan_out_host::JobWorkflowRequest {
        repo: &repo,
        sha: &sha,
        workflow: "ci",
        text,
        workflow_hash: "hash1",
        image: Some("ci:1"),
        flowd_socket: &root.join("flowd.sock"),
        project: "",
        cache_root: &root.join("cache"),
        work_root: &root.join("work"),
        slot_dir: &root.join("slots"),
        slots: 1,
        run_dir: &root.join("run"),
        now: 0,
    };
    match forge_ci::fan_out_host::run_job_workflow(&request) {
        Ok(forge_ci::exec::CiExecResult::Ran(report)) => {
            format!("conclusion={}", report.conclusion_label())
        }
        Ok(forge_ci::exec::CiExecResult::Busy { total }) => format!("busy {total}"),
        Err(why) => format!("refused: {why}"),
    }
}

/// With flowd stopped, `command` starts it once, gets its answer and says
/// `expected`.
fn starts_flowd_and_succeeds(command: &str, step_or_kind: &str, expected: &str) {
    let node = Node::new();
    let socket = node.path("flowd.sock");
    assert!(
        forge_uds::connect(&socket).is_err(),
        "flowd must be stopped before the command runs"
    );

    let out = node.run_command(command, &node.path("flowd"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains(expected), "{stdout}");

    let log = std::fs::read_to_string(node.path("flowd.sock.spawn.log")).unwrap();
    assert_eq!(log.matches("--- lazy spawn at").count(), 1, "{log}");
    let request = std::fs::read_to_string(node.path("request")).unwrap();
    assert!(
        request.contains(step_or_kind),
        "the started flowd answered the command: {request}"
    );
    assert!(
        forge_uds::connect(&socket).is_ok(),
        "the daemon outlives the command that started it"
    );
}

#[test]
fn ci_exec_with_flowd_stopped_starts_it_and_succeeds() {
    starts_flowd_and_succeeds("ci-exec", "a1", "COMMAND conclusion=success");
}

#[test]
fn registry_sync_with_flowd_stopped_starts_it_and_succeeds() {
    starts_flowd_and_succeeds("registry-sync", "registry_sync", "fixture pin held");
}

#[test]
fn ci_cancel_with_flowd_stopped_starts_it_and_succeeds() {
    starts_flowd_and_succeeds("ci-cancel", "cancel_run", "stopping fixture-run");
}

#[test]
fn ledger_adoption_with_flowd_stopped_starts_it_and_gets_its_answer() {
    starts_flowd_and_succeeds(
        "ledger-adoption",
        "ledger_verdict",
        "flowd's ledger has no line",
    );
}

/// The control: with no flowd to start, the same command refuses by name, so
/// the successes above come from the respawn and nothing else.
#[test]
fn with_no_flowd_to_start_the_command_refuses_by_name() {
    let node = Node::new();
    let out = node.run_command("ci-exec", &node.path("no-such-flowd"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("COMMAND refused:"), "{stdout}");
    assert!(
        stdout.contains(&node.path("flowd.sock").display().to_string()),
        "{stdout}"
    );
    assert!(!node.path("request").exists());
    assert!(
        !node.path("work").exists(),
        "refused before a workspace exists"
    );
}
