//! Recovery-required mode: a rename-ok / directory-sync-fail admission commit
//! is ambiguous. The store refuses all admissions until a reopen reconciles
//! the record exactly once.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::durable::{
    arm_fault, disarm_faults, AdmissionRecord, DurableError, FaultKind, FaultPoint, RecoveryMarker,
    RECOVERY_MARKER_FILE,
};
use flowd_authority::{DurableConfig, DurableStore};
use forge_flowd_protocol::{OperationId, OperationStatus, SessionConstraints};
use std::path::{Path, PathBuf};

const DIGEST: &str = "digest-recovery";
const KEY: &str = "recovery-key";

/// Operator plus a one-action child bound to `DIGEST`; returns the child
/// token and its session id.
fn store_with_one_action(dir: &Path) -> (DurableStore, String, String) {
    let store = DurableStore::create_or_open(dir, "recovery", DurableConfig::default()).unwrap();
    let (_, _, op_token) = store.bootstrap_operator("op-recovery").unwrap();
    let (info, _, child) = store
        .create_child_session(
            op_token.as_str(),
            vec!["operation.read".to_string()],
            None,
            SessionConstraints::default(),
            false,
            600,
            Some(DIGEST.to_string()),
        )
        .unwrap();
    (store, child.as_str().to_string(), info.session_id)
}

fn admit(
    store: &DurableStore,
    token: &str,
    key: &str,
) -> Result<(OperationId, bool, String), (flowd_authority::Code, String)> {
    store
        .admit_operation(
            token,
            "operation.read",
            None,
            key,
            DIGEST,
            "read",
            "{}",
            false,
        )
        .map_err(|s| (s.code(), s.message().to_string()))
}

fn admission_files(dir: &Path) -> Vec<(PathBuf, AdmissionRecord)> {
    std::fs::read_dir(dir.join("admissions"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|e| {
            let record = serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap();
            (e.path(), record)
        })
        .collect()
}

fn read_marker(dir: &Path) -> RecoveryMarker {
    serde_json::from_slice(&std::fs::read(dir.join(RECOVERY_MARKER_FILE)).unwrap()).unwrap()
}

/// Trigger the ambiguous commit; returns the on-disk record path and record.
fn trigger_ambiguous_commit(
    dir: &Path,
    store: &DurableStore,
    token: &str,
) -> (PathBuf, AdmissionRecord) {
    arm_fault(FaultPoint::AdmissionRecordBefore, FaultKind::DirectorySync);
    let (code, message) = admit(store, token, KEY).expect_err("ambiguous commit must fail");
    assert_eq!(disarm_faults().len(), 1);

    assert_eq!(code, flowd_authority::Code::Unavailable);
    assert!(message.contains("recovery required"), "{message}");

    let files = admission_files(dir);
    assert_eq!(files.len(), 1, "the record was renamed into place");
    let (path, record) = files.into_iter().next().unwrap();
    assert!(
        message.contains(&path.display().to_string()),
        "error names the record path: {message}"
    );

    let marker = read_marker(dir);
    assert_eq!(PathBuf::from(&marker.record_path), path);
    assert!(marker.error.contains("sync"), "{}", marker.error);
    (path, record)
}

#[test]
fn ambiguous_commit_refuses_all_admissions_and_schedules_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token, session_id) = store_with_one_action(tmp.path());
    let (_, record) = trigger_ambiguous_commit(tmp.path(), &store, &token);

    // Nothing published: no idempotency entry, no operation, no credential
    // consumption, no accepted audit line.
    assert!(matches!(
        store.lookup_request(&session_id, KEY),
        Err(DurableError::NotFound(_))
    ));
    assert!(store.get_operation(&record.operation_id).unwrap().is_none());
    let session = store.get_session(&session_id).unwrap().unwrap();
    assert!(session.one_action.unwrap().consumed_operation_id.is_none());
    assert_eq!(
        store
            .project_audit_records()
            .unwrap()
            .iter()
            .filter(|r| r.outcome == "accepted")
            .count(),
        0
    );

    // Same-key retry and any competing key are both refused with the same
    // error while the fault is gone.
    for key in [KEY, "competing-key"] {
        let (code, message) = admit(&store, &token, key).expect_err("refused in recovery");
        assert_eq!(code, flowd_authority::Code::Unavailable, "{key}");
        assert!(message.contains("recovery required"), "{key}: {message}");
    }
    // Still nothing published after the refused retries.
    assert_eq!(admission_files(tmp.path()).len(), 1);
    assert!(store.lookup_request(&session_id, KEY).is_err());

    // Read-only queries keep working.
    assert!(store.get_session(&session_id).unwrap().is_some());
    assert!(store.project_audit_records().is_ok());
}

#[test]
fn reopen_with_present_record_commits_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token, session_id) = store_with_one_action(tmp.path());
    let (record_path, record) = trigger_ambiguous_commit(tmp.path(), &store, &token);
    let committed = record.operation_id;

    drop(store);
    let reopened = DurableStore::open(tmp.path(), "recovery", DurableConfig::default()).unwrap();

    // Marker resolved and removed; record still there.
    assert!(!tmp.path().join(RECOVERY_MARKER_FILE).exists());
    assert!(record_path.exists());

    // Idempotent lookup returns the committed operation.
    let state = reopened.lookup_request(&session_id, KEY).unwrap();
    assert_eq!(state.operation_id, committed);
    assert_eq!(state.status, OperationStatus::Reconciling);

    // Same-key retry resolves to it without a fresh admission.
    let (op_id, recovered, _) = admit(&reopened, &token, KEY).unwrap();
    assert!(recovered);
    assert_eq!(op_id, committed);
    assert_eq!(admission_files(tmp.path()).len(), 1);

    // One-action credential consumed exactly once, by the committed op.
    let session = reopened.get_session(&session_id).unwrap().unwrap();
    assert_eq!(
        session.one_action.unwrap().consumed_operation_id,
        Some(committed)
    );
    let (code, _) = admit(&reopened, &token, "another-key").unwrap_err();
    assert_eq!(code, flowd_authority::Code::PermissionDenied);
}

#[test]
fn reopen_with_absent_record_treats_admission_as_not_committed() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token, session_id) = store_with_one_action(tmp.path());
    let (record_path, _) = trigger_ambiguous_commit(tmp.path(), &store, &token);

    // Simulate the crash losing the un-synced directory entry.
    drop(store);
    std::fs::remove_file(&record_path).unwrap();

    let reopened = DurableStore::open(tmp.path(), "recovery", DurableConfig::default()).unwrap();
    assert!(!tmp.path().join(RECOVERY_MARKER_FILE).exists());

    // Nothing committed: no lookup, credential still unconsumed, fresh
    // admission accepted.
    assert!(reopened.lookup_request(&session_id, KEY).is_err());
    let session = reopened.get_session(&session_id).unwrap().unwrap();
    assert!(session.one_action.unwrap().consumed_operation_id.is_none());
    let (_, recovered, _) = admit(&reopened, &token, KEY).unwrap();
    assert!(!recovered);
    assert_eq!(admission_files(tmp.path()).len(), 1);
}

fn write_marker(dir: &Path, body: &str) {
    std::fs::write(dir.join(RECOVERY_MARKER_FILE), body).unwrap();
}

fn open_err(dir: &Path) -> DurableError {
    match DurableStore::open(dir, "recovery", DurableConfig::default()) {
        Ok(_) => panic!("open must refuse a malformed marker"),
        Err(e) => e,
    }
}

#[test]
fn malformed_marker_refuses_to_open() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    {
        let (store, _, _) = store_with_one_action(dir);
        drop(store);
    }

    // Not JSON at all.
    write_marker(dir, "not json");
    let err = open_err(dir);
    assert!(
        matches!(err, DurableError::RecoveryMarkerMalformed { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("human"), "{err}");

    // Record path outside the admissions directory.
    let outside = RecoveryMarker {
        record_path: "/etc/passwd".to_string(),
        error: "x".to_string(),
        entered_at: 0,
    };
    write_marker(dir, &serde_json::to_string(&outside).unwrap());
    let err = open_err(dir);
    assert!(
        matches!(err, DurableError::RecoveryMarkerMalformed { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("outside"), "{err}");

    // Right directory, but the file name is not an operation id.
    let bad_name = RecoveryMarker {
        record_path: dir
            .join("admissions")
            .join("not-an-id.json")
            .display()
            .to_string(),
        error: "x".to_string(),
        entered_at: 0,
    };
    write_marker(dir, &serde_json::to_string(&bad_name).unwrap());
    let err = open_err(dir);
    assert!(
        matches!(err, DurableError::RecoveryMarkerMalformed { .. }),
        "{err}"
    );
    let status = flowd_authority::Status::from(err);
    assert_eq!(status.code(), flowd_authority::Code::FailedPrecondition);

    // Marker survives a refused open, so a human can inspect it.
    assert!(dir.join(RECOVERY_MARKER_FILE).exists());

    // Removing the marker lets the store open again.
    std::fs::remove_file(dir.join(RECOVERY_MARKER_FILE)).unwrap();
    DurableStore::open(dir, "recovery", DurableConfig::default()).unwrap();
}

#[test]
fn failure_before_rename_still_allows_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token, session_id) = store_with_one_action(tmp.path());

    // Make the admissions directory unwritable so the temp file cannot be
    // created: this fails before the rename.
    let admissions = tmp.path().join("admissions");
    let ro = std::fs::read_dir(&admissions).is_ok();
    assert!(ro);
    let mut perms = std::fs::metadata(&admissions).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o500);
    std::fs::set_permissions(&admissions, perms).unwrap();
    let result = admit(&store, &token, KEY);
    let mut perms = std::fs::metadata(&admissions).unwrap().permissions();
    perms.set_mode(0o700);
    std::fs::set_permissions(&admissions, perms).unwrap();

    if let Err((code, _)) = result {
        // Only meaningful when not running as root.
        assert_eq!(code, flowd_authority::Code::Internal);
        assert!(!tmp.path().join(RECOVERY_MARKER_FILE).exists());
        assert!(admission_files(tmp.path()).is_empty());
        let (_, recovered, _) = admit(&store, &token, KEY).unwrap();
        assert!(!recovered, "retry after a pre-rename failure admits fresh");
    }
    let session = store.get_session(&session_id).unwrap().unwrap();
    assert!(session.one_action.unwrap().consumed_operation_id.is_some());
}
