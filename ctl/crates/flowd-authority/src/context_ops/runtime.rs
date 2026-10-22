//! The durable, bounded, namespaced context-operation runtime
//! (`architecture.md` §7, transport amendment 2026-10-09).
//!
//! Every operation belongs to one namespace and is admitted under that
//! namespace's declared limits; busy admission refuses by name and never
//! drops accepted work. State is flowd's, one atomic JSON file per operation
//! under `<storage_dir>/context-operations/<namespace>/`, written with the
//! same checkpointing the execution-attempt store uses and crossed by the
//! same fault points, so a crash at any boundary leaves a record that is
//! either the old one or the new one. Leases carry fencing tokens; a stale
//! lease is replaceable, a superseded fence can never report. Cancellation
//! records its fence before anything is acknowledged. Recovery requeues what
//! was running under a lapsed lease with its attempt count intact and never
//! invents an output it did not record.
//!
//! The execution-attempt API is untouched: this is the separate facility
//! the amendment permits, not a reinterpretation of attempts.

use super::plan::{CapacityPool, OperationDefinition, PlanRejection};
use super::state::{
    transition, Event, InputSnapshotRef, Lease, OperationRecord, OperationState, ParkReason,
    StepRecord, Usage, VisibleOperation, RECORD_FORMAT_VERSION,
};
use crate::durable::{fault_check, Boundary};
use forge_flow_model::types::{StepConclusion, StepStatus};
use forge_flowd_protocol::OperationId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A namespace's declared limits. All mandatory; none defaults to unbounded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceLimits {
    /// Admitted, non-terminal operations the namespace may hold at once.
    pub max_operations: u32,
    /// Running operations per domain.
    pub per_domain_concurrency: u32,
    /// Non-terminal operations per domain (queued, waiting, blocked...).
    pub per_domain_operations: u32,
    /// Retry attempts a plan may ask for, at most.
    pub max_retry_attempts: u32,
    /// How far ahead a plan deadline may reach from admission.
    pub max_deadline_secs: u64,
    /// Running operations each pool may hold at once: separate reservations.
    pub pool_concurrency: PoolReservations,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolReservations {
    pub capture: u32,
    pub reads: u32,
    pub maintenance: u32,
}

impl PoolReservations {
    fn for_pool(&self, pool: CapacityPool) -> u32 {
        match pool {
            CapacityPool::Capture => self.capture,
            CapacityPool::Reads => self.reads,
            CapacityPool::Maintenance => self.maintenance,
        }
    }
}

/// Why a publication did not start.
#[derive(Debug)]
pub enum PublicationRefusal {
    Runtime(RuntimeError),
    /// A durable cancellation fence exists: nothing may publish after it.
    Cancelled {
        cancellation_fence: u64,
    },
    /// The operation holds no retained candidate to publish.
    NotCandidate {
        state: &'static str,
    },
    /// A different candidate than the one retained.
    CandidateMismatch {
        held: String,
        offered: String,
    },
    /// The principal is no longer permitted to publish.
    Unauthorized,
}

impl std::fmt::Display for PublicationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublicationRefusal::Runtime(e) => write!(f, "{e}"),
            PublicationRefusal::Cancelled { cancellation_fence } => write!(
                f,
                "cancellation fence {cancellation_fence} is durable: nothing may publish after it"
            ),
            PublicationRefusal::NotCandidate { state } => {
                write!(
                    f,
                    "the operation is {state}, not holding a candidate to publish"
                )
            }
            PublicationRefusal::CandidateMismatch { held, offered } => {
                write!(
                    f,
                    "candidate {offered} is not the retained candidate {held}"
                )
            }
            PublicationRefusal::Unauthorized => {
                write!(f, "the principal is no longer permitted to publish")
            }
        }
    }
}

impl std::error::Error for PublicationRefusal {}

/// What a cancellation request found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelReply {
    /// The fence is durable. Nothing publishes after it. `was` is the state
    /// the cancellation interrupted, so cleanup knows what remains.
    Fenced { fence: u64, was: String },
    /// A publication committed first; cancellation cannot reverse it.
    AlreadyCompleted { receipt: Option<String> },
    /// The operation had already ended.
    AlreadyTerminal { state: String },
}

/// What the owning system found out about an unknown external effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectResolution {
    NotApplied,
    Applied,
}

/// The operation/authorization guard, held while a candidate is published. The
/// guard is released when this is dropped; finish through its methods first.
pub struct PublicationGuard<'a> {
    runtime: &'a ContextOperationRuntime,
    id: OperationId,
    _gate: std::sync::MutexGuard<'a, ()>,
}

impl PublicationGuard<'_> {
    /// Record the publication receipt and complete the operation.
    pub fn complete(&self, receipt: &str, now: u64) -> RuntimeResult<OperationState> {
        self.runtime.with_state(self.id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Accepted {
                    publication_receipt: Some(receipt.to_string()),
                },
            )?;
            Ok(record.state.clone())
        })
    }

    /// The preconditions changed: nothing was published.
    pub fn supersede(&self, reason: &str, now: u64) -> RuntimeResult<OperationState> {
        self.runtime.with_state(self.id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Superseded {
                    reason: reason.to_string(),
                },
            )?;
            Ok(record.state.clone())
        })
    }

    /// Park the operation for an approval or unresolved conflict.
    pub fn block(&self, reason: ParkReason, now: u64) -> RuntimeResult<OperationState> {
        self.runtime.with_state(self.id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Blocked {
                    reason: reason.clone(),
                },
            )?;
            record.park = Some(reason);
            Ok(record.state.clone())
        })
    }
}

/// Everything an admission names.
#[derive(Debug, Clone)]
pub struct AdmissionRequest {
    pub namespace: String,
    pub domain: String,
    pub pool: CapacityPool,
    pub causation_id: String,
    pub idempotency_key: String,
    pub request_digest: String,
    pub definition: OperationDefinition,
    pub input_snapshot: InputSnapshotRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub operation_id: OperationId,
    /// The key was already admitted with the same request: nothing new.
    pub recovered: bool,
}

#[derive(Debug)]
pub enum RuntimeError {
    Io(std::io::Error),
    Serialization(String),
    Plan(PlanRejection),
    /// Admission refused for a declared limit, by name; nothing was recorded.
    Busy {
        limit: &'static str,
        observed: u64,
        declared: u64,
    },
    IdempotencyConflict {
        key: String,
    },
    UnknownOperation(OperationId),
    /// A lease was presented whose fence is not the current one.
    FenceSuperseded {
        presented: u64,
        current: u64,
    },
    LeaseHeld {
        holder: String,
        expires_at: u64,
    },
    InvalidTransition(super::state::InvalidTransition),
    RetriesExhausted {
        attempts: u32,
    },
    DeadlineExpired {
        deadline_at: u64,
        now: u64,
    },
    UnknownStep(String),
    NoNamespaceLimits(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::Io(e) => write!(f, "io: {e}"),
            RuntimeError::Serialization(e) => write!(f, "serialization: {e}"),
            RuntimeError::Plan(p) => write!(f, "plan rejected: {p}"),
            RuntimeError::Busy {
                limit,
                observed,
                declared,
            } => write!(
                f,
                "busy: {limit} is {observed} of {declared}; admission refused, nothing was queued"
            ),
            RuntimeError::IdempotencyConflict { key } => {
                write!(
                    f,
                    "idempotency key {key:?} was admitted with a different request"
                )
            }
            RuntimeError::UnknownOperation(id) => write!(f, "unknown operation {id}"),
            RuntimeError::FenceSuperseded { presented, current } => write!(
                f,
                "fence {presented} is superseded by {current}; this lease may not report"
            ),
            RuntimeError::LeaseHeld { holder, expires_at } => {
                write!(f, "lease held by {holder} until {expires_at}")
            }
            RuntimeError::InvalidTransition(t) => write!(f, "{t}"),
            RuntimeError::RetriesExhausted { attempts } => {
                write!(f, "retries exhausted after {attempts} attempt(s)")
            }
            RuntimeError::DeadlineExpired { deadline_at, now } => {
                write!(f, "deadline {deadline_at} passed at {now}")
            }
            RuntimeError::UnknownStep(s) => write!(f, "plan has no step {s:?}"),
            RuntimeError::NoNamespaceLimits(ns) => {
                write!(
                    f,
                    "namespace {ns:?} declares no limits; nothing is admitted without them"
                )
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<std::io::Error> for RuntimeError {
    fn from(e: std::io::Error) -> Self {
        RuntimeError::Io(e)
    }
}

impl From<super::state::InvalidTransition> for RuntimeError {
    fn from(t: super::state::InvalidTransition) -> Self {
        RuntimeError::InvalidTransition(t)
    }
}

pub type RuntimeResult<T> = Result<T, RuntimeError>;

/// Per-domain usage rollup, persisted beside the operations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainUsage {
    pub operations: u64,
    pub usage: Usage,
}

#[derive(Default)]
struct Inner {
    limits: BTreeMap<String, NamespaceLimits>,
    operations: HashMap<OperationId, OperationRecord>,
    /// namespace -> domain -> usage
    domain_usage: BTreeMap<String, BTreeMap<String, DomainUsage>>,
}

/// The runtime over one storage root; the caller holds the store's
/// lifetime lock (this is opened beside a `DurableStore`, never instead).
pub struct ContextOperationRuntime {
    root: PathBuf,
    inner: Mutex<Inner>,
    /// The operation/authorization guard (architecture §7.2). Publication holds
    /// it across the namespace commit; lease replacement, cancellation and
    /// anything the host serializes with revocation take it first, so none can
    /// interleave with a publication. Lock order is this guard, then the
    /// namespace write lock. Namespace code never takes this guard.
    gate: Mutex<()>,
}

pub const CONTEXT_OPERATIONS_DIR: &str = "context-operations";

impl ContextOperationRuntime {
    /// Open the runtime under `storage_dir`, recovering every namespace's
    /// operations: a record whose lease lapsed while running goes back to
    /// the queue with its attempt count kept; nothing else changes state.
    pub fn open(storage_dir: &Path, now: u64) -> RuntimeResult<Self> {
        let root = storage_dir.join(CONTEXT_OPERATIONS_DIR);
        std::fs::create_dir_all(&root)?;
        let mut inner = Inner::default();
        for ns_entry in std::fs::read_dir(&root)?.flatten() {
            let ns_dir = ns_entry.path();
            if !ns_dir.is_dir() {
                continue;
            }
            let namespace = ns_entry.file_name().to_string_lossy().to_string();
            let limits_path = ns_dir.join("limits.json");
            if let Ok(bytes) = std::fs::read(&limits_path) {
                let limits: NamespaceLimits = serde_json::from_slice(&bytes).map_err(|e| {
                    RuntimeError::Serialization(format!("{}: {e}", limits_path.display()))
                })?;
                inner.limits.insert(namespace.clone(), limits);
            }
            let usage_path = ns_dir.join("domain-usage.json");
            if let Ok(bytes) = std::fs::read(&usage_path) {
                let usage: BTreeMap<String, DomainUsage> =
                    serde_json::from_slice(&bytes).map_err(|e| {
                        RuntimeError::Serialization(format!("{}: {e}", usage_path.display()))
                    })?;
                inner.domain_usage.insert(namespace.clone(), usage);
            }
            let ops_dir = ns_dir.join("operations");
            let Ok(entries) = std::fs::read_dir(&ops_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let bytes = std::fs::read(&path)?;
                let mut record: OperationRecord = serde_json::from_slice(&bytes)
                    .map_err(|e| RuntimeError::Serialization(format!("{}: {e}", path.display())))?;
                // Recovery: a lapsed lease over a running step is an
                // interrupted attempt. Back to the queue, attempt kept, the
                // step's progress recorded as interrupted. No output is
                // invented: the step has no output digest unless one was
                // retained before the crash.
                if let OperationState::Running { step } = &record.state {
                    let lapsed = record.lease.as_ref().is_none_or(|l| l.expires_at <= now);
                    if lapsed {
                        let step = step.clone();
                        if let Some(s) = record.step_mut(&step) {
                            s.status = StepStatus::Queued;
                            s.finished_at = None;
                        }
                        record.lease = None;
                        record.last_error = Some(format!(
                            "interrupted while running step {step} (lease lapsed before completion)"
                        ));
                        record.state = OperationState::Queued;
                        record.updated_at = now;
                        write_json_atomic(&path, &record)?;
                    }
                }
                inner.operations.insert(record.operation_id, record);
            }
        }
        Ok(ContextOperationRuntime {
            root,
            inner: Mutex::new(inner),
            gate: Mutex::new(()),
        })
    }

    /// Declare (or replace) a namespace's limits. Durable before use.
    pub fn declare_limits(&self, namespace: &str, limits: NamespaceLimits) -> RuntimeResult<()> {
        let dir = self.root.join(namespace);
        std::fs::create_dir_all(dir.join("operations"))?;
        write_json_atomic(&dir.join("limits.json"), &limits)?;
        self.inner
            .lock()
            .unwrap()
            .limits
            .insert(namespace.to_string(), limits);
        Ok(())
    }

    pub fn limits(&self, namespace: &str) -> Option<NamespaceLimits> {
        self.inner.lock().unwrap().limits.get(namespace).cloned()
    }

    fn record_path(&self, record: &OperationRecord) -> PathBuf {
        self.root
            .join(&record.namespace)
            .join("operations")
            .join(format!("{}.json", record.operation_id))
    }

    fn persist(&self, record: &OperationRecord) -> RuntimeResult<()> {
        let path = self.record_path(record);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        fault_check(Boundary::OperationLifecycle.before())?;
        write_json_atomic(&path, record)?;
        fault_check(Boundary::OperationLifecycle.after())?;
        Ok(())
    }

    fn persist_usage(
        &self,
        namespace: &str,
        usage: &BTreeMap<String, DomainUsage>,
    ) -> RuntimeResult<()> {
        let dir = self.root.join(namespace);
        std::fs::create_dir_all(&dir)?;
        write_json_atomic(&dir.join("domain-usage.json"), usage)
    }

    /// Admit an operation: reject the plan, then the limits, then record the
    /// operation durably — before anything else can see or dispatch it.
    /// Idempotent on `(namespace, idempotency_key)` with the same request.
    pub fn admit(&self, request: AdmissionRequest, now: u64) -> RuntimeResult<Admission> {
        let plan = super::plan::normalize(&request.definition).map_err(RuntimeError::Plan)?;
        let mut inner = self.inner.lock().unwrap();
        let limits = inner
            .limits
            .get(&request.namespace)
            .cloned()
            .ok_or_else(|| RuntimeError::NoNamespaceLimits(request.namespace.clone()))?;
        if let Some(existing) = inner.operations.values().find(|r| {
            r.namespace == request.namespace && r.idempotency_key == request.idempotency_key
        }) {
            if existing.request_digest == request.request_digest {
                return Ok(Admission {
                    operation_id: existing.operation_id,
                    recovered: true,
                });
            }
            return Err(RuntimeError::IdempotencyConflict {
                key: request.idempotency_key.clone(),
            });
        }
        if plan.retry.max_attempts > limits.max_retry_attempts {
            return Err(RuntimeError::Busy {
                limit: "retry.max_attempts",
                observed: plan.retry.max_attempts as u64,
                declared: limits.max_retry_attempts as u64,
            });
        }
        if plan.deadline_at <= now {
            return Err(RuntimeError::DeadlineExpired {
                deadline_at: plan.deadline_at,
                now,
            });
        }
        if plan.deadline_at - now > limits.max_deadline_secs {
            return Err(RuntimeError::Busy {
                limit: "deadline_secs",
                observed: plan.deadline_at - now,
                declared: limits.max_deadline_secs,
            });
        }
        let live: Vec<&OperationRecord> = inner
            .operations
            .values()
            .filter(|r| r.namespace == request.namespace && !r.state.is_terminal())
            .collect();
        if live.len() as u64 >= limits.max_operations as u64 {
            return Err(RuntimeError::Busy {
                limit: "max_operations",
                observed: live.len() as u64,
                declared: limits.max_operations as u64,
            });
        }
        let in_domain = live.iter().filter(|r| r.domain == request.domain).count() as u64;
        if in_domain >= limits.per_domain_operations as u64 {
            return Err(RuntimeError::Busy {
                limit: "per_domain_operations",
                observed: in_domain,
                declared: limits.per_domain_operations as u64,
            });
        }
        let steps = plan
            .steps
            .iter()
            .map(|s| StepRecord {
                step_id: s.id.clone(),
                status: StepStatus::Queued,
                conclusion: None,
                attempt: 0,
                started_at: None,
                finished_at: None,
                output_digest: None,
                usage: Usage::default(),
            })
            .collect();
        let record = OperationRecord {
            format_version: RECORD_FORMAT_VERSION,
            operation_id: OperationId::new(),
            causation_id: request.causation_id,
            namespace: request.namespace.clone(),
            domain: request.domain.clone(),
            pool: request.pool,
            idempotency_key: request.idempotency_key,
            request_digest: request.request_digest,
            plan,
            input_snapshot: request.input_snapshot,
            state: OperationState::Queued,
            attempt: 0,
            lease: None,
            last_fence: 0,
            cancellation_fence: None,
            steps,
            usage: Usage::default(),
            last_error: None,
            park: None,
            output_digests: Vec::new(),
            admitted_at: now,
            updated_at: now,
        };
        fault_check(Boundary::AdmissionOperation.before())?;
        let path = self.record_path(&record);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_json_atomic(&path, &record)?;
        fault_check(Boundary::AdmissionOperation.after())?;
        let entry = inner
            .domain_usage
            .entry(request.namespace.clone())
            .or_default()
            .entry(request.domain.clone())
            .or_default();
        entry.operations += 1;
        let usage = inner.domain_usage[&request.namespace].clone();
        self.persist_usage(&request.namespace, &usage)?;
        let id = record.operation_id;
        inner.operations.insert(id, record);
        Ok(Admission {
            operation_id: id,
            recovered: false,
        })
    }

    pub fn get(&self, id: OperationId) -> Option<OperationRecord> {
        self.inner.lock().unwrap().operations.get(&id).cloned()
    }

    /// The reader's view: no private labels.
    pub fn visible(&self, id: OperationId) -> Option<VisibleOperation> {
        self.inner
            .lock()
            .unwrap()
            .operations
            .get(&id)
            .map(VisibleOperation::from)
    }

    pub fn list(&self, namespace: &str) -> Vec<VisibleOperation> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<VisibleOperation> = inner
            .operations
            .values()
            .filter(|r| r.namespace == namespace)
            .map(VisibleOperation::from)
            .collect();
        out.sort_by_key(|v| v.updated_at);
        out
    }

    pub fn domain_usage(&self, namespace: &str) -> BTreeMap<String, DomainUsage> {
        self.inner
            .lock()
            .unwrap()
            .domain_usage
            .get(namespace)
            .cloned()
            .unwrap_or_default()
    }

    /// Grant an executor a lease on a queued operation's next step, within
    /// the domain and pool concurrency. A running operation whose lease
    /// lapsed is leased again under a new fence; a live lease is refused.
    pub fn lease(
        &self,
        id: OperationId,
        holder: &str,
        ttl_secs: u64,
        now: u64,
    ) -> RuntimeResult<Lease> {
        let _gate = self.gate.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        let (namespace, domain, pool) = {
            let r = inner
                .operations
                .get(&id)
                .ok_or(RuntimeError::UnknownOperation(id))?;
            (r.namespace.clone(), r.domain.clone(), r.pool)
        };
        let limits = inner
            .limits
            .get(&namespace)
            .cloned()
            .ok_or_else(|| RuntimeError::NoNamespaceLimits(namespace.clone()))?;
        // Capacity: running operations with live leases, per domain and per pool.
        let running: Vec<(String, CapacityPool)> = inner
            .operations
            .values()
            .filter(|r| {
                r.operation_id != id && r.state.occupies_capacity() && r.namespace == namespace
            })
            .filter(|r| r.lease.as_ref().is_some_and(|l| l.expires_at > now))
            .map(|r| (r.domain.clone(), r.pool))
            .collect();
        let in_domain = running.iter().filter(|(d, _)| *d == domain).count() as u64;
        if in_domain >= limits.per_domain_concurrency as u64 {
            return Err(RuntimeError::Busy {
                limit: "per_domain_concurrency",
                observed: in_domain,
                declared: limits.per_domain_concurrency as u64,
            });
        }
        let in_pool = running.iter().filter(|(_, p)| *p == pool).count() as u64;
        let reserved = limits.pool_concurrency.for_pool(pool) as u64;
        if in_pool >= reserved {
            return Err(RuntimeError::Busy {
                limit: match pool {
                    CapacityPool::Capture => "pool_concurrency.capture",
                    CapacityPool::Reads => "pool_concurrency.reads",
                    CapacityPool::Maintenance => "pool_concurrency.maintenance",
                },
                observed: in_pool,
                declared: reserved,
            });
        }
        let record = inner.operations.get_mut(&id).unwrap();
        if now >= record.plan.deadline_at {
            let deadline_at = record.plan.deadline_at;
            record.state = transition(
                &record.state,
                &Event::Failed {
                    error: format!("deadline {deadline_at} passed"),
                },
            )
            .unwrap_or(OperationState::Failed {
                error: format!("deadline {deadline_at} passed"),
            });
            record.last_error = Some(format!("deadline {deadline_at} passed"));
            record.updated_at = now;
            let snapshot = record.clone();
            drop(inner);
            self.persist(&snapshot)?;
            return Err(RuntimeError::DeadlineExpired { deadline_at, now });
        }
        let step_id = match &record.state {
            OperationState::Queued => {
                let done = record.done_steps();
                record
                    .plan
                    .next_step(&done)
                    .map(|s| s.id.clone())
                    .ok_or_else(|| RuntimeError::UnknownStep("(plan complete)".into()))?
            }
            OperationState::Running { step } => {
                if let Some(lease) = &record.lease {
                    if lease.expires_at > now {
                        return Err(RuntimeError::LeaseHeld {
                            holder: lease.holder.clone(),
                            expires_at: lease.expires_at,
                        });
                    }
                }
                step.clone()
            }
            other => {
                return Err(RuntimeError::InvalidTransition(
                    super::state::InvalidTransition {
                        from: other.name(),
                        event: "LeaseGranted".into(),
                    },
                ))
            }
        };
        if record.attempt >= record.plan.retry.max_attempts {
            let attempts = record.attempt;
            record.state = OperationState::Failed {
                error: format!("retries exhausted after {attempts} attempt(s)"),
            };
            record.last_error = Some(format!("retries exhausted after {attempts} attempt(s)"));
            record.updated_at = now;
            let snapshot = record.clone();
            drop(inner);
            self.persist(&snapshot)?;
            return Err(RuntimeError::RetriesExhausted { attempts });
        }
        if matches!(record.state, OperationState::Queued) {
            record.state = transition(
                &record.state,
                &Event::LeaseGranted {
                    step: step_id.clone(),
                },
            )?;
        }
        record.attempt += 1;
        record.last_fence += 1;
        let lease = Lease {
            holder: holder.to_string(),
            fence: record.last_fence,
            expires_at: now + ttl_secs,
        };
        record.lease = Some(lease.clone());
        if let Some(s) = record.step_mut(&step_id) {
            s.status = StepStatus::InProgress;
            s.attempt += 1;
            s.started_at = Some(now);
        }
        record.updated_at = now;
        let snapshot = record.clone();
        drop(inner);
        // Durable before the executor is told it may start.
        self.persist(&snapshot)?;
        Ok(lease)
    }

    fn with_fenced<T>(
        &self,
        id: OperationId,
        fence: u64,
        now: u64,
        f: impl FnOnce(&mut OperationRecord) -> RuntimeResult<T>,
    ) -> RuntimeResult<T> {
        let mut inner = self.inner.lock().unwrap();
        let record = inner
            .operations
            .get_mut(&id)
            .ok_or(RuntimeError::UnknownOperation(id))?;
        if record.last_fence != fence {
            return Err(RuntimeError::FenceSuperseded {
                presented: fence,
                current: record.last_fence,
            });
        }
        if let Some(cancel) = record.cancellation_fence {
            if cancel >= fence && !matches!(record.state, OperationState::CancelRequested { .. }) {
                return Err(RuntimeError::FenceSuperseded {
                    presented: fence,
                    current: cancel,
                });
            }
        }
        let out = f(record)?;
        record.updated_at = now;
        let snapshot = record.clone();
        let namespace = snapshot.namespace.clone();
        let usage_snapshot = inner.domain_usage.get(&namespace).cloned();
        drop(inner);
        self.persist(&snapshot)?;
        if let Some(usage) = usage_snapshot {
            self.persist_usage(&namespace, &usage)?;
        }
        Ok(out)
    }

    /// The leased executor reports its step finished. Usage is recorded on
    /// the step, the operation and the domain. A successful final step
    /// retains the candidate; an earlier one advances; a failure retries
    /// through `waiting` while attempts remain and fails otherwise.
    pub fn report_step(
        &self,
        id: OperationId,
        fence: u64,
        conclusion: StepConclusion,
        output_digest: Option<String>,
        usage: Usage,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        let mut inner_usage_update: Option<(String, String, Usage)> = None;
        let state = self.with_fenced(id, fence, now, |record| {
            let step_id = match &record.state {
                OperationState::Running { step } => step.clone(),
                other => {
                    return Err(RuntimeError::InvalidTransition(super::state::InvalidTransition {
                        from: other.name(),
                        event: "report_step".into(),
                    }))
                }
            };
            record.usage.add(&usage);
            inner_usage_update = Some((record.namespace.clone(), record.domain.clone(), usage));
            {
                let s = record
                    .step_mut(&step_id)
                    .ok_or_else(|| RuntimeError::UnknownStep(step_id.clone()))?;
                s.status = StepStatus::Completed;
                s.conclusion = Some(conclusion.clone());
                s.finished_at = Some(now);
                s.usage.add(&usage);
                s.output_digest = output_digest.clone();
            }
            if let Some(d) = &output_digest {
                record.output_digests.push(d.clone());
            }
            let event = if conclusion.is_success() {
                let done = record.done_steps();
                match record.plan.next_step(&done) {
                    Some(next) => Event::StepAdvanced {
                        next_step: next.id.clone(),
                    },
                    None => Event::OutputRetained {
                        candidate_digest: output_digest.clone().unwrap_or_default(),
                    },
                }
            } else if matches!(conclusion, StepConclusion::Interrupted) {
                // A lost outcome is unknown, never a failure to retry blindly:
                // the step may have changed something outside this system.
                let owner = record
                    .plan
                    .step(&step_id)
                    .map(|s| s.executor_capability.clone())
                    .unwrap_or_default();
                let reason = ParkReason {
                    owner,
                    public: format!("outcome of step {step_id} is unknown; the owning system must reconcile it"),
                    private: None,
                };
                record.last_error = Some(format!("step {step_id} outcome unknown"));
                record.park = Some(reason.clone());
                Event::Blocked { reason }
            } else if record.attempt < record.plan.retry.max_attempts {
                let backoff = record.plan.retry.backoff_secs;
                record.last_error = Some(format!("step {step_id} concluded {conclusion:?}"));
                Event::Wait {
                    reason: format!("retry after step {step_id} concluded {conclusion:?}"),
                    until: now + backoff,
                }
            } else {
                record.last_error = Some(format!(
                    "step {step_id} concluded {conclusion:?}; retries exhausted after {} attempt(s)",
                    record.attempt
                ));
                Event::Failed {
                    error: record.last_error.clone().unwrap_or_default(),
                }
            };
            record.state = transition(&record.state, &event)?;
            if let Event::StepAdvanced { next_step } = &event {
                // The lease covers the operation, not one step: the executor
                // continues onto the next step under the same fence.
                if let Some(s) = record.step_mut(next_step) {
                    s.status = StepStatus::InProgress;
                    s.attempt += 1;
                    s.started_at = Some(now);
                }
            } else {
                record.lease = None;
            }
            Ok(record.state.clone())
        })?;
        if let Some((namespace, domain, usage)) = inner_usage_update {
            let mut inner = self.inner.lock().unwrap();
            let entry = inner
                .domain_usage
                .entry(namespace.clone())
                .or_default()
                .entry(domain)
                .or_default();
            entry.usage.add(&usage);
            let snapshot = inner.domain_usage[&namespace].clone();
            drop(inner);
            self.persist_usage(&namespace, &snapshot)?;
        }
        Ok(state)
    }

    /// A waiting operation whose wait has elapsed is eligible again, under
    /// the limits the next lease will check.
    pub fn make_eligible(&self, id: OperationId, now: u64) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            if let OperationState::Waiting { until, .. } = &record.state {
                if *until > now {
                    return Err(RuntimeError::InvalidTransition(
                        super::state::InvalidTransition {
                            from: "waiting",
                            event: format!("Eligible before {until}"),
                        },
                    ));
                }
            }
            record.state = transition(&record.state, &Event::Eligible)?;
            Ok(record.state.clone())
        })
    }

    /// contextctl begins acceptance of the retained candidate.
    pub fn start_validation(&self, id: OperationId, now: u64) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(&record.state, &Event::ValidationStarted)?;
            Ok(record.state.clone())
        })
    }

    pub fn accept(
        &self,
        id: OperationId,
        publication_receipt: Option<String>,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Accepted {
                    publication_receipt,
                },
            )?;
            Ok(record.state.clone())
        })
    }

    pub fn supersede(
        &self,
        id: OperationId,
        reason: &str,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Superseded {
                    reason: reason.to_string(),
                },
            )?;
            Ok(record.state.clone())
        })
    }

    /// Park the operation with an owner and a visible reason; the private
    /// label stays in the record and never in the visible view.
    pub fn block(
        &self,
        id: OperationId,
        reason: ParkReason,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::Blocked {
                    reason: reason.clone(),
                },
            )?;
            record.park = Some(reason);
            Ok(record.state.clone())
        })
    }

    pub fn resume(&self, id: OperationId, now: u64) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(&record.state, &Event::Resumed)?;
            record.park = None;
            Ok(record.state.clone())
        })
    }

    /// Request cancellation: the fence is durable before this returns, so
    /// no later publication under an older fence can land. A queued
    /// operation is cancelled outright.
    pub fn request_cancel(&self, id: OperationId, now: u64) -> RuntimeResult<OperationState> {
        let _gate = self.gate.lock().unwrap();
        self.fence_cancel(id, now)
    }

    fn fence_cancel(&self, id: OperationId, now: u64) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            // Decide the transition before changing anything: a refused
            // cancellation (an operation that already ended) must leave the
            // in-memory record exactly as it was on disk.
            let fence = record.last_fence + 1;
            let next = transition(&record.state, &Event::CancelFenced { fence })?;
            record.last_fence = fence;
            record.cancellation_fence = Some(fence);
            record.state = next;
            record.lease = None;
            Ok(record.state.clone())
        })
    }

    /// Run `f` while no publication, lease replacement or cancellation is in
    /// progress, and none starts until it returns. The host wraps a session
    /// revocation in this so a revocation and a publication are serialized.
    pub fn serialize<T>(&self, f: impl FnOnce() -> T) -> T {
        let _gate = self.gate.lock().unwrap();
        f()
    }

    /// Cleanup disposition recorded: the cancellation is complete.
    pub fn finish_cancel(
        &self,
        id: OperationId,
        disposition: &str,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::CancelCleanup {
                    disposition: disposition.to_string(),
                },
            )?;
            Ok(record.state.clone())
        })
    }

    /// A publication receipt from before the cancellation was found: the
    /// operation completed; cancellation cannot reverse it.
    pub fn cancel_found_publication(
        &self,
        id: OperationId,
        receipt: &str,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            record.state = transition(
                &record.state,
                &Event::CancelFoundPublication {
                    publication_receipt: receipt.to_string(),
                },
            )?;
            Ok(record.state.clone())
        })
    }

    /// Begin publishing the retained candidate `candidate_digest` that the
    /// executor submitted under `fence`. Takes the operation/authorization
    /// guard and, while holding it, rechecks that no cancellation fence exists,
    /// that `fence` is still the current lease fence, that the candidate is the
    /// retained one, and that `authorize` still permits the principal. The
    /// caller then takes the namespace write lock (inside its store commit) and
    /// finishes through the returned guard, which keeps the guard held until it
    /// is dropped.
    pub fn begin_publication<'a>(
        &'a self,
        id: OperationId,
        fence: u64,
        candidate_digest: &str,
        authorize: &dyn Fn(&OperationRecord) -> bool,
        now: u64,
    ) -> Result<PublicationGuard<'a>, PublicationRefusal> {
        let gate = self.gate.lock().unwrap();
        let record =
            self.get(id)
                .ok_or(PublicationRefusal::Runtime(RuntimeError::UnknownOperation(
                    id,
                )))?;
        if let Some(cancellation_fence) = record.cancellation_fence {
            return Err(PublicationRefusal::Cancelled { cancellation_fence });
        }
        if record.last_fence != fence {
            return Err(PublicationRefusal::Runtime(RuntimeError::FenceSuperseded {
                presented: fence,
                current: record.last_fence,
            }));
        }
        let held = match &record.state {
            OperationState::CandidateReady {
                candidate_digest: d,
            }
            | OperationState::Validating {
                candidate_digest: d,
            } => d.clone(),
            other => {
                return Err(PublicationRefusal::NotCandidate {
                    state: other.name(),
                })
            }
        };
        if held != candidate_digest {
            return Err(PublicationRefusal::CandidateMismatch {
                held,
                offered: candidate_digest.to_string(),
            });
        }
        if !authorize(&record) {
            return Err(PublicationRefusal::Unauthorized);
        }
        if matches!(record.state, OperationState::CandidateReady { .. }) {
            self.with_state(id, now, |r| {
                r.state = transition(&r.state, &Event::ValidationStarted)?;
                Ok(())
            })
            .map_err(PublicationRefusal::Runtime)?;
        }
        Ok(PublicationGuard {
            runtime: self,
            id,
            _gate: gate,
        })
    }

    /// Cancel an operation. Under the guard it first asks `lookup_receipt`
    /// whether a publication receipt already exists in the knowledge store; if
    /// so the operation is completed from it and the reply says what was
    /// already committed, because cancellation cannot reverse it. Otherwise the
    /// cancellation fence is made durable before the reply, so no publication
    /// can land after it.
    pub fn cancel_operation(
        &self,
        id: OperationId,
        lookup_receipt: &dyn Fn() -> Option<String>,
        now: u64,
    ) -> RuntimeResult<CancelReply> {
        let _gate = self.gate.lock().unwrap();
        let record = self.get(id).ok_or(RuntimeError::UnknownOperation(id))?;
        match &record.state {
            OperationState::Completed {
                publication_receipt,
            } => {
                return Ok(CancelReply::AlreadyCompleted {
                    receipt: publication_receipt.clone(),
                })
            }
            s if s.is_terminal() => {
                return Ok(CancelReply::AlreadyTerminal {
                    state: s.name().to_string(),
                })
            }
            _ => {}
        }
        if let Some(receipt) = lookup_receipt() {
            self.recover_locked(id, &receipt, now)?;
            return Ok(CancelReply::AlreadyCompleted {
                receipt: Some(receipt),
            });
        }
        let was = record.state.name().to_string();
        self.fence_cancel(id, now)?;
        let fence = self
            .get(id)
            .and_then(|r| r.cancellation_fence)
            .unwrap_or_default();
        Ok(CancelReply::Fenced { fence, was })
    }

    /// Cancel every non-terminal operation of `namespace` for which `matches`
    /// holds, each through [`cancel_operation`]: one whose publication already
    /// committed is completed from its receipt rather than undone, the rest get
    /// a durable fence. A purge uses this to fence source-backed operations
    /// before it acknowledges.
    pub fn fence_matching(
        &self,
        namespace: &str,
        matches: &dyn Fn(&OperationRecord) -> bool,
        lookup_receipt: &dyn Fn(OperationId) -> Option<String>,
        now: u64,
    ) -> RuntimeResult<Vec<(OperationId, CancelReply)>> {
        let ids: Vec<OperationId> = {
            let inner = self.inner.lock().unwrap();
            inner
                .operations
                .values()
                .filter(|r| r.namespace == namespace && !r.state.is_terminal() && matches(r))
                .map(|r| r.operation_id)
                .collect()
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push((id, self.cancel_operation(id, &|| lookup_receipt(id), now)?));
        }
        Ok(out)
    }

    /// Complete an operation from a publication receipt found in the knowledge
    /// store: the recovery path for a crash between the commit and the
    /// runtime's own record of it. Idempotent.
    pub fn recover_publication(
        &self,
        id: OperationId,
        receipt: &str,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        let _gate = self.gate.lock().unwrap();
        self.recover_locked(id, receipt, now)
    }

    fn recover_locked(
        &self,
        id: OperationId,
        receipt: &str,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_state(id, now, |record| {
            if matches!(record.state, OperationState::Completed { .. }) {
                return Ok(record.state.clone());
            }
            let validating = if matches!(record.state, OperationState::CandidateReady { .. }) {
                transition(&record.state, &Event::ValidationStarted)?
            } else {
                record.state.clone()
            };
            record.state = match &validating {
                OperationState::CancelRequested { .. } => transition(
                    &validating,
                    &Event::CancelFoundPublication {
                        publication_receipt: receipt.to_string(),
                    },
                )?,
                _ => transition(
                    &validating,
                    &Event::Accepted {
                        publication_receipt: Some(receipt.to_string()),
                    },
                )?,
            };
            Ok(record.state.clone())
        })
    }

    /// The leased executor lost the outcome of a step with an external effect.
    /// The operation is blocked with the owning system named, and no automatic
    /// retry happens until that system reconciles it ([`reconcile_effect`]).
    pub fn report_unknown_effect(
        &self,
        id: OperationId,
        fence: u64,
        owner: &str,
        public: &str,
        private: Option<&str>,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        self.with_fenced(id, fence, now, |record| {
            let reason = ParkReason {
                owner: owner.to_string(),
                public: public.to_string(),
                private: private.map(String::from),
            };
            record.state = transition(
                &record.state,
                &Event::Blocked {
                    reason: reason.clone(),
                },
            )?;
            record.park = Some(reason);
            record.lease = None;
            record.last_error = Some(format!("outcome unknown: {public}"));
            Ok(record.state.clone())
        })
    }

    /// The owning system says what happened to an unknown effect. `NotApplied`
    /// makes the step eligible to run again; `Applied` ends the operation as
    /// failed, because running the step again would repeat the effect.
    pub fn reconcile_effect(
        &self,
        id: OperationId,
        resolution: EffectResolution,
        now: u64,
    ) -> RuntimeResult<OperationState> {
        let _gate = self.gate.lock().unwrap();
        self.with_state(id, now, |record| {
            if record.park.is_none() {
                return Err(RuntimeError::InvalidTransition(
                    super::state::InvalidTransition {
                        from: record.state.name(),
                        event: "ReconcileEffect without a parked effect".into(),
                    },
                ));
            }
            match resolution {
                EffectResolution::NotApplied => {
                    record.state = transition(&record.state, &Event::Resumed)?;
                    for s in &mut record.steps {
                        if s.status == StepStatus::InProgress {
                            s.status = StepStatus::Queued;
                            s.finished_at = None;
                        }
                    }
                }
                EffectResolution::Applied => {
                    let error = "an external effect was applied before the step lost its outcome; \
                                 it will not be run again"
                        .to_string();
                    record.state = transition(
                        &record.state,
                        &Event::Failed {
                            error: error.clone(),
                        },
                    )?;
                    record.last_error = Some(error);
                }
            }
            record.park = None;
            Ok(record.state.clone())
        })
    }

    fn with_state<T>(
        &self,
        id: OperationId,
        now: u64,
        f: impl FnOnce(&mut OperationRecord) -> RuntimeResult<T>,
    ) -> RuntimeResult<T> {
        let mut inner = self.inner.lock().unwrap();
        let record = inner
            .operations
            .get_mut(&id)
            .ok_or(RuntimeError::UnknownOperation(id))?;
        let out = f(record)?;
        record.updated_at = now;
        let snapshot = record.clone();
        drop(inner);
        self.persist(&snapshot)?;
        Ok(out)
    }
}

/// Atomic JSON checkpoint: temp file, fsync, rename, directory sync — the
/// same shape the execution-attempt store uses.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> RuntimeResult<()> {
    use std::io::Write;
    let data =
        serde_json::to_vec_pretty(value).map_err(|e| RuntimeError::Serialization(e.to_string()))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("record"),
        std::process::id()
    ));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(&data)?;
    file.sync_all()?;
    std::fs::rename(&temp, path)?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}
