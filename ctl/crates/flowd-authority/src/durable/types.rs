//! Types and atomic filesystem utilities for the durable operations store.

use crate::status::Status;
use forge_flowd_protocol::{
    OneActionBinding as ProtoOneActionBinding, OperationEvent, OperationId, OperationResult,
    OperationStatus, SessionConstraints, SessionInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DurableError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database missing: {0}")]
    MissingDatabase(String),
    #[error("storage full: {0}")]
    StorageFull(String),
    #[error("commit failed: {0}")]
    CommitFailed(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: OperationStatus,
        to: OperationStatus,
    },
    #[error("result expired: {0}")]
    ResultExpired(String),
    #[error("policy denied: {0}")]
    PolicyDenied(String),
    #[error("resource exhausted: {0}")]
    ResourceExhausted(String),
    #[error("internal serialization error: {0}")]
    Serialization(String),
    #[error("store locked: another process holds the lifetime lock at {}", path.display())]
    StoreLocked { path: std::path::PathBuf },
    /// A commit's outcome is ambiguous (record renamed, directory sync
    /// failed). Admissions are refused until the store is reopened and the
    /// record is reconciled.
    #[error(
        "recovery required: commit outcome of admission record {} is ambiguous ({reason}); \
         refusing admissions until the store is reopened",
        record_path.display()
    )]
    RecoveryRequired {
        record_path: std::path::PathBuf,
        reason: String,
    },
    /// The persisted recovery marker cannot be interpreted. The store refuses
    /// to open; a human must inspect it.
    #[error(
        "recovery marker {} is malformed ({reason}); refusing to open the store until a human \
         inspects it",
        marker_path.display()
    )]
    RecoveryMarkerMalformed {
        marker_path: std::path::PathBuf,
        reason: String,
    },
    /// A `control_plane.*` budget was exceeded (`crate::budgets`). The
    /// message names the key; it is never a generic internal error.
    #[error("{0}")]
    BudgetExceeded(crate::budgets::LimitExceeded),
}

impl From<crate::budgets::LimitExceeded> for DurableError {
    fn from(err: crate::budgets::LimitExceeded) -> Self {
        DurableError::BudgetExceeded(err)
    }
}

impl From<DurableError> for Status {
    fn from(err: DurableError) -> Self {
        match err {
            DurableError::MissingDatabase(msg) => Status::unavailable(msg),
            DurableError::StorageFull(msg) => Status::resource_exhausted(msg),
            DurableError::CommitFailed(msg) => Status::unavailable(msg),
            DurableError::NotFound(msg) => Status::not_found(msg),
            DurableError::Conflict(msg) => Status::already_exists(msg),
            DurableError::InvalidTransition { from, to } => Status::failed_precondition(format!(
                "invalid state transition from {:?} to {:?}",
                from, to
            )),
            DurableError::ResultExpired(msg) => {
                let text = if msg.to_lowercase().contains("result expired") {
                    msg
                } else {
                    format!("result expired: {}", msg)
                };
                Status::failed_precondition(text)
            }
            DurableError::PolicyDenied(msg) => Status::permission_denied(msg),
            DurableError::ResourceExhausted(msg) => Status::resource_exhausted(msg),
            DurableError::Serialization(msg) => Status::internal(msg),
            DurableError::Io(err) => Status::internal(err.to_string()),
            DurableError::StoreLocked { path } => Status::unavailable(format!(
                "store locked: another process holds the lifetime lock at {}",
                path.display()
            )),
            err @ DurableError::RecoveryRequired { .. } => Status::unavailable(err.to_string()),
            err @ DurableError::RecoveryMarkerMalformed { .. } => {
                Status::failed_precondition(err.to_string())
            }
            DurableError::BudgetExceeded(limit) => Status::invalid_argument(limit.to_string()),
        }
    }
}

/// Configuration parameters for durable operations store.
#[derive(Debug, Clone)]
pub struct DurableConfig {
    pub max_concurrent_operations: usize,
    pub control_reserved_slots: usize,
    pub max_idempotency_records: usize,
    pub result_retention_seconds: u64,
    pub max_storage_bytes: Option<u64>,
    pub max_db_bytes: Option<u64>, // backwards-compatible alias
    pub simulate_disk_full: Arc<AtomicBool>,
    pub simulate_commit_failure: Arc<AtomicBool>,
    /// The `control_plane:` budgets this store enforces (`crate::budgets`):
    /// delegation depth, rotation overlap, output event size. Its
    /// `result_retention_secs` is the operator-facing key for
    /// `result_retention_seconds` above; [`DurableConfig::with_control_plane`]
    /// is the one place that copies it across, so config.yaml has one key.
    pub control_plane: crate::budgets::ControlPlaneBudgets,
}

impl Default for DurableConfig {
    fn default() -> Self {
        let control_plane = crate::budgets::ControlPlaneBudgets::default();
        Self {
            max_concurrent_operations: 10,
            control_reserved_slots: 2,
            max_idempotency_records: 10000,
            result_retention_seconds: control_plane.result_retention_secs, // 7 days default
            max_storage_bytes: None,
            max_db_bytes: None,
            simulate_disk_full: Arc::new(AtomicBool::new(false)),
            simulate_commit_failure: Arc::new(AtomicBool::new(false)),
            control_plane,
        }
    }
}

impl DurableConfig {
    /// The defaults with the operator's `control_plane:` block applied —
    /// the only constructor `config.yaml` reaches this struct through.
    pub fn with_control_plane(control_plane: crate::budgets::ControlPlaneBudgets) -> Self {
        Self {
            result_retention_seconds: control_plane.result_retention_secs,
            control_plane,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCredentialVersion {
    pub credential_id: String,
    pub session_id: String,
    pub verifier_sha256: [u8; 32],
    pub created_at: u64,
    pub expires_at: u64,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOneAction {
    pub canonical_request_digest: String,
    pub consumed_operation_id: Option<OperationId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSession {
    pub session_id: String,
    /// The OS uid the session was created for: the bootstrapping process's
    /// uid for a root session, inherited by every session delegated from
    /// it. The v2 gate matches and audits policy with it, never uid 0.
    /// `default` lets a session file written before this field still load.
    #[serde(default)]
    pub uid: u32,
    pub parent_session_id: Option<String>,
    pub depth: u32,
    pub actions: HashSet<String>,
    pub project_id: Option<String>,
    pub constraints: SessionConstraints,
    pub may_delegate: bool,
    pub created_at: u64,
    pub expires_at: u64,
    pub absolute_not_after: u64,
    pub revoked_at: Option<u64>,
    /// Policy generation at which this session was revoked (set together
    /// with `revoked_at`, under the mutation lock). Any admission whose
    /// recorded generation is at or past this value was checked against a
    /// stale view and must not be live.
    #[serde(default)]
    pub revoked_generation: Option<u64>,
    pub credential_versions: Vec<StoredCredentialVersion>,
    pub one_action: Option<StoredOneAction>,
    pub delegation_history: Vec<u64>,
    /// `kind/subject` keys (a secret, grant or executor key) this session was
    /// bound to, so a revocation of one can find the sessions that hold it.
    #[serde(default)]
    pub bound_subjects: Vec<String>,
}

/// Revocation status of a session as reported by lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRevocation {
    /// Unix seconds when the session was revoked.
    pub revoked_at: u64,
    /// Policy generation the revocation was committed at.
    pub policy_generation: u64,
}

impl StoredSession {
    pub fn to_session_info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            depth: self.depth,
            actions: self.actions.iter().cloned().collect(),
            project_id: self.project_id.clone(),
            constraints: self.constraints.clone(),
            may_delegate: self.may_delegate,
            created_at: self.created_at,
            expires_at: self.expires_at,
            absolute_not_after: self.absolute_not_after,
            revoked: self.revoked_at.is_some(),
            one_action_binding: self.one_action.as_ref().map(|oa| ProtoOneActionBinding {
                canonical_request_digest: oa.canonical_request_digest.clone(),
                consumed_operation_id: oa.consumed_operation_id,
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOperationRecord {
    pub operation_id: OperationId,
    pub session_id: String,
    pub method: String,
    pub project_id: Option<String>,
    pub canonical_intent_digest: String,
    pub request_spec_json: String,
    pub status: OperationStatus,
    pub result: Option<OperationResult>,
    pub events: Vec<OperationEvent>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub last_updated_at: u64,
    pub execution_lease_until: Option<u64>,
    pub capacity_reserved: bool,
    pub control_reserved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredIdempotencyRecord {
    pub installation: String,
    pub session_id: String,
    pub idempotency_key: String,
    pub method: String,
    pub canonical_intent_digest: String,
    pub operation_id: OperationId,
    pub created_at: u64,
    pub completed_at: Option<u64>,
    pub retention_until: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecord {
    pub session_id: String,
    pub issuing_controller: Option<String>,
    pub delegation_id: Option<String>,
    pub policy_version: u64,
    pub request_digest: String,
    pub peer_identity: Option<String>,
    pub executor: String,
    pub operation_id: String,
    pub method: String,
    pub outcome: String,
    pub timestamp: u64,
}

/// What one admission decided, with the admitted session's uid and project
/// binding read in the same locked step. The v2 gate hands the uid and
/// project to policy and audit, so neither is looked up a second time.
#[derive(Debug, Clone)]
pub struct AdmittedOperation {
    pub operation_id: OperationId,
    /// True when an identical earlier request (same session and
    /// idempotency key) was found; nothing new was admitted.
    pub recovered: bool,
    pub session_id: String,
    /// The admitted session's uid ([`StoredSession::uid`]).
    pub uid: u32,
    /// The project the session is bound to, if any.
    pub project_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthorizedContext {
    pub session_id: String,
    /// The stored session's uid (see [`StoredSession::uid`]).
    pub uid: u32,
    pub parent_session_id: Option<String>,
    pub depth: u32,
    pub actions: HashSet<String>,
    pub project_id: Option<String>,
    pub policy_generation: u64,
}

/// Hex encode bytes.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// SHA-256 digest computation.
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Generate >=256 bits of cryptographic random secret material and its SHA-256 verifier.
pub fn generate_credential() -> (String, [u8; 32]) {
    let mut secret_bytes = [0u8; 32];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut secret_bytes)
        .expect("system crypto RNG must be available");
    let token = hex_encode(&secret_bytes);
    let verifier = sha256_digest(token.as_bytes());
    (token, verifier)
}

// =============================================================================
// Fault injection: the single test-only surface for crashing the store at a
// persistence boundary. Production code never arms a fault; the checks are
// one thread-local read each.
// =============================================================================

macro_rules! fault_points {
    ($( $(#[$doc:meta])* $boundary:ident => $before:ident, $after:ident; )*) => {
        /// A persistence boundary of the durable store: one on-disk write (or
        /// removal) whose crash semantics matter. Each boundary owns a
        /// `Before` and an `After` [`FaultPoint`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Boundary {
            $( $(#[$doc])* $boundary, )*
        }

        /// Every point at which a simulated crash can interrupt the store:
        /// immediately before and immediately after each [`Boundary`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum FaultPoint {
            $( $before, $after, )*
        }

        impl Boundary {
            /// Every boundary, in declaration order.
            pub const ALL: &[Boundary] = &[$( Boundary::$boundary, )*];

            /// The fault point just before this boundary's write.
            pub const fn before(self) -> FaultPoint {
                match self { $( Boundary::$boundary => FaultPoint::$before, )* }
            }

            /// The fault point just after this boundary's write.
            pub const fn after(self) -> FaultPoint {
                match self { $( Boundary::$boundary => FaultPoint::$after, )* }
            }
        }

        impl FaultPoint {
            /// Every fault point, in declaration order. Generated from the
            /// same list as the enum, so it cannot fall out of step.
            pub const ALL: &[FaultPoint] = &[$( FaultPoint::$before, FaultPoint::$after, )*];

            /// The boundary this point belongs to.
            pub const fn boundary(self) -> Boundary {
                match self { $( FaultPoint::$before | FaultPoint::$after => Boundary::$boundary, )* }
            }

            /// Whether this is the `Before` point of its boundary.
            pub const fn is_before(self) -> bool {
                match self { $( FaultPoint::$before => true, FaultPoint::$after => false, )* }
            }
        }
    };
}

fault_points! {
    /// Canonical `admissions/<op>.json` write: the admission commit point.
    AdmissionRecord => AdmissionRecordBefore, AdmissionRecordAfter;
    /// Derived `operations/<op>.json` written right after an admission commits.
    AdmissionOperation => AdmissionOperationBefore, AdmissionOperationAfter;
    /// Every rewrite of `operations/<op>.json` after admission (status,
    /// result, lease, event, capacity release, crash reconciliation).
    OperationLifecycle => OperationLifecycleBefore, OperationLifecycleAfter;
    /// Repair or refusal rewrite of an operation file while indexes are
    /// rebuilt on open.
    RecoveredOperation => RecoveredOperationBefore, RecoveredOperationAfter;
    /// `sessions/<id>.json` write (bootstrap, enroll, delegate, rotate, revoke).
    SessionRecord => SessionRecordBefore, SessionRecordAfter;
    /// `policy-generation.json` write.
    PolicyGeneration => PolicyGenerationBefore, PolicyGenerationAfter;
    /// `recovery-required.json` write on an ambiguous admission commit.
    RecoveryMarker => RecoveryMarkerBefore, RecoveryMarkerAfter;
    /// Removal of `recovery-required.json` once the marker is resolved on open.
    RecoveryMarkerRemoval => RecoveryMarkerRemovalBefore, RecoveryMarkerRemovalAfter;
    /// `audit.jsonl` append.
    AuditAppend => AuditAppendBefore, AuditAppendAfter;
}

/// What a fault does when its point is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultKind {
    /// Return an error as if the process had died there. Valid at `Before`
    /// and `After` points.
    Crash,
    /// The data write of the boundary fails with `ENOSPC`; nothing is
    /// renamed into place. Armed on the boundary's `Before` point.
    DiskFull,
    /// The rename lands and the parent-directory sync fails, leaving the
    /// commit ambiguous. Armed on the boundary's `Before` point.
    DirectorySync,
}

/// An armed fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fault {
    pub point: FaultPoint,
    pub kind: FaultKind,
}

thread_local! {
    static ARMED_FAULTS: std::cell::RefCell<Vec<Fault>> = const { std::cell::RefCell::new(Vec::new()) };
    static TRIPPED_FAULTS: std::cell::RefCell<Vec<Fault>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Test hook: arm a fault on the current thread. Every time the store reaches
/// `point` on this thread while the fault is armed it fails as `kind`
/// describes. Several faults may be armed at once.
pub fn arm_fault(point: FaultPoint, kind: FaultKind) {
    ARMED_FAULTS.with(|f| f.borrow_mut().push(Fault { point, kind }));
}

/// Test hook: disarm every fault on the current thread. Returns the faults
/// that tripped since they were armed, in order, so a test can prove its
/// points were reached.
pub fn disarm_faults() -> Vec<Fault> {
    ARMED_FAULTS.with(|f| f.borrow_mut().clear());
    TRIPPED_FAULTS.with(|f| std::mem::take(&mut *f.borrow_mut()))
}

fn armed_at(point: FaultPoint, kind: FaultKind) -> Option<Fault> {
    let fault = Fault { point, kind };
    let armed = ARMED_FAULTS.with(|f| f.borrow().contains(&fault));
    if armed {
        TRIPPED_FAULTS.with(|f| f.borrow_mut().push(fault));
        Some(fault)
    } else {
        None
    }
}

/// Fail if a [`FaultKind::Crash`] is armed at `point`.
pub fn fault_check(point: FaultPoint) -> Result<(), std::io::Error> {
    match armed_at(point, FaultKind::Crash) {
        Some(_) => Err(std::io::Error::other(format!(
            "simulated crash at {point:?}"
        ))),
        None => Ok(()),
    }
}

fn disk_full_check(boundary: Boundary) -> Result<(), std::io::Error> {
    match armed_at(boundary.before(), FaultKind::DiskFull) {
        Some(_) => Err(std::io::Error::from_raw_os_error(ENOSPC)),
        None => Ok(()),
    }
}

fn parent_sync_fault_check(boundary: Boundary) -> Result<(), std::io::Error> {
    match armed_at(boundary.before(), FaultKind::DirectorySync) {
        Some(_) => Err(std::io::Error::other(
            "simulated parent directory sync failure",
        )),
        None => Ok(()),
    }
}

/// `ENOSPC` on every supported platform.
pub const ENOSPC: i32 = 28;

/// Perform a non-atomic data write of `boundary` with its faults applied:
/// `Before` crash, disk-full, then the write, then the `After` crash.
pub fn guarded_write<T>(
    boundary: Boundary,
    write: impl FnOnce() -> Result<T, std::io::Error>,
) -> Result<T, std::io::Error> {
    fault_check(boundary.before())?;
    disk_full_check(boundary)?;
    let out = write()?;
    fault_check(boundary.after())?;
    Ok(out)
}

/// Failure of an atomic write, tagged with whether the rename had already
/// landed. `renamed == false` means nothing visible changed on disk and the
/// caller may retry. `renamed == true` means the target file is in place but
/// its directory entry was not synced: the outcome is ambiguous across a
/// crash.
#[derive(Debug)]
pub struct AtomicWriteError {
    pub renamed: bool,
    pub source: std::io::Error,
}

impl std::fmt::Display for AtomicWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.renamed {
            write!(
                f,
                "parent directory sync failed after rename: {}",
                self.source
            )
        } else {
            write!(f, "{}", self.source)
        }
    }
}

impl std::error::Error for AtomicWriteError {}

/// Atomically write data to target path using Kubelet-style rename and fsync.
/// Writes to `<target_path>.tmp.<pid>_<counter>`, flushes, `sync_all()`,
/// atomically renames to `<target_path>`, and syncs parent directory.
///
/// No fault injection applies here; every write that is a persistence
/// boundary of the store goes through [`write_atomic_at`] instead.
pub fn write_atomic(target_path: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    write_atomic_staged(target_path, data).map_err(|e| e.source)
}

/// [`write_atomic`] that reports whether a failure happened before or after
/// the rename, for callers that must treat the two outcomes differently.
pub fn write_atomic_staged(target_path: &Path, data: &[u8]) -> Result<(), AtomicWriteError> {
    write_atomic_staged_at(None, target_path, data)
}

/// [`write_atomic`] as the persistence boundary `boundary`: a crash armed on
/// its `Before` point fails before anything is written, one on its `After`
/// point fails once the file is durably in place.
pub fn write_atomic_at(
    boundary: Boundary,
    target_path: &Path,
    data: &[u8],
) -> Result<(), std::io::Error> {
    fault_check(boundary.before())?;
    write_atomic_staged_at(Some(boundary), target_path, data).map_err(|e| e.source)?;
    fault_check(boundary.after())
}

/// The staged write with the data-write and directory-sync faults of
/// `boundary` applied. Crash points are left to the caller, which may need to
/// tell an `After` crash apart from an ambiguous commit.
pub fn write_atomic_staged_at(
    boundary: Option<Boundary>,
    target_path: &Path,
    data: &[u8],
) -> Result<(), AtomicWriteError> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);

    let before = |source: std::io::Error| AtomicWriteError {
        renamed: false,
        source,
    };

    let parent = target_path
        .parent()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "target has no parent directory",
            )
        })
        .map_err(before)?;
    std::fs::create_dir_all(parent).map_err(before)?;

    let file_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("object");
    let tmp_path = parent.join(format!("{}.tmp.{}_{}", file_name, pid, counter));

    let write_res = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(before)?;

        use std::io::Write;
        if let Some(b) = boundary {
            disk_full_check(b).map_err(before)?;
        }
        file.write_all(data).map_err(before)?;
        file.flush().map_err(before)?;
        file.sync_all().map_err(before)?;
        drop(file);

        std::fs::rename(&tmp_path, target_path).map_err(before)?;

        // The rename is only durable once the parent directory entry is
        // synced. A failure here must surface to the caller, otherwise a
        // lost commit could be acknowledged as success.
        let after = |source: std::io::Error| AtomicWriteError {
            renamed: true,
            source,
        };
        if let Some(b) = boundary {
            parent_sync_fault_check(b).map_err(after)?;
        }
        let parent_dir = std::fs::File::open(parent).map_err(after)?;
        parent_dir.sync_all().map_err(after)?;

        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    write_res
}

/// Recursively sweep and delete any leftover `*.tmp.*` files in a directory.
pub fn sweep_temp_files(dir: &Path) -> Result<usize, std::io::Error> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut swept = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.contains(".tmp.") {
                    let _ = std::fs::remove_file(&path);
                    swept += 1;
                }
            }
        } else if path.is_dir() {
            swept += sweep_temp_files(&path)?;
        }
    }
    Ok(swept)
}

/// Calculate total byte size of files in a directory recursively.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total += meta.len();
                }
            } else if p.is_dir() {
                total += dir_size(&p);
            }
        }
    }
    total
}

/// Map session_id and idempotency_key to safe filename.
pub fn safe_idempotency_filename(session_id: &str, key: &str) -> String {
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        format!("{}__{}.json", session_id, key)
    } else {
        let mut safe_key = String::new();
        for b in key.as_bytes() {
            if b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' {
                safe_key.push(*b as char);
            } else {
                use std::fmt::Write;
                let _ = write!(safe_key, "%{:02X}", b);
            }
        }
        format!("{}__{}.json", session_id, safe_key)
    }
}
