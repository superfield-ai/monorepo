//! Recovery-required mode for an ambiguous admission commit.
//!
//! `write_atomic` is: temp file, fsync, rename, parent-directory sync. If the
//! rename succeeds and the directory sync fails, the admission record is in
//! place but may not survive a crash. Neither "committed" nor "not committed"
//! can be reported truthfully, and retrying could re-admit the same intent
//! while the first record still exists.
//!
//! The store therefore stops admitting:
//!
//! - A marker file `<storage_dir>/recovery-required.json` names the ambiguous
//!   record and the error. It is written best-effort: its own failure is
//!   logged, never fatal.
//! - An in-memory flag, set under the admission write lock, refuses every
//!   later admission (same key, any other key) with
//!   [`DurableError::RecoveryRequired`]. Read-only queries keep working.
//!
//! On the next `open()`, [`reconcile_on_open`] resolves the marker before any
//! traffic is accepted: a present, parseable record is treated as committed
//! (its directory entry is synced, indexes rebuild from it as usual); an
//! absent record means the admission never happened. Either way the marker is
//! removed. A marker that cannot be interpreted refuses to open the store so
//! a human can look.

use super::admission::{admissions_dir, AdmissionRecord};
use super::{fault_check, guarded_write, Boundary, DurableError, DurableStoreInner};
use forge_flowd_protocol::OperationId;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Name of the recovery marker inside the storage directory.
pub const RECOVERY_MARKER_FILE: &str = "recovery-required.json";

/// Persisted description of an ambiguous commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryMarker {
    /// Absolute path of the admission record whose commit is ambiguous.
    pub record_path: String,
    /// The error returned by the post-rename directory sync.
    pub error: String,
    /// Unix seconds when recovery was entered.
    pub entered_at: u64,
}

/// In-memory recovery state held by the store while it refuses admissions.
#[derive(Debug, Clone)]
pub struct RecoveryState {
    pub record_path: PathBuf,
    pub reason: String,
}

/// Path of the recovery marker for `storage_dir`.
pub fn marker_path(storage_dir: &Path) -> PathBuf {
    storage_dir.join(RECOVERY_MARKER_FILE)
}

/// How a marker was resolved on open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryResolution {
    /// No marker: nothing to do.
    NotRequired,
    /// The named record exists and parses: the admission is committed.
    Committed(OperationId),
    /// The named record is absent: the admission never committed.
    NotCommitted(PathBuf),
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Enter recovery-required mode for `record_path`. Must be called under the
/// admission write lock. Returns the error to hand back to the caller.
pub(super) fn enter_locked(
    inner: &mut DurableStoreInner,
    storage_dir: &Path,
    record_path: &Path,
    reason: &str,
) -> DurableError {
    let state = RecoveryState {
        record_path: record_path.to_path_buf(),
        reason: reason.to_string(),
    };
    tracing::error!(
        record_path = %record_path.display(),
        error = %reason,
        "admission commit outcome ambiguous; entering recovery-required mode"
    );
    inner.recovery = Some(state.clone());

    let marker = RecoveryMarker {
        record_path: record_path.to_string_lossy().into_owned(),
        error: reason.to_string(),
        entered_at: now(),
    };
    if let Err(e) = write_marker(storage_dir, &marker) {
        tracing::error!(
            marker = %marker_path(storage_dir).display(),
            error = %e,
            "failed to persist recovery marker; in-memory recovery flag still set"
        );
    }

    DurableError::RecoveryRequired {
        record_path: state.record_path,
        reason: state.reason,
    }
}

/// Write the marker as directly as possible. The parent-directory sync is the
/// thing that just failed, so the marker uses a plain create + fsync and
/// attempts the directory sync separately as best effort.
fn write_marker(storage_dir: &Path, marker: &RecoveryMarker) -> std::io::Result<()> {
    use std::io::Write;
    let data = serde_json::to_vec_pretty(marker).map_err(std::io::Error::other)?;
    let path = marker_path(storage_dir);
    guarded_write(Boundary::RecoveryMarker, || {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        if let Ok(dir) = std::fs::File::open(storage_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    })
}

/// Why a replayed admission must not be published as live, if it must not.
///
/// Called during `open()` for every non-terminal admission record, after
/// sessions and the policy generation are loaded. An admission is stale
/// when its session or any ancestor has since been revoked, or when it
/// claims a generation at or past a revocation of its chain (which can only
/// come from a record written outside the mutation lock, so it is never
/// trusted).
pub(super) fn stale_admission_reason(
    inner: &DurableStoreInner,
    record: &AdmissionRecord,
) -> Option<String> {
    if record.policy_generation > inner.policy_generation {
        return Some(format!(
            "admission generation {} is ahead of the store generation {}",
            record.policy_generation, inner.policy_generation
        ));
    }
    let mut curr = inner.sessions.get(&record.session_id);
    if curr.is_none() {
        return Some(format!("session '{}' no longer exists", record.session_id));
    }
    while let Some(sess) = curr {
        if let Some(revoked_at) = sess.revoked_at {
            let gen = sess.revoked_generation.unwrap_or(inner.policy_generation);
            return Some(format!(
                "session '{}' revoked at {} (generation {}); admission checked at generation {}",
                sess.session_id, revoked_at, gen, record.policy_generation
            ));
        }
        curr = match &sess.parent_session_id {
            Some(pid) => match inner.sessions.get(pid) {
                Some(p) => Some(p),
                None => {
                    return Some(format!("ancestor session '{}' no longer exists", pid));
                }
            },
            None => None,
        };
    }
    None
}

/// Refuse the call if the store is in recovery-required mode.
pub(super) fn check_locked(inner: &DurableStoreInner) -> Result<(), DurableError> {
    match &inner.recovery {
        Some(state) => Err(DurableError::RecoveryRequired {
            record_path: state.record_path.clone(),
            reason: state.reason.clone(),
        }),
        None => Ok(()),
    }
}

fn malformed(storage_dir: &Path, reason: impl Into<String>) -> DurableError {
    DurableError::RecoveryMarkerMalformed {
        marker_path: marker_path(storage_dir),
        reason: reason.into(),
    }
}

/// Validate the record path named by a marker: it must be a `.json` file
/// directly inside this store's admissions directory, named by an operation
/// id. Returns the operation id.
fn validate_record_path(storage_dir: &Path, record_path: &Path) -> Result<OperationId, String> {
    let expected_dir = admissions_dir(storage_dir);
    let parent = record_path
        .parent()
        .ok_or_else(|| "record path has no parent directory".to_string())?;
    if parent != expected_dir {
        return Err(format!(
            "record path is outside the admissions directory {}",
            expected_dir.display()
        ));
    }
    if record_path.extension().and_then(|s| s.to_str()) != Some("json") {
        return Err("record path does not end in .json".to_string());
    }
    let stem = record_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "record file name is not valid UTF-8".to_string())?;
    stem.parse::<OperationId>()
        .map_err(|e| format!("record file name '{stem}' is not an operation id: {e}"))
}

/// Resolve a recovery marker left by a previous process. Called from
/// `init_at_path` before indexes are rebuilt, so a committed record is picked
/// up by the normal rebuild.
pub(super) fn reconcile_on_open(storage_dir: &Path) -> Result<RecoveryResolution, DurableError> {
    let marker_file = marker_path(storage_dir);
    let bytes = match std::fs::read(&marker_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RecoveryResolution::NotRequired)
        }
        Err(e) => return Err(DurableError::Io(e)),
    };
    let marker: RecoveryMarker = serde_json::from_slice(&bytes)
        .map_err(|e| malformed(storage_dir, format!("marker is not valid JSON: {e}")))?;
    let record_path = PathBuf::from(&marker.record_path);
    let op_id = validate_record_path(storage_dir, &record_path)
        .map_err(|reason| malformed(storage_dir, reason))?;

    let resolution = match std::fs::read(&record_path) {
        Ok(record_bytes) => {
            let record: AdmissionRecord = serde_json::from_slice(&record_bytes).map_err(|e| {
                malformed(
                    storage_dir,
                    format!(
                        "named record {} exists but does not parse: {e}",
                        record_path.display()
                    ),
                )
            })?;
            if record.operation_id != op_id {
                return Err(malformed(
                    storage_dir,
                    format!(
                        "named record {} holds operation {} instead of {}",
                        record_path.display(),
                        record.operation_id,
                        op_id
                    ),
                ));
            }
            // The record survived. Make its directory entry durable now so
            // the commit is no longer ambiguous.
            let dir = std::fs::File::open(admissions_dir(storage_dir)).map_err(DurableError::Io)?;
            dir.sync_all().map_err(DurableError::Io)?;
            tracing::warn!(
                operation_id = %op_id,
                record_path = %record_path.display(),
                original_error = %marker.error,
                "recovery: ambiguous admission record is present; treating it as committed"
            );
            RecoveryResolution::Committed(op_id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                operation_id = %op_id,
                record_path = %record_path.display(),
                original_error = %marker.error,
                "recovery: ambiguous admission record is absent; the admission did not commit"
            );
            RecoveryResolution::NotCommitted(record_path)
        }
        Err(e) => return Err(DurableError::Io(e)),
    };

    fault_check(Boundary::RecoveryMarkerRemoval.before()).map_err(DurableError::Io)?;
    std::fs::remove_file(&marker_file).map_err(DurableError::Io)?;
    if let Ok(dir) = std::fs::File::open(storage_dir) {
        dir.sync_all().map_err(DurableError::Io)?;
    }
    fault_check(Boundary::RecoveryMarkerRemoval.after()).map_err(DurableError::Io)?;
    tracing::info!(
        marker = %marker_file.display(),
        resolution = ?resolution,
        "recovery marker resolved and removed"
    );
    Ok(resolution)
}
