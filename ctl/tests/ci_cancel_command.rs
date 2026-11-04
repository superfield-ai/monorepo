//! `forgectl-ci-cancel-command`, at the CLI boundary: `forgectl ci cancel`
//! against a real in-process flowd. Who may cancel (the run's own uid, from a
//! repo of the run's project), what an unknown or finished id answers, and a
//! real `run-ci` whose client is stopped, then cancelled: its first line
//! names the run, the stopped client says the run keeps going, and the
//! cancelled run leaves no container and a ledger line that says cancelled.
//! Only objects this test created are touched.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::support;
use support::lib_helpers::{own_uid, start_scratch_flowd_granting, xdg_config_home_for};

/// Pinned, like the other run_ci end-to-end tests.
const ALPINE: &str =
    "alpine@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6";

fn git(dir: &Path, args: &[&str]) {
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
}

fn forgectl_cmd(repo: &Path, xdg: &Path, args: &[&str]) -> Command {
    let mut cmd = support::forgectl();
    cmd.current_dir(repo)
        .arg("--db")
        .arg(repo.join("proj.plan"))
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CAPS")
        .env("XDG_CONFIG_HOME", xdg);
    cmd
}

fn forgectl(repo: &Path, xdg: &Path, args: &[&str]) -> Output {
    forgectl_cmd(repo, xdg, args)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A repo whose plan store is `proj.plan` (ledger project `proj`), with one
/// feature branch and, when `ci` is given, that `.forgectl.yaml`.
fn repo(base: &Path, xdg: &Path, ci: Option<&str>) -> PathBuf {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    if let Some(ci) = ci {
        std::fs::write(repo.join(".forgectl.yaml"), ci).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    // One commit ahead of trunk: run-ci answers a branch with nothing ahead
    // `NO-CHANGE` and starts no container.
    git(&repo, &["checkout", "-q", "-b", "feature/auth"]);
    std::fs::write(repo.join("auth.txt"), "change\n").unwrap();
    git(&repo, &["add", "auth.txt"]);
    git(&repo, &["commit", "-qm", "auth change"]);
    git(&repo, &["checkout", "-q", "main"]);
    let out = forgectl(
        &repo,
        xdg,
        &["add-feature", "auth", "users cannot log in", "feature/auth"],
    );
    assert!(out.status.success(), "{}", both(&out));
    repo
}

fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// Removes this test's own run container when the test ends, pass or fail,
/// so a failing assertion never leaves a `sleep` running.
struct OwnContainer(String);

impl Drop for OwnContainer {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let label = format!("{}={}", forge_flowd::reconcile::RUN_LABEL_KEY, self.0);
        for id in forge_flowd::spawn::containers_with_label(&label).unwrap_or_default() {
            let _ = forge_flowd::spawn::remove_container(&id);
        }
    }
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

/// Another uid's run, and another project's, are each refused by name and
/// left live; unknown and finished ids are reported as such; the owner's own
/// cancel answers stopping.
#[test]
fn ci_cancel_refuses_other_uids_and_projects_and_names_unknown_and_finished_runs() {
    let (socket, log_root) = start_scratch_flowd_granting(&[], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let repo = repo(&base, &xdg, None);
    let runs = forge_flowd::revocation::live_runs();

    let theirs = unique("other-uid");
    let theirs_guard = runs.register_owned(&theirs, &[], Some((own_uid() + 1, "proj".to_string())));
    let out = forgectl(&repo, &xdg, &["ci", "cancel", &theirs]);
    assert!(!out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains(&format!("belongs to uid {}", own_uid() + 1)),
        "{}",
        both(&out)
    );
    assert!(
        !theirs_guard.is_cancelled(),
        "another uid's run must keep running"
    );

    let elsewhere = unique("other-project");
    let elsewhere_guard =
        runs.register_owned(&elsewhere, &[], Some((own_uid(), "other".to_string())));
    let out = forgectl(&repo, &xdg, &["ci", "cancel", &elsewhere]);
    assert!(!out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains("project 'other', not of this repo's project 'proj'"),
        "{}",
        both(&out)
    );
    assert!(
        !elsewhere_guard.is_cancelled(),
        "another project's run must keep running"
    );

    let out = forgectl(&repo, &xdg, &["ci", "cancel", &unique("never-ran")]);
    assert!(!out.status.success(), "{}", both(&out));
    assert!(both(&out).contains("unknown run"), "{}", both(&out));

    let finished = unique("finished");
    forge_flowd::ledger::append(
        &log_root,
        &forge_flowd::ledger::RunLedgerLine {
            ts: forge_flowd::ledger::now_ts(),
            run_id: finished.clone(),
            uid: own_uid(),
            project: "proj".to_string(),
            sha: String::new(),
            workflow_hash: String::new(),
            step_id: "ci".to_string(),
            exit_code: Some(1),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: String::new(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();
    let out = forgectl(&repo, &xdg, &["ci", "cancel", &finished]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains("already finished") && both(&out).contains("exited 1"),
        "{}",
        both(&out)
    );

    let mine = unique("mine");
    let mine_guard = runs.register_owned(&mine, &[], Some((own_uid(), "proj".to_string())));
    let out = forgectl(&repo, &xdg, &["ci", "cancel", &mine]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains(&format!("stopping {mine}")),
        "{}",
        both(&out)
    );
    assert!(mine_guard.is_cancelled());
}

/// A real `run-ci`: its first line names the run; stopping the client says
/// the run keeps going, and it does; `ci cancel` then stops it, its
/// container is gone, and the ledger records it as cancelled.
#[test]
fn a_stopped_run_ci_keeps_going_until_cancelled_and_is_recorded_cancelled() {
    let docker = Command::new("docker").arg("info").output();
    assert!(
        docker.is_ok_and(|o| o.status.success()),
        "docker is required for this behavioral test and is not available"
    );
    forge_ci::prefetch::ensure_pinned_image(ALPINE).unwrap_or_else(|why| panic!("{why}"));
    let (socket, log_root) = start_scratch_flowd_granting(&[], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let ci = format!("ci:\n  command: 'sleep 300'\n  image: '{ALPINE}'\n");
    let repo = repo(&base, &xdg, Some(&ci));

    let mut client = forgectl_cmd(&repo, &xdg, &["run-ci", "auth"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(client.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    let handle = first
        .split("run id ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("run-ci's first line must name the run id: {first:?}"))
        .to_string();
    assert!(
        first.contains(&format!("forgectl ci cancel {handle}")),
        "{first:?}"
    );

    let runs = forge_flowd::revocation::live_runs();
    let label_of = |run_id: &str| format!("{}={run_id}", forge_flowd::reconcile::RUN_LABEL_KEY);
    let running = |run_id: &str| {
        forge_flowd::spawn::containers_with_label(&label_of(run_id))
            .map(|ids| !ids.is_empty())
            .unwrap_or(false)
    };
    let mut run_id = String::new();
    wait_for(120, "run-ci's container to start", || {
        match runs.matching(&handle).into_iter().next() {
            Some(run) if running(&run.run_id) => {
                run_id = run.run_id;
                true
            }
            _ => false,
        }
    });

    let _own = OwnContainer(run_id.clone());

    // Stop the client without cancelling, with a burst of stop signals of
    // every kind it watches, so a handler that is not async-signal-safe
    // would be re-entered mid-work and abort (SIGABRT) or crash.
    let pid = client.id() as i32;
    for i in 0..300 {
        let sig = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP][i % 3];
        if unsafe { libc::kill(pid, sig) } != 0 {
            break;
        }
    }
    let out = client.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(129 | 130 | 143)),
        "a stopped client must exit 128+signal, not abort or crash: {:?}\n{stderr}",
        out.status
    );
    assert_eq!(
        stderr
            .matches(&format!("CI run {handle} keeps going"))
            .count(),
        1,
        "a stopped client must say the run keeps going, once: {stderr}"
    );
    assert!(
        running(&run_id),
        "the run must keep going after its client stops"
    );

    let out = forgectl(&repo, &xdg, &["ci", "cancel", &handle]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(both(&out).contains("stopping"), "{}", both(&out));

    wait_for(60, "the cancelled run to end", || {
        runs.matching(&handle).is_empty()
    });
    assert!(
        !running(&run_id),
        "the cancelled run's container must be gone"
    );
    let ledger = std::fs::read_to_string(log_root.join("runs.jsonl")).unwrap();
    let line: serde_json::Value = ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["run_id"] == run_id.as_str())
        .expect("the cancelled run must have a ledger line");
    assert!(
        forge_flowd::run_cancel::is_cancelled(line["stopped_by"].as_str()),
        "the ledger must record the run as cancelled, not failed: {line}"
    );

    let out = forgectl(&repo, &xdg, &["ci", "cancel", &handle]);
    assert!(both(&out).contains("already finished"), "{}", both(&out));
}
