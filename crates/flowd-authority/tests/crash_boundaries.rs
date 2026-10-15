//! One fault-injection harness over every persistence boundary of the
//! durable store.
//!
//! For each [`FaultPoint`] (the `Before` and `After` side of every boundary)
//! one test arms the fault, drives the operation that reaches it, asserts the
//! operation's observable result, "restarts" by dropping the store and
//! reopening it from disk, and then proves the recovery invariants:
//!
//! - no duplicate admission for an idempotency key,
//! - exactly one reservation per live attempt,
//! - a one-action credential is consumed at most once,
//! - the policy generation never moves backwards,
//! - the recovery marker is resolved,
//! - the in-memory indexes equal a fresh rebuild from disk.
//!
//! Further cases cover disk full (`ENOSPC` on the data write) and a failed
//! directory sync at every boundary that has a data write, a truncated
//! record of every family on disk, and a stale lock file from a dead process.
//! A meta-test fails as soon as a fault point exists without a test.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::durable::{
    arm_fault, disarm_faults, AdmissionRecord, Boundary, DurableError, Fault, FaultKind,
    FaultPoint, RecoveryMarker, StoredOperationRecord, StoredSession, ENOSPC,
    POLICY_GENERATION_FILE, RECOVERY_MARKER_FILE, STORE_LOCK_FILE,
};
use flowd_authority::{DurableConfig, DurableStore};
use forge_flowd_protocol::{OperationId, OperationStatus, SessionConstraints};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const INSTALLATION: &str = "crash-boundaries";
const ONE_ACTION_DIGEST: &str = "digest-one-action";
const RUN_DIGEST: &str = "digest-run";
const ONE_ACTION_KEY: &str = "one-action-key";
const RUN_KEY: &str = "run-key";

// =============================================================================
// Fixture
// =============================================================================

/// A store with an operator, a one-action child bound to
/// `ONE_ACTION_DIGEST`, and nothing admitted yet.
struct Fixture {
    dir: PathBuf,
    store: Option<DurableStore>,
    operator_token: String,
    operator_session: String,
    child_token: String,
    child_session: String,
}

impl Fixture {
    fn new(dir: &Path) -> Self {
        let store = DurableStore::create_or_open(dir, INSTALLATION, DurableConfig::default())
            .expect("fresh store opens");
        let (operator, _, operator_token) = store.bootstrap_operator("operator").unwrap();
        let (child, _, child_token) = store
            .create_child_session(
                operator_token.as_str(),
                vec!["operation.read".to_string()],
                None,
                SessionConstraints::default(),
                false,
                3600,
                Some(ONE_ACTION_DIGEST.to_string()),
            )
            .unwrap();
        Self {
            dir: dir.to_path_buf(),
            store: Some(store),
            operator_token: operator_token.as_str().to_string(),
            operator_session: operator.session_id,
            child_token: child_token.as_str().to_string(),
            child_session: child.session_id,
        }
    }

    fn store(&self) -> &DurableStore {
        self.store.as_ref().expect("store is open")
    }

    fn generation(&self) -> u64 {
        self.store().policy_generation()
    }

    /// Admit through the one-action child (control slot).
    fn admit_one_action(
        &self,
        key: &str,
    ) -> Result<(OperationId, bool), (flowd_authority::Code, String)> {
        self.store()
            .admit_operation(
                &self.child_token,
                "operation.read",
                None,
                key,
                ONE_ACTION_DIGEST,
                "read",
                "{}",
                false,
            )
            .map(|(id, recovered, _)| (id, recovered))
            .map_err(|s| (s.code(), s.message().to_string()))
    }

    /// Admit a run through the operator (capacity slot).
    fn admit_run(&self, key: &str) -> Result<(OperationId, bool), (flowd_authority::Code, String)> {
        self.store()
            .admit_operation(
                &self.operator_token,
                "run.submit",
                None,
                key,
                RUN_DIGEST,
                "run",
                "{}",
                true,
            )
            .map(|(id, recovered, _)| (id, recovered))
            .map_err(|s| (s.code(), s.message().to_string()))
    }

    fn revoke_child(&self) -> Result<u64, (flowd_authority::Code, String)> {
        self.store()
            .revoke_session(&self.operator_token, &self.child_session, false)
            .map(|(_, at, _)| at)
            .map_err(|s| (s.code(), s.message().to_string()))
    }

    /// Simulate the process dying: drop every handle to the store.
    fn crash(&mut self) {
        self.store = None;
    }

    fn try_reopen(&mut self) -> Result<(), DurableError> {
        self.store = None;
        self.store = Some(DurableStore::open(
            &self.dir,
            INSTALLATION,
            DurableConfig::default(),
        )?);
        Ok(())
    }

    fn reopen(&mut self) {
        self.try_reopen().expect("store reopens after the fault");
    }
}

// =============================================================================
// Disk readers
// =============================================================================

/// Every `.json` file in `dir`, parsed as `T` where it parses.
fn read_json_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<(PathBuf, Option<T>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, Option<T>)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|p| {
            let parsed = serde_json::from_slice(&std::fs::read(&p).unwrap()).ok();
            (p, parsed)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn admissions_on_disk(dir: &Path) -> Vec<AdmissionRecord> {
    read_json_dir(&dir.join("admissions"))
        .into_iter()
        .filter_map(|(_, r)| r)
        .collect()
}

fn operations_on_disk(dir: &Path) -> Vec<StoredOperationRecord> {
    read_json_dir(&dir.join("operations"))
        .into_iter()
        .filter_map(|(_, r)| r)
        .collect()
}

fn sessions_on_disk(dir: &Path) -> Vec<StoredSession> {
    read_json_dir(&dir.join("sessions"))
        .into_iter()
        .filter_map(|(_, r)| r)
        .collect()
}

fn policy_generation_on_disk(dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(dir.join(POLICY_GENERATION_FILE)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("generation")?
        .as_u64()
}

fn operation_path(dir: &Path, id: &OperationId) -> PathBuf {
    dir.join("operations").join(format!("{id}.json"))
}

fn temp_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in walk(dir) {
        if entry
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.contains(".tmp."))
        {
            out.push(entry);
        }
    }
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

// =============================================================================
// Invariants
// =============================================================================

/// (revoked at, one-action consumer, credential count)
type SessionView = (Option<u64>, Option<Option<OperationId>>, usize);

/// Everything the store exposes about the records on disk, in a comparable
/// shape. Two opens of the same directory must yield the same snapshot.
#[derive(Debug, PartialEq)]
struct Snapshot {
    generation: u64,
    /// operation id -> (status, capacity reserved, control reserved)
    operations: BTreeMap<String, (OperationStatus, bool, bool)>,
    /// session id -> (revoked at, one-action consumer, credential count)
    sessions: BTreeMap<String, SessionView>,
    /// (session, key) -> operation the idempotency index resolves to
    lookups: BTreeMap<(String, String), Option<OperationId>>,
}

fn snapshot(dir: &Path, store: &DurableStore) -> Snapshot {
    let mut operations = BTreeMap::new();
    for op in operations_on_disk(dir) {
        let live = store.get_operation(&op.operation_id).unwrap();
        let status = live.map(|s| s.status).unwrap_or(OperationStatus::Unknown);
        operations.insert(
            op.operation_id.to_string(),
            (status, op.capacity_reserved, op.control_reserved),
        );
    }
    let mut sessions = BTreeMap::new();
    for sess in sessions_on_disk(dir) {
        let live = store.get_session(&sess.session_id).unwrap();
        let view = live
            .map(|s| {
                (
                    s.revoked_at,
                    s.one_action.map(|oa| oa.consumed_operation_id),
                    s.credential_versions.len(),
                )
            })
            .unwrap_or((None, None, 0));
        sessions.insert(sess.session_id.clone(), view);
    }
    let mut lookups = BTreeMap::new();
    for record in admissions_on_disk(dir) {
        let resolved = store
            .lookup_request(&record.session_id, &record.idempotency_key)
            .ok()
            .map(|s| s.operation_id);
        lookups.insert(
            (record.session_id.clone(), record.idempotency_key.clone()),
            resolved,
        );
    }
    Snapshot {
        generation: store.policy_generation(),
        operations,
        sessions,
        lookups,
    }
}

/// Which cross-record checks apply. A deliberately truncated record breaks
/// the admission/operation pairing on purpose, so those tests relax it.
#[derive(Clone, Copy)]
enum Pairing {
    Strict,
    Relaxed,
}

/// The recovery invariants, checked against the reopened store and the files
/// on disk. `floor` is the policy generation observed before the fault.
fn check_invariants(dir: &Path, store: &DurableStore, floor: u64, pairing: Pairing, ctx: &str) {
    let admissions = admissions_on_disk(dir);
    let operations = operations_on_disk(dir);
    let sessions = sessions_on_disk(dir);

    // No duplicate admission for an idempotency key, and no two admissions
    // for one operation.
    let mut keys = HashSet::new();
    let mut ids = HashSet::new();
    for record in &admissions {
        assert!(
            keys.insert((record.session_id.clone(), record.idempotency_key.clone())),
            "{ctx}: duplicate admission for key {:?}",
            (&record.session_id, &record.idempotency_key)
        );
        assert!(
            ids.insert(record.operation_id),
            "{ctx}: duplicate admission for operation {}",
            record.operation_id
        );
    }

    // Indexes equal a rebuild from disk: every committed admission resolves
    // through the idempotency index to its own operation, which exists both
    // on disk (repaired if needed) and in memory with the on-disk status.
    for record in &admissions {
        let state = store
            .lookup_request(&record.session_id, &record.idempotency_key)
            .unwrap_or_else(|e| {
                panic!("{ctx}: admission {} not indexed: {e}", record.operation_id)
            });
        assert_eq!(state.operation_id, record.operation_id, "{ctx}");
        assert!(
            operation_path(dir, &record.operation_id).exists(),
            "{ctx}: operation file for {} missing after reopen",
            record.operation_id
        );
    }
    for op in &operations {
        let live = store
            .get_operation(&op.operation_id)
            .unwrap()
            .unwrap_or_else(|| {
                panic!(
                    "{ctx}: operation {} on disk but not loaded",
                    op.operation_id
                )
            });
        assert_eq!(live.status, op.status, "{ctx}: {}", op.operation_id);
    }

    // Exactly one reservation per live attempt: every live operation is
    // backed by exactly one admission record, and holds exactly the slots
    // that record reserved. Terminal and refused operations hold none.
    if let Pairing::Strict = pairing {
        for op in &operations {
            let backing: Vec<_> = admissions
                .iter()
                .filter(|r| r.operation_id == op.operation_id)
                .collect();
            assert_eq!(
                backing.len(),
                1,
                "{ctx}: operation {} backed by {} admission records",
                op.operation_id,
                backing.len()
            );
            let reserved = &backing[0].reserved;
            if op.status.is_terminal() || op.status == OperationStatus::Refused {
                assert!(
                    !op.capacity_reserved,
                    "{ctx}: finished operation {} still holds capacity",
                    op.operation_id
                );
            } else {
                assert_eq!(op.capacity_reserved, reserved.capacity_slot, "{ctx}");
                assert_eq!(op.control_reserved, reserved.control_slot, "{ctx}");
                assert!(
                    op.capacity_reserved ^ op.control_reserved,
                    "{ctx}: live operation {} holds {} slots",
                    op.operation_id,
                    u8::from(op.capacity_reserved) + u8::from(op.control_reserved)
                );
            }
        }
    }

    // A one-action credential is consumed at most once, by the single
    // admission that claims it, in memory and on disk alike.
    for sess in &sessions {
        let claims: Vec<_> = admissions
            .iter()
            .filter(|r| {
                r.consumed_one_action
                    .as_ref()
                    .is_some_and(|c| c.session_id == sess.session_id)
            })
            .map(|r| r.operation_id)
            .collect();
        assert!(
            claims.len() <= 1,
            "{ctx}: one-action session {} consumed by {claims:?}",
            sess.session_id
        );
        if let Some(oa) = &sess.one_action {
            if let Some(consumed) = oa.consumed_operation_id {
                assert_eq!(
                    claims,
                    vec![consumed],
                    "{ctx}: disk view of {}",
                    sess.session_id
                );
            }
            let live = store.get_session(&sess.session_id).unwrap().unwrap();
            let live_consumed = live.one_action.unwrap().consumed_operation_id;
            assert_eq!(
                live_consumed,
                claims.first().copied(),
                "{ctx}: index view of {}",
                sess.session_id
            );
        }
    }

    // Policy generation is monotonic and durable.
    let generation = store.policy_generation();
    assert!(
        generation >= floor,
        "{ctx}: generation moved backwards: {generation} < {floor}"
    );
    let revoked_floor = sessions
        .iter()
        .filter_map(|s| s.revoked_generation)
        .max()
        .unwrap_or(0);
    assert!(
        generation >= revoked_floor,
        "{ctx}: generation {generation} below a recorded revocation at {revoked_floor}"
    );
    assert_eq!(
        policy_generation_on_disk(dir),
        Some(generation),
        "{ctx}: generation file disagrees with the store"
    );

    // Recovery marker resolved, temp files swept.
    assert!(
        !dir.join(RECOVERY_MARKER_FILE).exists(),
        "{ctx}: recovery marker still present after reopen"
    );
    assert!(
        temp_files(dir).is_empty(),
        "{ctx}: temp files left behind: {:?}",
        temp_files(dir)
    );
}

/// Reopen, check the invariants, then reopen once more and prove the
/// projection is identical: the indexes are a pure function of the disk.
fn reopen_and_verify(fx: &mut Fixture, floor: u64, pairing: Pairing, ctx: &str) -> Snapshot {
    fx.reopen();
    check_invariants(&fx.dir, fx.store(), floor, pairing, ctx);
    let first = snapshot(&fx.dir, fx.store());
    fx.reopen();
    let second = snapshot(&fx.dir, fx.store());
    assert_eq!(
        first, second,
        "{ctx}: second reopen rebuilt different indexes"
    );
    check_invariants(&fx.dir, fx.store(), floor, pairing, ctx);
    first
}

fn tripped(point: FaultPoint, kind: FaultKind) -> Vec<Fault> {
    let faults = disarm_faults();
    assert!(
        faults.contains(&Fault { point, kind }),
        "fault {point:?}/{kind:?} was armed but never reached (tripped: {faults:?})"
    );
    faults
}

fn is_io(err: &DurableError) -> bool {
    matches!(err, DurableError::Io(_))
}

/// Trigger an ambiguous admission commit (rename ok, directory sync failed)
/// through the one-action child. Returns the committed record.
fn ambiguous_commit(fx: &Fixture, ctx: &str) -> AdmissionRecord {
    arm_fault(FaultPoint::AdmissionRecordBefore, FaultKind::DirectorySync);
    let (code, message) = fx
        .admit_one_action(ONE_ACTION_KEY)
        .expect_err("ambiguous commit is refused");
    tripped(FaultPoint::AdmissionRecordBefore, FaultKind::DirectorySync);
    assert_eq!(code, flowd_authority::Code::Unavailable, "{ctx}: {message}");
    assert!(message.contains("recovery required"), "{ctx}: {message}");
    let records = admissions_on_disk(&fx.dir);
    assert_eq!(records.len(), 1, "{ctx}: record renamed into place");
    records.into_iter().next().unwrap()
}

// =============================================================================
// One crash scenario per fault point
// =============================================================================

/// Arm a crash at `point`, drive the operation that reaches it, assert the
/// operation's result, restart, and verify the invariants.
fn crash_at(point: FaultPoint) {
    let tmp = tempfile::tempdir().unwrap();
    let mut fx = Fixture::new(tmp.path());
    let ctx = format!("crash at {point:?}");
    let floor = fx.generation();
    let crash = FaultKind::Crash;

    match point {
        // ---- admission commit point -------------------------------------
        FaultPoint::AdmissionRecordBefore | FaultPoint::AdmissionRecordAfter => {
            arm_fault(point, crash);
            let (code, _) = fx.admit_one_action(ONE_ACTION_KEY).expect_err(&ctx);
            tripped(point, crash);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}");
            let committed = admissions_on_disk(&fx.dir);
            if point.is_before() {
                assert!(committed.is_empty(), "{ctx}: nothing committed");
            } else {
                assert_eq!(committed.len(), 1, "{ctx}: record committed");
                assert!(!operation_path(&fx.dir, &committed[0].operation_id).exists());
            }
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            let (op, recovered) = fx.admit_one_action(ONE_ACTION_KEY).unwrap();
            if point.is_before() {
                assert!(!recovered, "{ctx}: credential still usable");
                assert!(snap.lookups.is_empty(), "{ctx}");
            } else {
                assert!(recovered, "{ctx}: retry resolves to the committed op");
                assert_eq!(op, committed[0].operation_id, "{ctx}");
                assert_eq!(
                    snap.operations[&op.to_string()].0,
                    OperationStatus::Reconciling,
                    "{ctx}: repaired operation went through reconciliation"
                );
            }
            // One-action credential consumed exactly once either way.
            let (code, _) = fx.admit_one_action("second-key").unwrap_err();
            assert_eq!(code, flowd_authority::Code::PermissionDenied, "{ctx}");
            assert_eq!(admissions_on_disk(&fx.dir).len(), 1, "{ctx}");
        }

        // ---- derived operation file after the commit --------------------
        FaultPoint::AdmissionOperationBefore | FaultPoint::AdmissionOperationAfter => {
            arm_fault(point, crash);
            // A derived write failure is tolerated: the admission stands.
            let (op, recovered) = fx
                .admit_run(RUN_KEY)
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            tripped(point, crash);
            assert!(!recovered, "{ctx}");
            assert_eq!(
                operation_path(&fx.dir, &op).exists(),
                !point.is_before(),
                "{ctx}: derived file presence"
            );
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.operations[&op.to_string()].0,
                OperationStatus::Reconciling
            );
            assert!(
                snap.operations[&op.to_string()].1,
                "{ctx}: capacity still reserved"
            );
            let (again, recovered) = fx.admit_run(RUN_KEY).unwrap();
            assert!(recovered && again == op, "{ctx}: no second admission");
        }

        // ---- operation lifecycle rewrite --------------------------------
        FaultPoint::OperationLifecycleBefore | FaultPoint::OperationLifecycleAfter => {
            let (op, _) = fx.admit_run(RUN_KEY).unwrap();
            arm_fault(point, crash);
            let err = fx
                .store()
                .transition_operation_status(&op, OperationStatus::Running)
                .expect_err(&ctx);
            tripped(point, crash);
            assert!(is_io(&err), "{ctx}: {err}");
            let on_disk = operations_on_disk(&fx.dir)
                .into_iter()
                .find(|o| o.operation_id == op)
                .unwrap();
            let expected = if point.is_before() {
                OperationStatus::Accepted
            } else {
                OperationStatus::Running
            };
            assert_eq!(on_disk.status, expected, "{ctx}: disk state");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.operations[&op.to_string()].0,
                OperationStatus::Reconciling
            );
            assert!(
                snap.operations[&op.to_string()].1,
                "{ctx}: reservation retained"
            );
        }

        // ---- repair of a missing operation file on open -----------------
        FaultPoint::RecoveredOperationBefore | FaultPoint::RecoveredOperationAfter => {
            arm_fault(FaultPoint::AdmissionRecordAfter, crash);
            let _ = fx.admit_one_action(ONE_ACTION_KEY);
            tripped(FaultPoint::AdmissionRecordAfter, crash);
            let committed = admissions_on_disk(&fx.dir)[0].operation_id;
            fx.crash();

            arm_fault(point, crash);
            let err = fx.try_reopen().expect_err(&ctx);
            tripped(point, crash);
            assert!(is_io(&err), "{ctx}: {err}");
            assert_eq!(
                operation_path(&fx.dir, &committed).exists(),
                !point.is_before(),
                "{ctx}: repaired file presence"
            );
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.lookups[&(fx.child_session.clone(), ONE_ACTION_KEY.to_string())],
                Some(committed)
            );
            let (code, _) = fx.admit_one_action("second-key").unwrap_err();
            assert_eq!(code, flowd_authority::Code::PermissionDenied, "{ctx}");
        }

        // ---- session record write ---------------------------------------
        FaultPoint::SessionRecordBefore | FaultPoint::SessionRecordAfter => {
            arm_fault(point, crash);
            let (code, _) = fx.revoke_child().expect_err(&ctx);
            tripped(point, crash);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}");
            // Nothing advanced in memory.
            assert_eq!(fx.generation(), floor, "{ctx}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            let revoked = snap.sessions[&fx.child_session].0.is_some();
            assert_eq!(revoked, !point.is_before(), "{ctx}: revocation durability");
            if revoked {
                // The session file carried generation floor+1; the counter
                // must have caught up with it.
                assert_eq!(snap.generation, floor + 1, "{ctx}");
                let (code, _) = fx.admit_one_action(ONE_ACTION_KEY).unwrap_err();
                assert_eq!(code, flowd_authority::Code::PermissionDenied, "{ctx}");
            } else {
                fx.admit_one_action(ONE_ACTION_KEY).unwrap();
            }
        }

        // ---- policy generation write ------------------------------------
        FaultPoint::PolicyGenerationBefore | FaultPoint::PolicyGenerationAfter => {
            arm_fault(point, crash);
            let (code, _) = fx.revoke_child().expect_err(&ctx);
            tripped(point, crash);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}");
            assert_eq!(
                policy_generation_on_disk(&fx.dir),
                Some(if point.is_before() { floor } else { floor + 1 }),
                "{ctx}: generation file"
            );
            fx.crash();
            // The revoked session files were written first in both cases,
            // so the reopened store must sit at floor + 1 either way.
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(snap.generation, floor + 1, "{ctx}");
            assert!(snap.sessions[&fx.child_session].0.is_some(), "{ctx}");
            let (code, _) = fx.admit_one_action(ONE_ACTION_KEY).unwrap_err();
            assert_eq!(code, flowd_authority::Code::PermissionDenied, "{ctx}");
        }

        // ---- recovery marker write --------------------------------------
        FaultPoint::RecoveryMarkerBefore | FaultPoint::RecoveryMarkerAfter => {
            arm_fault(point, crash);
            let record = ambiguous_commit(&fx, &ctx);
            // `ambiguous_commit` disarmed everything; the marker crash is in
            // the tripped list it checked, so confirm it separately here.
            assert_eq!(
                fx.dir.join(RECOVERY_MARKER_FILE).exists(),
                !point.is_before(),
                "{ctx}: marker presence"
            );
            // In-memory recovery mode holds regardless of the marker.
            let (code, message) = fx.admit_one_action("other-key").unwrap_err();
            assert_eq!(code, flowd_authority::Code::Unavailable, "{ctx}: {message}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            // With or without a marker the surviving record is committed.
            assert_eq!(
                snap.lookups[&(fx.child_session.clone(), ONE_ACTION_KEY.to_string())],
                Some(record.operation_id)
            );
            let (op, recovered) = fx.admit_one_action(ONE_ACTION_KEY).unwrap();
            assert!(recovered && op == record.operation_id, "{ctx}");
        }

        // ---- recovery marker removal on open ----------------------------
        FaultPoint::RecoveryMarkerRemovalBefore | FaultPoint::RecoveryMarkerRemovalAfter => {
            let record = ambiguous_commit(&fx, &ctx);
            assert!(fx.dir.join(RECOVERY_MARKER_FILE).exists(), "{ctx}");
            fx.crash();

            arm_fault(point, crash);
            let err = fx.try_reopen().expect_err(&ctx);
            tripped(point, crash);
            assert!(is_io(&err), "{ctx}: {err}");
            assert_eq!(
                fx.dir.join(RECOVERY_MARKER_FILE).exists(),
                point.is_before(),
                "{ctx}: marker presence after the failed open"
            );
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.lookups[&(fx.child_session.clone(), ONE_ACTION_KEY.to_string())],
                Some(record.operation_id)
            );
            assert_eq!(admissions_on_disk(&fx.dir).len(), 1, "{ctx}");
        }

        // ---- audit append -----------------------------------------------
        FaultPoint::AuditAppendBefore | FaultPoint::AuditAppendAfter => {
            arm_fault(point, crash);
            // Audit failure after an admission commit is logged, not fatal.
            let (op, recovered) = fx
                .admit_run(RUN_KEY)
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            tripped(point, crash);
            assert!(!recovered, "{ctx}");
            let lines = std::fs::read_to_string(fx.dir.join("audit.jsonl")).unwrap_or_default();
            let accepted = lines.lines().filter(|l| l.contains("\"accepted\"")).count();
            assert_eq!(
                accepted,
                usize::from(!point.is_before()),
                "{ctx}: audit line"
            );
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.operations[&op.to_string()].0,
                OperationStatus::Reconciling
            );
            let (again, recovered) = fx.admit_run(RUN_KEY).unwrap();
            assert!(recovered && again == op, "{ctx}");
        }
    }
}

/// One named test per fault point. The list doubles as the coverage table
/// the meta-test checks against `FaultPoint::ALL`.
macro_rules! crash_tests {
    ($( $name:ident => $point:ident, )*) => {
        $(
            #[test]
            fn $name() {
                crash_at(FaultPoint::$point);
            }
        )*
        const COVERED_POINTS: &[FaultPoint] = &[$( FaultPoint::$point, )*];
    };
}

crash_tests! {
    crash_before_admission_record => AdmissionRecordBefore,
    crash_after_admission_record => AdmissionRecordAfter,
    crash_before_admission_operation => AdmissionOperationBefore,
    crash_after_admission_operation => AdmissionOperationAfter,
    crash_before_operation_lifecycle => OperationLifecycleBefore,
    crash_after_operation_lifecycle => OperationLifecycleAfter,
    crash_before_recovered_operation => RecoveredOperationBefore,
    crash_after_recovered_operation => RecoveredOperationAfter,
    crash_before_session_record => SessionRecordBefore,
    crash_after_session_record => SessionRecordAfter,
    crash_before_policy_generation => PolicyGenerationBefore,
    crash_after_policy_generation => PolicyGenerationAfter,
    crash_before_recovery_marker => RecoveryMarkerBefore,
    crash_after_recovery_marker => RecoveryMarkerAfter,
    crash_before_recovery_marker_removal => RecoveryMarkerRemovalBefore,
    crash_after_recovery_marker_removal => RecoveryMarkerRemovalAfter,
    crash_before_audit_append => AuditAppendBefore,
    crash_after_audit_append => AuditAppendAfter,
}

/// Adding a boundary without a crash test fails here (and the exhaustive
/// match in `crash_at` fails to compile).
#[test]
fn every_fault_point_has_a_crash_test() {
    let covered: HashSet<FaultPoint> = COVERED_POINTS.iter().copied().collect();
    let all: HashSet<FaultPoint> = FaultPoint::ALL.iter().copied().collect();
    assert_eq!(covered.len(), COVERED_POINTS.len(), "duplicate entries");
    let missing: Vec<_> = all.difference(&covered).collect();
    assert!(
        missing.is_empty(),
        "fault points without a test: {missing:?}"
    );
    assert_eq!(FaultPoint::ALL.len(), Boundary::ALL.len() * 2);
    for b in Boundary::ALL {
        assert_eq!(b.before().boundary(), *b);
        assert_eq!(b.after().boundary(), *b);
        assert!(b.before().is_before() && !b.after().is_before());
    }
}

// =============================================================================
// Disk full and failed directory sync at every boundary with a data write
// =============================================================================

/// What a write-fault at a boundary observably does. `None` means the
/// boundary has no data write of that shape.
fn write_fault_at(boundary: Boundary, kind: FaultKind) -> Option<()> {
    let tmp = tempfile::tempdir().unwrap();
    let mut fx = Fixture::new(tmp.path());
    let ctx = format!("{kind:?} at {boundary:?}");
    let floor = fx.generation();
    let point = boundary.before();
    let is_enospc =
        |message: &str| message.contains("No space left") || message.contains("os error 28");

    match boundary {
        Boundary::AdmissionRecord => {
            arm_fault(point, kind);
            let (code, message) = fx.admit_one_action(ONE_ACTION_KEY).expect_err(&ctx);
            tripped(point, kind);
            match kind {
                FaultKind::DiskFull => {
                    assert_eq!(code, flowd_authority::Code::Internal, "{ctx}: {message}");
                    assert!(is_enospc(&message), "{ctx}: {message}");
                    assert!(admissions_on_disk(&fx.dir).is_empty(), "{ctx}");
                    // Nothing was renamed: a retry admits fresh.
                    let (_, recovered) = fx.admit_one_action(ONE_ACTION_KEY).unwrap();
                    assert!(!recovered, "{ctx}");
                }
                _ => {
                    assert_eq!(code, flowd_authority::Code::Unavailable, "{ctx}: {message}");
                    assert_eq!(admissions_on_disk(&fx.dir).len(), 1, "{ctx}");
                }
            }
            fx.crash();
            reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(admissions_on_disk(&fx.dir).len(), 1, "{ctx}");
            let (code, _) = fx.admit_one_action("second-key").unwrap_err();
            assert_eq!(code, flowd_authority::Code::PermissionDenied, "{ctx}");
        }
        Boundary::AdmissionOperation => {
            arm_fault(point, kind);
            let (op, _) = fx
                .admit_run(RUN_KEY)
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            tripped(point, kind);
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.operations[&op.to_string()].0,
                OperationStatus::Reconciling
            );
        }
        Boundary::OperationLifecycle => {
            let (op, _) = fx.admit_run(RUN_KEY).unwrap();
            arm_fault(point, kind);
            let err = fx
                .store()
                .transition_operation_status(&op, OperationStatus::Running)
                .expect_err(&ctx);
            tripped(point, kind);
            assert!(is_io(&err), "{ctx}: {err}");
            if kind == FaultKind::DiskFull {
                assert!(is_enospc(&err.to_string()), "{ctx}: {err}");
            }
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.operations[&op.to_string()].0,
                OperationStatus::Reconciling
            );
        }
        Boundary::RecoveredOperation => {
            arm_fault(FaultPoint::AdmissionRecordAfter, FaultKind::Crash);
            let _ = fx.admit_one_action(ONE_ACTION_KEY);
            tripped(FaultPoint::AdmissionRecordAfter, FaultKind::Crash);
            fx.crash();
            arm_fault(point, kind);
            let err = fx.try_reopen().expect_err(&ctx);
            tripped(point, kind);
            assert!(is_io(&err), "{ctx}: {err}");
            reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
        }
        Boundary::SessionRecord => {
            arm_fault(point, kind);
            let (code, message) = fx.revoke_child().expect_err(&ctx);
            tripped(point, kind);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}: {message}");
            assert_eq!(fx.generation(), floor, "{ctx}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            // ENOSPC renamed nothing; a sync failure left the file in place.
            let revoked = snap.sessions[&fx.child_session].0.is_some();
            assert_eq!(revoked, kind == FaultKind::DirectorySync, "{ctx}");
        }
        Boundary::PolicyGeneration => {
            arm_fault(point, kind);
            let (code, _) = fx.revoke_child().expect_err(&ctx);
            tripped(point, kind);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(snap.generation, floor + 1, "{ctx}");
        }
        Boundary::RecoveryMarker => {
            if kind == FaultKind::DirectorySync {
                return None;
            }
            arm_fault(point, kind);
            let record = ambiguous_commit(&fx, &ctx);
            assert!(!fx.dir.join(RECOVERY_MARKER_FILE).exists(), "{ctx}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            assert_eq!(
                snap.lookups[&(fx.child_session.clone(), ONE_ACTION_KEY.to_string())],
                Some(record.operation_id)
            );
        }
        Boundary::RecoveryMarkerRemoval => return None,
        Boundary::AuditAppend => {
            if kind == FaultKind::DirectorySync {
                return None;
            }
            arm_fault(point, kind);
            // Bootstrap-class mutations surface the audit failure.
            let (code, message) = fx
                .store()
                .enroll_controller(
                    &fx.operator_token,
                    "ctl-1",
                    vec!["operation.read".to_string()],
                    None,
                    SessionConstraints::default(),
                    false,
                    600,
                    600,
                )
                .map(|_| ())
                .map_err(|s| (s.code(), s.message().to_string()))
                .expect_err(&ctx);
            tripped(point, kind);
            assert_eq!(code, flowd_authority::Code::Internal, "{ctx}: {message}");
            assert!(is_enospc(&message), "{ctx}: {message}");
            fx.crash();
            let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, &ctx);
            // Session and generation were already durable: the enrolment
            // survives the restart even though the caller saw an error.
            assert!(snap.sessions.contains_key("ctl-1"), "{ctx}");
            assert_eq!(snap.generation, floor + 1, "{ctx}");
        }
    }
    Some(())
}

#[test]
fn disk_full_at_every_data_write() {
    let mut exercised = Vec::new();
    for b in Boundary::ALL {
        if write_fault_at(*b, FaultKind::DiskFull).is_some() {
            exercised.push(*b);
        }
    }
    assert_eq!(
        exercised,
        vec![
            Boundary::AdmissionRecord,
            Boundary::AdmissionOperation,
            Boundary::OperationLifecycle,
            Boundary::RecoveredOperation,
            Boundary::SessionRecord,
            Boundary::PolicyGeneration,
            Boundary::RecoveryMarker,
            Boundary::AuditAppend,
        ]
    );
}

#[test]
fn failed_directory_sync_at_every_atomic_write() {
    let mut exercised = Vec::new();
    for b in Boundary::ALL {
        if write_fault_at(*b, FaultKind::DirectorySync).is_some() {
            exercised.push(*b);
        }
    }
    assert_eq!(
        exercised,
        vec![
            Boundary::AdmissionRecord,
            Boundary::AdmissionOperation,
            Boundary::OperationLifecycle,
            Boundary::RecoveredOperation,
            Boundary::SessionRecord,
            Boundary::PolicyGeneration,
        ]
    );
}

#[test]
fn enospc_is_reported_as_the_os_error() {
    let err = std::io::Error::from_raw_os_error(ENOSPC);
    assert_eq!(err.raw_os_error(), Some(28));
}

// =============================================================================
// Malformed durable records: one truncated file per record family
// =============================================================================

fn truncate(path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    assert!(bytes.len() > 4, "{} too small to truncate", path.display());
    std::fs::write(path, &bytes[..bytes.len() / 2]).unwrap();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).is_err(),
        "{} still parses after truncation",
        path.display()
    );
}

/// A store with one one-action admission and one run, both live.
fn populated(dir: &Path) -> (Fixture, OperationId, OperationId) {
    let fx = Fixture::new(dir);
    let (one_action, _) = fx.admit_one_action(ONE_ACTION_KEY).unwrap();
    let (run, _) = fx.admit_run(RUN_KEY).unwrap();
    (fx, one_action, run)
}

#[test]
fn truncated_admission_record_is_not_indexed_and_does_not_duplicate() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut fx, one_action, run) = populated(tmp.path());
    let floor = fx.generation();
    fx.crash();
    truncate(&fx.dir.join("admissions").join(format!("{one_action}.json")));

    let snap = reopen_and_verify(&mut fx, floor, Pairing::Relaxed, "truncated admission");
    // The intact admission is indexed; the broken one is not.
    assert_eq!(
        snap.lookups[&(fx.operator_session.clone(), RUN_KEY.to_string())],
        Some(run)
    );
    assert!(fx
        .store()
        .lookup_request(&fx.child_session, ONE_ACTION_KEY)
        .is_err());
    // Its operation file is still loaded and reconciled, never re-admitted
    // under the same key by this harness's own retry, and the one-action
    // credential is no longer marked consumed by anything.
    assert_eq!(
        snap.operations[&one_action.to_string()].0,
        OperationStatus::Reconciling
    );
    let one_action_claims = admissions_on_disk(&fx.dir)
        .iter()
        .filter(|r| r.consumed_one_action.is_some())
        .count();
    assert_eq!(one_action_claims, 0);
}

#[test]
fn truncated_operation_record_is_repaired_from_its_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut fx, _, run) = populated(tmp.path());
    fx.store()
        .transition_operation_status(&run, OperationStatus::Running)
        .unwrap();
    let floor = fx.generation();
    fx.crash();
    truncate(&operation_path(&fx.dir, &run));

    let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, "truncated operation");
    // Rebuilt from the admission as Accepted, then reconciled on open.
    assert_eq!(
        snap.operations[&run.to_string()].0,
        OperationStatus::Reconciling
    );
    assert!(
        snap.operations[&run.to_string()].1,
        "capacity re-reserved from the admission"
    );
    let (again, recovered) = fx.admit_run(RUN_KEY).unwrap();
    assert!(recovered && again == run);
}

#[test]
fn truncated_session_record_refuses_its_live_admissions() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut fx, one_action, run) = populated(tmp.path());
    let floor = fx.generation();
    fx.crash();
    truncate(
        &fx.dir
            .join("sessions")
            .join(format!("{}.json", fx.child_session)),
    );

    let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, "truncated session");
    assert!(fx.store().get_session(&fx.child_session).unwrap().is_none());
    // The admission whose session vanished is refused and holds no slot;
    // the operator's run is untouched.
    assert_eq!(
        snap.operations[&one_action.to_string()].0,
        OperationStatus::Refused
    );
    assert_eq!(
        snap.operations[&run.to_string()].0,
        OperationStatus::Reconciling
    );
    let (code, _) = fx.admit_one_action("after-loss").unwrap_err();
    assert_eq!(code, flowd_authority::Code::Unauthenticated);
}

#[test]
fn truncated_policy_generation_floors_from_session_revocations() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut fx, _, _) = populated(tmp.path());
    fx.revoke_child().unwrap();
    let floor = fx.generation();
    fx.crash();
    truncate(&fx.dir.join(POLICY_GENERATION_FILE));

    let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, "truncated policy");
    // The revoked child carries the latest generation, so nothing is lost.
    assert_eq!(snap.generation, floor);
}

#[test]
fn truncated_recovery_marker_refuses_to_open_until_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut fx = Fixture::new(tmp.path());
    let floor = fx.generation();
    let record = ambiguous_commit(&fx, "truncated marker");
    fx.crash();
    truncate(&fx.dir.join(RECOVERY_MARKER_FILE));

    let err = fx
        .try_reopen()
        .expect_err("malformed marker refuses to open");
    assert!(
        matches!(err, DurableError::RecoveryMarkerMalformed { .. }),
        "{err}"
    );
    assert!(
        fx.dir.join(RECOVERY_MARKER_FILE).exists(),
        "marker kept for a human"
    );

    // The marker body is lost, but it is still well formed as a marker once
    // the operator rewrites it, or simply removes it: either way the
    // surviving record is committed exactly once.
    let marker = RecoveryMarker {
        record_path: fx
            .dir
            .join("admissions")
            .join(format!("{}.json", record.operation_id))
            .display()
            .to_string(),
        error: "rewritten by operator".to_string(),
        entered_at: 0,
    };
    std::fs::write(
        fx.dir.join(RECOVERY_MARKER_FILE),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, "rewritten marker");
    assert_eq!(
        snap.lookups[&(fx.child_session.clone(), ONE_ACTION_KEY.to_string())],
        Some(record.operation_id)
    );
}

// =============================================================================
// Stale lock file from a dead process
// =============================================================================

#[test]
fn stale_lock_file_from_a_dead_process_does_not_block_open() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut fx, _, run) = populated(tmp.path());
    let floor = fx.generation();
    fx.crash();
    // A dead process leaves its lock file (with whatever it wrote) and a
    // half-written temp file behind; the kernel already released the flock.
    std::fs::write(fx.dir.join(STORE_LOCK_FILE), b"pid 4242\n").unwrap();
    let leftover = fx
        .dir
        .join("operations")
        .join(format!("{run}.json.tmp.4242_7"));
    std::fs::write(&leftover, b"{\"partial\":").unwrap();

    let snap = reopen_and_verify(&mut fx, floor, Pairing::Strict, "stale lock");
    assert!(!leftover.exists(), "temp file swept on open");
    assert_eq!(
        snap.operations[&run.to_string()].0,
        OperationStatus::Reconciling
    );
    // The reopened store holds the lock again: a second opener is refused.
    match DurableStore::open(&fx.dir, "second", DurableConfig::default()) {
        Err(DurableError::StoreLocked { .. }) => {}
        other => panic!("second opener must be refused, got {other:?}"),
    }
}
