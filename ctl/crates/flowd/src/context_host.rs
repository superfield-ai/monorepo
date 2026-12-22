//! The context domain service (`ctx-flowd-service`,
//! `docs/contextctl/architecture.md` §§2, 6, 7.1), hosted in flowd.
//!
//! This is the domain half, free of any wire type: each method takes a
//! namespace the transport layer has already authorized the caller for, checks
//! the configured limits *before* anything is made durable, does the work
//! against the namespace's [`contextctl::store::NamespaceStore`], and records
//! what it cost. [`crate::context_service`] is the gRPC half that resolves the
//! bearer credential to a session and calls in here.
//!
//! What it enforces, every limit named by its `control_plane.context_*` key:
//!
//! - namespace, record, artifact, event, selector and history limits at
//!   admission, so an over-capacity mutation is refused before it is
//!   acknowledged and never half-applied;
//! - separate in-flight reservations for capture, reads and maintenance, so
//!   none can starve another and overload is a refusal, not a queue;
//! - exact reads only: an evidence read larger than its limit is refused,
//!   never truncated;
//! - redaction: nothing recorded in metrics, logs or status carries a request
//!   body, a bearer credential or a name the reader is not scoped to.
//!
//! Nothing here decides who may do what: authority comes from the session the
//! transport resolved. Content a caller supplies, however it is worded, never
//! widens it.

use contextctl::capture::{
    AdapterDeclaration, CaptureClass, CaptureStream, EventId, EventInput, Outcome, Truncation,
};
use contextctl::schema::{validate_identifier, Digest, Identifier, ProducerId, StreamId};
use contextctl::store::{
    CommitRequest, IdempotencyKey, Limits, NamespaceStore, ObjectPath, StoreError,
};
use flowd_authority::budgets::{ControlPlaneBudgets, LimitExceeded};
use flowd_authority::context_ops::{ContextOperationRuntime, NamespaceLimits, PoolReservations};
use forge_flowd_protocol::InstallProfile;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The protocol version of the context service.
pub const CONTEXT_PROTOCOL_VERSION: u32 = 1;
/// The version of the declared service targets below.
pub const TARGETS_VERSION: &str = "context-targets/1";
/// Capabilities this server implements, as a client names them.
pub const CAPABILITIES: &[&str] = &[
    "publish_source/1",
    "capture/1",
    "evidence_read/1",
    "artifacts/1",
    "status/1",
];

/// Latency samples kept per operation. A p95 over fewer than
/// [`MIN_TARGET_SAMPLES`] is not a measurement.
const SAMPLE_WINDOW: usize = 512;
pub const MIN_TARGET_SAMPLES: usize = 20;
const LOG_LINES: usize = 64;

/// Declared p95 latency targets by operation (milliseconds). A target is only
/// ever *advertised as met* with at least [`MIN_TARGET_SAMPLES`] measurements
/// inside it; an unmeasured target is listed as declared and not met.
pub const SERVICE_TARGETS: &[(&str, u64)] = &[
    ("publish_source", 500),
    ("capture", 500),
    ("read_evidence", 250),
    ("stage_artifact", 2_000),
    ("read_artifact", 2_000),
    ("status", 250),
];

/// Why a request was refused or failed, with nothing in it a reader of a
/// different scope should not see.
#[derive(Debug)]
pub enum ContextError {
    /// Malformed input; the message never echoes the offending value.
    Invalid(String),
    /// A configured limit, named by its key.
    Limit(LimitExceeded),
    /// A separate reservation is full.
    Busy {
        pool: &'static str,
        key: &'static str,
        limit: u32,
    },
    /// Absent, or not visible to this scope: the two are indistinguishable.
    NotFound,
    /// A precondition or idempotency conflict.
    Conflict(&'static str),
    /// The store refused or failed; only a class, never its text.
    Store(&'static str),
}

impl std::fmt::Display for ContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContextError::Invalid(m) => write!(f, "invalid request: {m}"),
            ContextError::Limit(l) => write!(f, "{l}"),
            ContextError::Busy { pool, key, limit } => write!(
                f,
                "control_plane.{key} exceeded: {limit} {pool} request(s) already in flight; nothing was accepted"
            ),
            ContextError::NotFound => write!(f, "not found"),
            ContextError::Conflict(m) => write!(f, "conflict: {m}"),
            ContextError::Store(m) => write!(f, "store: {m}"),
        }
    }
}

impl std::error::Error for ContextError {}

fn store_error(e: StoreError) -> ContextError {
    match e {
        StoreError::ExpectedHeadMismatch { .. } => {
            ContextError::Conflict("the record has moved since the revision named")
        }
        StoreError::IdempotencyConflict { .. } => {
            ContextError::Conflict("the idempotency key was used with a different request")
        }
        StoreError::ObjectExists { .. } => ContextError::Conflict("that revision already exists"),
        StoreError::TooLarge { .. } => {
            ContextError::Invalid("payload larger than the store accepts".into())
        }
        StoreError::Locked(_) => ContextError::Store("namespace is held by another writer"),
        StoreError::Schema(_) | StoreError::InvalidPath(_) => {
            ContextError::Invalid("an identifier is not valid".into())
        }
        _ => ContextError::Store("the namespace store could not complete the request"),
    }
}

// --- reservations -----------------------------------------------------

/// One in-flight reservation.
pub struct Pool {
    name: &'static str,
    key: &'static str,
    limit: u32,
    in_flight: AtomicU32,
    refused: AtomicU64,
}

pub struct Permit<'a>(&'a Pool);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Pool {
    fn new(name: &'static str, key: &'static str, limit: u32) -> Self {
        Pool {
            name,
            key,
            limit,
            in_flight: AtomicU32::new(0),
            refused: AtomicU64::new(0),
        }
    }

    fn acquire(&self) -> Result<Permit<'_>, ContextError> {
        let mut seen = self.in_flight.load(Ordering::SeqCst);
        loop {
            if seen >= self.limit {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(ContextError::Busy {
                    pool: self.name,
                    key: self.key,
                    limit: self.limit,
                });
            }
            match self.in_flight.compare_exchange(
                seen,
                seen + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(Permit(self)),
                Err(now) => seen = now,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolKind {
    Capture,
    Reads,
    Maintenance,
}

// --- metrics ----------------------------------------------------------

#[derive(Default, Clone)]
struct OpStats {
    count: u64,
    errors: u64,
    samples: VecDeque<u64>,
    bytes_in: u64,
    bytes_out: u64,
}

impl OpStats {
    fn note(&mut self, millis: u64, ok: bool, bytes_in: u64, bytes_out: u64) {
        self.count += 1;
        if !ok {
            self.errors += 1;
        }
        self.bytes_in += bytes_in;
        self.bytes_out += bytes_out;
        if self.samples.len() == SAMPLE_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(millis);
    }

    fn percentile(&self, p: usize) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let mut v: Vec<u64> = self.samples.iter().copied().collect();
        v.sort_unstable();
        v[((v.len() * p).div_ceil(100))
            .saturating_sub(1)
            .min(v.len() - 1)]
    }
}

#[derive(Default)]
struct Metrics {
    /// Per namespace, per operation: what a scoped status reads.
    by_namespace: BTreeMap<String, BTreeMap<&'static str, OpStats>>,
    /// Per operation across namespaces: what service targets are measured on.
    overall: BTreeMap<&'static str, OpStats>,
    log: BTreeMap<String, VecDeque<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationStat {
    pub operation: String,
    pub count: u64,
    pub errors: u64,
    pub p50_millis: u64,
    pub p95_millis: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetStatus {
    pub operation: String,
    pub target_p95_millis: u64,
    pub measured_p95_millis: u64,
    pub samples: u64,
    pub met: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolStatus {
    pub name: String,
    pub limit: u32,
    pub in_flight: u32,
    pub refused: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleOp {
    pub operation_id: String,
    pub state: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub namespace: String,
    pub head_commit_seq: u64,
    pub records: u32,
    pub artifacts: u32,
    pub pinned_artifacts: u32,
    pub stats: Vec<OperationStat>,
    pub pools: Vec<PoolStatus>,
    pub recent_log: Vec<String>,
    pub operations: Vec<VisibleOp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guarantee {
    pub name: &'static str,
    pub statement: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub protocol_version: u32,
    pub targets_version: &'static str,
    pub capabilities: Vec<String>,
    pub unsupported: Vec<String>,
    pub install_profile: &'static str,
    pub guarantees: Vec<Guarantee>,
    pub not_guaranteed: Vec<&'static str>,
    pub targets: Vec<TargetStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub revision: String,
    pub digest: String,
    pub commit_seq: u64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub digest: String,
    pub bytes: u64,
    pub commit_seq: u64,
    pub already_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOutcomeView {
    pub kind: &'static str,
    pub producer: String,
    pub incarnation: u64,
    pub sequence: u64,
    pub capture_pos: u64,
    pub commit_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureView {
    pub outcomes: Vec<CaptureOutcomeView>,
    pub accepted: u64,
    pub gaps: Vec<String>,
    pub recovered: u32,
    pub lost: u32,
}

/// The adapter a capture request declares, still unvalidated.
#[derive(Debug, Clone, Default)]
pub struct AdapterRequest {
    pub class: String,
    pub payload_limit_bytes: u64,
    pub truncation: String,
    pub max_admission: u32,
}

#[derive(Debug, Clone)]
pub struct CaptureEventInput {
    pub producer: String,
    pub incarnation: u64,
    pub sequence: u64,
    pub source_time: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct PublishInput {
    pub source_id: String,
    pub content: Vec<u8>,
    pub idempotency_key: String,
    pub expected_revision: String,
    pub expect_absent: bool,
}

/// Remove anything that looks like a bearer credential or a long opaque token
/// from text on its way into a log or a status reply.
pub fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, word) in text.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        let opaque = word.len() >= 32
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='));
        if lower == "bearer" || lower.starts_with("bearer:") || opaque {
            out.push_str("[redacted]");
        } else {
            out.push_str(word);
        }
    }
    if lower_contains_bearer_prefix(text) {
        return "[redacted]".to_string();
    }
    out
}

fn lower_contains_bearer_prefix(text: &str) -> bool {
    text.to_ascii_lowercase().contains("authorization:")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct ContextHost {
    root: PathBuf,
    limits: ControlPlaneBudgets,
    profile: InstallProfile,
    stores: Mutex<BTreeMap<String, Arc<NamespaceStore>>>,
    runtime: ContextOperationRuntime,
    capture: Pool,
    reads: Pool,
    maintenance: Pool,
    metrics: Mutex<Metrics>,
}

impl ContextHost {
    /// Open the host over `root`: `root/namespaces/<ns>` holds each namespace's
    /// store and `root/operations` the operation runtime.
    pub fn open(
        root: &Path,
        limits: ControlPlaneBudgets,
        profile: InstallProfile,
    ) -> Result<Self, String> {
        limits.validate()?;
        std::fs::create_dir_all(root.join("namespaces")).map_err(|e| e.to_string())?;
        let runtime = ContextOperationRuntime::open(&root.join("operations"), now_secs())
            .map_err(|e| e.to_string())?;
        Ok(ContextHost {
            root: root.to_path_buf(),
            capture: Pool::new(
                "capture",
                "context_capture_concurrency",
                limits.context_capture_concurrency,
            ),
            reads: Pool::new(
                "read",
                "context_read_concurrency",
                limits.context_read_concurrency,
            ),
            maintenance: Pool::new(
                "maintenance",
                "context_maintenance_concurrency",
                limits.context_maintenance_concurrency,
            ),
            limits,
            profile,
            stores: Mutex::new(BTreeMap::new()),
            runtime,
            metrics: Mutex::new(Metrics::default()),
        })
    }

    pub fn limits(&self) -> &ControlPlaneBudgets {
        &self.limits
    }

    pub fn runtime(&self) -> &ContextOperationRuntime {
        &self.runtime
    }

    fn pool(&self, kind: PoolKind) -> &Pool {
        match kind {
            PoolKind::Capture => &self.capture,
            PoolKind::Reads => &self.reads,
            PoolKind::Maintenance => &self.maintenance,
        }
    }

    /// Reserve a slot in `kind`'s pool or refuse by key.
    pub fn reserve(&self, kind: PoolKind) -> Result<Permit<'_>, ContextError> {
        self.pool(kind).acquire()
    }

    fn selector(&self, what: &'static str, value: &str) -> Result<(), ContextError> {
        if value.len() as u64 > u64::from(self.limits.context_max_selector_bytes) {
            return Err(ContextError::Limit(LimitExceeded::new(
                "context_max_selector_bytes",
                u64::from(self.limits.context_max_selector_bytes),
                value.len() as u64,
                "bytes",
            )));
        }
        validate_identifier(what, value)
            .map_err(|_| ContextError::Invalid(format!("{what} is not a valid identifier")))
    }

    fn namespace_dir(&self, ns: &str) -> PathBuf {
        self.root.join("namespaces").join(ns)
    }

    fn count_entries(dir: &Path) -> u32 {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .count() as u32
            })
            .unwrap_or(0)
    }

    /// The namespace's store, opened on first use under the namespace limit.
    fn store(&self, ns: &str) -> Result<Arc<NamespaceStore>, ContextError> {
        self.selector("namespace", ns)?;
        let mut stores = self.stores.lock().unwrap();
        if let Some(s) = stores.get(ns) {
            return Ok(Arc::clone(s));
        }
        let existing = Self::count_entries(&self.root.join("namespaces"));
        if !self.namespace_dir(ns).exists()
            && u64::from(existing) >= u64::from(self.limits.context_max_namespaces)
        {
            return Err(ContextError::Limit(LimitExceeded::new(
                "context_max_namespaces",
                u64::from(self.limits.context_max_namespaces),
                u64::from(existing) + 1,
                "namespaces",
            )));
        }
        let id = contextctl::schema::NamespaceId::new(ns)
            .map_err(|_| ContextError::Invalid("namespace is not a valid identifier".into()))?;
        let store = NamespaceStore::open_with(
            &self.root.join("namespaces"),
            &id,
            Arc::new(contextctl::store::NoFaults),
            Limits {
                max_object_bytes: self.limits.context_max_record_bytes,
                max_artifact_bytes: self.limits.context_max_artifact_bytes,
            },
        )
        .map_err(store_error)?;
        let store = Arc::new(store);
        stores.insert(ns.to_string(), Arc::clone(&store));
        // The operation runtime's per-namespace limits take their capture,
        // read and maintenance reservations from the same keys.
        if self.runtime.limits(ns).is_none() {
            let _ = self.runtime.declare_limits(
                ns,
                NamespaceLimits {
                    max_operations: 64,
                    per_domain_concurrency: 2,
                    per_domain_operations: 16,
                    max_retry_attempts: 3,
                    max_deadline_secs: 86_400,
                    pool_concurrency: PoolReservations {
                        capture: self.limits.context_capture_concurrency,
                        reads: self.limits.context_read_concurrency,
                        maintenance: self.limits.context_maintenance_concurrency,
                    },
                },
            );
        }
        Ok(store)
    }

    fn epoch(store: &NamespaceStore) -> u64 {
        match store.current_epoch() {
            0 => store.issue_epoch(),
            e => e,
        }
    }

    fn check_history(&self, store: &NamespaceStore, adding: u64) -> Result<(), ContextError> {
        let reach = store.head_commit_seq() + adding;
        if reach > self.limits.context_max_history_commits {
            return Err(ContextError::Limit(LimitExceeded::new(
                "context_max_history_commits",
                self.limits.context_max_history_commits,
                reach,
                "commits",
            )));
        }
        Ok(())
    }

    // --- operations -----------------------------------------------------

    pub fn handshake(&self, version: u32, requested: &[String]) -> Result<Handshake, ContextError> {
        if version != CONTEXT_PROTOCOL_VERSION {
            return Err(ContextError::Invalid(format!(
                "protocol version {version} is not supported; this server speaks {CONTEXT_PROTOCOL_VERSION}"
            )));
        }
        let (supported, unsupported): (Vec<String>, Vec<String>) = requested
            .iter()
            .cloned()
            .partition(|c| CAPABILITIES.contains(&c.as_str()));
        let (guarantees, not_guaranteed): (Vec<Guarantee>, Vec<&'static str>) = match self.profile {
            InstallProfile::Protected => (
                vec![
                    Guarantee {
                        name: "authenticated_carrier",
                        statement: "every request is resolved to a session by bearer credential over the authenticated carrier",
                    },
                    Guarantee {
                        name: "exclusive_namespace_writer",
                        statement: "one flowd process holds each namespace's write lock",
                    },
                    Guarantee {
                        name: "store_custody",
                        statement: "the namespace stores are owned by the flowd service account; session users have no path to them",
                    },
                ],
                vec!["protection from the flowd service account itself"],
            ),
            // Another process of the one product account could reach the stores, so custody is not claimed for a closed
            // account either.
            InstallProfile::Developer | InstallProfile::ProtectedClosedAccount => (
                vec![
                    Guarantee {
                        name: "authenticated_carrier",
                        statement: "every request is resolved to a session by bearer credential over the authenticated carrier",
                    },
                    Guarantee {
                        name: "exclusive_namespace_writer",
                        statement: "one flowd process holds each namespace's write lock",
                    },
                ],
                vec![
                    "store custody: a same-user process can read or change the namespace stores directly",
                    "protection from the user who runs flowd",
                ],
            ),
        };
        Ok(Handshake {
            protocol_version: CONTEXT_PROTOCOL_VERSION,
            targets_version: TARGETS_VERSION,
            capabilities: supported,
            unsupported,
            install_profile: self.profile.as_str(),
            guarantees,
            not_guaranteed,
            targets: self.targets(),
        })
    }

    /// The declared targets with what has been measured; `met` only with
    /// enough samples inside the target.
    pub fn targets(&self) -> Vec<TargetStatus> {
        let m = self.metrics.lock().unwrap();
        SERVICE_TARGETS
            .iter()
            .map(|(op, target)| {
                let stats = m.overall.get(op);
                let samples = stats.map(|s| s.samples.len()).unwrap_or(0);
                let p95 = stats.map(|s| s.percentile(95)).unwrap_or(0);
                TargetStatus {
                    operation: (*op).to_string(),
                    target_p95_millis: *target,
                    measured_p95_millis: p95,
                    samples: samples as u64,
                    met: samples >= MIN_TARGET_SAMPLES && p95 <= *target,
                }
            })
            .collect()
    }

    pub fn publish_source(
        &self,
        ns: &str,
        principal: &str,
        input: PublishInput,
    ) -> Result<Published, ContextError> {
        self.measured("publish_source", ns, input.content.len() as u64, || {
            let _permit = self.reserve(PoolKind::Capture)?;
            self.selector("source", &input.source_id)?;
            if !input.idempotency_key.is_empty() {
                self.selector("idempotency key", &input.idempotency_key)?;
            }
            if !input.expected_revision.is_empty() {
                self.selector("revision", &input.expected_revision)?;
            }
            let bytes = input.content.len() as u64;
            if bytes > self.limits.context_max_record_bytes {
                return Err(ContextError::Limit(LimitExceeded::new(
                    "context_max_record_bytes",
                    self.limits.context_max_record_bytes,
                    bytes,
                    "bytes",
                )));
            }
            let store = self.store(ns)?;
            self.check_history(&store, 1)?;
            let head_key = format!("sources/{}", input.source_id);
            let is_new = store.head(&head_key).is_none();
            if is_new {
                let records = store.heads().len() as u64;
                if records >= u64::from(self.limits.context_max_records_per_namespace) {
                    return Err(ContextError::Limit(LimitExceeded::new(
                        "context_max_records_per_namespace",
                        u64::from(self.limits.context_max_records_per_namespace),
                        records + 1,
                        "records",
                    )));
                }
            }
            let digest = contextctl::sha256_hex(&input.content);
            let revision: String = digest.chars().take(32).collect();
            let path = ObjectPath::revision("sources", &input.source_id, &revision)
                .map_err(store_error)?;
            let mut expected = BTreeMap::new();
            if input.expect_absent {
                expected.insert(head_key.clone(), None);
            } else if !input.expected_revision.is_empty() {
                expected.insert(head_key.clone(), Some(input.expected_revision.clone()));
            }
            let mut tx = store.begin().map_err(store_error)?;
            if let Err(e) = store.stage_object(&mut tx, path, &input.content) {
                store.abort(tx);
                return Err(store_error(e));
            }
            let idempotency = (!input.idempotency_key.is_empty()).then(|| IdempotencyKey {
                epoch: Self::epoch(&store),
                key: format!("publish/{}", input.idempotency_key),
            });
            let ack = store
                .commit(
                    tx,
                    CommitRequest {
                        principal: principal.to_string(),
                        idempotency,
                        request_digest: contextctl::sha256_hex(
                            format!(
                                "{}\0{digest}\0{}\0{}",
                                input.source_id, input.expected_revision, input.expect_absent
                            )
                            .as_bytes(),
                        ),
                        expected_heads: expected,
                        events: vec![serde_json::json!({
                            "kind": "source-published",
                            "source": input.source_id,
                            "revision": revision,
                            "digest": digest,
                        })],
                        result: serde_json::json!({ "revision": revision, "digest": digest }),
                        ..CommitRequest::default()
                    },
                )
                .map_err(store_error)?;
            Ok((
                Published {
                    revision,
                    digest,
                    commit_seq: ack.commit_seq,
                    replayed: ack.replayed,
                },
                0,
            ))
        })
    }

    fn adapter(&self, req: &AdapterRequest) -> Result<AdapterDeclaration, ContextError> {
        let class = match req.class.as_str() {
            "" | "durable" => CaptureClass::Durable,
            "bounded_loss" => CaptureClass::BoundedLoss,
            "best_effort" => CaptureClass::BestEffort,
            _ => return Err(ContextError::Invalid("unknown capture class".into())),
        };
        let truncation = match req.truncation.as_str() {
            "" | "refuse" => Truncation::Refuse,
            "truncate_marked" => Truncation::TruncateMarked,
            _ => return Err(ContextError::Invalid("unknown truncation policy".into())),
        };
        let limit = if req.payload_limit_bytes == 0 {
            self.limits.context_max_record_bytes
        } else {
            req.payload_limit_bytes
                .min(self.limits.context_max_record_bytes)
        };
        let max_admission = if req.max_admission == 0 {
            self.limits.context_max_events_per_capture
        } else {
            req.max_admission
                .min(self.limits.context_max_events_per_capture)
        };
        Ok(AdapterDeclaration {
            class,
            payload_limit_bytes: limit as usize,
            truncation,
            max_admission: max_admission as usize,
        })
    }

    pub fn capture(
        &self,
        ns: &str,
        stream: &str,
        adapter: &AdapterRequest,
        events: Vec<CaptureEventInput>,
    ) -> Result<CaptureView, ContextError> {
        let bytes_in: u64 = events.iter().map(|e| e.payload.len() as u64).sum();
        self.measured("capture", ns, bytes_in, || {
            let _permit = self.reserve(PoolKind::Capture)?;
            self.selector("stream", stream)?;
            if events.len() as u64 > u64::from(self.limits.context_max_events_per_capture) {
                return Err(ContextError::Limit(LimitExceeded::new(
                    "context_max_events_per_capture",
                    u64::from(self.limits.context_max_events_per_capture),
                    events.len() as u64,
                    "events",
                )));
            }
            for e in &events {
                self.selector("producer", &e.producer)?;
            }
            let declaration = self.adapter(adapter)?;
            let store = self.store(ns)?;
            self.check_history(&store, events.len() as u64)?;
            let stream_id = StreamId::new(stream)
                .map_err(|_| ContextError::Invalid("stream is not a valid identifier".into()))?;
            let mut cs = CaptureStream::open(&store, stream_id, declaration)
                .map_err(|_| ContextError::Store("the capture stream could not be opened"))?;
            let mut inputs = Vec::with_capacity(events.len());
            for e in &events {
                inputs.push(EventInput {
                    id: EventId {
                        producer: ProducerId::new(e.producer.clone()).map_err(|_| {
                            ContextError::Invalid("producer is not a valid identifier".into())
                        })?,
                        incarnation: e.incarnation,
                        sequence: e.sequence,
                    },
                    source_time: e.source_time,
                    payload: e.payload.clone(),
                });
            }
            let outcomes = cs
                .capture_batch(inputs)
                .map_err(|_| ContextError::Store("the capture could not be completed"))?;
            let view = outcomes
                .into_iter()
                .map(|o| match o {
                    Outcome::Accepted(p) => ("accepted", None, p.capture_pos, p.commit_seq),
                    Outcome::Duplicate(p) => ("duplicate", None, p.capture_pos, p.commit_seq),
                    Outcome::Conflict { id, .. } => ("conflict", Some(id), 0, 0),
                    Outcome::PayloadTooLarge { id, .. } => ("payload_too_large", Some(id), 0, 0),
                    Outcome::Backpressured(id) => ("backpressured", Some(id), 0, 0),
                })
                .zip(&events)
                .map(
                    |((kind, _id, capture_pos, commit_seq), e)| CaptureOutcomeView {
                        kind,
                        producer: e.producer.clone(),
                        incarnation: e.incarnation,
                        sequence: e.sequence,
                        capture_pos,
                        commit_seq,
                    },
                )
                .collect();
            let cov = cs.coverage();
            Ok((
                CaptureView {
                    outcomes: view,
                    accepted: cov.accepted,
                    gaps: cov
                        .gaps
                        .iter()
                        .map(|g| {
                            format!(
                                "{}/{}: {}..{}",
                                g.producer, g.incarnation, g.after, g.before
                            )
                        })
                        .collect(),
                    recovered: cov.recovered.len() as u32,
                    lost: cov.lost.len() as u32,
                },
                0,
            ))
        })
    }

    /// An exact read: `digest:<hex>` or `source:<id>`. Larger than the limit is
    /// refused, never truncated.
    pub fn read_evidence(
        &self,
        ns: &str,
        selector: &str,
    ) -> Result<(String, Vec<u8>, String), ContextError> {
        self.measured_out("read_evidence", ns, || {
            let _permit = self.reserve(PoolKind::Reads)?;
            if selector.len() as u64 > u64::from(self.limits.context_max_selector_bytes) {
                return Err(ContextError::Limit(LimitExceeded::new(
                    "context_max_selector_bytes",
                    u64::from(self.limits.context_max_selector_bytes),
                    selector.len() as u64,
                    "bytes",
                )));
            }
            let store = self.store(ns)?;
            let max = self.limits.context_max_evidence_read_bytes;
            let (digest, revision, bytes) = if let Some(hex) = selector.strip_prefix("digest:") {
                let digest = Digest::new(hex).map_err(|_| {
                    ContextError::Invalid("a digest selector is 64 lowercase hex characters".into())
                })?;
                self.guard_read_size(
                    std::fs::metadata(
                        self.namespace_dir(ns)
                            .join("artifacts")
                            .join(digest.as_str()),
                    )
                    .map(|m| m.len())
                    .ok(),
                    max,
                )?;
                let bytes = store
                    .read_artifact(&digest)
                    .map_err(store_error)?
                    .ok_or(ContextError::NotFound)?;
                (digest.as_str().to_string(), String::new(), bytes)
            } else if let Some(id) = selector.strip_prefix("source:") {
                self.selector("source", id)?;
                let revision = store
                    .head(&format!("sources/{id}"))
                    .ok_or(ContextError::NotFound)?;
                let path = ObjectPath::revision("sources", id, &revision).map_err(store_error)?;
                self.guard_read_size(
                    std::fs::metadata(self.namespace_dir(ns).join(path.relative()))
                        .map(|m| m.len())
                        .ok(),
                    max,
                )?;
                let bytes = store
                    .read_object(&path)
                    .map_err(store_error)?
                    .ok_or(ContextError::NotFound)?;
                (contextctl::sha256_hex(&bytes), revision, bytes)
            } else {
                return Err(ContextError::Invalid(
                    "a selector is `digest:<hex>` or `source:<id>`".into(),
                ));
            };
            let out = bytes.len() as u64;
            Ok(((digest, bytes, revision), out))
        })
    }

    fn guard_read_size(&self, size: Option<u64>, max: u64) -> Result<(), ContextError> {
        match size {
            Some(s) if s > max => Err(ContextError::Limit(LimitExceeded::new(
                "context_max_evidence_read_bytes",
                max,
                s,
                "bytes",
            ))),
            _ => Ok(()),
        }
    }

    /// Stage an artifact the caller has fully uploaded. The declared digest and
    /// size must match the bytes; nothing is acknowledged until the namespace
    /// store has durably committed it, and a pin is recorded for retention.
    pub fn stage_artifact(
        &self,
        ns: &str,
        principal: &str,
        declared_digest: &str,
        declared_size: u64,
        data: Vec<u8>,
    ) -> Result<Staged, ContextError> {
        let bytes_in = data.len() as u64;
        self.measured("stage_artifact", ns, bytes_in, || {
            let _permit = self.reserve(PoolKind::Capture)?;
            let digest = Digest::new(declared_digest).map_err(|_| {
                ContextError::Invalid("the declared digest is 64 lowercase hex characters".into())
            })?;
            if declared_size != data.len() as u64 {
                return Err(ContextError::Invalid(
                    "the upload ended before, or went past, its declared size; nothing was stored"
                        .into(),
                ));
            }
            if declared_size > self.limits.context_max_artifact_bytes {
                return Err(ContextError::Limit(LimitExceeded::new(
                    "context_max_artifact_bytes",
                    self.limits.context_max_artifact_bytes,
                    declared_size,
                    "bytes",
                )));
            }
            if contextctl::sha256_hex(&data) != digest.as_str() {
                return Err(ContextError::Invalid(
                    "the uploaded bytes do not match the declared digest; nothing was stored"
                        .into(),
                ));
            }
            let store = self.store(ns)?;
            let present = store.read_artifact(&digest).map_err(store_error)?.is_some();
            let commit_seq = if present {
                store.head_commit_seq()
            } else {
                let held = Self::count_entries(&self.namespace_dir(ns).join("artifacts"));
                if u64::from(held) >= u64::from(self.limits.context_max_artifacts_per_namespace) {
                    return Err(ContextError::Limit(LimitExceeded::new(
                        "context_max_artifacts_per_namespace",
                        u64::from(self.limits.context_max_artifacts_per_namespace),
                        u64::from(held) + 1,
                        "artifacts",
                    )));
                }
                self.check_history(&store, 1)?;
                let mut tx = store.begin().map_err(store_error)?;
                if let Err(e) = store.stage_artifact(&mut tx, &data) {
                    store.abort(tx);
                    return Err(store_error(e));
                }
                store
                    .commit(
                        tx,
                        CommitRequest {
                            principal: principal.to_string(),
                            request_digest: contextctl::sha256_hex(
                                format!("stage\0{}", digest.as_str()).as_bytes(),
                            ),
                            events: vec![serde_json::json!({
                                "kind": "artifact-staged",
                                "digest": digest.as_str(),
                                "bytes": declared_size,
                                "pin": true,
                            })],
                            result: serde_json::json!({ "digest": digest.as_str() }),
                            ..CommitRequest::default()
                        },
                    )
                    .map_err(store_error)?
                    .commit_seq
            };
            // The pin follows the durable commit; a crash between the two is
            // repaired by staging the same bytes again.
            let pins = self.namespace_dir(ns).join("pins");
            std::fs::create_dir_all(&pins)
                .map_err(|_| ContextError::Store("the pin could not be recorded"))?;
            let pin = pins.join(digest.as_str());
            if !pin.exists() {
                std::fs::write(&pin, principal.as_bytes())
                    .and_then(|_| std::fs::File::open(&pin).and_then(|f| f.sync_all()))
                    .map_err(|_| ContextError::Store("the pin could not be recorded"))?;
            }
            Ok((
                Staged {
                    digest: digest.as_str().to_string(),
                    bytes: declared_size,
                    commit_seq,
                    already_present: present,
                },
                0,
            ))
        })
    }

    pub fn read_artifact(&self, ns: &str, digest: &str) -> Result<Vec<u8>, ContextError> {
        self.measured_out("read_artifact", ns, || {
            let _permit = self.reserve(PoolKind::Reads)?;
            let digest = Digest::new(digest).map_err(|_| {
                ContextError::Invalid("a digest is 64 lowercase hex characters".into())
            })?;
            let store = self.store(ns)?;
            let bytes = store
                .read_artifact(&digest)
                .map_err(store_error)?
                .ok_or(ContextError::NotFound)?;
            let out = bytes.len() as u64;
            Ok((bytes, out))
        })
    }

    pub fn status(&self, ns: &str) -> Result<Status, ContextError> {
        self.measured("status", ns, 0, || {
            let _permit = self.reserve(PoolKind::Maintenance)?;
            let store = self.store(ns)?;
            let dir = self.namespace_dir(ns);
            let m = self.metrics.lock().unwrap();
            let stats = m
                .by_namespace
                .get(ns)
                .map(|ops| {
                    ops.iter()
                        .map(|(op, s)| OperationStat {
                            operation: (*op).to_string(),
                            count: s.count,
                            errors: s.errors,
                            p50_millis: s.percentile(50),
                            p95_millis: s.percentile(95),
                            bytes_in: s.bytes_in,
                            bytes_out: s.bytes_out,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let recent_log = m
                .log
                .get(ns)
                .map(|l| l.iter().cloned().collect())
                .unwrap_or_default();
            drop(m);
            let operations = self
                .runtime
                .list(ns)
                .into_iter()
                .map(|v| VisibleOp {
                    operation_id: v.operation_id.to_string(),
                    state: v.state,
                    reason: scrub(
                        &v.blocked_reason
                            .unwrap_or_default()
                            .chars()
                            .take(200)
                            .collect::<String>(),
                    ),
                })
                .collect();
            let pools = [PoolKind::Capture, PoolKind::Reads, PoolKind::Maintenance]
                .into_iter()
                .map(|k| {
                    let p = self.pool(k);
                    PoolStatus {
                        name: p.name.to_string(),
                        limit: p.limit,
                        in_flight: p.in_flight.load(Ordering::SeqCst),
                        refused: p.refused.load(Ordering::SeqCst),
                    }
                })
                .collect();
            Ok((
                Status {
                    namespace: ns.to_string(),
                    head_commit_seq: store.head_commit_seq(),
                    records: store.heads().len() as u32,
                    artifacts: Self::count_entries(&dir.join("artifacts")),
                    pinned_artifacts: Self::count_entries(&dir.join("pins")),
                    stats,
                    pools,
                    recent_log,
                    operations,
                },
                0,
            ))
        })
    }

    // --- measurement ----------------------------------------------------

    /// Run `f` and record its latency, outcome and cost under `op` for `ns`.
    /// `f` returns its value and the bytes it sent back.
    fn measured<T>(
        &self,
        op: &'static str,
        ns: &str,
        bytes_in: u64,
        f: impl FnOnce() -> Result<(T, u64), ContextError>,
    ) -> Result<T, ContextError> {
        let started = std::time::Instant::now();
        let result = f();
        let (ok, bytes_out) = match &result {
            Ok((_, out)) => (true, *out),
            Err(_) => (false, 0),
        };
        self.record(
            op,
            ns,
            started.elapsed().as_millis() as u64,
            ok,
            bytes_in,
            bytes_out,
            &result,
        );
        result.map(|(v, _)| v)
    }

    fn measured_out<T>(
        &self,
        op: &'static str,
        ns: &str,
        f: impl FnOnce() -> Result<(T, u64), ContextError>,
    ) -> Result<T, ContextError> {
        self.measured(op, ns, 0, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn record<T>(
        &self,
        op: &'static str,
        ns: &str,
        millis: u64,
        ok: bool,
        bytes_in: u64,
        bytes_out: u64,
        result: &Result<(T, u64), ContextError>,
    ) {
        let outcome = match result {
            Ok(_) => "ok",
            Err(ContextError::Invalid(_)) => "invalid",
            Err(ContextError::Limit(_)) => "limit",
            Err(ContextError::Busy { .. }) => "busy",
            Err(ContextError::NotFound) => "not_found",
            Err(ContextError::Conflict(_)) => "conflict",
            Err(ContextError::Store(_)) => "store_error",
        };
        let mut m = self.metrics.lock().unwrap();
        m.by_namespace
            .entry(ns.to_string())
            .or_default()
            .entry(op)
            .or_default()
            .note(millis, ok, bytes_in, bytes_out);
        m.overall
            .entry(op)
            .or_default()
            .note(millis, ok, bytes_in, bytes_out);
        // Operation, outcome class, latency and sizes. No body, no credential,
        // no identifier a caller chose.
        let line = format!(
            "t={} op={op} outcome={outcome} ms={millis} in={bytes_in} out={bytes_out}",
            now_secs()
        );
        let log = m.log.entry(ns.to_string()).or_default();
        if log.len() == LOG_LINES {
            log.pop_front();
        }
        log.push_back(line);
    }
}
