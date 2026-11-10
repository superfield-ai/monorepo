//! `forgectl-ci-cancel-command`: who may cancel a run, and what an unknown
//! or finished run id answers. A private registry and a scratch ledger: no
//! container, no daemon, no wait.

use super::*;
use std::sync::Arc;

fn scratch_log_root(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-run-cancel-{}-{name}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn request(project: &str, run_id: &str) -> CancelRunRequest {
    CancelRunRequest {
        protocol: forge_core::bound::wire::PROTOCOL_VERSION,
        kind: forge_core::bound::wire::CANCEL_RUN_KIND.to_string(),
        project: project.to_string(),
        run_id: run_id.to_string(),
    }
}

fn ledger_line(log_root: &Path, run_id: &str, uid: u32, project: &str, exit: i32) {
    crate::ledger::append(
        log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: run_id.to_string(),
            uid,
            project: project.to_string(),
            sha: String::new(),
            workflow_hash: String::new(),
            step_id: "ci".to_string(),
            exit_code: Some(exit),
            duration_ms: 1,
            stopped_by: None,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: String::new(),
            workflow_source: None,
            group: None,
        },
    )
    .unwrap();
}

/// Another uid's live run, and another project's, are each refused by name
/// and left running. The owner's own cancel then marks it.
#[test]
fn another_uid_and_another_project_are_refused_by_name_and_stop_nothing() {
    let runs = Arc::new(LiveRuns::default());
    let log_root = scratch_log_root("authz");
    let guard = runs.register_owned("4242-0-ci", &[], Some((1000, "proj".to_string())));

    match resolve(&request("proj", "4242-0-ci"), 2000, &runs, &log_root) {
        CancelRunResponse::Refused { reason } => {
            assert!(reason.contains("belongs to uid 1000"), "{reason}");
            assert!(reason.contains("caller uid 2000"), "{reason}");
        }
        other => panic!("another uid's run must be refused, got {other:?}"),
    }
    assert!(!guard.is_cancelled(), "a refused cancel must stop nothing");

    match resolve(&request("other", "4242"), 1000, &runs, &log_root) {
        CancelRunResponse::Refused { reason } => {
            assert!(reason.contains("project 'proj'"), "{reason}");
            assert!(reason.contains("project 'other'"), "{reason}");
        }
        other => panic!("another project's run must be refused, got {other:?}"),
    }
    assert!(!guard.is_cancelled(), "a refused cancel must stop nothing");

    assert_eq!(
        resolve(&request("proj", "4242"), 1000, &runs, &log_root),
        CancelRunResponse::Stopping {
            run_ids: vec!["4242-0-ci".to_string()]
        }
    );
    assert!(guard.is_cancelled());
    assert!(is_cancelled(guard.stopped_by().as_deref()));
}

/// An id flowd never saw is unknown; one in the ledger is finished, with its
/// exit code; a finished run of another uid is still refused by name.
#[test]
fn unknown_and_finished_run_ids_are_reported_as_such() {
    let runs = Arc::new(LiveRuns::default());
    let log_root = scratch_log_root("finished");
    assert_eq!(
        resolve(&request("proj", "777-0-ci"), 1000, &runs, &log_root),
        CancelRunResponse::Unknown
    );
    ledger_line(&log_root, "777-0-ci", 1000, "proj", 3);
    assert_eq!(
        resolve(&request("proj", "777"), 1000, &runs, &log_root),
        CancelRunResponse::Finished {
            run_id: "777-0-ci".to_string(),
            exit_code: Some(3),
            stopped_by: None,
        }
    );
    // A handle is a whole pid, never a prefix of one.
    assert_eq!(
        resolve(&request("proj", "77"), 1000, &runs, &log_root),
        CancelRunResponse::Unknown
    );
    assert!(matches!(
        resolve(&request("proj", "777-0-ci"), 2000, &runs, &log_root),
        CancelRunResponse::Refused { .. }
    ));
}

/// `forge-ci-drops-flowd-server-link`: forge-ci reads the markers from the
/// protocol crate, flowd writes them through these re-exports. One string.
#[test]
fn the_stderr_markers_are_the_protocol_crates_constants() {
    assert_eq!(RUN_STOPPED_PREFIX, forge_flowd_protocol::RUN_STOPPED_PREFIX);
    assert_eq!(RUN_STOPPED_PREFIX, "flowd: run stopped: ");
    assert_eq!(
        crate::output::OUTPUT_LIMIT_EXCEEDED,
        forge_flowd_protocol::OUTPUT_LIMIT_EXCEEDED
    );
    assert_eq!(
        crate::output::OUTPUT_LIMIT_EXCEEDED,
        "OUTPUT_LIMIT_EXCEEDED"
    );
}
