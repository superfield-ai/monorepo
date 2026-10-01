//! Kubelet-style atomic file-per-object checkpointing store, sessions,
//! and state machine for flowd v2.
//!
//! Enforces:
//! - Pure Rust: ZERO SQLite / C dependencies.
//! - Atomic file-per-object checkpointing with fsync and directory sync.
//! - Directory Layout:
//!   - Operations: `<storage_dir>/operations/<operation_id>.json`
//!   - Idempotency: `<storage_dir>/idempotency/<session_id>__<key>.json`
//!   - Sessions: `<storage_dir>/sessions/<session_id>.json`
//!   - Audit log: `<log_dir>/audit.jsonl` (or `<storage_dir>/audit.jsonl`)
//! - Startup sweep of leftover `*.tmp.*` files.
//! - Crash reconciliation: Accepted/Running/Cancelling -> Reconciling with retained reservations.
//! - Strict state machine transitions per docs/flowd-transports.md §8.2.
//! - Idempotency recovery before precondition / one-action re-evaluation.
//! - One-action delegations atomically consumed on operation admission.
//! - Terminal-state capacity reservation (disk full refuses new admissions, allows terminal writes).
//! - Monotonic event sequence numbers with retention gap reporting.
//! - Detach semantics: Losing a client watch does NOT terminate admitted operations.
//! - JSONL audit log projection from committed records without credentials.

pub mod attempts;
pub mod pushes;
pub mod types;
pub use types::*;

use forge_flowd_protocol::{
    BearerToken, CancelResult, CancellationResult, EventKind, OperationEvent, OperationId,
    OperationResult, OperationState, OperationStatus, SessionConstraints, SessionInfo,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tonic::Status;
use uuid::Uuid;

/// In-memory state of DurableStore.
#[derive(Default)]
struct DurableStoreInner {
    operations: HashMap<OperationId, StoredOperationRecord>,
    idempotency: HashMap<(String, String), StoredIdempotencyRecord>,
    sessions: HashMap<String, StoredSession>,
    audit_records: Vec<AuditRecord>,
}

/// Atomic File-per-Object Checkpointing Store for flowd v2.
#[derive(Clone)]
pub struct DurableStore {
    inner: Arc<std::sync::RwLock<DurableStoreInner>>,
    installation: String,
    storage_dir: PathBuf,
    audit_path: PathBuf,
    config: DurableConfig,
    policy_generation: Arc<AtomicU64>,
    event_senders: Arc<
        std::sync::RwLock<
            HashMap<String, tokio::sync::broadcast::Sender<crate::pb::OperationEvent>>,
        >,
    >,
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

        std::fs::create_dir_all(&ops_dir).map_err(DurableError::Io)?;
        std::fs::create_dir_all(&idemp_dir).map_err(DurableError::Io)?;
        std::fs::create_dir_all(&sess_dir).map_err(DurableError::Io)?;

        // Exclude any second live process on this store before touching state.
        let lifetime_lock = acquire_lifetime_lock(storage_dir)?;

        // Startup sweep of dangling *.tmp.* files across all storage directories
        let _ = sweep_temp_files(storage_dir);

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

        // Load idempotency associations
        if idemp_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&idemp_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                        if let Ok(bytes) = std::fs::read(&path) {
                            if let Ok(idemp) =
                                serde_json::from_slice::<StoredIdempotencyRecord>(&bytes)
                            {
                                inner.idempotency.insert(
                                    (idemp.session_id.clone(), idemp.idempotency_key.clone()),
                                    idemp,
                                );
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
            policy_generation: Arc::new(AtomicU64::new(1)),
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

    pub fn policy_generation(&self) -> u64 {
        self.policy_generation.load(Ordering::SeqCst)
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

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.audit_path)?;

        let line = serde_json::to_string(&record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.sync_all()?;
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
            write_atomic(&op_path, &data)?;

            let parent_id = inner
                .sessions
                .get(&record.session_id)
                .and_then(|s| s.parent_session_id.clone());

            let audit = AuditRecord {
                session_id: record.session_id.clone(),
                issuing_controller: parent_id,
                delegation_id: None,
                policy_version: self.policy_generation(),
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
    // Session & Credential Persistence
    // =========================================================================

    /// Bootstrap the root operator session.
    pub fn bootstrap_operator(
        &self,
        operator_session_id: &str,
    ) -> Result<(SessionInfo, String, BearerToken), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)
            .map_err(|e| DurableError::PolicyDenied(e.message().to_string()))?;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let actions: HashSet<String> = vec![
            "server.info",
            "run.submit",
            "run.preview",
            "gate.perform",
            "operation.read",
            "operation.cancel",
            "operation.renew",
            "session.delegate",
            "session.rotate",
            "session.revoke",
            "admin.enroll",
            "admin.revoke",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let constraints = SessionConstraints {
            max_concurrent_runs: Some(100),
            max_runtime_seconds: Some(86400),
            source_oid: None,
            workflow_digest: None,
            execution_profile: None,
        };
        let expires_at = now + 365 * 86400;
        let absolute_not_after = expires_at;

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: operator_session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at,
            revoked: false,
        };

        let session = StoredSession {
            session_id: operator_session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions,
            project_id: None,
            constraints: constraints.clone(),
            may_delegate: true,
            created_at: now,
            expires_at,
            absolute_not_after,
            revoked_at: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", operator_session_id));
        let data = serde_json::to_vec_pretty(&session)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&session_path, &data)?;

        let mut inner = self.inner.write().unwrap();
        inner
            .sessions
            .insert(operator_session_id.to_string(), session.clone());

        let audit = AuditRecord {
            session_id: operator_session_id.to_string(),
            issuing_controller: None,
            delegation_id: None,
            policy_version: 1,
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.bootstrap".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        self.append_audit_locked(&mut inner, audit)?;
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        let info = session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Register a simple session (for testing).
    pub fn register_simple_session(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
    ) -> Result<(), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let verifier = sha256_digest(token.as_bytes());
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id,
            session_id: session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at: exp,
            revoked: false,
        };

        let session = StoredSession {
            session_id: session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions: actions.into_iter().collect(),
            project_id: None,
            constraints: SessionConstraints::default(),
            may_delegate: true,
            created_at: now,
            expires_at: exp,
            absolute_not_after: exp,
            revoked_at: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", session_id));
        let data = serde_json::to_vec_pretty(&session)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&session_path, &data)?;

        let mut inner = self.inner.write().unwrap();
        inner.sessions.insert(session_id.to_string(), session);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Release reserved capacity for a session.
    pub fn release_capacity(&self, session_id: &str) {
        let mut inner = self.inner.write().unwrap();
        let ops_dir = self.storage_dir.join("operations");

        for op in inner.operations.values_mut() {
            if op.session_id == session_id && op.capacity_reserved {
                op.capacity_reserved = false;
                let op_path = ops_dir.join(format!("{}.json", op.operation_id));
                if let Ok(data) = serde_json::to_vec_pretty(&op) {
                    let _ = write_atomic(&op_path, &data);
                }
            }
        }
    }

    /// Load a stored session and its active credential versions by session_id.
    pub fn get_session(&self, session_id: &str) -> Result<Option<StoredSession>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.sessions.get(session_id).cloned())
    }

    /// Resolve raw bearer token against all stored credential versions using constant-time comparison.
    pub fn resolve_token(
        &self,
        raw_token: &str,
        now: u64,
    ) -> Result<(StoredSession, StoredCredentialVersion), Status> {
        let inner = self.inner.read().unwrap();
        Self::resolve_token_locked(&inner, raw_token, now)
    }

    fn resolve_token_locked(
        inner: &DurableStoreInner,
        raw_token: &str,
        now: u64,
    ) -> Result<(StoredSession, StoredCredentialVersion), Status> {
        let presented_verifier = sha256_digest(raw_token.as_bytes());

        let mut matched = None;
        for session in inner.sessions.values() {
            for cred in &session.credential_versions {
                if cred.verifier_sha256.ct_eq(&presented_verifier).into() {
                    matched = Some((session.clone(), cred.clone()));
                    break;
                }
            }
            if matched.is_some() {
                break;
            }
        }

        let (session, cred_ver) = matched
            .ok_or_else(|| Status::unauthenticated("invalid or unknown bearer credential"))?;

        if cred_ver.revoked {
            return Err(Status::permission_denied(
                "credential version has been revoked",
            ));
        }

        if now > cred_ver.expires_at {
            return Err(Status::permission_denied(
                "credential version has expired after rotation overlap",
            ));
        }

        Ok((session, cred_ver))
    }

    /// Check if session or any ancestor is expired or revoked.
    pub fn check_hierarchy(&self, session: &StoredSession, now: u64) -> Result<(), Status> {
        let inner = self.inner.read().unwrap();
        Self::check_hierarchy_locked(&inner, session, now)
    }

    fn check_hierarchy_locked(
        inner: &DurableStoreInner,
        session: &StoredSession,
        now: u64,
    ) -> Result<(), Status> {
        if session.revoked_at.is_some() {
            return Err(Status::permission_denied("session has been revoked"));
        }
        if now > session.expires_at || now > session.absolute_not_after {
            return Err(Status::permission_denied("session has expired"));
        }

        let mut curr_parent_id = session.parent_session_id.clone();

        while let Some(parent_id) = curr_parent_id {
            let parent = inner.sessions.get(&parent_id).ok_or_else(|| {
                Status::permission_denied("ancestor session not found (revoked or purged)")
            })?;

            if parent.revoked_at.is_some() {
                return Err(Status::permission_denied(
                    "ancestor session has been revoked",
                ));
            }
            if now > parent.expires_at || now > parent.absolute_not_after {
                return Err(Status::permission_denied("ancestor session has expired"));
            }
            curr_parent_id = parent.parent_session_id.clone();
        }

        Ok(())
    }

    /// Calculate active runs in the session subtree.
    pub fn subtree_active_runs(&self, target_session_id: &str) -> usize {
        let inner = self.inner.read().unwrap();
        self.subtree_active_runs_locked(&inner, target_session_id)
    }

    fn subtree_active_runs_locked(
        &self,
        inner: &DurableStoreInner,
        target_session_id: &str,
    ) -> usize {
        let mut direct_runs = 0;
        for op in inner.operations.values() {
            if op.session_id == target_session_id
                && op.capacity_reserved
                && matches!(
                    op.status,
                    OperationStatus::Accepted
                        | OperationStatus::Running
                        | OperationStatus::Cancelling
                        | OperationStatus::Reconciling
                )
            {
                direct_runs += 1;
            }
        }

        let mut child_runs = 0;
        for sess in inner.sessions.values() {
            if sess.parent_session_id.as_deref() == Some(target_session_id) {
                child_runs += self.subtree_active_runs_locked(inner, &sess.session_id);
            }
        }

        direct_runs + child_runs
    }

    /// Authenticate request and check live authorization, hierarchy, action, and project.
    pub fn authenticate_and_authorize(
        &self,
        raw_token: &str,
        required_action: &str,
        project_id: Option<&str>,
    ) -> Result<AuthorizedContext, Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (session, _) = self.resolve_token(raw_token, now)?;
        self.check_hierarchy(&session, now)?;

        if !session.actions.contains(required_action) {
            return Err(Status::permission_denied(format!(
                "session lacks required action: {}",
                required_action
            )));
        }

        if let Some(bound_proj) = &session.project_id {
            if let Some(req_proj) = project_id {
                if bound_proj != req_proj {
                    return Err(Status::permission_denied(format!(
                        "session restricted to project '{}', cannot access '{}'",
                        bound_proj, req_proj
                    )));
                }
            }
        }

        Ok(AuthorizedContext {
            session_id: session.session_id.clone(),
            parent_session_id: session.parent_session_id.clone(),
            depth: session.depth,
            actions: session.actions.clone(),
            project_id: session.project_id.clone(),
            policy_generation: self.policy_generation(),
        })
    }

    /// Check if a session is alive (used by watch loop).
    pub fn check_session_alive(&self, session_id: &str) -> Result<(), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let session = self
            .get_session(session_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::unauthenticated("session not found"))?;

        self.check_hierarchy(&session, now)?;
        Ok(())
    }

    /// Enroll a controller.
    #[allow(clippy::too_many_arguments)]
    pub fn enroll_controller(
        &self,
        admin_token: &str,
        requested_session_id: &str,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: SessionConstraints,
        may_delegate: bool,
        duration_seconds: u64,
        absolute_duration_seconds: u64,
    ) -> Result<(SessionInfo, String, BearerToken), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (admin_session, _) = self.resolve_token(admin_token, now)?;
        self.check_hierarchy(&admin_session, now)?;

        if !admin_session.actions.contains("admin.enroll") {
            return Err(Status::permission_denied(
                "administrative permission 'admin.enroll' required to enroll controllers",
            ));
        }

        let expires_at = now + duration_seconds.max(60);
        let absolute_not_after = now + absolute_duration_seconds.max(duration_seconds);

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: requested_session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at,
            revoked: false,
        };

        let session = StoredSession {
            session_id: requested_session_id.to_string(),
            parent_session_id: Some(admin_session.session_id.clone()),
            depth: 1,
            actions: actions.into_iter().collect(),
            project_id,
            constraints,
            may_delegate,
            created_at: now,
            expires_at,
            absolute_not_after,
            revoked_at: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false).map_err(Status::from)?;

        let mut inner = self.inner.write().unwrap();
        if inner.sessions.contains_key(requested_session_id) {
            return Err(Status::already_exists(format!(
                "session id '{}' is already enrolled",
                requested_session_id
            )));
        }

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", requested_session_id));
        let data =
            serde_json::to_vec_pretty(&session).map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&session_path, &data).map_err(|e| Status::internal(e.to_string()))?;

        inner
            .sessions
            .insert(requested_session_id.to_string(), session.clone());

        let audit = AuditRecord {
            session_id: requested_session_id.to_string(),
            issuing_controller: Some(admin_session.session_id.clone()),
            delegation_id: None,
            policy_version: self.policy_generation(),
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.enroll".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        let _ = self.append_audit_locked(&mut inner, audit);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        let info = session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Delegate a child session.
    #[allow(clippy::too_many_arguments)]
    pub fn create_child_session(
        &self,
        parent_token: &str,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: SessionConstraints,
        may_delegate: bool,
        duration_seconds: u64,
        one_action_digest: Option<String>,
    ) -> Result<(SessionInfo, String, BearerToken), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (parent_session, _) = self.resolve_token(parent_token, now)?;
        self.check_hierarchy(&parent_session, now)?;

        if !parent_session.may_delegate {
            return Err(Status::permission_denied(
                "parent session does not have delegation rights (may_delegate is false)",
            ));
        }

        if !parent_session.actions.contains("session.delegate") {
            return Err(Status::permission_denied(
                "parent session lacks 'session.delegate' action",
            ));
        }

        if parent_session.depth >= 4 {
            return Err(Status::permission_denied(
                "maximum delegation depth of 4 exceeded",
            ));
        }

        // Rate limiting: max 10 child sessions in last 60 seconds
        let window = now.saturating_sub(60);
        let mut del_hist = parent_session.delegation_history.clone();
        del_hist.retain(|&ts| ts >= window);
        if del_hist.len() >= 10 {
            return Err(Status::resource_exhausted(
                "delegation rate limit exceeded: maximum 10 child sessions per minute",
            ));
        }
        del_hist.push(now);

        // Scope intersection
        let mut child_actions = HashSet::new();
        for a in &actions {
            if !parent_session.actions.contains(a) {
                return Err(Status::permission_denied(format!(
                    "privilege expansion: requested action '{}' is not held by parent session",
                    a
                )));
            }
            child_actions.insert(a.clone());
        }

        // Project binding check
        let child_project = if let Some(parent_proj) = &parent_session.project_id {
            if let Some(req_proj) = &project_id {
                if req_proj != parent_proj {
                    return Err(Status::permission_denied(
                        "privilege expansion: child cannot expand project scope beyond parent",
                    ));
                }
            }
            Some(parent_proj.clone())
        } else {
            project_id
        };

        let child_max_runs = match (
            parent_session.constraints.max_concurrent_runs,
            constraints.max_concurrent_runs,
        ) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let child_max_runtime = match (
            parent_session.constraints.max_runtime_seconds,
            constraints.max_runtime_seconds,
        ) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let child_constraints = SessionConstraints {
            max_concurrent_runs: child_max_runs,
            max_runtime_seconds: child_max_runtime,
            source_oid: constraints
                .source_oid
                .or_else(|| parent_session.constraints.source_oid.clone()),
            workflow_digest: constraints
                .workflow_digest
                .or_else(|| parent_session.constraints.workflow_digest.clone()),
            execution_profile: constraints
                .execution_profile
                .or_else(|| parent_session.constraints.execution_profile.clone()),
        };

        let child_absolute = parent_session.absolute_not_after;
        let requested_expires = now + duration_seconds.max(1);
        let child_expires = requested_expires
            .min(parent_session.expires_at)
            .min(child_absolute);

        let child_depth = parent_session.depth + 1;
        let child_may_delegate = may_delegate && parent_session.may_delegate && (child_depth < 4);

        let child_session_id = format!("sess-child-{}", Uuid::new_v4());
        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: child_session_id.clone(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at: child_expires,
            revoked: false,
        };

        let child_session = StoredSession {
            session_id: child_session_id.clone(),
            parent_session_id: Some(parent_session.session_id.clone()),
            depth: child_depth,
            actions: child_actions.clone(),
            project_id: child_project.clone(),
            constraints: child_constraints.clone(),
            may_delegate: child_may_delegate,
            created_at: now,
            expires_at: child_expires,
            absolute_not_after: child_absolute,
            revoked_at: None,
            credential_versions: vec![cred_ver],
            one_action: one_action_digest.as_ref().map(|digest| StoredOneAction {
                canonical_request_digest: digest.clone(),
                consumed_operation_id: None,
            }),
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false).map_err(Status::from)?;

        // Update parent delegation history on disk
        let mut updated_parent = parent_session.clone();
        updated_parent.delegation_history = del_hist;
        let parent_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", parent_session.session_id));
        let p_data = serde_json::to_vec_pretty(&updated_parent)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&parent_path, &p_data).map_err(|e| Status::internal(e.to_string()))?;

        // Write child session to disk
        let child_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", child_session_id));
        let c_data = serde_json::to_vec_pretty(&child_session)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&child_path, &c_data).map_err(|e| Status::internal(e.to_string()))?;

        let mut inner = self.inner.write().unwrap();
        inner
            .sessions
            .insert(parent_session.session_id.clone(), updated_parent);
        inner
            .sessions
            .insert(child_session_id.clone(), child_session.clone());

        let audit = AuditRecord {
            session_id: child_session_id.clone(),
            issuing_controller: Some(parent_session.session_id.clone()),
            delegation_id: None,
            policy_version: self.policy_generation(),
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.create_child".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        let _ = self.append_audit_locked(&mut inner, audit);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        let info = child_session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Rotate credential version for the calling session.
    pub fn rotate_credential(
        &self,
        caller_token: &str,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (session, _) = self.resolve_token(caller_token, now)?;
        self.check_hierarchy(&session, now)?;

        let overlap = overlap_seconds.min(60);
        let old_expires_at = now + overlap;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let mut updated_session = session.clone();
        for cred in &mut updated_session.credential_versions {
            if !cred.revoked && cred.expires_at > old_expires_at {
                cred.expires_at = old_expires_at;
            }
        }

        updated_session
            .credential_versions
            .push(StoredCredentialVersion {
                credential_id: cred_id.clone(),
                session_id: session.session_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at: session.expires_at,
                revoked: false,
            });

        self.check_storage_capacity(false).map_err(Status::from)?;

        let sess_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", session.session_id));
        let data = serde_json::to_vec_pretty(&updated_session)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&sess_path, &data).map_err(|e| Status::internal(e.to_string()))?;

        let mut inner = self.inner.write().unwrap();
        inner
            .sessions
            .insert(session.session_id.clone(), updated_session);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        Ok((
            session.session_id,
            cred_id,
            BearerToken::new(raw_token),
            old_expires_at,
        ))
    }

    /// Revoke a session and all its descendants.
    pub fn revoke_session(
        &self,
        caller_token: &str,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (caller_session, _) = self.resolve_token(caller_token, now)?;
        self.check_hierarchy(&caller_session, now)?;

        let caller_id = caller_session.session_id.clone();
        let is_admin = caller_session.actions.contains("admin.revoke");
        let is_self = caller_id == target_session_id;

        // Check if caller is an ancestor of target
        let mut is_ancestor = false;
        {
            let inner = self.inner.read().unwrap();
            let mut curr = inner.sessions.get(target_session_id).cloned();
            while let Some(s) = curr {
                if let Some(pid) = &s.parent_session_id {
                    if pid == &caller_id {
                        is_ancestor = true;
                        break;
                    }
                    curr = inner.sessions.get(pid).cloned();
                } else {
                    break;
                }
            }
        }

        if !is_admin && !is_self && !is_ancestor {
            return Err(Status::permission_denied(
                "insufficient authority to revoke target session",
            ));
        }

        let mut inner = self.inner.write().unwrap();
        let mut targets = vec![target_session_id.to_string()];
        let mut idx = 0;
        while idx < targets.len() {
            let parent = targets[idx].clone();
            for sess in inner.sessions.values() {
                if sess.parent_session_id.as_deref() == Some(&parent)
                    && !targets.contains(&sess.session_id)
                {
                    targets.push(sess.session_id.clone());
                }
            }
            idx += 1;
        }

        let sess_dir = self.storage_dir.join("sessions");
        for id in &targets {
            if let Some(sess) = inner.sessions.get_mut(id) {
                sess.revoked_at = Some(now);
                if emergency {
                    for cred in &mut sess.credential_versions {
                        cred.revoked = true;
                    }
                }
                let sess_path = sess_dir.join(format!("{}.json", id));
                if let Ok(data) = serde_json::to_vec_pretty(&sess) {
                    let _ = write_atomic(&sess_path, &data);
                }
            }
        }

        let count = targets.len() as u32;
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        Ok((target_session_id.to_string(), now, count))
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;

        // A single write lock covers live authorization, idempotency lookup,
        // one-action consumption, and the idempotency insert, so concurrent
        // admissions linearize.
        let mut inner = self.inner.write().unwrap();
        let (session, _) = Self::resolve_token_locked(&inner, token, now)?;
        Self::check_hierarchy_locked(&inner, &session, now)?;

        let session_id = session.session_id.clone();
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
                    return Ok((record.operation_id, true, session_id));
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
            let session_sub_runs = self.subtree_active_runs_locked(&inner, &session_id);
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
                    let parent_sub_runs = self.subtree_active_runs_locked(&inner, &pid);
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

        // Create operation record with initial Accepted status
        let initial_event = OperationEvent {
            sequence: 1,
            timestamp: now,
            kind: EventKind::StateChange,
            payload: serde_json::json!({ "state": "accepted" }),
        };

        let op_record = StoredOperationRecord {
            operation_id: op_id,
            session_id: session_id.clone(),
            method: method.to_string(),
            project_id: project_id.map(String::from),
            canonical_intent_digest: canonical_request_digest.to_string(),
            request_spec_json: spec_json.to_string(),
            status: OperationStatus::Accepted,
            result: None,
            events: vec![initial_event],
            created_at: now,
            started_at: None,
            finished_at: None,
            last_updated_at: now,
            execution_lease_until: None,
            capacity_reserved: is_run,
            control_reserved: !is_run,
        };

        let idemp_record = StoredIdempotencyRecord {
            installation: self.installation.clone(),
            session_id: session_id.clone(),
            idempotency_key: idempotency_key.to_string(),
            method: method.to_string(),
            canonical_intent_digest: canonical_request_digest.to_string(),
            operation_id: op_id,
            created_at: now,
            completed_at: None,
            retention_until,
        };

        // 1. Write operation record to <storage_dir>/operations/<op_id>.json
        let op_path = self
            .storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        let op_data =
            serde_json::to_vec_pretty(&op_record).map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&op_path, &op_data).map_err(|e| Status::internal(e.to_string()))?;

        // 2. Write idempotency record to <storage_dir>/idempotency/<session_id>__<key>.json
        let idemp_file = safe_idempotency_filename(&session_id, idempotency_key);
        let idemp_path = self.storage_dir.join("idempotency").join(idemp_file);
        let idemp_data = serde_json::to_vec_pretty(&idemp_record)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&idemp_path, &idemp_data).map_err(|e| Status::internal(e.to_string()))?;

        // 3. Atomically consume one-action delegation if applicable
        if let Some(session_entry) = inner.sessions.get_mut(&session_id) {
            if let Some(ref mut oa) = session_entry.one_action {
                oa.consumed_operation_id = Some(op_id);
                let sess_path = self
                    .storage_dir
                    .join("sessions")
                    .join(format!("{}.json", session_id));
                if let Ok(sess_data) = serde_json::to_vec_pretty(&session_entry) {
                    let _ = write_atomic(&sess_path, &sess_data);
                }
            }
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
            policy_version: self.policy_generation(),
            request_digest: canonical_request_digest.to_string(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: op_id.to_string(),
            method: method.to_string(),
            outcome: outcome_str.to_string(),
            timestamp: now,
        };
        let _ = self.append_audit_locked(&mut inner, audit);

        // Update in-memory state
        inner.operations.insert(op_id, op_record);
        inner.idempotency.insert(
            (session_id.clone(), idempotency_key.to_string()),
            idemp_record,
        );

        drop(inner);
        Ok((op_id, false, session_id))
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
        write_atomic(&op_path, &op_data)?;

        // Update idempotency record on terminal status
        if is_terminal {
            let session_id = record.session_id.clone();
            let method = record.method.clone();
            let digest = record.canonical_intent_digest.clone();

            for idemp in inner.idempotency.values_mut() {
                if idemp.operation_id == *op_id {
                    idemp.completed_at = Some(now);
                    idemp.retention_until = now + self.config.result_retention_seconds;
                    let idemp_file =
                        safe_idempotency_filename(&idemp.session_id, &idemp.idempotency_key);
                    let idemp_path = self.storage_dir.join("idempotency").join(idemp_file);
                    if let Ok(idemp_data) = serde_json::to_vec_pretty(&idemp) {
                        let _ = write_atomic(&idemp_path, &idemp_data);
                    }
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
                policy_version: self.policy_generation(),
                request_digest: digest,
                peer_identity: None,
                executor: self.installation.clone(),
                operation_id: op_id.to_string(),
                method,
                outcome: outcome_str.to_string(),
                timestamp: now,
            };
            let _ = self.append_audit_locked(&mut inner, audit);
        }

        drop(inner);

        // Broadcast event to active watchers
        let senders = self.event_senders.read().unwrap();
        if let Some(tx) = senders.get(&op_id.to_string()) {
            let _ = tx.send(crate::pb::OperationEvent {
                sequence: next_seq,
                timestamp: now,
                kind: crate::pb::EventKind::StateChange as i32,
                payload: serde_json::json!({ "state": new_status.as_str() }).to_string(),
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
        write_atomic(&op_path, &op_data)?;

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
        write_atomic(&op_path, &data)?;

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
        write_atomic(&op_path, &data)?;

        drop(inner);

        // Broadcast event
        let senders = self.event_senders.read().unwrap();
        if let Some(tx) = senders.get(&op_id.to_string()) {
            let _ = tx.send(crate::pb::OperationEvent {
                sequence: event.sequence,
                timestamp: event.timestamp,
                kind: match event.kind {
                    EventKind::Stdout => crate::pb::EventKind::Stdout as i32,
                    EventKind::Stderr => crate::pb::EventKind::Stderr as i32,
                    EventKind::StateChange => crate::pb::EventKind::StateChange as i32,
                    EventKind::Progress => crate::pb::EventKind::Progress as i32,
                    EventKind::SecretRedacted => crate::pb::EventKind::SecretRedacted as i32,
                },
                payload: payload.to_string(),
            });
        }

        Ok(event)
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
    ) -> tokio::sync::broadcast::Receiver<crate::pb::OperationEvent> {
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
    ) -> Option<tokio::sync::broadcast::Sender<crate::pb::OperationEvent>> {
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
