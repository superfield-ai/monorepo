//! Kubelet-style atomic file-per-object checkpointing store, sessions,
//! and state machine for flowd v2.
//!
//! Enforces:
//! - Pure Rust: ZERO SQLite / C dependencies.
//! - Atomic file-per-object checkpointing with fsync and directory sync.
//! - Directory Layout:
//!   - Admissions (commit point): `<storage_dir>/admissions/<operation_id>.json`
//!   - Operations (derived lifecycle): `<storage_dir>/operations/<operation_id>.json`
//!   - Idempotency (legacy, read-only): `<storage_dir>/idempotency/<session_id>__<key>.json`
//!   - Sessions: `<storage_dir>/sessions/<session_id>.json`
//!   - Audit log: `<log_dir>/audit.jsonl` (or `<storage_dir>/audit.jsonl`)
//! - One canonical admission record per operation (see `admission`); the
//!   idempotency table, one-action consumption set and reservation state are
//!   indexes rebuilt from committed records on open.
//! - Startup sweep of leftover `*.tmp.*` files.
//! - Crash reconciliation: Accepted/Running/Cancelling -> Reconciling with retained reservations.
//! - Strict state machine transitions per docs/flowd-transports.md §8.2.
//! - Idempotency recovery before precondition / one-action re-evaluation.
//! - One-action delegations atomically consumed on operation admission.
//! - Terminal-state capacity reservation (disk full refuses new admissions, allows terminal writes).
//! - Monotonic event sequence numbers with retention gap reporting.
//! - Detach semantics: Losing a client watch does NOT terminate admitted operations.
//! - JSONL audit log projection from committed records without credentials.

pub mod admission;
pub mod attempts;
pub mod policy;
pub mod pushes;
pub mod recovery;
pub mod sessions;
pub mod types;
pub mod validate;
pub use admission::{AdmissionRecord, ConsumedOneAction, ReservedResources};
pub use policy::{INITIAL_POLICY_GENERATION, POLICY_GENERATION_FILE};
pub use recovery::{RecoveryMarker, RecoveryResolution, RECOVERY_MARKER_FILE};
pub use types::*;
pub use validate::{Refusal, RequestPolicy, RunRequest, ValidatedRequest};

use crate::status::Status;
use forge_flowd_protocol::{
    CancelResult, CancellationResult, EventKind, OperationEvent, OperationId, OperationResult,
    OperationState, OperationStatus,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// In-memory state of DurableStore.
#[derive(Default)]
struct DurableStoreInner {
    operations: HashMap<OperationId, StoredOperationRecord>,
    idempotency: HashMap<(String, String), StoredIdempotencyRecord>,
    sessions: HashMap<String, StoredSession>,
    audit_records: Vec<AuditRecord>,
    /// Set when an admission commit's outcome is ambiguous; refuses every
    /// admission until the store is reopened and reconciled.
    recovery: Option<recovery::RecoveryState>,
    /// Current policy generation. Lives inside the mutation lock so a
    /// revocation (which advances it) and an admission (which records it)
    /// can never interleave. See `policy`.
    policy_generation: u64,
    /// What the authority resolved from policy for request validation
    /// (`validate`). Lives inside the mutation lock so a policy change and an
    /// admission can never interleave.
    request_policy: validate::RequestPolicy,
}

/// What one [`DurableStore::sweep_expired_results`] pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetentionSweep {
    /// Completed operations removed, with their admission and idempotency
    /// records.
    pub removed: Vec<OperationId>,
    /// Expired index entries left in place because their operation was
    /// still non-terminal.
    pub skipped_live: usize,
}

/// Atomic File-per-Object Checkpointing Store for flowd v2.
#[derive(Clone)]
pub struct DurableStore {
    inner: Arc<std::sync::RwLock<DurableStoreInner>>,
    installation: String,
    storage_dir: PathBuf,
    audit_path: PathBuf,
    config: DurableConfig,
    event_senders:
        Arc<std::sync::RwLock<HashMap<String, tokio::sync::broadcast::Sender<OperationEvent>>>>,
    last_seen_wall_clock: Arc<AtomicU64>,
    clock_jump_detected: Arc<AtomicBool>,
    /// Exclusive `flock` on `<storage_dir>/store.lock`, held for the lifetime
    /// of the store (all clones). The kernel drops it when the last handle
    /// closes, so a crashed process never leaves a blocking stale lock.
    _lifetime_lock: Arc<std::fs::File>,
    _temp_dir: Option<Arc<tempfile::TempDir>>,
}

/// Name of the lifetime lock file inside the storage directory.
pub const STORE_LOCK_FILE: &str = "store.lock";

/// Take the exclusive lifetime lock for `storage_dir`, failing fast if another
/// live process already holds it.
fn acquire_lifetime_lock(storage_dir: &Path) -> Result<std::fs::File, DurableError> {
    let lock_path = storage_dir.join(STORE_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(DurableError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(DurableError::StoreLocked { path: lock_path })
        }
        Err(std::fs::TryLockError::Error(e)) => Err(DurableError::Io(e)),
    }
}

impl std::fmt::Debug for DurableStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableStore")
            .field("installation", &self.installation)
            .field("storage_dir", &self.storage_dir)
            .finish()
    }
}

impl DurableStore {
    /// Open an existing storage directory. Refuses to silently recreate if missing.
    pub fn open(
        path: impl AsRef<Path>,
        installation: &str,
        config: DurableConfig,
    ) -> Result<Self, DurableError> {
        let p = path.as_ref().to_path_buf();
        if !p.exists() {
            return Err(DurableError::MissingDatabase(format!(
                "storage directory '{}' does not exist; refusing to silently recreate empty store",
                p.display()
            )));
        }

        let store = Self::init_at_path(&p, installation, config, None)?;
        store.reconcile_crash_recovery()?;
        Ok(store)
    }

    /// Create or open a storage directory.
    pub fn create_or_open(
        path: impl AsRef<Path>,
        installation: &str,
        config: DurableConfig,
    ) -> Result<Self, DurableError> {
        let p = path.as_ref().to_path_buf();
        std::fs::create_dir_all(&p).map_err(DurableError::Io)?;

        let store = Self::init_at_path(&p, installation, config, None)?;
        store.reconcile_crash_recovery()?;
        Ok(store)
    }

    /// Open an isolated in-memory store (backed by a temporary directory).
    pub fn new_in_memory(installation: &str, config: DurableConfig) -> Result<Self, DurableError> {
        let temp = tempfile::tempdir().map_err(DurableError::Io)?;
        let p = temp.path().to_path_buf();
        let store = Self::init_at_path(&p, installation, config, Some(Arc::new(temp)))?;
        store.reconcile_crash_recovery()?;
        Ok(store)
    }

    fn init_at_path(
        storage_dir: &Path,
        installation: &str,
        config: DurableConfig,
        temp_dir: Option<Arc<tempfile::TempDir>>,
    ) -> Result<Self, DurableError> {
        let ops_dir = storage_dir.join("operations");
        let idemp_dir = storage_dir.join("idempotency");
        let sess_dir = storage_dir.join("sessions");
        let audit_path = storage_dir.join("audit.jsonl");

        std::fs::create_dir_all(admission::admissions_dir(storage_dir))
            .map_err(DurableError::Io)?;
        std::fs::create_dir_all(&ops_dir).map_err(DurableError::Io)?;
        // Legacy directory: still created so older tooling and the temp-file
        // sweep keep working; nothing new is written here.
        std::fs::create_dir_all(&idemp_dir).map_err(DurableError::Io)?;
        std::fs::create_dir_all(&sess_dir).map_err(DurableError::Io)?;

        // Exclude any second live process on this store before touching state.
        let lifetime_lock = acquire_lifetime_lock(storage_dir)?;

        // Startup sweep of dangling *.tmp.* files across all storage directories
        let _ = sweep_temp_files(storage_dir);

        // Resolve any ambiguous commit left by the previous process before
        // indexes are rebuilt, so a surviving record is picked up as committed.
        recovery::reconcile_on_open(storage_dir)?;

        let mut inner = DurableStoreInner::default();

        // Load sessions
        if sess_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&sess_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                        if let Ok(bytes) = std::fs::read(&path) {
                            if let Ok(sess) = serde_json::from_slice::<StoredSession>(&bytes) {
                                inner.sessions.insert(sess.session_id.clone(), sess);
                            }
                        }
                    }
                }
            }
        }

        // Load operations
        if ops_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&ops_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                        if let Ok(bytes) = std::fs::read(&path) {
                            if let Ok(op) = serde_json::from_slice::<StoredOperationRecord>(&bytes)
                            {
                                inner.operations.insert(op.operation_id, op);
                            }
                        }
                    }
                }
            }
        }

        // The policy generation must be known before admissions are
        // replayed, so each one can be re-validated against it.
        inner.policy_generation = policy::floor_on_open(storage_dir, &inner);

        // Rebuild the derived indexes (idempotency, one-action consumption,
        // reservations) from committed admission records plus legacy files.
        // Admissions checked at a generation a later revocation superseded
        // are published as refused, never as live.
        admission::rebuild_indexes(storage_dir, &mut inner, &config)?;

        // Make the generation durable in its own file even when it was only
        // recoverable from session records.
        policy::persist(storage_dir, inner.policy_generation)?;

        // Load audit records from audit.jsonl if present
        if audit_path.exists() {
            if let Ok(file) = std::fs::File::open(&audit_path) {
                use std::io::{BufRead, BufReader};
                let reader = BufReader::new(file);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(rec) = serde_json::from_str::<AuditRecord>(&line) {
                        inner.audit_records.push(rec);
                    }
                }
            }
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Ok(Self {
            inner: Arc::new(std::sync::RwLock::new(inner)),
            installation: installation.to_string(),
            storage_dir: storage_dir.to_path_buf(),
            audit_path,
            config,
            event_senders: Arc::new(std::sync::RwLock::new(HashMap::new())),
            last_seen_wall_clock: Arc::new(AtomicU64::new(now)),
            clock_jump_detected: Arc::new(AtomicBool::new(false)),
            _lifetime_lock: Arc::new(lifetime_lock),
            _temp_dir: temp_dir,
        })
    }

    pub fn installation(&self) -> &str {
        &self.installation
    }

    /// Current policy generation. Must not be called while holding the
    /// store lock; locked code reads `inner.policy_generation` directly.
    pub fn policy_generation(&self) -> u64 {
        self.inner.read().unwrap().policy_generation
    }

    /// Load the canonical admission record for an operation from disk.
    pub fn get_admission_record(
        &self,
        op_id: &OperationId,
    ) -> Result<Option<AdmissionRecord>, DurableError> {
        admission::load(&self.storage_dir, op_id)
    }

    pub fn config(&self) -> &DurableConfig {
        &self.config
    }

    pub fn storage_dir(&self) -> &Path {
        &self.storage_dir
    }

    pub fn audit_path(&self) -> &Path {
        &self.audit_path
    }

    /// Check if storage space / capacity limit is exceeded.
    /// Returns error if full, except when allow_terminal is true.
    fn check_storage_capacity(&self, allow_terminal: bool) -> Result<(), DurableError> {
        if self.config.simulate_disk_full.load(Ordering::SeqCst) && !allow_terminal {
            return Err(DurableError::StorageFull(
                "durable storage full: simulated disk quota exceeded; refusing new admissions"
                    .to_string(),
            ));
        }

        let limit = self.config.max_storage_bytes.or(self.config.max_db_bytes);
        if let Some(max_bytes) = limit {
            if !allow_terminal {
                let current_size = dir_size(&self.storage_dir);
                if current_size >= max_bytes {
                    return Err(DurableError::StorageFull(format!(
                        "durable storage full: file size {} >= limit {}; refusing new effects (terminal capacity reserved)",
                        current_size, max_bytes
                    )));
                }
            }
        }

        if self.config.simulate_commit_failure.load(Ordering::SeqCst) && !allow_terminal {
            return Err(DurableError::CommitFailed(
                "transaction commit failed: simulated I/O fault".to_string(),
            ));
        }

        Ok(())
    }

    /// Append an audit line to disk and in-memory log.
    fn append_audit_locked(
        &self,
        inner: &mut DurableStoreInner,
        record: AuditRecord,
    ) -> Result<(), DurableError> {
        use std::io::Write;
        inner.audit_records.push(record.clone());

        if let Some(parent) = self.audit_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let line = serde_json::to_string(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        guarded_write(Boundary::AuditAppend, || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.audit_path)?;
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
            file.sync_all()
        })?;
        Ok(())
    }

    /// Check backward wall-clock jump.
    pub fn check_clock(&self, now: u64) -> Result<(), Status> {
        if self.clock_jump_detected.load(Ordering::SeqCst) {
            return Err(Status::unavailable(
                "backward wall-clock jump detected: refusing new admissions until time is trustworthy",
            ));
        }
        let last = self.last_seen_wall_clock.load(Ordering::SeqCst);
        if last > 0 && now + 1 < last {
            self.clock_jump_detected.store(true, Ordering::SeqCst);
            return Err(Status::unavailable(
                "backward wall-clock jump detected: refusing new admissions until time is trustworthy",
            ));
        }
        if now > last {
            self.last_seen_wall_clock.store(now, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn trigger_clock_jump_for_test(&self) {
        self.clock_jump_detected.store(true, Ordering::SeqCst);
    }

    pub fn reset_clock_jump(&self) {
        self.clock_jump_detected.store(false, Ordering::SeqCst);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.last_seen_wall_clock.store(now, Ordering::SeqCst);
    }

    // =========================================================================
    // Crash Reconciliation
    // =========================================================================

    /// Reconcile operations left in Accepted, Running, or Cancelling states after crash/restart.
    /// Per §8.2: Accepted/Running/Cancelling -> Reconciling. Reservations are retained!
    pub fn reconcile_crash_recovery(&self) -> Result<Vec<OperationId>, DurableError> {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut reconciled = Vec::new();
        let mut updates = Vec::new();

        for (op_id, record) in inner.operations.iter_mut() {
            if matches!(
                record.status,
                OperationStatus::Accepted | OperationStatus::Running | OperationStatus::Cancelling
            ) {
                let old_status = record.status;
                record.status = OperationStatus::Reconciling;
                record.last_updated_at = now;

                let next_seq = record.events.len() as u64 + 1;
                let payload = serde_json::json!({
                    "state": "reconciling",
                    "reason": "crash_recovery",
                    "previous_status": old_status.as_str()
                });

                record.events.push(OperationEvent {
                    sequence: next_seq,
                    timestamp: now,
                    kind: EventKind::StateChange,
                    payload,
                });

                updates.push((*op_id, record.clone()));
                reconciled.push(*op_id);
            }
        }

        let ops_dir = self.storage_dir.join("operations");
        for (op_id, record) in updates {
            let op_path = ops_dir.join(format!("{}.json", op_id));
            let data = serde_json::to_vec_pretty(&record)
                .map_err(|e| DurableError::Serialization(e.to_string()))?;
            write_atomic_at(Boundary::OperationLifecycle, &op_path, &data)?;

            let parent_id = inner
                .sessions
                .get(&record.session_id)
                .and_then(|s| s.parent_session_id.clone());

            let audit = AuditRecord {
                session_id: record.session_id.clone(),
                issuing_controller: parent_id,
                delegation_id: None,
                policy_version: inner.policy_generation,
                request_digest: record.canonical_intent_digest.clone(),
                peer_identity: None,
                executor: self.installation.clone(),
                operation_id: op_id.to_string(),
                method: record.method.clone(),
                outcome: "reconciling".to_string(),
                timestamp: now,
            };
            self.append_audit_locked(&mut inner, audit)?;
        }

        Ok(reconciled)
    }

    // =========================================================================
    // Transactional Operation Admission & Idempotency
    // =========================================================================

    /// Durably admit an operation with capacity reservation, idempotency check,
    /// and one-action binding consumption.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_operation(
        &self,
        token: &str,
        required_action: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
        method: &str,
        spec_json: &str,
        is_run: bool,
    ) -> Result<(OperationId, bool, String), Status> {
        let admitted = self.admit_operation_as_session(
            token,
            required_action,
            project_id,
            idempotency_key,
            canonical_request_digest,
            method,
            spec_json,
            is_run,
        )?;
        Ok((
            admitted.operation_id,
            admitted.recovered,
            admitted.session_id,
        ))
    }

    /// [`Self::admit_operation`], also returning the admitted session's uid
    /// and project binding (the v2 gate's policy and audit identity).
    #[allow(clippy::too_many_arguments)]
    pub fn admit_operation_as_session(
        &self,
        token: &str,
        required_action: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
        method: &str,
        spec_json: &str,
        is_run: bool,
    ) -> Result<AdmittedOperation, Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;

        // A single write lock covers live authorization, idempotency lookup,
        // one-action consumption, and the idempotency insert, so concurrent
        // admissions linearize.
        let mut inner = self.inner.write().unwrap();
        self.admit_locked(
            &mut inner,
            now,
            token,
            required_action,
            project_id,
            idempotency_key,
            canonical_request_digest,
            method,
            spec_json,
            is_run,
        )
    }

    /// Replace what the authority resolved from policy for request
    /// validation. Taken under the mutation lock, so no admission is checked
    /// against a half-applied policy.
    pub fn set_request_policy(&self, policy: validate::RequestPolicy) {
        self.inner.write().unwrap().request_policy = policy;
    }

    /// The current request validation policy.
    pub fn request_policy(&self) -> validate::RequestPolicy {
        self.inner.read().unwrap().request_policy.clone()
    }

    /// The authority's entry point for every run and step request: validate
    /// under the mutation lock, audit a refusal through the durable audit
    /// append (its failure is this call's failure), then admit under the
    /// same lock. A refusal is `PERMISSION_DENIED` naming the field.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_run_request(
        &self,
        token: &str,
        required_action: &str,
        idempotency_key: &str,
        canonical_request_digest: &str,
        method: &str,
        request: validate::RunRequest,
        is_run: bool,
    ) -> Result<(validate::ValidatedRequest, OperationId, bool, String), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.check_clock(now)?;

        let mut inner = self.inner.write().unwrap();
        let validated = match validate::validate_request(&inner.request_policy, request) {
            Ok(validated) => validated,
            Err(refusal) => {
                // The refusing session is named when the credential resolves;
                // an unknown credential is still audited, as "unauthenticated".
                let (session_id, parent) = match Self::resolve_token_locked(&inner, token, now) {
                    Ok((session, _)) => (
                        session.session_id.clone(),
                        session.parent_session_id.clone(),
                    ),
                    Err(_) => ("unauthenticated".to_string(), None),
                };
                let audit = AuditRecord {
                    session_id,
                    issuing_controller: parent,
                    delegation_id: None,
                    policy_version: inner.policy_generation,
                    request_digest: canonical_request_digest.to_string(),
                    peer_identity: None,
                    executor: self.installation.clone(),
                    operation_id: String::new(),
                    method: method.to_string(),
                    outcome: refusal.audit_outcome(),
                    timestamp: now,
                };
                self.append_audit_locked(&mut inner, audit)
                    .map_err(Status::from)?;
                return Err(Status::from(refusal));
            }
        };
        let spec_json = serde_json::to_string(validated.spec()).unwrap_or_default();
        let project_id = validated.spec().project_id.clone();
        let admitted = self.admit_locked(
            &mut inner,
            now,
            token,
            required_action,
            Some(&project_id),
            idempotency_key,
            canonical_request_digest,
            method,
            &spec_json,
            is_run,
        )?;
        Ok((
            validated,
            admitted.operation_id,
            admitted.recovered,
            admitted.session_id,
        ))
    }

    /// Only the session that began an attempt may read or cancel it.
    pub fn authorize_attempt_access(
        &self,
        session_id: &str,
        record_session_id: &str,
    ) -> Result<(), Status> {
        validate::check_attempt_owner(session_id, record_session_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_locked(
        &self,
        inner: &mut DurableStoreInner,
        now: u64,
        token: &str,
        required_action: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
        method: &str,
        spec_json: &str,
        is_run: bool,
    ) -> Result<AdmittedOperation, Status> {
        // 0. An ambiguous earlier commit refuses every admission, including
        //    idempotent retries, until the store is reopened and reconciled.
        recovery::check_locked(inner).map_err(Status::from)?;

        let (session, _) = Self::resolve_token_locked(inner, token, now)?;
        Self::check_hierarchy_locked(inner, &session, now)?;
        // Every check below is performed against this generation. A
        // revocation can only advance it by taking the same write lock, so it
        // cannot move before the commit below; the assertion before the
        // commit point makes that structural guarantee observable.
        let checked_generation = inner.policy_generation;

        let session_id = session.session_id.clone();
        let session_uid = session.uid;
        let session_project = session.project_id.clone();
        let parent_session_id = session.parent_session_id.clone();

        // 1. Check idempotency association BEFORE re-evaluating preconditions or consuming one-action
        {
            let key = (session_id.clone(), idempotency_key.to_string());
            if let Some(record) = inner.idempotency.get(&key) {
                if record.canonical_intent_digest == canonical_request_digest {
                    // Identical retry: check retention if completed
                    if record.completed_at.is_some() && now >= record.retention_until {
                        return Err(Status::failed_precondition(
                            "result expired: operation admission record has expired beyond retention window; replay forbidden",
                        ));
                    }
                    // Return existing operation without re-executing or consuming quota
                    return Ok(AdmittedOperation {
                        operation_id: record.operation_id,
                        recovered: true,
                        session_id,
                        uid: session_uid,
                        project_id: session_project,
                    });
                } else {
                    // Conflicting request digest with same key
                    return Err(Status::already_exists(
                        "idempotency key conflict: identical key reused with different request payload",
                    ));
                }
            }
        }

        // 2. New admission requires current execution authority
        if !session.actions.contains(required_action) {
            return Err(Status::permission_denied(format!(
                "session lacks required action: {}",
                required_action
            )));
        }

        // A project-bound session is refused a request that names another
        // project. A request that names none is not refused here: the v2
        // gate then takes the session's own project (`AdmittedOperation`),
        // so it can never act on a project the session is not bound to.
        if let Some(bound_proj) = &session.project_id {
            if let Some(req_proj) = project_id {
                if bound_proj != req_proj {
                    return Err(Status::permission_denied(
                        "project not authorized for session",
                    ));
                }
            }
        }

        // 3. One-action delegation validation
        if let Some(one_action) = &session.one_action {
            if one_action.consumed_operation_id.is_some() {
                return Err(Status::permission_denied(
                    "one-action delegation already consumed",
                ));
            }
            if one_action.canonical_request_digest != canonical_request_digest {
                return Err(Status::permission_denied(
                    "request does not match one-action canonical binding",
                ));
            }
        }

        // 4. Capacity & Quota validation
        self.check_storage_capacity(false).map_err(Status::from)?;

        let op_id = OperationId::new();
        let retention_until = session
            .expires_at
            .max(now + self.config.result_retention_seconds);

        // Check deduplication record limit
        if inner.idempotency.len() >= self.config.max_idempotency_records {
            return Err(Status::resource_exhausted(
                "idempotency record limit reached: refusing new admission to protect deduplication history",
            ));
        }

        if is_run {
            // Check session subtree quota
            let session_sub_runs = self.subtree_active_runs_locked(inner, &session_id);
            if let Some(max_runs) = session.constraints.max_concurrent_runs {
                if session_sub_runs >= max_runs as usize {
                    return Err(Status::resource_exhausted(
                        "session concurrency quota exceeded: retry with backoff",
                    ));
                }
            }

            // Check ancestor subtree quotas
            let mut curr_pid = session.parent_session_id.clone();
            while let Some(pid) = curr_pid {
                if let Some(parent_sess) = inner.sessions.get(&pid) {
                    let parent_sub_runs = self.subtree_active_runs_locked(inner, &pid);
                    if let Some(max_runs) = parent_sess.constraints.max_concurrent_runs {
                        if parent_sub_runs >= max_runs as usize {
                            return Err(Status::resource_exhausted(
                                "ancestor concurrency quota exceeded for session tree: retry with backoff",
                            ));
                        }
                    }
                    curr_pid = parent_sess.parent_session_id.clone();
                } else {
                    break;
                }
            }

            // Check global execution capacity (leaving control reserved slots free)
            let mut active_runs = 0;
            for op in inner.operations.values() {
                if op.capacity_reserved
                    && matches!(
                        op.status,
                        OperationStatus::Accepted
                            | OperationStatus::Running
                            | OperationStatus::Cancelling
                            | OperationStatus::Reconciling
                    )
                {
                    active_runs += 1;
                }
            }

            let allowed_run_capacity = self
                .config
                .max_concurrent_operations
                .saturating_sub(self.config.control_reserved_slots);

            if active_runs >= allowed_run_capacity {
                return Err(Status::resource_exhausted(format!(
                    "capacity exhausted: {}/{} execution slots in use; retry with backoff after 5s",
                    active_runs, allowed_run_capacity
                )));
            }
        }

        // Build the canonical admission record. Its single atomic write below
        // is the commit point; everything after it is a derived index or a
        // derived file that `open()` can rebuild from this record.
        let absolute_deadline = session
            .constraints
            .max_runtime_seconds
            .map(|max| now + max)
            .unwrap_or(session.absolute_not_after)
            .min(session.absolute_not_after);
        let record = AdmissionRecord {
            format_version: admission::ADMISSION_FORMAT_VERSION,
            operation_id: op_id,
            attempt: 1,
            installation: self.installation.clone(),
            session_id: session_id.clone(),
            idempotency_key: idempotency_key.to_string(),
            method: method.to_string(),
            canonical_intent_digest: canonical_request_digest.to_string(),
            project_id: project_id.map(String::from),
            request_spec_json: spec_json.to_string(),
            consumed_one_action: session.one_action.as_ref().map(|oa| ConsumedOneAction {
                session_id: session_id.clone(),
                canonical_request_digest: oa.canonical_request_digest.clone(),
            }),
            policy_generation: checked_generation,
            reserved: ReservedResources {
                capacity_slot: is_run,
                control_slot: !is_run,
            },
            runtime_name: None,
            absolute_deadline,
            retention_until,
            admitted_at: now,
        };
        let op_record = record.to_initial_operation_record();

        // 1. Commit point: one atomic write of the canonical admission record.
        //    The generation the checks ran at must still be current; the
        //    lock makes this impossible to violate, and the release-mode
        //    refusal keeps a stale check from ever admitting.
        debug_assert_eq!(
            inner.policy_generation, checked_generation,
            "policy generation advanced while the admission lock was held"
        );
        if inner.policy_generation != checked_generation {
            return Err(Status::aborted(
                "policy generation advanced during admission; retry",
            ));
        }
        let crashed = |e: std::io::Error| Status::internal(e.to_string());
        fault_check(Boundary::AdmissionRecord.before()).map_err(crashed)?;
        if let Err(e) = record.commit(&self.storage_dir) {
            if e.renamed {
                // Rename landed, directory sync did not: the record may or
                // may not survive a crash. Refuse this and every later
                // admission until a reopen reconciles the record. Nothing is
                // published, so no effect is scheduled for it.
                let err = recovery::enter_locked(
                    inner,
                    &self.storage_dir,
                    &record.path(&self.storage_dir),
                    &e.to_string(),
                );
                return Err(Status::from(err));
            }
            // Failure before rename: nothing committed, retry allowed.
            return Err(Status::internal(e.to_string()));
        }
        fault_check(Boundary::AdmissionRecord.after()).map_err(crashed)?;

        // 2. Publish to every in-memory index while still holding the lock.
        //    From here on the admission is a fact; derived writes may only
        //    lag behind and are repaired on restart.
        admission::publish_locked(inner, &record, op_record.clone(), &self.config);

        // 3. Derived operation lifecycle file.
        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let derived = serde_json::to_vec_pretty(&op_record)
            .map_err(|e| DurableError::Serialization(e.to_string()))
            .and_then(|data| {
                write_atomic_at(Boundary::AdmissionOperation, &op_path, &data)
                    .map_err(DurableError::Io)
            });
        if let Err(e) = derived {
            tracing::warn!(
                operation_id = %op_id,
                error = %e,
                "derived operation record write failed after admission commit; will be repaired on restart"
            );
        }

        // 4. Emit audit record to audit.jsonl
        let outcome_str = if method == "set-ci" || method == "import" {
            "permission_to_write"
        } else {
            "accepted"
        };
        let audit = AuditRecord {
            session_id: session_id.clone(),
            issuing_controller: parent_session_id,
            delegation_id: None,
            policy_version: record.policy_generation,
            request_digest: canonical_request_digest.to_string(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: op_id.to_string(),
            method: method.to_string(),
            outcome: outcome_str.to_string(),
            timestamp: now,
        };
        if let Err(e) = self.append_audit_locked(inner, audit) {
            tracing::warn!(
                operation_id = %op_id,
                error = %e,
                "audit append failed after admission commit"
            );
        }

        Ok(AdmittedOperation {
            operation_id: op_id,
            recovered: false,
            session_id,
            uid: session_uid,
            project_id: session_project,
        })
    }

    // =========================================================================
    // State Transitions & Lifecycle
    // =========================================================================

    /// Transition an operation to a new status, checking valid transitions and reserving terminal space.
    pub fn transition_operation_status(
        &self,
        op_id: &OperationId,
        new_status: OperationStatus,
    ) -> Result<(), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let is_terminal = new_status.is_terminal();
        self.check_storage_capacity(is_terminal)?;

        let mut inner = self.inner.write().unwrap();
        let record = inner
            .operations
            .get_mut(op_id)
            .ok_or_else(|| DurableError::NotFound(format!("operation '{}' not found", op_id)))?;

        let current_status = record.status;
        if !current_status.can_transition_to(new_status) {
            return Err(DurableError::InvalidTransition {
                from: current_status,
                to: new_status,
            });
        }

        record.status = new_status;
        record.last_updated_at = now;

        if new_status == OperationStatus::Running && record.started_at.is_none() {
            record.started_at = Some(now);
        }

        if is_terminal {
            record.finished_at = Some(now);
            record.capacity_reserved = false;
        }

        // Append state change event
        let next_seq = record.events.len() as u64 + 1;
        let payload = serde_json::json!({
            "state": new_status.as_str(),
            "from": current_status.as_str()
        });
        record.events.push(OperationEvent {
            sequence: next_seq,
            timestamp: now,
            kind: EventKind::StateChange,
            payload,
        });

        // Write operation record atomically
        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let op_data = serde_json::to_vec_pretty(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic_at(Boundary::OperationLifecycle, &op_path, &op_data)?;

        // Update idempotency record on terminal status
        if is_terminal {
            let session_id = record.session_id.clone();
            let method = record.method.clone();
            let digest = record.canonical_intent_digest.clone();

            // The idempotency table is a derived index: terminal state is
            // rebuilt from the operation record on open, so only the
            // in-memory entry changes here.
            for idemp in inner.idempotency.values_mut() {
                if idemp.operation_id == *op_id {
                    idemp.completed_at = Some(now);
                    idemp.retention_until = now + self.config.result_retention_seconds;
                }
            }

            let parent_id = inner
                .sessions
                .get(&session_id)
                .and_then(|s| s.parent_session_id.clone());

            let outcome_str = if method == "set-ci" || method == "import" {
                "permission_to_write"
            } else {
                new_status.as_str()
            };

            let audit = AuditRecord {
                session_id,
                issuing_controller: parent_id,
                delegation_id: None,
                policy_version: inner.policy_generation,
                request_digest: digest,
                peer_identity: None,
                executor: self.installation.clone(),
                operation_id: op_id.to_string(),
                method,
                outcome: outcome_str.to_string(),
                timestamp: now,
            };
            self.append_audit_locked(&mut inner, audit)?;
        }

        drop(inner);

        // Broadcast event to active watchers
        let senders = self.event_senders.read().unwrap();
        if let Some(tx) = senders.get(&op_id.to_string()) {
            let _ = tx.send(OperationEvent {
                sequence: next_seq,
                timestamp: now,
                kind: EventKind::StateChange,
                payload: serde_json::json!({ "state": new_status.as_str() }),
            });
        }

        Ok(())
    }

    /// Store the execution result for an operation.
    pub fn set_operation_result(
        &self,
        op_id: &OperationId,
        result: OperationResult,
    ) -> Result<(), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_storage_capacity(true)?;

        let mut inner = self.inner.write().unwrap();
        let record = inner
            .operations
            .get_mut(op_id)
            .ok_or_else(|| DurableError::NotFound(format!("operation '{}' not found", op_id)))?;

        record.result = Some(result);
        record.last_updated_at = now;

        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let op_data = serde_json::to_vec_pretty(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic_at(Boundary::OperationLifecycle, &op_path, &op_data)?;

        Ok(())
    }

    /// Read an operation's state and all its recorded events.
    pub fn get_operation(
        &self,
        op_id: &OperationId,
    ) -> Result<Option<OperationState>, DurableError> {
        let inner = self.inner.read().unwrap();
        let state = inner.operations.get(op_id).map(|r| OperationState {
            operation_id: r.operation_id,
            status: r.status,
            result: r.result.clone(),
            events: r.events.clone(),
            created_at: r.created_at,
            started_at: r.started_at,
            finished_at: r.finished_at,
        });
        Ok(state)
    }

    /// Retrieve the session ID that owns an operation.
    pub fn get_operation_session_id(
        &self,
        op_id: &OperationId,
    ) -> Result<Option<String>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.operations.get(op_id).map(|r| r.session_id.clone()))
    }

    /// Check whether a caller session has read scope for a target session.
    pub fn check_read_scope(
        &self,
        caller_session_id: &str,
        target_session_id: &str,
    ) -> Result<(), Status> {
        if caller_session_id == target_session_id {
            return Ok(());
        }

        let inner = self.inner.read().unwrap();
        let caller = inner
            .sessions
            .get(caller_session_id)
            .ok_or_else(|| Status::unauthenticated("caller session not found"))?;

        if caller.actions.contains("admin.read")
            || caller.actions.contains("admin.revoke")
            || caller.actions.contains("*")
        {
            return Ok(());
        }

        // Check if caller is an ancestor of target session
        let mut curr = inner.sessions.get(target_session_id).cloned();
        while let Some(s) = curr {
            if let Some(pid) = &s.parent_session_id {
                if pid == caller_session_id {
                    return Ok(());
                }
                curr = inner.sessions.get(pid).cloned();
            } else {
                break;
            }
        }

        Err(Status::permission_denied(
            "caller does not have read scope for target operation",
        ))
    }

    /// Renew an operation execution lease.
    pub fn renew_operation_lease(
        &self,
        op_id: &OperationId,
        extend_by_seconds: u64,
    ) -> Result<u64, DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let new_expiry = now + extend_by_seconds;

        self.check_storage_capacity(false)?;

        let mut inner = self.inner.write().unwrap();
        let record = inner
            .operations
            .get_mut(op_id)
            .ok_or_else(|| DurableError::NotFound(format!("operation not found: {}", op_id)))?;

        record.execution_lease_until = Some(new_expiry);
        record.last_updated_at = now;

        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let data = serde_json::to_vec_pretty(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic_at(Boundary::OperationLifecycle, &op_path, &data)?;

        Ok(new_expiry)
    }

    /// Append an event to an operation with a monotonic sequence number.
    pub fn append_event(
        &self,
        op_id: &OperationId,
        kind: EventKind,
        payload: serde_json::Value,
    ) -> Result<OperationEvent, DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_storage_capacity(true)?;

        // `control_plane.max_output_event_bytes`: one event payload, as it
        // will be stored and streamed, may not exceed the budget. Checked
        // before the lock so an oversized event never costs a write.
        let payload_bytes = serde_json::to_vec(&payload)
            .map_err(|e| DurableError::Serialization(e.to_string()))?
            .len() as u64;
        crate::budgets::check(
            "max_output_event_bytes",
            self.config.control_plane.max_output_event_bytes,
            payload_bytes,
            "bytes",
        )?;

        let mut inner = self.inner.write().unwrap();
        let record = inner
            .operations
            .get_mut(op_id)
            .ok_or_else(|| DurableError::NotFound(format!("operation '{}' not found", op_id)))?;

        let next_seq = record.events.len() as u64 + 1;
        let event = OperationEvent {
            sequence: next_seq,
            timestamp: now,
            kind,
            payload: payload.clone(),
        };

        record.events.push(event.clone());
        record.last_updated_at = now;

        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let data = serde_json::to_vec_pretty(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic_at(Boundary::OperationLifecycle, &op_path, &data)?;

        drop(inner);

        // Broadcast event
        let senders = self.event_senders.read().unwrap();
        if let Some(tx) = senders.get(&op_id.to_string()) {
            let _ = tx.send(event.clone());
        }

        Ok(event)
    }

    /// `control_plane.result_retention_secs`: drop every completed result
    /// whose retention window has closed as of `now` (unix seconds, passed
    /// in so a test can drive it with a fake clock). Removes the operation
    /// record, its admission record (the commit point `open()` rebuilds the
    /// idempotency index from — leaving it would resurrect the entry on the
    /// next start), the idempotency index entry and any idle event channel.
    /// Live operations are never touched: only records with `completed_at`
    /// set and `retention_until <= now` qualify.
    pub fn sweep_expired_results(&self, now: u64) -> Result<RetentionSweep, DurableError> {
        let mut inner = self.inner.write().unwrap();
        let expired: Vec<((String, String), OperationId)> = inner
            .idempotency
            .iter()
            .filter(|(_, rec)| rec.completed_at.is_some() && rec.retention_until <= now)
            .map(|(key, rec)| (key.clone(), rec.operation_id))
            .collect();

        let mut report = RetentionSweep::default();
        for (key, op_id) in expired {
            // Only a terminal operation may go; a record that is somehow
            // still live keeps its index entry so replay stays refusable.
            let terminal = inner
                .operations
                .get(&op_id)
                .map(|op| op.status.is_terminal())
                .unwrap_or(true);
            if !terminal {
                report.skipped_live += 1;
                continue;
            }
            for path in [
                self.storage_dir
                    .join("operations")
                    .join(format!("{}.json", op_id)),
                admission::admissions_dir(&self.storage_dir).join(format!("{}.json", op_id)),
            ] {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(DurableError::Io(e)),
                }
            }
            inner.operations.remove(&op_id);
            inner.idempotency.remove(&key);
            self.event_senders
                .write()
                .unwrap()
                .remove(&op_id.to_string());
            report.removed.push(op_id);
        }
        Ok(report)
    }

    /// Read events starting from a given sequence number, detecting retention gaps.
    pub fn get_events_after(
        &self,
        op_id: &OperationId,
        from_sequence: u64,
    ) -> Result<(Vec<OperationEvent>, Option<u64>), DurableError> {
        let inner = self.inner.read().unwrap();
        let record = inner
            .operations
            .get(op_id)
            .ok_or_else(|| DurableError::NotFound(format!("operation '{}' not found", op_id)))?;

        let min_seq = record.events.first().map(|e| e.sequence);
        let retention_gap =
            min_seq.filter(|&min_available| from_sequence > 0 && from_sequence < min_available);

        let events: Vec<OperationEvent> = record
            .events
            .iter()
            .filter(|e| e.sequence >= from_sequence)
            .cloned()
            .collect();

        Ok((events, retention_gap))
    }

    /// Get or create broadcast receiver for operation events.
    pub fn get_or_create_event_channel(
        &self,
        op_id: &OperationId,
    ) -> tokio::sync::broadcast::Receiver<OperationEvent> {
        let op_key = op_id.to_string();
        {
            let senders = self.event_senders.read().unwrap();
            if let Some(tx) = senders.get(&op_key) {
                return tx.subscribe();
            }
        }
        let mut senders = self.event_senders.write().unwrap();
        if let Some(tx) = senders.get(&op_key) {
            tx.subscribe()
        } else {
            let (tx, rx) = tokio::sync::broadcast::channel(100);
            senders.insert(op_key, tx);
            rx
        }
    }

    /// Get sender for operation events.
    pub fn get_sender(
        &self,
        op_id: &OperationId,
    ) -> Option<tokio::sync::broadcast::Sender<OperationEvent>> {
        self.event_senders
            .read()
            .unwrap()
            .get(&op_id.to_string())
            .cloned()
    }

    /// Lookup an admitted request by idempotency key, checking retention expiration.
    pub fn lookup_request(
        &self,
        session_id: &str,
        idempotency_key: &str,
    ) -> Result<OperationState, DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let inner = self.inner.read().unwrap();
        let key = (session_id.to_string(), idempotency_key.to_string());
        let record = inner.idempotency.get(&key).ok_or_else(|| {
            DurableError::NotFound(format!(
                "no admission record found for session '{}' and idempotency key '{}'",
                session_id, idempotency_key
            ))
        })?;

        if record.completed_at.is_some() && now >= record.retention_until {
            return Err(DurableError::ResultExpired(format!(
                "admission record expired at {} (current time {}); replay forbidden",
                record.retention_until, now
            )));
        }

        let op_id = record.operation_id;
        inner
            .operations
            .get(&op_id)
            .map(|r| OperationState {
                operation_id: r.operation_id,
                status: r.status,
                result: r.result.clone(),
                events: r.events.clone(),
                created_at: r.created_at,
                started_at: r.started_at,
                finished_at: r.finished_at,
            })
            .ok_or_else(|| DurableError::NotFound(format!("operation '{}' not found", op_id)))
    }

    /// Cancel an admitted operation.
    pub fn cancel_operation(&self, op_id: &OperationId) -> Result<CancelResult, DurableError> {
        let op = match self.get_operation(op_id)? {
            Some(op) => op,
            None => {
                return Ok(CancelResult {
                    operation_id: *op_id,
                    result: CancellationResult::NotFound,
                });
            }
        };

        match op.status {
            OperationStatus::Accepted => {
                self.transition_operation_status(op_id, OperationStatus::Cancelled)?;
                Ok(CancelResult {
                    operation_id: *op_id,
                    result: CancellationResult::Stopping,
                })
            }
            OperationStatus::Running => {
                self.transition_operation_status(op_id, OperationStatus::Cancelling)?;
                Ok(CancelResult {
                    operation_id: *op_id,
                    result: CancellationResult::Stopping,
                })
            }
            OperationStatus::Cancelling => Ok(CancelResult {
                operation_id: *op_id,
                result: CancellationResult::Stopping,
            }),
            OperationStatus::Succeeded | OperationStatus::Failed => Ok(CancelResult {
                operation_id: *op_id,
                result: CancellationResult::Completed,
            }),
            OperationStatus::Cancelled => Ok(CancelResult {
                operation_id: *op_id,
                result: CancellationResult::TooLate,
            }),
            OperationStatus::Reconciling | OperationStatus::Unknown | OperationStatus::Refused => {
                Ok(CancelResult {
                    operation_id: *op_id,
                    result: CancellationResult::TooLate,
                })
            }
        }
    }

    /// Project audit records from committed records.
    /// Invariant: Absolutely NO bearer tokens or secrets are included.
    pub fn project_audit_records(&self) -> Result<Vec<AuditRecord>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.audit_records.clone())
    }

    /// Project audit records as JSONL formatted string.
    pub fn project_audit_jsonl(&self) -> Result<String, DurableError> {
        let records = self.project_audit_records()?;
        let mut out = String::new();
        for r in records {
            let line = serde_json::to_string(&r)
                .map_err(|e| DurableError::Serialization(e.to_string()))?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}
