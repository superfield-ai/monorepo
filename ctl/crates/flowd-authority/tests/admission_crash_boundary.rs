//! Crash-boundary tests for the canonical admission record: the single
//! `admissions/<op>.json` write is the commit point, and every index is
//! rebuilt from it on reopen.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::durable::{
    arm_fault, disarm_faults, sha256_digest, AdmissionRecord, FaultKind, FaultPoint,
    StoredCredentialVersion, StoredIdempotencyRecord, StoredOneAction, StoredOperationRecord,
    StoredSession,
};
use flowd_authority::{DurableConfig, DurableStore};
use forge_flowd_protocol::{
    EventKind, OperationEvent, OperationId, OperationStatus, SessionConstraints,
};
use std::collections::HashSet;
use std::path::Path;

const DIGEST: &str = "digest-oa";
const KEY: &str = "crash-key";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Operator plus a one-action child bound to `DIGEST`; returns the child token.
fn store_with_one_action(dir: &Path) -> (DurableStore, String) {
    let store = DurableStore::create_or_open(dir, "crash-test", DurableConfig::default()).unwrap();
    let (_, _, op_token) = store.bootstrap_operator("op-crash").unwrap();
    let (_, _, child) = store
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
    (store, child.as_str().to_string())
}

fn admit(
    store: &DurableStore,
    token: &str,
    key: &str,
) -> Result<(OperationId, bool, String), flowd_authority::Code> {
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
        .map_err(|s| s.code())
}

fn admission_files(dir: &Path) -> Vec<AdmissionRecord> {
    std::fs::read_dir(dir.join("admissions"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|e| serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap())
        .collect()
}

#[test]
fn crash_after_commit_before_publish_is_recovered_on_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token) = store_with_one_action(tmp.path());

    arm_fault(FaultPoint::AdmissionRecordAfter, FaultKind::Crash);
    let err = admit(&store, &token, KEY).expect_err("simulated crash");
    assert_eq!(disarm_faults().len(), 1);
    assert_eq!(err, flowd_authority::Code::Internal);

    // The canonical record is on disk; no derived operation file was written.
    let records = admission_files(tmp.path());
    assert_eq!(records.len(), 1);
    let committed = records[0].operation_id;
    assert!(!tmp
        .path()
        .join("operations")
        .join(format!("{committed}.json"))
        .exists());
    assert!(records[0].consumed_one_action.is_some());

    // "Restart": drop the lifetime lock and reopen from disk.
    drop(store);
    let reopened = DurableStore::open(tmp.path(), "crash-test", DurableConfig::default()).unwrap();

    // Same key resolves to the committed operation without a fresh admission.
    let (op_id, recovered, _) = admit(&reopened, &token, KEY).unwrap();
    assert!(recovered);
    assert_eq!(op_id, committed);
    let state = reopened
        .lookup_request(&records[0].session_id, KEY)
        .unwrap();
    assert_eq!(state.operation_id, committed);
    // Repaired operation record went through crash reconciliation.
    assert_eq!(state.status, OperationStatus::Reconciling);
    assert!(tmp
        .path()
        .join("operations")
        .join(format!("{committed}.json"))
        .exists());

    // The one-action credential is consumed by the committed admission.
    let session = reopened
        .get_session(&records[0].session_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        session.one_action.unwrap().consumed_operation_id,
        Some(committed)
    );
    let err = admit(&reopened, &token, "other-key").unwrap_err();
    assert_eq!(err, flowd_authority::Code::PermissionDenied);
}

#[test]
fn crash_before_commit_admits_nothing_and_keeps_credential_usable() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, token) = store_with_one_action(tmp.path());

    arm_fault(FaultPoint::AdmissionRecordBefore, FaultKind::Crash);
    let err = admit(&store, &token, KEY).expect_err("simulated crash");
    assert_eq!(disarm_faults().len(), 1);
    assert_eq!(err, flowd_authority::Code::Internal);
    assert!(admission_files(tmp.path()).is_empty());

    drop(store);
    let reopened = DurableStore::open(tmp.path(), "crash-test", DurableConfig::default()).unwrap();

    assert!(reopened.lookup_request("ignored", KEY).is_err());
    let (_, recovered, session_id) = admit(&reopened, &token, KEY).unwrap();
    assert!(!recovered, "nothing was admitted before the crash");
    let session = reopened.get_session(&session_id).unwrap().unwrap();
    assert!(session.one_action.unwrap().consumed_operation_id.is_some());
}

/// Build a store in the previous layout by hand: a session with a persisted
/// consumed one-action, an `idempotency/` file and an `operations/` file, and
/// no `admissions/` directory at all.
#[test]
fn legacy_layout_opens_and_rebuilds_identical_indexes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let token = "legacy-token-secret";
    let session_id = "legacy-sess";
    let op_id = OperationId::new();
    let t = now();

    // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: this literal gains the new uid field (any fixed test uid).
    let session = StoredSession {
        session_id: session_id.to_string(),
        parent_session_id: None,
        depth: 0,
        actions: HashSet::from(["operation.read".to_string()]),
        project_id: None,
        constraints: SessionConstraints::default(),
        may_delegate: false,
        created_at: t,
        expires_at: t + 3600,
        absolute_not_after: t + 3600,
        revoked_at: None,
        revoked_generation: None,
        credential_versions: vec![StoredCredentialVersion {
            credential_id: "cred-legacy".to_string(),
            session_id: session_id.to_string(),
            verifier_sha256: sha256_digest(token.as_bytes()),
            created_at: t,
            expires_at: t + 3600,
            revoked: false,
        }],
        one_action: Some(StoredOneAction {
            canonical_request_digest: DIGEST.to_string(),
            consumed_operation_id: Some(op_id),
        }),
        delegation_history: Vec::new(),
        bound_subjects: Vec::new(),
    };
    let idemp = StoredIdempotencyRecord {
        installation: "legacy".to_string(),
        session_id: session_id.to_string(),
        idempotency_key: KEY.to_string(),
        method: "read".to_string(),
        canonical_intent_digest: DIGEST.to_string(),
        operation_id: op_id,
        created_at: t,
        completed_at: None,
        retention_until: t + 3600,
    };
    let op = StoredOperationRecord {
        operation_id: op_id,
        session_id: session_id.to_string(),
        method: "read".to_string(),
        project_id: None,
        canonical_intent_digest: DIGEST.to_string(),
        request_spec_json: "{}".to_string(),
        status: OperationStatus::Succeeded,
        result: None,
        events: vec![OperationEvent {
            sequence: 1,
            timestamp: t,
            kind: EventKind::StateChange,
            payload: serde_json::json!({ "state": "accepted" }),
        }],
        created_at: t,
        started_at: Some(t),
        finished_at: Some(t),
        last_updated_at: t,
        execution_lease_until: None,
        capacity_reserved: false,
        control_reserved: true,
    };

    for (sub, name, bytes) in [
        (
            "sessions",
            format!("{session_id}.json"),
            serde_json::to_vec_pretty(&session).unwrap(),
        ),
        (
            "idempotency",
            format!("{session_id}__{KEY}.json"),
            serde_json::to_vec_pretty(&idemp).unwrap(),
        ),
        (
            "operations",
            format!("{op_id}.json"),
            serde_json::to_vec_pretty(&op).unwrap(),
        ),
    ] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
        std::fs::write(dir.join(sub).join(name), bytes).unwrap();
    }

    let store = DurableStore::open(dir, "legacy", DurableConfig::default()).unwrap();

    // Idempotency index: same key resolves to the legacy operation, with
    // terminal state derived from the operation record.
    let state = store.lookup_request(session_id, KEY).unwrap();
    assert_eq!(state.operation_id, op_id);
    assert_eq!(state.status, OperationStatus::Succeeded);
    let (resolved, recovered, _) = admit(&store, token, KEY).unwrap();
    assert!(recovered);
    assert_eq!(resolved, op_id);

    // One-action consumption index.
    let err = admit(&store, token, "fresh-key").unwrap_err();
    assert_eq!(err, flowd_authority::Code::PermissionDenied);

    // Nothing was rewritten into the new layout just by opening.
    assert!(admission_files(dir).is_empty());
}
