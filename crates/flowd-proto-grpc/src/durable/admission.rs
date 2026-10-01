//! Canonical admission record: the single durable commit point of operation
//! admission.
//!
//! Admission used to write three independent files (operation record,
//! idempotency mapping, consumed one-action session). Atomic replacement of
//! each file does not make the group atomic, so a crash between them left a
//! partial admission. Now exactly one file is the commit point:
//! `<storage_dir>/admissions/<operation_id>.json`, written once with
//! `write_atomic` under the admission write lock. Everything else is a derived
//! index rebuilt from committed admission records on `open()`:
//!
//! - the idempotency table `(session_id, key) -> operation`,
//! - the one-action consumption set (`consumed_operation_id` on sessions),
//! - capacity/reservation state (`capacity_reserved` on operation records).
//!
//! Operation-record decision: the legacy `operations/<id>.json` file is kept
//! as a separate derived write issued after the commit point rather than
//! folded into the admission record. It is a mutable lifecycle document
//! (status, events, result, lease) that is rewritten many times, while the
//! admission record is immutable evidence of the admission decision. The
//! admission record carries everything needed to recreate the initial
//! operation record (spec, project, reservation), so if the process dies after
//! the commit point but before the operation file lands, `open()` repairs the
//! missing operation file from the admission record before crash
//! reconciliation runs.
//!
//! Backward compatibility: legacy `idempotency/*.json` files and sessions with
//! a persisted `consumed_operation_id` are still read during the rebuild, so
//! stores written by the previous layout open and answer identically.

use super::{
    write_atomic, write_atomic_staged, AtomicWriteError, DurableConfig, DurableError,
    DurableStoreInner, StoredIdempotencyRecord, StoredOperationRecord,
};
use forge_flowd_protocol::{EventKind, OperationEvent, OperationId, OperationStatus};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tonic::Status;

/// Current on-disk format version of [`AdmissionRecord`].
pub const ADMISSION_FORMAT_VERSION: u32 = 1;

/// Name of the admissions directory inside the storage directory.
pub const ADMISSIONS_DIR: &str = "admissions";

/// Reference to the one-action credential consumed by an admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumedOneAction {
    /// Session that held the one-action binding.
    pub session_id: String,
    /// Canonical request digest the binding was bound to.
    pub canonical_request_digest: String,
}

/// Resources reserved by an admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedResources {
    /// One execution slot (runs).
    pub capacity_slot: bool,
    /// One control slot (non-run operations).
    pub control_slot: bool,
}

/// The canonical, immutable admission record. Its atomic write is the commit
/// point of operation admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    pub format_version: u32,
    pub operation_id: OperationId,
    /// Attempt number within the operation (first admission is attempt 1).
    pub attempt: u32,
    pub installation: String,
    pub session_id: String,
    pub idempotency_key: String,
    pub method: String,
    pub canonical_intent_digest: String,
    pub project_id: Option<String>,
    pub request_spec_json: String,
    pub consumed_one_action: Option<ConsumedOneAction>,
    pub policy_generation: u64,
    pub reserved: ReservedResources,
    /// Deterministic runtime name, when known at admission time.
    pub runtime_name: Option<String>,
    /// Absolute wall-clock deadline (unix seconds) after which the operation
    /// may no longer run.
    pub absolute_deadline: u64,
    /// Retention horizon for idempotent replay before the operation completes.
    pub retention_until: u64,
    pub admitted_at: u64,
}

/// Directory holding canonical admission records.
pub fn admissions_dir(storage_dir: &Path) -> PathBuf {
    storage_dir.join(ADMISSIONS_DIR)
}

impl AdmissionRecord {
    /// On-disk path of this record.
    pub fn path(&self, storage_dir: &Path) -> PathBuf {
        admissions_dir(storage_dir).join(format!("{}.json", self.operation_id))
    }

    /// Write this record atomically. This is the admission commit point.
    ///
    /// A failure with `renamed == false` committed nothing. A failure with
    /// `renamed == true` is ambiguous: the record is in place but its
    /// directory entry was not synced, so the caller must enter recovery
    /// (see `recovery`).
    pub fn commit(&self, storage_dir: &Path) -> Result<(), AtomicWriteError> {
        let data = serde_json::to_vec_pretty(self).map_err(|e| AtomicWriteError {
            renamed: false,
            source: std::io::Error::other(format!("serialization failed: {e}")),
        })?;
        write_atomic_staged(&self.path(storage_dir), &data)
    }

    /// Derived idempotency index entry, taking terminal state from the
    /// operation record when it exists.
    pub fn to_idempotency_entry(
        &self,
        op: Option<&StoredOperationRecord>,
        config: &DurableConfig,
    ) -> StoredIdempotencyRecord {
        let (completed_at, retention_until) = match op {
            Some(op) if op.status.is_terminal() => {
                let finished = op.finished_at.unwrap_or(op.last_updated_at);
                (Some(finished), finished + config.result_retention_seconds)
            }
            _ => (None, self.retention_until),
        };
        StoredIdempotencyRecord {
            installation: self.installation.clone(),
            session_id: self.session_id.clone(),
            idempotency_key: self.idempotency_key.clone(),
            method: self.method.clone(),
            canonical_intent_digest: self.canonical_intent_digest.clone(),
            operation_id: self.operation_id,
            created_at: self.admitted_at,
            completed_at,
            retention_until,
        }
    }

    /// The initial (Accepted) operation record derived from this admission.
    pub fn to_initial_operation_record(&self) -> StoredOperationRecord {
        StoredOperationRecord {
            operation_id: self.operation_id,
            session_id: self.session_id.clone(),
            method: self.method.clone(),
            project_id: self.project_id.clone(),
            canonical_intent_digest: self.canonical_intent_digest.clone(),
            request_spec_json: self.request_spec_json.clone(),
            status: OperationStatus::Accepted,
            result: None,
            events: vec![OperationEvent {
                sequence: 1,
                timestamp: self.admitted_at,
                kind: EventKind::StateChange,
                payload: serde_json::json!({ "state": "accepted" }),
            }],
            created_at: self.admitted_at,
            started_at: None,
            finished_at: None,
            last_updated_at: self.admitted_at,
            execution_lease_until: None,
            capacity_reserved: self.reserved.capacity_slot,
            control_reserved: self.reserved.control_slot,
        }
    }
}

/// Publish a committed admission record into every in-memory index. Called
/// under the admission write lock, after the record is on disk.
pub(super) fn publish_locked(
    inner: &mut DurableStoreInner,
    record: &AdmissionRecord,
    op_record: StoredOperationRecord,
    config: &DurableConfig,
) {
    let idemp = record.to_idempotency_entry(Some(&op_record), config);
    inner.operations.insert(record.operation_id, op_record);
    inner.idempotency.insert(
        (record.session_id.clone(), record.idempotency_key.clone()),
        idemp,
    );
    if let Some(consumed) = &record.consumed_one_action {
        if let Some(sess) = inner.sessions.get_mut(&consumed.session_id) {
            if let Some(oa) = sess.one_action.as_mut() {
                if oa.consumed_operation_id.is_none() {
                    oa.consumed_operation_id = Some(record.operation_id);
                }
            }
        }
    }
}

/// Load one committed admission record from disk, if it exists.
pub(super) fn load(
    storage_dir: &Path,
    op_id: &OperationId,
) -> Result<Option<AdmissionRecord>, DurableError> {
    let path = admissions_dir(storage_dir).join(format!("{}.json", op_id));
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| DurableError::Serialization(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DurableError::Io(e)),
    }
}

fn read_json_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<T> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(v) = serde_json::from_slice::<T>(&bytes) {
                    out.push(v);
                }
            }
        }
    }
    out
}

/// Rebuild the derived indexes from committed admission records plus any
/// legacy idempotency files. Sessions and operation records must already be
/// loaded into `inner`. Missing operation files are repaired from their
/// admission record.
pub(super) fn rebuild_indexes(
    storage_dir: &Path,
    inner: &mut DurableStoreInner,
    config: &DurableConfig,
) -> Result<(), DurableError> {
    let ops_dir = storage_dir.join("operations");

    for record in read_json_dir::<AdmissionRecord>(&admissions_dir(storage_dir)) {
        if record.format_version > ADMISSION_FORMAT_VERSION {
            tracing::warn!(
                operation_id = %record.operation_id,
                format_version = record.format_version,
                "skipping admission record with unsupported format version"
            );
            continue;
        }
        let mut op_record = match inner.operations.get(&record.operation_id) {
            Some(op) => op.clone(),
            None => {
                // Crash after the commit point and before the derived
                // operation write: repair from the admission record.
                record.to_initial_operation_record()
            }
        };
        // Re-validate a replayed admission against the current policy
        // generation before any index publishes it as live. A session (or
        // ancestor) revoked after the admission's checks ran turns the
        // operation into a refused one; nothing may be scheduled for it.
        let mut rewrite = !inner.operations.contains_key(&record.operation_id);
        if !op_record.status.is_terminal() {
            if let Some(reason) = super::recovery::stale_admission_reason(inner, &record) {
                tracing::warn!(
                    operation_id = %record.operation_id,
                    admitted_generation = record.policy_generation,
                    current_generation = inner.policy_generation,
                    reason = %reason,
                    "recovered admission superseded by a later revocation; refusing it"
                );
                refuse_recovered(&mut op_record, &reason, inner.policy_generation);
                rewrite = true;
            }
        }
        if rewrite {
            let data = serde_json::to_vec_pretty(&op_record)
                .map_err(|e| DurableError::Serialization(e.to_string()))?;
            write_atomic(
                &ops_dir.join(format!("{}.json", record.operation_id)),
                &data,
            )?;
        }
        publish_locked(inner, &record, op_record, config);
    }

    // Legacy layout: idempotency files written before the canonical record
    // existed. They only fill keys no admission record claims.
    for legacy in read_json_dir::<StoredIdempotencyRecord>(&storage_dir.join("idempotency")) {
        let key = (legacy.session_id.clone(), legacy.idempotency_key.clone());
        if inner.idempotency.contains_key(&key) {
            continue;
        }
        let mut entry = legacy;
        if let Some(op) = inner.operations.get(&entry.operation_id) {
            if op.status.is_terminal() && entry.completed_at.is_none() {
                let finished = op.finished_at.unwrap_or(op.last_updated_at);
                entry.completed_at = Some(finished);
                entry.retention_until = finished + config.result_retention_seconds;
            }
        }
        inner.idempotency.insert(key, entry);
    }

    Ok(())
}

/// Turn a replayed, superseded admission into a refused operation that holds
/// no reservation.
fn refuse_recovered(op: &mut StoredOperationRecord, reason: &str, generation: u64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(op.last_updated_at);
    let previous = op.status;
    op.status = OperationStatus::Refused;
    op.capacity_reserved = false;
    op.control_reserved = false;
    op.finished_at = Some(now);
    op.last_updated_at = now;
    let next_seq = op.events.len() as u64 + 1;
    op.events.push(OperationEvent {
        sequence: next_seq,
        timestamp: now,
        kind: EventKind::StateChange,
        payload: serde_json::json!({
            "state": "refused",
            "reason": "stale_admission_on_recovery",
            "detail": reason,
            "policy_generation": generation,
            "previous_status": previous.as_str(),
        }),
    });
}

/// Where a simulated crash interrupts `admit_operation`. Test hook only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionCrashPoint {
    /// Return before the canonical admission record is written.
    BeforeCommit,
    /// Return after the canonical record is on disk and before any in-memory
    /// index or derived file is touched.
    AfterCommit,
}

thread_local! {
    static CRASH_POINT: std::cell::Cell<Option<AdmissionCrashPoint>> =
        const { std::cell::Cell::new(None) };
}

/// Test hook: make the next admissions on the current thread fail at the
/// given point, as if the process had crashed there. Production code never
/// sets this.
pub fn set_admission_crash_point(point: Option<AdmissionCrashPoint>) {
    CRASH_POINT.with(|c| c.set(point));
}

pub(super) fn crash_check(point: AdmissionCrashPoint) -> Result<(), Status> {
    if CRASH_POINT.with(|c| c.get()) == Some(point) {
        return Err(Status::internal(format!(
            "simulated crash at admission {:?}",
            point
        )));
    }
    Ok(())
}
