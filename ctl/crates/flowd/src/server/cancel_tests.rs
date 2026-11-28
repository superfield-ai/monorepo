//! `forgectl-ci-cancel-command`, against a real container: a cancelled v1
//! run's container is removed, the slot custody flowd took for it is
//! released, and its ledger line says cancelled. Only this test's own
//! labelled container is ever touched.

use super::tests::{base_request, node_grants, scratch_roots};
use super::*;
use std::os::fd::AsRawFd;

/// Same cross-process lock `server/tests.rs` takes: a reconcile sweep in a
/// parallel test must not remove this test's container first.
fn lock_against_concurrent_reconcile_sweeps() -> std::fs::File {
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

/// Wait for `cond`, failing by name after `secs`. Polls a condition that an
/// event (a container starting, a thread ending) makes true.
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

/// Removes this test's own run container when the test ends, pass or fail.
struct OwnContainer(String);

impl Drop for OwnContainer {
    fn drop(&mut self) {
        let label = format!("{}={}", crate::reconcile::RUN_LABEL_KEY, self.0);
        for id in crate::spawn::containers_with_label(&label).unwrap_or_default() {
            let _ = crate::spawn::remove_container(&id);
        }
    }
}

#[test]
fn a_cancelled_run_leaves_no_container_frees_its_slot_and_is_recorded_cancelled() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: it runs a real container"
    );
    let _lock = lock_against_concurrent_reconcile_sweeps();
    let roots = scratch_roots("cancel");
    let uid = unsafe { libc::getuid() };
    let pid = std::process::id();

    // The client's slot, held the way forge-ci's capacity gate holds it.
    let slot_dir = roots.run_root.parent().unwrap().join("slots");
    std::fs::create_dir_all(&slot_dir).unwrap();
    let slot = std::fs::File::create(slot_dir.join("slot-0")).unwrap();
    slot.lock().unwrap();

    let run_id = format!(
        "cancel-test-{pid}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _own = OwnContainer(run_id.clone());
    let mut request = base_request(
        "ci",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.commands = vec!["sleep 300".to_string()];
    request.project = "proj".to_string();
    request.run_id = run_id.clone();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let run_roots = roots.clone();
    // `flowd-custody-workflow-release`: custody is taken only for the slot
    // the client names in its request, so name the one this test holds.
    let claim = Some(slot_dir.join("slot-0"));
    std::thread::spawn(move || {
        let response =
            resolve_run_step_for(request, &node_grants(vec![]), &run_roots, uid, pid, claim);
        let _ = done_tx.send(response);
    });

    let label = format!("{}={run_id}", crate::reconcile::RUN_LABEL_KEY);
    let running = || {
        crate::spawn::containers_with_label(&label)
            .map(|ids| !ids.is_empty())
            .unwrap_or(false)
    };
    wait_for(120, "the run's container to start", running);
    assert_eq!(
        forge_core::slot_custody::live(&slot_dir).len(),
        1,
        "flowd must hold custody of the slot while the container runs"
    );

    let cancel = forge_core::bound::wire::CancelRunRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::CANCEL_RUN_KIND.to_string(),
        project: "proj".to_string(),
        run_id: run_id.clone(),
    };
    assert_eq!(
        crate::run_cancel::resolve(
            &cancel,
            uid,
            crate::revocation::live_runs(),
            &roots.log_root
        ),
        wire::CancelRunResponse::Stopping {
            run_ids: vec![run_id.clone()]
        }
    );

    let response = done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("a cancelled run must end promptly; it kept going");
    assert!(
        matches!(response, RunStepResponse::Ran { exit_code, .. } if exit_code != Some(0)),
        "{response:?}"
    );
    // `ci-infrastructure-failure-classes-and-per-check-outcomes`: the client
    // is told the run was stopped on purpose, so it does not rerun it as an
    // infrastructure failure.
    let RunStepResponse::Ran { stderr, .. } = &response else {
        unreachable!()
    };
    assert!(
        stderr.contains(&format!(
            "{}{}",
            crate::run_cancel::RUN_STOPPED_PREFIX,
            crate::run_cancel::CANCELLED_PREFIX
        )),
        "{stderr}"
    );
    assert!(!running(), "the cancelled run's container must be gone");
    assert!(
        forge_core::slot_custody::live(&slot_dir).is_empty(),
        "the cancelled run's slot must be released"
    );
    let ledger = std::fs::read_to_string(roots.log_root.join("runs.jsonl")).unwrap();
    let line: serde_json::Value = ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["run_id"] == run_id.as_str())
        .expect("the cancelled run must have a ledger line");
    assert!(
        crate::run_cancel::is_cancelled(line["stopped_by"].as_str()),
        "the ledger must record the run as cancelled: {line}"
    );

    // Once finished, the same id answers "finished", not "stopping".
    assert!(matches!(
        crate::run_cancel::resolve(
            &cancel,
            uid,
            crate::revocation::live_runs(),
            &roots.log_root
        ),
        wire::CancelRunResponse::Finished { .. }
    ));
    drop(slot);
    let _ = std::fs::remove_dir_all(roots.run_root.parent().unwrap());
}
