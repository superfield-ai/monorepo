//! `forgectl-sync-all-survives-caller-timeout`, at the CLI boundary: a caller
//! that cuts `forgectl sync-all` off during a CI run still gets the verdict
//! recorded, and no `.forgectl-ci-report` file is ever left in the feature
//! worktree. The real `forgectl` binary, a real in-process flowd, a real
//! container and a fixture CI command that writes its report before it ends.
//! Only processes and containers this test started are touched.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

/// Pinned, like the other run_ci end-to-end tests.
const ALPINE: &str =
    "alpine@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6";

/// Writes the report first, so it exists for as long as the run goes on.
const CI: &str = r#"printf '{"collected":3,"executed":3}' > "$FORGECTL_CI_REPORT" && sleep 8"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn wait_for(secs: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "timed out after {secs}s waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A scratch repository whose one feature lives in its own linked worktree.
struct Fixture {
    repo: PathBuf,
    worktree: PathBuf,
    xdg: PathBuf,
    log_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        forge_ci::prefetch::ensure_pinned_image(ALPINE).unwrap_or_else(|why| panic!("{why}"));
        let (socket, log_root) = start_scratch_flowd_granting(&[], None);
        let base = socket.parent().unwrap().to_path_buf();
        let xdg = xdg_config_home_for(&socket);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        let yaml = format!(
            "ci:\n  command: '{}'\n  image: '{ALPINE}'\n",
            CI.replace('\'', "''")
        );
        std::fs::write(repo.join(".forgectl.yaml"), yaml).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        let worktree = base.join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/auth",
                worktree.to_str().unwrap(),
            ],
        );
        std::fs::write(worktree.join("auth.txt"), "change\n").unwrap();
        git(&worktree, &["add", "auth.txt"]);
        git(&worktree, &["commit", "-qm", "auth change"]);
        let fixture = Fixture {
            repo,
            worktree,
            xdg,
            log_root,
        };
        let out = fixture.forgectl(&["add-feature", "auth", "users cannot log in", "feature/auth"]);
        assert!(out.status.success(), "{}", both(&out));
        fixture
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(self.repo.join("proj.plan"))
            .args(args)
            .env_remove("FORGECTL_AGENT")
            .env("XDG_CONFIG_HOME", &self.xdg)
            // Its own state directory, so the recorder's output files are
            // this fixture's alone.
            .env("XDG_STATE_HOME", self.state_home());
        cmd
    }

    fn state_home(&self) -> PathBuf {
        self.repo.parent().unwrap().join("state")
    }

    /// The files the detached recorder keeps its worker's output in.
    fn recorder_files(&self) -> Vec<String> {
        std::fs::read_dir(self.state_home().join("forgectl").join("ci-recorder"))
            .map(|dir| {
                dir.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn forgectl(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("the forgectl binary must be runnable")
    }

    fn shown(&self) -> String {
        both(&self.forgectl(&["show-feature", "auth"]))
    }

    /// The pid the plan names as running this feature's CI.
    fn ci_pid(&self) -> Option<u64> {
        let out = self.forgectl(&["export"]);
        let text = String::from_utf8_lossy(&out.stdout);
        let json: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
        find_key(&json, "ci_run_pid")
    }

    /// Whether `pid` runs on this fixture's own plan, so that signalling it
    /// reaches only a process this test started.
    fn is_our_process(&self, pid: i32) -> bool {
        let plan = self.repo.join("proj.plan");
        pid > 1
            && std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| String::from_utf8_lossy(&line).contains(&*plan.to_string_lossy()))
    }

    fn assert_no_report_in_worktree(&self) {
        let left: Vec<String> = std::fs::read_dir(&self.worktree)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".forgectl-ci-report"))
            .collect();
        assert!(left.is_empty(), "report left in the worktree: {left:?}");
    }

    fn assert_worktree_clean(&self) {
        self.assert_no_report_in_worktree();
        assert_eq!(
            git(&self.worktree, &["status", "--porcelain", "--ignored"]),
            ""
        );
    }

    /// Start `sync-all` in its own process group, the way a caller with a
    /// timeout does, and return once its container runs.
    fn start_sync_all(&self) -> Running {
        let mut command = self.command(&["sync-all", "auth"]);
        command
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let client = command.spawn().unwrap();
        let mut running = Running {
            client: Some(client),
            worker: 0,
            run_id: String::new(),
        };
        let runs = forge_flowd::revocation::live_runs();
        wait_for(120, "sync-all's container to start", || {
            let Some(pid) = self.ci_pid() else {
                return false;
            };
            running.worker = pid as i32;
            match runs.matching(&pid.to_string()).into_iter().next() {
                Some(run) if container_exists(&run.run_id) => {
                    running.run_id = run.run_id;
                    true
                }
                _ => false,
            }
        });
        running
    }
}

fn find_key(value: &serde_json::Value, key: &str) -> Option<u64> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .or_else(|| map.values().find_map(|v| find_key(v, key))),
        serde_json::Value::Array(list) => list.iter().find_map(|v| find_key(v, key)),
        _ => None,
    }
}

fn run_label(run_id: &str) -> String {
    format!("{}={run_id}", forge_flowd::reconcile::RUN_LABEL_KEY)
}

fn container_exists(run_id: &str) -> bool {
    forge_flowd::spawn::containers_with_label(&run_label(run_id))
        .map(|ids| !ids.is_empty())
        .unwrap_or(false)
}

/// One `sync-all` this test started. Dropping it stops what is left of it,
/// pass or fail.
struct Running {
    client: Option<Child>,
    worker: i32,
    run_id: String,
}

impl Running {
    /// Signal the client's whole process group, then collect its output. The
    /// output ends only once nothing holds the caller's pipes any more.
    fn cut_off(&mut self, signal: i32) -> Output {
        let client = self.client.take().unwrap();
        assert_eq!(unsafe { libc::kill(-(client.id() as i32), signal) }, 0);
        let out = client.wait_with_output().unwrap();
        assert!(
            container_exists(&self.run_id),
            "the caller must be released while the run is still going"
        );
        out
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = client.kill();
            let _ = client.wait();
        }
        if self.run_id.is_empty() || !std::thread::panicking() {
            return;
        }
        // A failed assertion: the worker this test started may still run.
        if self.worker > 1 {
            unsafe { libc::kill(self.worker, libc::SIGKILL) };
        }
        for id in
            forge_flowd::spawn::containers_with_label(&run_label(&self.run_id)).unwrap_or_default()
        {
            let _ = forge_flowd::spawn::remove_container(&id);
        }
    }
}

/// A `sync-all` nobody stops relays the run's output and status, records the
/// verdict and leaves neither a report nor a recorder file.
#[test]
fn an_uninterrupted_sync_all_relays_its_output_and_status_and_leaves_nothing() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: it runs a real CI container"
    );
    let fixture = Fixture::new();
    let out = fixture.forgectl(&["sync-all", "auth"]);
    assert!(out.status.success(), "{}", both(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("auth: ci=PASS"), "{}", both(&out));
    assert!(!both(&out).contains("keeps going"), "{}", both(&out));
    let shown = fixture.shown();
    assert!(shown.contains("CI: green=true"), "{shown}");
    assert!(shown.contains("collected=3 executed=3"), "{shown}");
    fixture.assert_worktree_clean();
}

/// The caller's timeout, as `SIGTERM` and as `SIGKILL` to the process group:
/// the verdict is still recorded when the container exits, the container is
/// gone, and the worktree never holds the report.
#[test]
fn a_cut_off_sync_all_still_records_its_verdict_and_leaves_no_report() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: it runs a real CI container"
    );
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let fixture = Fixture::new();
        let mut running = fixture.start_sync_all();
        let out = running.cut_off(signal);
        assert!(!out.status.success(), "{}", both(&out));
        if signal == libc::SIGTERM {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(&format!("CI run {} keeps going", running.worker)),
                "{stderr}"
            );
        }
        assert!(!fixture.shown().contains("CI: green=true"));
        wait_for(120, "the verdict to be recorded", || {
            fixture.assert_no_report_in_worktree();
            fixture.shown().contains("CI: green=true")
        });
        let shown = fixture.shown();
        assert!(shown.contains("collected=3 executed=3"), "{shown}");
        assert!(!container_exists(&running.run_id), "container left behind");
        fixture.assert_worktree_clean();
        // `forgectl-late-ci-record-keeps-counts`: the client that would have
        // removed the recorder's output files is gone, so the recorder does.
        wait_for(30, "the recorder's output files to be removed", || {
            fixture.recorder_files().is_empty()
        });
    }
}

/// Even with the recorder's worker killed too, flowd ends the run, the
/// worktree stays clean, and the next forgectl command records the verdict
/// from flowd's ledger.
#[test]
fn a_killed_recorder_leaves_no_report_and_the_next_command_records_the_verdict() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: it runs a real CI container"
    );
    let fixture = Fixture::new();
    let mut running = fixture.start_sync_all();
    assert!(
        fixture.is_our_process(running.worker),
        "the plan must name a process of this test"
    );
    assert_eq!(unsafe { libc::kill(running.worker, libc::SIGKILL) }, 0);
    let client = running.client.take().unwrap();
    let out = client.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(128 + libc::SIGKILL),
        "{}",
        both(&out)
    );
    let ledger = fixture.log_root.join("runs.jsonl");
    wait_for(120, "flowd's ledger line", || {
        fixture.assert_no_report_in_worktree();
        std::fs::read_to_string(&ledger)
            .unwrap_or_default()
            .contains(&running.run_id)
    });
    assert!(!container_exists(&running.run_id), "container left behind");
    fixture.assert_worktree_clean();
    let out = fixture.forgectl(&["check-merge-ready", "auth"]);
    assert!(
        both(&out).contains("adopted from flowd ledger"),
        "{}",
        both(&out)
    );
    let shown = fixture.shown();
    assert!(shown.contains("CI: green=true"), "{shown}");
    // `forgectl-late-ci-record-keeps-counts`: the counts of the run's own
    // report, found where flowd delivered it.
    assert!(shown.contains("collected=3 executed=3"), "{shown}");
    fixture.assert_worktree_clean();
    wait_for(30, "the recorder's output files to be removed", || {
        fixture.recorder_files().is_empty()
    });
}
