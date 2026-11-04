//! Durable publication of context-operation candidates
//! (`ctx-operation-publication`, `docs/contextctl/architecture.md` §7.2).
//!
//! Two logs record one piece of work: the namespace's knowledge journal and the
//! operation runtime's own records. They cannot be committed atomically, and
//! this module does not pretend they can. Every step is ordered so that a crash
//! between any two leaves a state from which exactly one effective publication
//! follows:
//!
//! - **Dispatch.** A knowledge commit records an outbox intent named
//!   `<namespace>/<trigger commit>/<rule>`. [`dispatch_outbox`] admits the
//!   operation under that same name as its idempotency key, then retires the
//!   intent in a second commit. A crash between the two re-admits to the same
//!   operation and retires the intent: no operation is lost or doubled.
//! - **Acceptance.** [`Publisher::publish`] takes the runtime's
//!   operation/authorization guard, rechecks the lease fence, the absence of a
//!   cancellation fence, the retained candidate and the principal's current
//!   permission, and only then takes the namespace write lock (inside the store
//!   commit). The commit carries a publication receipt keyed by the operation, so
//!   a retry replays the same receipt and never publishes twice. The runtime
//!   records completion last.
//! - **Recovery.** [`recover`] completes any operation whose receipt is in the
//!   knowledge journal but whose runtime record never learned of it.
//! - **Cancellation.** [`cancel`] decides under the same guard: either a receipt
//!   already exists, and the reply says what was committed, or a durable
//!   cancellation fence is recorded before the reply and nothing publishes
//!   after it.
//!
//! Lock order is the runtime guard, then the namespace write lock. The
//! namespace store never takes the runtime guard.

use contextctl::freshness::{pin, validate, DependencyCertificate, Freshness};
use contextctl::schema::canonical_digest;
use contextctl::schema::Identifier;
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, IdempotencyKey, NamespaceStore, ObjectPath, StoreError};
use flowd_authority::context_ops::executor::CandidateStore;
use flowd_authority::context_ops::{
    AdmissionRequest, CancelReply, CapacityPool, ContextOperationRuntime, InputSnapshotRef,
    OperationDefinition, OperationRecord, OperationState, PublicationRefusal, RuntimeError,
};
use forge_flowd_protocol::OperationId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The stable name of the work a commit asks for: the idempotency key of its
/// admission, so a redelivered intent can only ever be the same operation.
pub fn intent_id(namespace: &str, trigger_commit: u64, rule: &str) -> String {
    format!("{namespace}/{trigger_commit}/{rule}")
}

/// What an outbox intent's payload says to admit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchPayload {
    pub domain: String,
    pub pool: CapacityPool,
    pub trigger_commit: u64,
    pub rule: String,
    pub definition: OperationDefinition,
    pub input_snapshot: InputSnapshotRef,
}

fn ensure_epoch(store: &NamespaceStore) -> u64 {
    match store.current_epoch() {
        0 => store.issue_epoch(),
        e => e,
    }
}

// --- dispatch ----------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// Intents admitted for the first time and retired.
    pub admitted: Vec<String>,
    /// Intents whose operation already existed (a restart after admission) and
    /// were retired.
    pub recovered: Vec<String>,
    /// Intents the runtime refused for a declared limit. They stay pending, to
    /// be offered again: accepted work is never dropped.
    pub busy: Vec<String>,
    /// Intents that are not what their name says, or not readable. They stay
    /// pending and visible.
    pub rejected: Vec<String>,
}

#[derive(Debug)]
pub enum DispatchError {
    Runtime(RuntimeError),
    Store(StoreError),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DispatchError::Runtime(e) => write!(f, "{e}"),
            DispatchError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for DispatchError {}

/// Admit every pending outbox intent of `store`'s namespace and retire it.
/// Safe to run at any time and after any crash; it is also the reconciliation
/// of admissions after a restart.
pub fn dispatch_outbox(
    runtime: &ContextOperationRuntime,
    store: &NamespaceStore,
    now: u64,
) -> Result<DispatchReport, DispatchError> {
    let namespace = store.namespace().as_str().to_string();
    let mut report = DispatchReport::default();
    let mut intents = store.pending_outbox();
    intents.sort_by(|a, b| a.intent_id.cmp(&b.intent_id));
    for intent in intents {
        let Ok(payload) = serde_json::from_value::<DispatchPayload>(intent.payload.clone()) else {
            report.rejected.push(intent.intent_id);
            continue;
        };
        if intent.intent_id != intent_id(&namespace, payload.trigger_commit, &payload.rule) {
            report.rejected.push(intent.intent_id);
            continue;
        }
        // The canonical digest, never `serde_json::to_vec` of the payload: the
        // journal stores the payload canonically (keys sorted), so after a
        // restart it reads back sorted. A build where any crate enables
        // `serde_json/preserve_order` (melt-telemetry does, in the workspace)
        // keeps the first run's payload in insertion order, the two encodings
        // differ, and recovery refused its own admission as an
        // IdempotencyConflict (`tests-flaky-under-load`). Without
        // preserve_order both encodings are the same bytes, so digests already
        // on disk do not change.
        let Ok(request_digest) = canonical_digest(&intent.payload) else {
            report.rejected.push(intent.intent_id);
            continue;
        };
        let admission = runtime.admit(
            AdmissionRequest {
                namespace: namespace.clone(),
                domain: payload.domain.clone(),
                pool: payload.pool,
                causation_id: format!("commit-{}", payload.trigger_commit),
                idempotency_key: intent.intent_id.clone(),
                request_digest,
                definition: payload.definition.clone(),
                input_snapshot: payload.input_snapshot.clone(),
            },
            now,
        );
        let admission = match admission {
            Ok(a) => a,
            Err(RuntimeError::Busy { .. }) => {
                report.busy.push(intent.intent_id);
                continue;
            }
            Err(e) => return Err(DispatchError::Runtime(e)),
        };
        // Retire the intent. A crash before this commit leaves it pending and
        // the next run finds the admission already there.
        let tx = store.begin().map_err(DispatchError::Store)?;
        store
            .commit(
                tx,
                CommitRequest {
                    principal: "outbox-dispatcher".to_string(),
                    idempotency: Some(IdempotencyKey {
                        epoch: ensure_epoch(store),
                        key: format!("dispatch/{}", intent.intent_id),
                    }),
                    request_digest: sha256_hex(intent.intent_id.as_bytes()),
                    completed_intents: vec![intent.intent_id.clone()],
                    events: vec![serde_json::json!({
                        "kind": "outbox-dispatched",
                        "intent": intent.intent_id,
                        "operation": admission.operation_id.to_string(),
                    })],
                    ..CommitRequest::default()
                },
            )
            .map_err(DispatchError::Store)?;
        if admission.recovered {
            report.recovered.push(intent.intent_id);
        } else {
            report.admitted.push(intent.intent_id);
        }
    }
    Ok(report)
}

// --- receipts ----------------------------------------------------------

/// The publication receipt for `operation` in the knowledge journal, if one
/// was committed: the key is the operation's, so it exists at most once.
pub fn receipt_for(store: &NamespaceStore, operation: OperationId) -> Option<String> {
    let key = format!("publish/{operation}");
    (1..=store.current_epoch()).find_map(|epoch| {
        store
            .idempotency_result(&IdempotencyKey {
                epoch,
                key: key.clone(),
            })
            .map(|entry| {
                format!(
                    "commit-{}:{}",
                    entry.commit_seq,
                    entry
                        .result
                        .get("candidate")
                        .and_then(|c| c.as_str())
                        .unwrap_or_default()
                )
            })
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Operations completed from a receipt their runtime record had not seen.
    pub completed: Vec<String>,
    /// Operations in validation with no receipt: not published, and safe to
    /// publish again.
    pub unpublished: Vec<String>,
}

/// Complete every operation of this namespace whose publication receipt is in
/// the journal but not in the runtime. Run after a restart.
pub fn recover(
    runtime: &ContextOperationRuntime,
    store: &NamespaceStore,
    now: u64,
) -> Result<RecoveryReport, RuntimeError> {
    let namespace = store.namespace().as_str();
    let mut report = RecoveryReport::default();
    for visible in runtime.list(namespace) {
        let in_flight = matches!(
            visible.state.as_str(),
            "candidate_ready" | "validating" | "cancel_requested"
        );
        if !in_flight {
            continue;
        }
        match receipt_for(store, visible.operation_id) {
            Some(receipt) => {
                runtime.recover_publication(visible.operation_id, &receipt, now)?;
                report.completed.push(visible.operation_id.to_string());
            }
            None if visible.state == "validating" => {
                report.unpublished.push(visible.operation_id.to_string());
            }
            None => {}
        }
    }
    Ok(report)
}

// --- cancellation ------------------------------------------------------

/// Cancel `operation`: complete it from an existing receipt (reporting what was
/// already committed) or record a durable fence before replying.
pub fn cancel(
    runtime: &ContextOperationRuntime,
    store: &NamespaceStore,
    operation: OperationId,
    now: u64,
) -> Result<CancelReply, RuntimeError> {
    runtime.cancel_operation(operation, &|| receipt_for(store, operation), now)
}

// --- acceptance --------------------------------------------------------

/// Where the accepted candidate becomes knowledge.
#[derive(Debug, Clone)]
pub struct PublicationTarget {
    /// A revisioned object kind of the store (`projections`, `records`...).
    pub kind: String,
    pub id: String,
    /// The head the caller expects: `None` does not check, `Some(None)` requires
    /// the object to be new, `Some(Some(rev))` requires that revision.
    pub expected_head: Option<Option<String>>,
}

#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub operation: OperationId,
    /// The lease fence the executor submitted the candidate under.
    pub fence: u64,
    pub candidate_digest: String,
    pub target: PublicationTarget,
    /// The dependencies the candidate must still satisfy (`ctx-snapshot-freshness`).
    pub certificate: Option<DependencyCertificate>,
    pub principal: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Published {
    Completed {
        receipt: String,
        commit_seq: u64,
        /// The receipt already existed: a retry, not a second publication.
        replayed: bool,
    },
    /// The preconditions changed; nothing was published.
    Superseded { reason: String },
}

#[derive(Debug)]
pub enum PublishError {
    Refused(PublicationRefusal),
    /// The retained candidate is missing or does not match its digest.
    CandidateUnavailable,
    Store(StoreError),
    Runtime(RuntimeError),
    /// A fault injected by a test between two steps.
    InjectedCrash(&'static str),
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishError::Refused(r) => write!(f, "{r}"),
            PublishError::CandidateUnavailable => {
                write!(
                    f,
                    "the retained candidate is missing or does not match its digest"
                )
            }
            PublishError::Store(e) => write!(f, "store: {e}"),
            PublishError::Runtime(e) => write!(f, "{e}"),
            PublishError::InjectedCrash(at) => write!(f, "injected crash {at}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// Test hooks for the crash windows between the two logs.
#[derive(Debug, Default, Clone, Copy)]
pub struct Faults {
    /// Fail after the knowledge commit is durable and before the runtime hears.
    pub after_commit: bool,
    /// Fail after the runtime marked validation and before the commit starts.
    pub before_commit: bool,
}

pub struct Publisher<'a> {
    pub runtime: &'a ContextOperationRuntime,
    pub store: &'a NamespaceStore,
    pub candidates: &'a CandidateStore,
    pub faults: Faults,
}

impl<'a> Publisher<'a> {
    pub fn new(
        runtime: &'a ContextOperationRuntime,
        store: &'a NamespaceStore,
        candidates: &'a CandidateStore,
    ) -> Self {
        Publisher {
            runtime,
            store,
            candidates,
            faults: Faults::default(),
        }
    }

    /// Accept the retained candidate and publish it, or say why not.
    /// `authorize` is the host's current-permission check for the operation's
    /// principal, evaluated while the operation guard is held.
    pub fn publish(
        &self,
        request: &PublishRequest,
        authorize: &dyn Fn(&OperationRecord) -> bool,
        now: u64,
    ) -> Result<Published, PublishError> {
        let bytes = self
            .candidates
            .read(&request.candidate_digest)
            .ok_or(PublishError::CandidateUnavailable)?;
        // 1. The operation/authorization guard, rechecked under it.
        let guard = self
            .runtime
            .begin_publication(
                request.operation,
                request.fence,
                &request.candidate_digest,
                authorize,
                now,
            )
            .map_err(PublishError::Refused)?;
        if self.faults.before_commit {
            return Err(PublishError::InjectedCrash("before the knowledge commit"));
        }
        // 1b. A candidate built from content a purge has since withdrawn never
        //     publishes, whatever else is true of it.
        let snapshot = pin(self.store, None)
            .map_err(|e| PublishError::Runtime(RuntimeError::Serialization(e.to_string())))?;
        if let Some(record) =
            self.candidates
                .record(&request.candidate_digest, request.operation, request.fence)
        {
            if record
                .envelope
                .inputs
                .iter()
                .any(|i| snapshot.store().is_digest_withdrawn(&i.digest))
            {
                self.candidates.discard(&record);
                let reason = "a source the candidate was built from has been withdrawn".to_string();
                guard
                    .supersede(&reason, now)
                    .map_err(PublishError::Runtime)?;
                return Ok(Published::Superseded { reason });
            }
        }
        // 2. Current dependencies, from authoritative state, not from any
        //    dispatcher having caught up.
        if let Some(certificate) = &request.certificate {
            let freshness = validate(&snapshot, certificate, now);
            if !matches!(freshness, Freshness::Current) {
                let reason = format!("dependencies are {}", freshness.name());
                guard
                    .supersede(&reason, now)
                    .map_err(PublishError::Runtime)?;
                return Ok(Published::Superseded { reason });
            }
        }
        // 3. The namespace write lock is taken inside this commit, after the
        //    guard. The receipt is keyed by the operation: a retry replays it.
        let revision: String = request.candidate_digest.chars().take(32).collect();
        let path = ObjectPath::revision(&request.target.kind, &request.target.id, &revision)
            .map_err(PublishError::Store)?;
        let head_key = path.head_key();
        let mut tx = self.store.begin().map_err(PublishError::Store)?;
        if let Err(e) = self.store.stage_object(&mut tx, path, &bytes) {
            self.store.abort(tx);
            return Err(PublishError::Store(e));
        }
        let mut expected_heads = BTreeMap::new();
        if let Some(expected) = &request.target.expected_head {
            expected_heads.insert(head_key, expected.clone());
        }
        let committed = self.store.commit(
            tx,
            CommitRequest {
                principal: request.principal.clone(),
                idempotency: Some(IdempotencyKey {
                    epoch: ensure_epoch(self.store),
                    key: format!("publish/{}", request.operation),
                }),
                request_digest: sha256_hex(
                    format!(
                        "{}\0{}\0{}\0{}",
                        request.operation,
                        request.candidate_digest,
                        request.target.kind,
                        request.target.id
                    )
                    .as_bytes(),
                ),
                expected_heads,
                events: vec![serde_json::json!({
                    "kind": "publication-receipt",
                    "operation": request.operation.to_string(),
                    "fence": request.fence,
                    "candidate": request.candidate_digest,
                    "target": format!("{}/{}", request.target.kind, request.target.id),
                    "revision": revision,
                })],
                result: serde_json::json!({
                    "operation": request.operation.to_string(),
                    "candidate": request.candidate_digest,
                }),
                ..CommitRequest::default()
            },
        );
        let ack = match committed {
            Ok(ack) => ack,
            Err(StoreError::ExpectedHeadMismatch { .. }) => {
                let reason = "the target moved since the candidate was based on it".to_string();
                guard
                    .supersede(&reason, now)
                    .map_err(PublishError::Runtime)?;
                return Ok(Published::Superseded { reason });
            }
            // Anything else leaves the operation in validation, unpublished or
            // published-and-unacknowledged; `recover` and a retry settle which.
            Err(e) => return Err(PublishError::Store(e)),
        };
        let receipt = format!("commit-{}:{}", ack.commit_seq, request.candidate_digest);
        if self.faults.after_commit {
            return Err(PublishError::InjectedCrash("after the knowledge commit"));
        }
        // 4. The runtime records completion last.
        guard
            .complete(&receipt, now)
            .map_err(PublishError::Runtime)?;
        Ok(Published::Completed {
            receipt,
            commit_seq: ack.commit_seq,
            replayed: ack.replayed,
        })
    }
}

/// A convenience for hosts: the visible state name of an operation.
pub fn state_name(runtime: &ContextOperationRuntime, id: OperationId) -> Option<&'static str> {
    runtime.get(id).map(|r| match r.state {
        OperationState::Queued => "queued",
        OperationState::Running { .. } => "running",
        OperationState::Waiting { .. } => "waiting",
        OperationState::CandidateReady { .. } => "candidate_ready",
        OperationState::Validating { .. } => "validating",
        OperationState::Completed { .. } => "completed",
        OperationState::Superseded { .. } => "superseded",
        OperationState::Blocked { .. } => "blocked",
        OperationState::Failed { .. } => "failed",
        OperationState::CancelRequested { .. } => "cancel_requested",
        OperationState::Cancelled { .. } => "cancelled",
    })
}
