//! Bounded propagation of refresh and investigation work
//! (`ctx-bounded-maintenance`, `docs/contextctl/architecture.md` §§7.2, 9.2, 10).
//!
//! A [`Ledger`] admits operations triggered by committed changes and rule
//! revisions, coalesces them per target and hands them out under limits. It is
//! pure bookkeeping: it reads no store, runs no executor and writes no record.
//! Current reads never consult it, so a paused or lagging ledger can make a
//! projection stale, never falsely current.
//!
//! Five rules shape it:
//! - Admission is idempotent. An operation id is derived from the namespace,
//!   kind, target and triggering commit or rule revision, so replaying the
//!   same trigger is a duplicate, not a second operation.
//! - Coalescing keeps the frontier. Triggers for one target merge into one
//!   pending entry that carries the highest required frontier and the union of
//!   inputs. A busy queue refuses a new target outright, and the caller keeps
//!   its cursor: accepted work is never silently dropped.
//! - Limits park, they never erase. Causation depth, calls and cost per
//!   causation root, and retries are bounded. Work over a limit is parked with
//!   its owner, its reason and its frontier, and resumes only by an authorized
//!   [`Ledger::resume`].
//! - A content no-op stops propagation. Only a changed result admits
//!   follow-ups, so a cyclic trigger graph converges once content settles and
//!   is parked by depth when it does not.
//! - Nothing here promotes knowledge. A contradiction becomes a
//!   [`ProposalRequest`], deduplicated by content, for the guarded proposal
//!   acceptance in `contextctl-governance`. Repetition adds no weight.

use crate::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What an operation does to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    /// Top-down: re-derive a maintained projection from its inputs.
    Refresh,
    /// Bottom-up: gather supporting and opposing evidence for a target.
    Investigate,
}

/// Why an operation was admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cause {
    /// A committed change at this commit sequence.
    Commit { seq: u64 },
    /// A policy or rule revision.
    RuleRevision { rule: String, revision: String },
    /// A changed result of another operation.
    Followup { from: String },
    /// An authorized resume of parked work.
    Resume { by: String, sequence: u64 },
}

impl Cause {
    fn key(&self) -> String {
        match self {
            Cause::Commit { seq } => format!("commit:{seq}"),
            Cause::RuleRevision { rule, revision } => format!("rule:{rule}@{revision}"),
            Cause::Followup { from } => format!("from:{from}"),
            Cause::Resume { by, sequence } => format!("resume:{by}:{sequence}"),
        }
    }
}

/// One trigger offered to [`Ledger::admit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    pub kind: OpKind,
    pub target: String,
    pub cause: Cause,
    /// The commit position the target must be reconciled through.
    pub frontier: u64,
    /// Inputs the trigger names as changed.
    pub inputs: BTreeSet<String>,
    /// Who answers for this work when it parks.
    pub owner: String,
}

impl Trigger {
    /// A trigger for a committed change.
    pub fn commit(kind: OpKind, target: &str, seq: u64, owner: &str) -> Trigger {
        Trigger {
            kind,
            target: target.into(),
            cause: Cause::Commit { seq },
            frontier: seq,
            inputs: BTreeSet::new(),
            owner: owner.into(),
        }
    }

    /// A trigger for a rule revision. `frontier` is the commit position at
    /// which the revision was published.
    pub fn rule(
        kind: OpKind,
        target: &str,
        rule: &str,
        revision: &str,
        frontier: u64,
        owner: &str,
    ) -> Trigger {
        Trigger {
            kind,
            target: target.into(),
            cause: Cause::RuleRevision {
                rule: rule.into(),
                revision: revision.into(),
            },
            frontier,
            inputs: BTreeSet::new(),
            owner: owner.into(),
        }
    }

    pub fn with_inputs<I: IntoIterator<Item = String>>(mut self, inputs: I) -> Trigger {
        self.inputs.extend(inputs);
        self
    }
}

/// The operation id: the same trigger in the same namespace is always the
/// same operation.
pub fn operation_id(namespace: &str, trigger: &Trigger) -> String {
    let kind = match trigger.kind {
        OpKind::Refresh => "refresh",
        OpKind::Investigate => "investigate",
    };
    let raw = format!(
        "{namespace}\n{kind}\n{}\n{}",
        trigger.target,
        trigger.cause.key()
    );
    format!("op-{}", &sha256_hex(raw.as_bytes())[..16])
}

/// Per-namespace limits. Every one is mandatory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Distinct pending targets. A new target past this is refused as busy.
    pub max_queue: usize,
    /// How many follow-up generations one causation root may produce.
    pub max_depth: u32,
    /// Dispatches charged to one causation root.
    pub max_calls_per_root: u32,
    /// Executor cost charged to one causation root.
    pub max_cost_per_root: u64,
    /// Failed attempts tolerated before the work parks.
    pub max_retries: u32,
}

/// Why work is parked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParkReason {
    DepthExceeded {
        depth: u32,
        max: u32,
    },
    CallLimit {
        root: String,
        calls: u32,
        max: u32,
    },
    CostLimit {
        root: String,
        cost: u64,
        max: u64,
    },
    RetriesExhausted {
        attempts: u32,
        last_error: String,
    },
    /// A follow-up met a full queue.
    QueueFull {
        max: usize,
    },
}

/// The key one target's work coalesces under.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TargetKey {
    pub kind: OpKind,
    pub target: String,
}

/// Coalesced work for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub key: TargetKey,
    /// Every admitted operation folded into this entry.
    pub operations: BTreeSet<String>,
    /// Every causation root it is charged to.
    pub roots: BTreeSet<String>,
    /// The deepest causation among the folded operations.
    pub depth: u32,
    /// The highest frontier any folded trigger required.
    pub frontier: u64,
    pub inputs: BTreeSet<String>,
    pub attempts: u32,
    pub owner: String,
    /// Admission order, for oldest-first dispatch.
    pub sequence: u64,
}

impl Pending {
    fn absorb(&mut self, other: Pending) {
        self.operations.extend(other.operations);
        self.roots.extend(other.roots);
        self.depth = self.depth.max(other.depth);
        self.frontier = self.frontier.max(other.frontier);
        self.inputs.extend(other.inputs);
        self.attempts = self.attempts.max(other.attempts);
        self.sequence = self.sequence.min(other.sequence);
    }
}

/// Parked work, visible with its owner and reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parked {
    pub work: Pending,
    pub owner: String,
    pub reason: ParkReason,
}

/// Work handed to an executor. `token` fences its completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    pub token: u64,
    pub work: Pending,
}

impl Work {
    pub fn kind(&self) -> OpKind {
        self.work.key.kind
    }

    pub fn target(&self) -> &str {
        &self.work.key.target
    }
}

/// A contradiction an investigation found against a record's base revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// The record the claim contradicts.
    pub record: String,
    /// The record revision the investigation read.
    pub base_revision: String,
    /// The claim that contradicts it.
    pub claim: String,
    /// The evidence cited.
    pub evidence: BTreeSet<String>,
}

/// A request to submit a governed proposal. The ledger only records it; the
/// record changes only if `contextctl-governance` accepts the proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRequest {
    /// Content-derived: the same finding is the same request.
    pub id: String,
    pub finding: Finding,
    /// The operations that produced it.
    pub operations: BTreeSet<String>,
}

fn proposal_request_id(namespace: &str, f: &Finding) -> String {
    let evidence: Vec<&str> = f.evidence.iter().map(String::as_str).collect();
    let raw = format!(
        "{namespace}\n{}\n{}\n{}\n{}",
        f.record,
        f.base_revision,
        f.claim,
        evidence.join(",")
    );
    format!("pr-{}", &sha256_hex(raw.as_bytes())[..16])
}

/// What an executor reports for one [`Work`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkResult {
    /// The target changed. Each follow-up is admitted one generation deeper.
    Changed { followups: Vec<TargetKey> },
    /// Inputs examined, content unchanged. Propagation stops here.
    NoOp,
    /// An investigation found a contradiction.
    Contradiction(Finding),
    /// Retrieval failed. Not an empty input set: the work is retried.
    RetrievalFailed { reason: String },
    /// The operation failed (a rejected candidate, an executor error).
    Failed { reason: String },
}

/// The durable record of what happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Coalesced {
        key: TargetKey,
        operation: String,
        frontier: u64,
    },
    Changed {
        key: TargetKey,
        frontier: u64,
        cost: u64,
    },
    NoOp {
        key: TargetKey,
        frontier: u64,
        cost: u64,
    },
    Contradiction {
        key: TargetKey,
        request: String,
        /// The same finding was already requested. It adds no weight.
        repeated: bool,
    },
    RetrievalFailed {
        key: TargetKey,
        attempt: u32,
        reason: String,
    },
    Failed {
        key: TargetKey,
        attempt: u32,
        reason: String,
    },
    Parked {
        key: TargetKey,
        owner: String,
        reason: ParkReason,
        frontier: u64,
    },
    Resumed {
        key: TargetKey,
        by: String,
    },
    /// In-flight work returned to the queue on restart.
    Requeued {
        key: TargetKey,
        token: u64,
    },
}

/// The result of an admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// A new pending entry.
    Queued(String),
    /// Folded into the target's pending or in-flight-follow-on entry.
    Coalesced(String),
    /// This operation was already admitted.
    Duplicate(String),
    /// Folded into parked work, which keeps the frontier.
    Parked(String, ParkReason),
    /// The queue is full: refused, nothing recorded. Retry later.
    Busy,
}

/// A completion the ledger refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionError {
    /// The token is not in flight: superseded by a restart or already done.
    Fenced(u64),
}

/// Where one target's frontier stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontierGap {
    pub key: TargetKey,
    pub required: u64,
    pub completed: u64,
    pub state: GapState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GapState {
    Queued,
    InFlight,
    Parked,
    /// Required but tracked nowhere. Must never happen.
    Lost,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Usage {
    calls: u32,
    cost: u64,
}

/// The bounded propagation ledger. Serializable whole, so a restart loses
/// neither pending frontiers nor parked work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    namespace: String,
    limits: Limits,
    next_sequence: u64,
    next_token: u64,
    admitted: BTreeSet<String>,
    #[serde(with = "pairs")]
    pending: BTreeMap<TargetKey, Pending>,
    in_flight: BTreeMap<u64, Pending>,
    #[serde(with = "pairs")]
    parked: BTreeMap<TargetKey, Parked>,
    usage: BTreeMap<String, Usage>,
    #[serde(with = "pairs")]
    required: BTreeMap<TargetKey, u64>,
    #[serde(with = "pairs")]
    completed: BTreeMap<TargetKey, u64>,
    proposals: BTreeMap<String, ProposalRequest>,
    events: Vec<Event>,
}

impl Ledger {
    pub fn new(namespace: &str, limits: Limits) -> Ledger {
        Ledger {
            namespace: namespace.into(),
            limits,
            next_sequence: 0,
            next_token: 0,
            admitted: BTreeSet::new(),
            pending: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            parked: BTreeMap::new(),
            usage: BTreeMap::new(),
            required: BTreeMap::new(),
            completed: BTreeMap::new(),
            proposals: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    /// Admit a top-level trigger: its operation is its own causation root.
    pub fn admit(&mut self, trigger: Trigger) -> Admission {
        let op = operation_id(&self.namespace, &trigger);
        self.admit_as(trigger, op.clone(), BTreeSet::from([op]), 0, false)
    }

    /// `roots` are the causation roots the work is charged to. A follow-up
    /// (`followup`) that meets a full queue is parked rather than refused,
    /// since its cause has already completed and could not retry it.
    fn admit_as(
        &mut self,
        trigger: Trigger,
        op: String,
        roots: BTreeSet<String>,
        depth: u32,
        followup: bool,
    ) -> Admission {
        if self.admitted.contains(&op) {
            return Admission::Duplicate(op);
        }
        let key = TargetKey {
            kind: trigger.kind,
            target: trigger.target.clone(),
        };
        let fresh = !self.pending.contains_key(&key) && !self.parked.contains_key(&key);
        let full = fresh && self.pending.len() >= self.limits.max_queue;
        if full && !followup {
            return Admission::Busy;
        }
        self.admitted.insert(op.clone());
        let required = self.required.entry(key.clone()).or_insert(0);
        *required = (*required).max(trigger.frontier);
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let entry = Pending {
            key: key.clone(),
            operations: BTreeSet::from([op.clone()]),
            roots,
            depth,
            frontier: trigger.frontier,
            inputs: trigger.inputs,
            attempts: 0,
            owner: trigger.owner,
            sequence,
        };
        if let Some(parked) = self.parked.get_mut(&key) {
            parked.work.absorb(entry);
            return Admission::Parked(op, parked.reason.clone());
        }
        if depth > self.limits.max_depth {
            let reason = ParkReason::DepthExceeded {
                depth,
                max: self.limits.max_depth,
            };
            self.park(entry, reason.clone());
            return Admission::Parked(op, reason);
        }
        if full {
            let reason = ParkReason::QueueFull {
                max: self.limits.max_queue,
            };
            self.park(entry, reason.clone());
            return Admission::Parked(op, reason);
        }
        match self.pending.get_mut(&key) {
            Some(existing) => {
                existing.absorb(entry);
                self.events.push(Event::Coalesced {
                    key,
                    operation: op.clone(),
                    frontier: existing.frontier,
                });
                Admission::Coalesced(op)
            }
            None => {
                self.pending.insert(key, entry);
                Admission::Queued(op)
            }
        }
    }

    fn park(&mut self, work: Pending, reason: ParkReason) {
        let key = work.key.clone();
        self.events.push(Event::Parked {
            key: key.clone(),
            owner: work.owner.clone(),
            reason: reason.clone(),
            frontier: work.frontier,
        });
        let owner = work.owner.clone();
        match self.parked.get_mut(&key) {
            Some(p) => p.work.absorb(work),
            None => {
                self.parked.insert(
                    key,
                    Parked {
                        work,
                        owner,
                        reason,
                    },
                );
            }
        }
    }

    fn over_budget(&self, work: &Pending) -> Option<ParkReason> {
        for root in &work.roots {
            let u = self.usage.get(root).cloned().unwrap_or_default();
            if u.calls >= self.limits.max_calls_per_root {
                return Some(ParkReason::CallLimit {
                    root: root.clone(),
                    calls: u.calls,
                    max: self.limits.max_calls_per_root,
                });
            }
            if u.cost >= self.limits.max_cost_per_root {
                return Some(ParkReason::CostLimit {
                    root: root.clone(),
                    cost: u.cost,
                    max: self.limits.max_cost_per_root,
                });
            }
        }
        None
    }

    /// Hand out up to `max` operations, oldest first, one per target at a
    /// time. Work over its call or cost budget is parked instead.
    pub fn dispatch(&mut self, max: usize) -> Vec<Work> {
        let busy: BTreeSet<TargetKey> = self.in_flight.values().map(|p| p.key.clone()).collect();
        let mut ready: Vec<&Pending> = self
            .pending
            .values()
            .filter(|p| !busy.contains(&p.key))
            .collect();
        ready.sort_by_key(|p| p.sequence);
        let keys: Vec<TargetKey> = ready.into_iter().map(|p| p.key.clone()).collect();
        let mut out = Vec::new();
        for key in keys {
            if out.len() >= max {
                break;
            }
            let work = self.pending.remove(&key).expect("listed above");
            if let Some(reason) = self.over_budget(&work) {
                self.park(work, reason);
                continue;
            }
            for root in &work.roots {
                self.usage.entry(root.clone()).or_default().calls += 1;
            }
            let token = self.next_token;
            self.next_token += 1;
            self.in_flight.insert(token, work.clone());
            out.push(Work { token, work });
        }
        out
    }

    /// Record an operation's result. A token not in flight is fenced.
    pub fn complete(
        &mut self,
        token: u64,
        cost: u64,
        result: WorkResult,
    ) -> Result<(), CompletionError> {
        let Some(work) = self.in_flight.remove(&token) else {
            return Err(CompletionError::Fenced(token));
        };
        for root in &work.roots {
            self.usage.entry(root.clone()).or_default().cost += cost;
        }
        let key = work.key.clone();
        match result {
            WorkResult::Changed { followups } => {
                self.done(&work);
                self.events.push(Event::Changed {
                    key,
                    frontier: work.frontier,
                    cost,
                });
                let from = format!("{token}:{}", work.operations.iter().next().unwrap());
                for next in followups {
                    let trigger = Trigger {
                        kind: next.kind,
                        target: next.target,
                        cause: Cause::Followup { from: from.clone() },
                        frontier: work.frontier,
                        inputs: BTreeSet::from([work.key.target.clone()]),
                        owner: work.owner.clone(),
                    };
                    let op = operation_id(&self.namespace, &trigger);
                    self.admit_as(trigger, op, work.roots.clone(), work.depth + 1, true);
                }
            }
            WorkResult::NoOp => {
                self.done(&work);
                self.events.push(Event::NoOp {
                    key,
                    frontier: work.frontier,
                    cost,
                });
            }
            WorkResult::Contradiction(finding) => {
                self.done(&work);
                let id = proposal_request_id(&self.namespace, &finding);
                let repeated = self.proposals.contains_key(&id);
                self.proposals
                    .entry(id.clone())
                    .or_insert_with(|| ProposalRequest {
                        id: id.clone(),
                        finding,
                        operations: BTreeSet::new(),
                    })
                    .operations
                    .extend(work.operations.iter().cloned());
                self.events.push(Event::Contradiction {
                    key,
                    request: id,
                    repeated,
                });
            }
            WorkResult::RetrievalFailed { reason } => {
                let attempt = work.attempts + 1;
                self.events.push(Event::RetrievalFailed {
                    key,
                    attempt,
                    reason: reason.clone(),
                });
                self.retry(work, reason);
            }
            WorkResult::Failed { reason } => {
                let attempt = work.attempts + 1;
                self.events.push(Event::Failed {
                    key,
                    attempt,
                    reason: reason.clone(),
                });
                self.retry(work, reason);
            }
        }
        Ok(())
    }

    fn done(&mut self, work: &Pending) {
        let c = self.completed.entry(work.key.clone()).or_insert(0);
        *c = (*c).max(work.frontier);
    }

    fn retry(&mut self, mut work: Pending, last_error: String) {
        work.attempts += 1;
        if work.attempts > self.limits.max_retries {
            let attempts = work.attempts;
            self.park(
                work,
                ParkReason::RetriesExhausted {
                    attempts,
                    last_error,
                },
            );
            return;
        }
        self.requeue(work);
    }

    fn requeue(&mut self, work: Pending) {
        if let Some(parked) = self.parked.get_mut(&work.key) {
            parked.work.absorb(work);
            return;
        }
        match self.pending.get_mut(&work.key) {
            Some(existing) => existing.absorb(work),
            None => {
                self.pending.insert(work.key.clone(), work);
            }
        }
    }

    /// Resume parked work by an authorized actor. It starts a fresh causation
    /// root at depth zero with no attempts, and keeps its frontier and inputs.
    pub fn resume(&mut self, key: &TargetKey, by: &str) -> bool {
        let Some(parked) = self.parked.remove(key) else {
            return false;
        };
        let mut work = parked.work;
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let root = operation_id(
            &self.namespace,
            &Trigger {
                kind: key.kind,
                target: key.target.clone(),
                cause: Cause::Resume {
                    by: by.into(),
                    sequence,
                },
                frontier: work.frontier,
                inputs: BTreeSet::new(),
                owner: work.owner.clone(),
            },
        );
        work.roots = BTreeSet::from([root]);
        work.depth = 0;
        work.attempts = 0;
        work.sequence = sequence;
        self.events.push(Event::Resumed {
            key: key.clone(),
            by: by.into(),
        });
        self.requeue(work);
        true
    }

    /// After a restart, nothing is running: every in-flight operation goes
    /// back to the queue, and its old token is fenced.
    pub fn recover(&mut self) {
        let in_flight = std::mem::take(&mut self.in_flight);
        for (token, work) in in_flight {
            self.events.push(Event::Requeued {
                key: work.key.clone(),
                token,
            });
            self.requeue(work);
        }
    }

    /// Every target whose required frontier is ahead of its completed one,
    /// and where that work is.
    pub fn gaps(&self) -> Vec<FrontierGap> {
        let in_flight: BTreeSet<&TargetKey> = self.in_flight.values().map(|p| &p.key).collect();
        let mut out = Vec::new();
        for (key, required) in &self.required {
            let completed = self.completed.get(key).copied().unwrap_or(0);
            if completed >= *required {
                continue;
            }
            let state = if self.parked.contains_key(key) {
                GapState::Parked
            } else if in_flight.contains(key) {
                GapState::InFlight
            } else if self.pending.contains_key(key) {
                GapState::Queued
            } else {
                GapState::Lost
            };
            out.push(FrontierGap {
                key: key.clone(),
                required: *required,
                completed,
                state,
            });
        }
        out
    }

    pub fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.pending.values()
    }

    /// Work handed out and not yet completed.
    pub fn in_flight(&self) -> Vec<Work> {
        self.in_flight
            .iter()
            .map(|(token, work)| Work {
                token: *token,
                work: work.clone(),
            })
            .collect()
    }

    pub fn parked(&self) -> impl Iterator<Item = &Parked> {
        self.parked.values()
    }

    pub fn completed_through(&self, key: &TargetKey) -> u64 {
        self.completed.get(key).copied().unwrap_or(0)
    }

    pub fn required_through(&self, key: &TargetKey) -> u64 {
        self.required.get(key).copied().unwrap_or(0)
    }

    pub fn proposal_requests(&self) -> impl Iterator<Item = &ProposalRequest> {
        self.proposals.values()
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The whole ledger as JSON, for durable storage.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ledger serializes")
    }

    /// Load a ledger and [`recover`](Ledger::recover) its in-flight work.
    pub fn from_json(json: &str) -> Result<Ledger, serde_json::Error> {
        let mut ledger: Ledger = serde_json::from_str(json)?;
        ledger.recover();
        Ok(ledger)
    }
}

/// Maps with structured keys, stored as a list of pairs (JSON keys are strings).
mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map.iter())
    }

    pub fn deserialize<'de, K, V, D>(d: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}
