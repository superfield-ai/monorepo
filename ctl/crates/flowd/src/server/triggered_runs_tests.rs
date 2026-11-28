//! `ci-scheduled-and-tag-triggered-runs`: the `triggered_runs` request over
//! a socket pair watches the named repository as the peer's uid and answers
//! with the project's recorded runs.

use super::tests::{node_grants, scratch_roots};
use super::*;

fn ask(roots: &ServerRoots, request: &wire::TriggeredRunsRequest) -> Vec<u8> {
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let roots = roots.clone();
    let handle = std::thread::spawn(move || {
        handle_connection(
            server_side,
            &node_grants(vec![]),
            &roots,
            &GateContext::default(),
        )
        .unwrap();
    });
    wire::write_frame(&mut client, &serde_json::to_vec(request).unwrap()).unwrap();
    let answer = wire::read_frame(&mut client).unwrap();
    handle.join().unwrap();
    answer
}

fn request(repo: &str) -> wire::TriggeredRunsRequest {
    wire::TriggeredRunsRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::TRIGGERED_RUNS_KIND.to_string(),
        project: "proj".into(),
        repo: repo.into(),
        trunk: "main".into(),
    }
}

#[test]
fn a_triggered_runs_request_watches_the_repository_as_the_peer_uid() {
    let roots = scratch_roots("triggered-runs");
    let repo = roots.run_root.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let answer: wire::TriggeredRunsResponse =
        serde_json::from_slice(&ask(&roots, &request(repo.to_str().unwrap()))).unwrap();
    assert_eq!(answer.kind, wire::TRIGGERED_RUNS_KIND);
    assert!(answer.runs.is_empty());
    let watched = crate::triggers::watched_projects(&roots.log_root);
    assert_eq!(watched.len(), 1);
    assert_eq!(watched[0].project, "proj");
    assert_eq!(watched[0].uid, unsafe { libc::getuid() });
}

#[test]
fn a_triggered_runs_request_for_a_path_that_is_no_repository_is_an_error() {
    let roots = scratch_roots("triggered-runs-bad");
    let answer: RunStepResponse =
        serde_json::from_slice(&ask(&roots, &request("not/absolute"))).unwrap();
    assert!(
        matches!(&answer, RunStepResponse::Error { message, .. } if message.contains("not an absolute path")),
        "{answer:?}"
    );
    assert!(crate::triggers::watched_projects(&roots.log_root).is_empty());
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The same cross-process lock `server/tests.rs` takes: a reconcile sweep in
/// a parallel test must not remove this test's container first.
fn lock_against_concurrent_reconcile_sweeps() -> std::fs::File {
    use std::os::fd::AsRawFd;
    let path = std::env::temp_dir().join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process reconcile test lock file");
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    file
}

/// A fired schedule runs in a real container through the confined
/// `run_step` path: the secret comes from flowd's `secret_grants` file, the
/// run reads it, and neither the kept log nor the verdict line holds its
/// value. A broken command is recorded failed.
#[test]
fn a_fired_schedule_runs_confined_with_a_flowd_secret_that_never_reaches_the_log() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: it runs a real container"
    );
    let _lock = lock_against_concurrent_reconcile_sweeps();
    let roots = scratch_roots("triggered-confined");
    let repo = roots.run_root.parent().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  command: full\n  image: 'alpine:3'\n  profiles:\n    \
         - name: nightly\n      schedule: 'every 1m'\n      secrets: ['EVAL_KEY']\n      \
         command: 'cat /run/secrets/EVAL_KEY && echo && echo key-was-read'\n    \
         - name: broken\n      schedule: 'every 1m'\n      command: 'exit 3'\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "profiles"]);
    let uid = unsafe { libc::getuid() };
    crate::triggers::watch(
        &roots.log_root,
        crate::triggers::WatchedProject {
            project: "proj".into(),
            repo: repo.display().to_string(),
            trunk: "main".into(),
            uid,
        },
    )
    .unwrap();
    let secret_file = roots.run_root.parent().unwrap().join("eval-key");
    std::fs::write(&secret_file, "s3cr3t-eval-value").unwrap();
    let grants = move || NodeGrants {
        secret_grants: vec![SecretGrant {
            name: "EVAL_KEY".into(),
            step: String::new(),
            project: "proj".into(),
            source: crate::secrets::SecretSource::File {
                file: secret_file.clone(),
            },
            expires_at: None,
        }],
        ..node_grants(vec![])
    };
    let runner = crate::triggers::ConfinedRunner {
        roots: roots.clone(),
        grants,
    };

    assert!(crate::triggers::tick(&roots.log_root, 29_000_000).is_empty());
    let jobs = crate::triggers::tick(&roots.log_root, 29_000_001);
    assert_eq!(jobs.len(), 2);
    let lines: Vec<_> = jobs
        .iter()
        .map(|job| crate::triggers::execute(&roots.log_root, &runner, job))
        .collect();

    let nightly = lines.iter().find(|l| l.profile == "nightly").unwrap();
    let log = std::fs::read_to_string(&nightly.log).unwrap();
    assert_eq!(nightly.outcome, "passed", "{nightly:?}\n{log}");
    assert!(log.contains("key-was-read"), "{log}");
    assert!(log.contains("REDACTED"), "{log}");
    assert!(!log.contains("s3cr3t-eval-value"), "{log}");
    let broken = lines.iter().find(|l| l.profile == "broken").unwrap();
    assert_eq!(broken.outcome, "failed", "{broken:?}");
    assert_eq!(broken.exit_code, Some(3));

    // Recorded like a feature run: in the run ledger by secret name only.
    let ledger = std::fs::read_to_string(roots.log_root.join("runs.jsonl")).unwrap();
    assert!(ledger.contains("\"EVAL_KEY\""), "{ledger}");
    assert!(!ledger.contains("s3cr3t-eval-value"), "{ledger}");
    let recorded = std::fs::read_to_string(roots.log_root.join("triggered-runs.jsonl")).unwrap();
    assert!(!recorded.contains("s3cr3t-eval-value"), "{recorded}");
    assert_eq!(crate::triggers::runs_for(&roots.log_root, "proj").len(), 2);
}
