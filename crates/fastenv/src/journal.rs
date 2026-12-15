// journal.rs — the durable operation journal of the fastenv runtime service.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Runtime contract, version 1")
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("State and recovery")
//   - docs/technical/runtime-architecture/09-security.md (token revocation is journaled)
//
// This is the storage and state half of crash safety. It is a library. The
// version 1 lifecycle server (`wire_server`) calls `begin` before it acts and
// `complete` before it replies, for the operations it serves. `recovery.rs`
// adopts or kills the processes the journal names.
//
// Rules this file keeps:
//   - Intent is fsynced before a side effect. The result is fsynced before the
//     reply. The same request ID and body returns the stored operation.
//   - A crash between an effect and its result leaves `Unknown`. An unknown
//     operation is never run again, whatever it is. The same request ID returns
//     `Unknown` until a caller resolves it or abandons it, with an audit record.
//   - Every request names a durable client session. An expired, closed, foreign
//     or unseen session is refused. A request ID belongs to one session.
//   - A mutation of a process names the exact incarnation. A name, a missing
//     incarnation, a stale generation, another scope, or a retired
//     incarnation is refused. Generations and incarnations are immutable.
//   - The log is append-only, hash-chained and fsynced. A torn final record
//     (no newline) is dropped. A corrupt history, a competing daemon on the
//     same root, or a journal from another root is refused.
//   - If a record cannot be written, new work stops. A terminal record may use
//     a reserved file. If that fails too, the outcome is kept in memory and
//     reported as not yet durable.
//
// Out of scope: a same-uid host process that rewrites the whole directory is
// inside the trust boundary (09-security.md). The hash chain detects damage and
// reordering, not a rollback of the tail by that uid.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::backend::{
    canonical_json, Cursor, Envelope, Event, ExitView, Generation, HealthState, IncarnationId,
    Lifecycle, Mutation, Operation, OperationState, Refusal, RequestId, Scope, ServiceSpec,
    ServiceView, SessionId, Snapshot, SESSION_RETRY_WINDOW,
};

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// How long `open` waits for a lock that a forked child may still hold.
const LOCK_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);
/// The default number of events kept for replay.
pub const DEFAULT_MAX_EVENTS: usize = 4096;
/// The most denial records one principal writes per boot. Past it only a counter moves.
pub const MAX_DENIALS_PER_BOOT: usize = 256;
/// The default reserve held back for terminal records.
pub const DEFAULT_RESERVE_BYTES: u64 = 64 * 1024;

// ---- clock, ids, faults ----------------------------------------------------

/// Milliseconds since the Unix epoch. Tests drive a manual clock.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// A fresh random UUID (version 4 layout) from the kernel.
pub fn fresh_uuid() -> std::io::Result<String> {
    let mut b = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// Where in an append a fault fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Point {
    /// Nothing of the record is written yet.
    BeforeWrite,
    /// The bytes are written and not synced.
    AfterWrite,
    /// The bytes are synced.
    AfterSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// The process dies here. The journal instance refuses everything after.
    Crash,
    /// Half of the record reaches the file, then the process dies.
    Torn,
    /// The write fails with no space left.
    NoSpace,
    /// The journal refuses the record: nothing is written, not even in memory, and the instance
    /// lives on.
    Refuse,
}

/// `(record kind, point, attempt)` to the fault to inject. A test hook.
pub type FaultHook = Arc<dyn Fn(&str, Point, u32) -> Fault + Send + Sync>;

/// A switch that turns one protection off so a test can show it is needed.
/// It exists only when debug assertions are on, so a release build has no such
/// field. Nothing but the defeat runs in `tests/runtime_journal.rs` sets it.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// A repeated request ID runs again.
    DisableDedup,
    /// A mutation may name any incarnation and any generation.
    DisableIncarnationChecks,
    /// `replace` skips its compare-and-swap: a stale or absent
    /// `expected_generation` allocates the next generation anyway, both at
    /// intent and at allocation. Every other check stays on.
    DisableGenerationCompare,
    /// A refused write that records a job's move leaves the job as recorded, so it can read
    /// `Running` when its end, or its stop, could not be saved.
    NoRefusedWriteHold,
}

pub struct Options {
    pub clock: Arc<dyn Clock>,
    /// This boot's ID (`/proc/sys/kernel/random/boot_id`).
    pub boot_id: String,
    /// The reserved cgroup root this daemon owns. Recorded; a mismatch refuses.
    pub cgroup_root: String,
    pub retry_window_ms: u64,
    pub max_events: usize,
    pub reserve_bytes: u64,
    /// Compact automatically after this many log records. 0 disables.
    pub compact_every: usize,
    pub fault: Option<FaultHook>,
    #[cfg(debug_assertions)]
    pub defeat: Defeat,
}

impl Options {
    pub fn new(boot_id: &str, cgroup_root: &str) -> Options {
        Options {
            clock: Arc::new(SystemClock),
            boot_id: boot_id.to_owned(),
            cgroup_root: cgroup_root.to_owned(),
            retry_window_ms: SESSION_RETRY_WINDOW.as_millis() as u64,
            max_events: DEFAULT_MAX_EVENTS,
            reserve_bytes: DEFAULT_RESERVE_BYTES,
            compact_every: 0,
            fault: None,
            #[cfg(debug_assertions)]
            defeat: Defeat::None,
        }
    }
}

// ---- errors ----------------------------------------------------------------

#[derive(Debug)]
pub enum JournalError {
    /// Another process holds this root. Two daemons never share one.
    Locked(PathBuf),
    /// The history is damaged. Nothing is served.
    Corrupt(String),
    /// The journal belongs to another root or another cgroup root.
    RootMismatch(String),
    Io(std::io::Error),
    /// A fault injected a crash. The instance refuses everything after.
    Crashed,
    /// A record could not be written. New work is refused until it can be.
    Degraded(String),
    SessionUnknown,
    SessionExpired,
    ForeignSession,
    RequestOwnedByOtherSession,
    ChangedBody,
    StaleGeneration {
        current: u64,
    },
    AlreadyExists,
    UnknownScope,
    UnknownIncarnation,
    /// The incarnation cannot take this operation in its lifecycle state.
    IncarnationState(Lifecycle),
    IncarnationLive,
    IdentityNotDurable,
    NotPending,
    NotUnknown,
    UnknownRequest,
    IllegalTransition {
        from: Lifecycle,
        to: Lifecycle,
    },
    BadIdentity(String),
    /// The cursor is ahead of the journal head.
    CursorAhead,
    /// The operation does not allocate this kind of object.
    WrongOperation(&'static str),
}

impl JournalError {
    /// The refusal a server returns for this error, when it is a refusal.
    pub fn refusal(&self) -> Option<Refusal> {
        let (field, reason) = match self {
            JournalError::SessionUnknown => ("session", "session-unknown"),
            JournalError::SessionExpired => ("session", "session-expired"),
            JournalError::ForeignSession => ("session", "session-foreign"),
            JournalError::RequestOwnedByOtherSession => {
                ("request", "request-owned-by-other-session")
            }
            JournalError::ChangedBody => ("request", "changed-body"),
            JournalError::StaleGeneration { .. } => ("expected_generation", "stale-generation"),
            JournalError::AlreadyExists => ("scope", "already-exists"),
            JournalError::UnknownScope => ("scope", "unknown-scope"),
            JournalError::UnknownIncarnation => ("incarnation", "unknown-incarnation"),
            JournalError::IncarnationState(_) => ("incarnation", "incarnation-state"),
            JournalError::IncarnationLive => ("incarnation", "incarnation-live"),
            JournalError::IdentityNotDurable => ("incarnation", "identity-not-durable"),
            JournalError::Degraded(_) => ("journal", "persistence-failed"),
            _ => return None,
        };
        Some(Refusal::new(field, reason, None))
    }
}

impl JournalError {
    /// Whether this is an authority failure that leaves a denial record.
    pub fn is_denial(&self) -> bool {
        matches!(
            self,
            JournalError::SessionUnknown
                | JournalError::SessionExpired
                | JournalError::ForeignSession
                | JournalError::RequestOwnedByOtherSession
                | JournalError::ChangedBody
                | JournalError::StaleGeneration { .. }
                | JournalError::UnknownScope
                | JournalError::UnknownIncarnation
                | JournalError::IncarnationState(_)
                | JournalError::IncarnationLive
                | JournalError::IdentityNotDurable
                | JournalError::AlreadyExists
        )
    }
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JournalError::Locked(p) => write!(f, "another daemon holds {}", p.display()),
            JournalError::Corrupt(m) => write!(f, "the journal is corrupt: {m}"),
            JournalError::RootMismatch(m) => write!(f, "the journal is for another root: {m}"),
            JournalError::Io(e) => write!(f, "journal io: {e}"),
            JournalError::Crashed => f.write_str("the journal crashed (injected)"),
            JournalError::Degraded(m) => write!(f, "persistence failed, new work is refused: {m}"),
            JournalError::StaleGeneration { current } => {
                write!(f, "stale generation (current is {current})")
            }
            JournalError::IncarnationState(l) => {
                write!(f, "the incarnation is {l:?} and cannot take this operation")
            }
            JournalError::IllegalTransition { from, to } => {
                write!(f, "illegal lifecycle move {from:?} to {to:?}")
            }
            JournalError::BadIdentity(m) => write!(f, "bad process identity: {m}"),
            JournalError::WrongOperation(m) => write!(f, "wrong operation for this call: {m}"),
            other => match other.refusal() {
                Some(r) => write!(f, "{}", r.reason),
                None => write!(f, "{other:?}"),
            },
        }
    }
}

impl std::error::Error for JournalError {}

impl From<std::io::Error> for JournalError {
    fn from(e: std::io::Error) -> JournalError {
        JournalError::Io(e)
    }
}

// ---- records and state -----------------------------------------------------

/// The pinned identity of one process: where and when it started, and where it lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub boot_id: String,
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`: clock ticks after boot.
    pub start_time: u64,
    /// The cgroup path. It ends with `inc-<incarnation id>`.
    pub cgroup: String,
}

/// The cgroup name the daemon reserves for one incarnation.
pub fn cgroup_name(inc: &IncarnationId) -> String {
    format!("inc-{inc}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveOutcome {
    Succeeded {
        result: Value,
    },
    Failed {
        reason: String,
    },
    /// An audited decision to give up on an uncertain operation.
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Record {
    Init {
        root_id: String,
        cgroup_root: String,
        at_ms: u64,
    },
    Boot {
        boot_id: String,
        at_ms: u64,
    },
    SessionOpen {
        session: String,
        principal: String,
        at_ms: u64,
    },
    SessionClose {
        session: String,
        at_ms: u64,
    },
    Intent {
        request: String,
        session: String,
        principal: String,
        digest: String,
        op: String,
        scope: Scope,
        expected_generation: Option<u64>,
        incarnation: Option<String>,
        at_ms: u64,
    },
    Result {
        request: String,
        state: OperationState,
        /// An incarnation move that commits with the result, in one fsync.
        lifecycle: Option<LifecycleMove>,
        at_ms: u64,
    },
    Generation {
        request: String,
        scope_key: String,
        generation: u64,
        spec_digest: String,
    },
    Incarnation {
        request: String,
        id: String,
        scope_key: String,
        generation: u64,
    },
    Identity {
        incarnation: String,
        identity: ProcessIdentity,
    },
    Lifecycle {
        incarnation: String,
        mv: LifecycleMove,
        at_ms: u64,
    },
    /// The health the incarnation's declared readiness probe measured
    /// (feature `fastenv-snapshot-reports-health`). Only a probe that ran
    /// writes one, so an incarnation with none stays `unobserved`.
    Health {
        incarnation: String,
        health: HealthState,
        /// The readiness record the probe measured, as `activate` reports it.
        readiness: Option<Value>,
        at_ms: u64,
    },
    Resolve {
        request: String,
        outcome: ResolveOutcome,
        actor: String,
        note: String,
        at_ms: u64,
    },
    Revoke {
        token: String,
        reason: String,
        at_ms: u64,
    },
    /// A token was issued: who got it, under which parent, until when. Never
    /// the token itself, never its signature.
    Delegate {
        token: String,
        parent: Option<String>,
        principal: String,
        job: String,
        expires_ms: u64,
        at_ms: u64,
    },
    Prune {
        cutoff_ms: u64,
    },
    /// An authority refusal, attributed to the principal that presented it.
    Denial {
        principal: String,
        request: String,
        session: String,
        op: String,
        reason: String,
        at_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LifecycleMove {
    pub incarnation: String,
    pub to: Lifecycle,
    pub exit: Option<ExitView>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SessionRec {
    principal: String,
    opened_ms: u64,
    closed_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OpRec {
    request: String,
    session: String,
    principal: String,
    digest: String,
    op: String,
    scope: Scope,
    expected_generation: Option<u64>,
    incarnation: Option<String>,
    state: OperationState,
    started_ms: u64,
    finished_ms: Option<u64>,
    /// The generation this request allocated, if any.
    generation: Option<u64>,
    /// Incarnations this request allocated, oldest first.
    incarnations: Vec<String>,
    resolution: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ServiceRec {
    principal: String,
    scope: Scope,
    current: u64,
    /// Immutable: generation to spec digest. Never rewritten.
    specs: BTreeMap<u64, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IncRec {
    principal: String,
    scope: Scope,
    scope_key: String,
    generation: u64,
    /// The order the incarnation was allocated in. Incarnation IDs are fresh
    /// UUIDs, so they do not order, and a generation may have several over
    /// time. `snapshot` names the newest with this, never the greatest ID.
    #[serde(default)]
    seq: u64,
    lifecycle: Lifecycle,
    identity: Option<ProcessIdentity>,
    exit: Option<ExitView>,
    note: Option<String>,
    /// The last health a probe of this incarnation measured. `unobserved`
    /// until a declared probe ran, and left out of the encoding then, so a
    /// state written before the field reads, and checks, the same.
    #[serde(default = "health_unobserved", skip_serializing_if = "is_unobserved")]
    health: HealthState,
}

fn health_unobserved() -> HealthState {
    HealthState::Unobserved
}

fn is_unobserved(h: &HealthState) -> bool {
    *h == HealthState::Unobserved
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StoredEvent {
    principal: String,
    /// The service the event is about, where the record names one. A scoped
    /// reader is served only its own scope's events, so an event nothing
    /// attributes to a scope (a revocation, a denial of an unauthorized
    /// request) reaches no scoped stream at all: the safe direction.
    #[serde(default)]
    scope: Option<Scope>,
    event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DelegationRec {
    parent: Option<String>,
    principal: String,
    job: String,
    expires_ms: u64,
    at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct State {
    root_id: String,
    cgroup_root: String,
    boot_id: String,
    sessions: BTreeMap<String, SessionRec>,
    ops: BTreeMap<String, OpRec>,
    services: BTreeMap<String, ServiceRec>,
    incarnations: BTreeMap<String, IncRec>,
    revoked: BTreeMap<String, (String, u64)>,
    /// Issued tokens by ID: audit of delegation (feature `fastenv-socket-grant`).
    #[serde(default)]
    delegations: BTreeMap<String, DelegationRec>,
    events: VecDeque<StoredEvent>,
    next_cursor: u64,
    /// Denial records per principal, kept across compaction.
    denials: BTreeMap<String, u64>,
    /// The allocation order of the next incarnation. See `IncRec::seq`.
    #[serde(default)]
    next_incarnation_seq: u64,
}

fn scope_key(principal: &str, scope: &Scope) -> String {
    format!("{principal}/{}/{}", scope.deployment_id, scope.service_id)
}

/// Whether the lifecycle diagram of service-seam.md allows the move.
pub fn can_transition(from: Lifecycle, to: Lifecycle) -> bool {
    use Lifecycle::*;
    matches!(
        (from, to),
        (Created, Preparing)
            | (Preparing, Prepared)
            | (Prepared, Activating)
            | (Activating, Running)
            | (Running, Stopping)
            | (Stopping, Exited)
            | (Running, Exited)
            | (Exited, Removed)
            | (Failed, Removed)
            | (Created | Preparing | Prepared | Activating, Failed)
            | (
                Preparing | Activating | Running | Stopping | Prepared,
                Uncertain
            )
            | (Uncertain, Exited | Failed | Stopping)
            | (Activating | Prepared, Exited)
    )
}

fn is_live(l: Lifecycle) -> bool {
    use Lifecycle::*;
    matches!(
        l,
        Created | Preparing | Prepared | Activating | Running | Stopping | Uncertain
    )
}

impl State {
    fn push_event(
        &mut self,
        max: usize,
        principal: &str,
        scope: Option<&Scope>,
        inc: Option<&str>,
        kind: &str,
        data: Value,
    ) {
        self.next_cursor += 1;
        let incarnation = inc.and_then(|i| IncarnationId::parse(i).ok());
        self.events.push_back(StoredEvent {
            principal: principal.to_owned(),
            scope: scope.cloned(),
            event: Event {
                cursor: Cursor(self.next_cursor),
                incarnation,
                kind: kind.to_owned(),
                data,
            },
        });
        while self.events.len() > max.max(1) {
            self.events.pop_front();
        }
    }

    fn earliest_cursor(&self) -> u64 {
        self.events
            .front()
            .map(|e| e.event.cursor.0)
            .unwrap_or(self.next_cursor + 1)
    }

    /// A scope with a record and no incarnation that is not `Removed`: nothing runs in it and
    /// nothing is owed to it. The key names the owner, so a same-name scope of another owner is
    /// a different key. A `create` adopts such a scope instead of refusing `already-exists`.
    fn scope_is_empty(&self, key: &str) -> bool {
        self.services.contains_key(key)
            && self
                .incarnations
                .values()
                .filter(|i| i.scope_key == key)
                .all(|i| i.lifecycle == Lifecycle::Removed)
    }

    fn apply_move(&mut self, max: usize, mv: &LifecycleMove) -> Result<(), String> {
        let (principal, scope, key) = {
            let inc = self
                .incarnations
                .get_mut(&mv.incarnation)
                .ok_or_else(|| format!("move of unknown incarnation {}", mv.incarnation))?;
            if !can_transition(inc.lifecycle, mv.to) {
                return Err(format!(
                    "illegal move {:?} to {:?} for {}",
                    inc.lifecycle, mv.to, mv.incarnation
                ));
            }
            inc.lifecycle = mv.to;
            if mv.exit.is_some() {
                inc.exit = mv.exit;
            }
            inc.note = mv.note.clone();
            (
                inc.principal.clone(),
                inc.scope.clone(),
                mv.incarnation.clone(),
            )
        };
        self.push_event(
            max,
            &principal,
            Some(&scope),
            Some(&key),
            "lifecycle",
            json!({ "to": mv.to, "exit": mv.exit, "note": mv.note }),
        );
        Ok(())
    }

    /// Apply one record. A record that does not fit the state is corruption.
    fn apply(&mut self, max: usize, rec: &Record) -> Result<(), String> {
        match rec {
            Record::Init {
                root_id,
                cgroup_root,
                ..
            } => {
                self.root_id = root_id.clone();
                self.cgroup_root = cgroup_root.clone();
            }
            Record::Boot { boot_id, .. } => self.boot_id = boot_id.clone(),
            Record::SessionOpen {
                session,
                principal,
                at_ms,
            } => {
                self.sessions.entry(session.clone()).or_insert(SessionRec {
                    principal: principal.clone(),
                    opened_ms: *at_ms,
                    closed_ms: None,
                });
            }
            Record::SessionClose { session, at_ms } => {
                let s = self
                    .sessions
                    .get_mut(session)
                    .ok_or("close of an unknown session")?;
                s.closed_ms.get_or_insert(*at_ms);
            }
            Record::Intent {
                request,
                session,
                principal,
                digest,
                op,
                scope,
                expected_generation,
                incarnation,
                at_ms,
            } => {
                if self.ops.contains_key(request) {
                    return Err(format!("duplicate intent for {request}"));
                }
                // Stored IDs are read back as typed IDs, so a malformed one is corruption.
                RequestId::parse(request).map_err(|e| e.to_string())?;
                SessionId::parse(session).map_err(|e| e.to_string())?;
                if let Some(i) = incarnation {
                    IncarnationId::parse(i).map_err(|e| e.to_string())?;
                }
                self.ops.insert(
                    request.clone(),
                    OpRec {
                        request: request.clone(),
                        session: session.clone(),
                        principal: principal.clone(),
                        digest: digest.clone(),
                        op: op.clone(),
                        scope: scope.clone(),
                        expected_generation: *expected_generation,
                        incarnation: incarnation.clone(),
                        state: OperationState::Pending,
                        started_ms: *at_ms,
                        finished_ms: None,
                        generation: None,
                        incarnations: vec![],
                        resolution: None,
                    },
                );
                self.push_event(
                    max,
                    principal,
                    Some(scope),
                    incarnation.as_deref(),
                    "operation.accepted",
                    json!({ "request": request, "op": op }),
                );
            }
            Record::Result {
                request,
                state,
                lifecycle,
                at_ms,
            } => {
                let (principal, scope, inc) = {
                    let op = self.ops.get_mut(request).ok_or("result without intent")?;
                    if op.state != OperationState::Pending {
                        return Err(format!("result for {request} does not match its intent"));
                    }
                    op.state = state.clone();
                    op.finished_ms = Some(*at_ms);
                    (
                        op.principal.clone(),
                        Some(op.scope.clone()),
                        op.incarnation.clone(),
                    )
                };
                if let Some(mv) = lifecycle {
                    self.apply_move(max, mv)?;
                }
                let tag = match state {
                    OperationState::Pending => "pending",
                    OperationState::Succeeded { .. } => "succeeded",
                    OperationState::Failed { .. } => "failed",
                    OperationState::Unknown { .. } => "unknown",
                };
                self.push_event(
                    max,
                    &principal,
                    scope.as_ref(),
                    inc.as_deref(),
                    "operation.result",
                    json!({ "request": request, "state": tag }),
                );
            }
            Record::Generation {
                request,
                scope_key: key,
                generation,
                spec_digest,
            } => {
                let principal = self
                    .ops
                    .get(request)
                    .map(|o| o.principal.clone())
                    .ok_or("generation without intent")?;
                let scope = self.ops[request].scope.clone();
                let svc = self.services.entry(key.clone()).or_insert(ServiceRec {
                    principal: principal.clone(),
                    scope: scope.clone(),
                    current: 0,
                    specs: BTreeMap::new(),
                });
                if *generation != svc.current + 1 || svc.specs.contains_key(generation) {
                    return Err(format!("generation {generation} is not the next of {key}"));
                }
                svc.current = *generation;
                svc.specs.insert(*generation, spec_digest.clone());
                if let Some(o) = self.ops.get_mut(request) {
                    o.generation = Some(*generation);
                }
                self.push_event(
                    max,
                    &principal,
                    Some(&scope),
                    None,
                    "generation",
                    json!({ "generation": generation }),
                );
            }
            Record::Incarnation {
                request,
                id,
                scope_key: key,
                generation,
            } => {
                if self.incarnations.contains_key(id) {
                    return Err(format!("incarnation {id} reused"));
                }
                IncarnationId::parse(id).map_err(|e| e.to_string())?;
                let op = self
                    .ops
                    .get_mut(request)
                    .ok_or("incarnation without intent")?;
                op.incarnations.push(id.clone());
                let (principal, scope) = (op.principal.clone(), op.scope.clone());
                self.next_incarnation_seq += 1;
                let seq = self.next_incarnation_seq;
                self.incarnations.insert(
                    id.clone(),
                    IncRec {
                        principal: principal.clone(),
                        scope: scope.clone(),
                        scope_key: key.clone(),
                        generation: *generation,
                        seq,
                        lifecycle: Lifecycle::Created,
                        identity: None,
                        exit: None,
                        note: None,
                        health: HealthState::Unobserved,
                    },
                );
                self.push_event(
                    max,
                    &principal,
                    Some(&scope),
                    Some(id),
                    "incarnation",
                    json!({ "generation": generation }),
                );
            }
            Record::Identity {
                incarnation,
                identity,
            } => {
                let inc = self
                    .incarnations
                    .get_mut(incarnation)
                    .ok_or("identity for an unknown incarnation")?;
                if inc.identity.is_some() {
                    return Err("identity recorded twice".into());
                }
                inc.identity = Some(identity.clone());
            }
            Record::Lifecycle { mv, .. } => self.apply_move(max, mv)?,
            Record::Health {
                incarnation,
                health,
                readiness,
                ..
            } => {
                let inc = self
                    .incarnations
                    .get_mut(incarnation)
                    .ok_or("health for an unknown incarnation")?;
                inc.health = *health;
                let (principal, scope) = (inc.principal.clone(), inc.scope.clone());
                self.push_event(
                    max,
                    &principal,
                    Some(&scope),
                    Some(incarnation),
                    "health",
                    json!({ "health": health, "readiness": readiness }),
                );
            }
            Record::Resolve {
                request,
                outcome,
                actor,
                note,
                at_ms,
            } => {
                let op = self.ops.get_mut(request).ok_or("resolve without intent")?;
                if !matches!(op.state, OperationState::Unknown { .. }) {
                    return Err("resolve of an operation that is not unknown".into());
                }
                op.state = match outcome {
                    ResolveOutcome::Succeeded { result } => OperationState::Succeeded {
                        result: result.clone(),
                    },
                    ResolveOutcome::Failed { reason } => OperationState::Failed {
                        reason: reason.clone(),
                    },
                    ResolveOutcome::Abandoned => OperationState::Failed {
                        reason: format!("abandoned by {actor}: {note}"),
                    },
                };
                op.finished_ms = Some(*at_ms);
                op.resolution = Some((actor.clone(), note.clone()));
                let (principal, scope) = (op.principal.clone(), op.scope.clone());
                self.push_event(
                    max,
                    &principal,
                    Some(&scope),
                    None,
                    "operation.resolved",
                    json!({ "request": request }),
                );
            }
            Record::Revoke {
                token,
                reason,
                at_ms,
            } => {
                self.revoked
                    .entry(token.clone())
                    .or_insert((reason.clone(), *at_ms));
                self.push_event(max, "", None, None, "revocation", json!({ "token": token }));
            }
            Record::Denial {
                principal,
                request,
                op,
                reason,
                ..
            } => {
                *self.denials.entry(principal.clone()).or_default() += 1;
                self.push_event(
                    max,
                    principal,
                    None,
                    None,
                    "denial",
                    json!({ "request": request, "op": op, "reason": reason }),
                );
            }
            Record::Delegate {
                token,
                parent,
                principal,
                job,
                expires_ms,
                at_ms,
            } => {
                self.delegations.insert(
                    token.clone(),
                    DelegationRec {
                        parent: parent.clone(),
                        principal: principal.clone(),
                        job: job.clone(),
                        expires_ms: *expires_ms,
                        at_ms: *at_ms,
                    },
                );
            }
            Record::Prune { cutoff_ms } => {
                // A token that expired before the cutoff and is not revoked can
                // never pass again, so its audit entry is dropped. A revoked
                // token stays in `revoked`.
                self.delegations.retain(|_, d| d.expires_ms >= *cutoff_ms);
                self.ops.retain(|_, o| match (&o.state, o.finished_ms) {
                    (OperationState::Succeeded { .. } | OperationState::Failed { .. }, Some(f)) => {
                        f >= *cutoff_ms
                    }
                    _ => true,
                });
                let ops = &self.ops;
                self.sessions.retain(|id, s| {
                    let dead = s.closed_ms.is_some() || s.opened_ms < *cutoff_ms;
                    !dead || ops.values().any(|o| &o.session == id)
                });
            }
        }
        Ok(())
    }
}

// ---- the log file ----------------------------------------------------------

struct Log {
    file: File,
    len: u64,
    last_sum: String,
    next_seq: u64,
    records: usize,
}

#[derive(Serialize)]
struct LineOut<'a> {
    seq: u64,
    prev: &'a str,
    rec: &'a Record,
}

#[derive(Deserialize)]
struct LineIn {
    seq: u64,
    prev: String,
    rec: Record,
}

fn chain_sum(prev: &str, json: &str) -> String {
    let mut h = Sha256::new();
    h.update(prev.as_bytes());
    h.update(b"\n");
    h.update(json.as_bytes());
    hex::encode(h.finalize())
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)
}

fn enospc() -> std::io::Error {
    std::io::Error::from_raw_os_error(libc::ENOSPC)
}

enum AppendFail {
    Crashed,
    Refused,
    Io(std::io::Error),
}

const REFUSED: &str = "the journal refused the record";

impl Log {
    fn encode(&self, rec: &Record) -> Vec<u8> {
        let json = serde_json::to_string(&LineOut {
            seq: self.next_seq,
            prev: &self.last_sum,
            rec,
        })
        .expect("a record serializes");
        let sum = chain_sum(&self.last_sum, &json);
        format!("{sum}\t{json}\n").into_bytes()
    }

    /// Write and fsync one record. On any failure the file is cut back to its
    /// previous length so a later append never follows a fragment.
    fn append(
        &mut self,
        rec: &Record,
        kind: &str,
        fault: &Option<FaultHook>,
        attempt: u32,
    ) -> Result<(), AppendFail> {
        let hook = |p: Point| fault.as_ref().map_or(Fault::None, |f| f(kind, p, attempt));
        let bytes = self.encode(rec);
        match hook(Point::BeforeWrite) {
            Fault::Crash => return Err(AppendFail::Crashed),
            Fault::Torn => {
                let _ = self.file.write_all(&bytes[..bytes.len() / 2]);
                let _ = self.file.sync_data();
                return Err(AppendFail::Crashed);
            }
            Fault::NoSpace => return Err(AppendFail::Io(enospc())),
            Fault::Refuse => return Err(AppendFail::Refused),
            Fault::None => {}
        }
        let before = self.len;
        let res = self.file.write_all(&bytes);
        if let Err(e) = res {
            let _ = self.file.set_len(before);
            return Err(AppendFail::Io(e));
        }
        if hook(Point::AfterWrite) == Fault::Crash {
            return Err(AppendFail::Crashed);
        }
        if let Err(e) = self.file.sync_data() {
            let _ = self.file.set_len(before);
            return Err(AppendFail::Io(e));
        }
        if hook(Point::AfterSync) == Fault::Crash {
            // The record is durable. The process dies before it can say so.
            self.len += bytes.len() as u64;
            return Err(AppendFail::Crashed);
        }
        let tab = bytes.iter().position(|b| *b == b'\t').unwrap_or(0);
        self.last_sum = String::from_utf8_lossy(&bytes[..tab]).into_owned();
        self.len += bytes.len() as u64;
        self.next_seq += 1;
        self.records += 1;
        Ok(())
    }
}

struct Replayed {
    state: State,
    seq: u64,
    sum: String,
    len: u64,
    records: usize,
    torn_tail_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct SnapshotFile {
    seq: u64,
    sum: String,
    state: State,
    check: String,
}

fn snapshot_check(seq: u64, sum: &str, state: &State) -> String {
    let v = serde_json::to_value(state).expect("state serializes");
    let mut s = String::new();
    canonical_json(&v, &mut s);
    chain_sum(&format!("{seq}:{sum}"), &s)
}

fn corrupt(m: impl Into<String>) -> JournalError {
    JournalError::Corrupt(m.into())
}

/// Replay the snapshot and the log. A torn final record is dropped; anything
/// else that does not verify is corruption.
fn replay(dir: &Path, max_events: usize) -> Result<Replayed, JournalError> {
    let mut state = State::default();
    let (mut seq, mut sum) = (0u64, GENESIS.to_owned());
    let snap_path = dir.join("snapshot.json");
    if snap_path.exists() {
        let text = std::fs::read_to_string(&snap_path)?;
        let snap: SnapshotFile =
            serde_json::from_str(&text).map_err(|e| corrupt(format!("snapshot: {e}")))?;
        if snapshot_check(snap.seq, &snap.sum, &snap.state) != snap.check {
            return Err(corrupt("snapshot checksum"));
        }
        state = snap.state;
        seq = snap.seq;
        sum = snap.sum;
    }
    let snap_seq = seq;
    let snap_sum = sum.clone();

    let bytes = std::fs::read(dir.join("journal.log")).or_else(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Ok(Vec::new())
        } else {
            Err(e)
        }
    })?;
    let total = bytes.len() as u64;
    let mut good_len = 0usize;
    let mut records = 0usize;
    let mut chain: Option<(u64, String)> = None;
    let mut off = 0usize;
    while off < bytes.len() {
        let Some(nl) = bytes[off..].iter().position(|b| *b == b'\n') else {
            break; // an incomplete final record: dropped
        };
        let line = std::str::from_utf8(&bytes[off..off + nl])
            .map_err(|_| corrupt(format!("non-utf8 record at byte {off}")))?;
        let (rec_sum, json) = line
            .split_once('\t')
            .ok_or_else(|| corrupt(format!("record at byte {off} has no checksum")))?;
        let li: LineIn = serde_json::from_str(json)
            .map_err(|e| corrupt(format!("record at byte {off}: {e}")))?;
        let anchor_ok = match &chain {
            Some((s, sm)) => li.seq == s + 1 && &li.prev == sm,
            // The first record: it continues the snapshot, or overlaps it after a
            // crash between the snapshot and the log rewrite.
            None if snap_seq == 0 => li.seq == 1 && li.prev == GENESIS,
            None if li.seq == snap_seq + 1 => li.prev == snap_sum,
            None => li.seq <= snap_seq,
        };
        if !anchor_ok {
            return Err(corrupt(format!("record {} breaks the chain", li.seq)));
        }
        if chain_sum(&li.prev, json) != rec_sum {
            return Err(corrupt(format!("record {} fails its checksum", li.seq)));
        }
        if li.seq == snap_seq && snap_seq > 0 && rec_sum != snap_sum {
            return Err(corrupt("the log disagrees with the snapshot"));
        }
        if li.seq > snap_seq {
            state
                .apply(max_events, &li.rec)
                .map_err(|m| corrupt(format!("record {}: {m}", li.seq)))?;
            seq = li.seq;
            sum = rec_sum.to_owned();
        }
        chain = Some((li.seq, rec_sum.to_owned()));
        records += 1;
        off += nl + 1;
        good_len = off;
    }
    Ok(Replayed {
        state,
        seq,
        sum,
        len: good_len as u64,
        records,
        torn_tail_bytes: total - good_len as u64,
    })
}

// ---- the journal -----------------------------------------------------------

/// What `open` found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    pub replayed_records: usize,
    pub torn_tail_bytes: u64,
    /// The previous boot ID, when it differs from this one.
    pub previous_boot: Option<String>,
    /// Operations that had intent and no result. They are now `unknown`.
    pub interrupted: Vec<RequestId>,
}

/// Whether the record that closed an operation reached the disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Completed {
    pub operation: Operation,
    /// False when the outcome is only in memory. It is reconciled on the next write.
    pub durable: bool,
}

/// What `begin` decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Begin {
    /// Intent is durable. The caller may now act, once.
    Fresh(Ticket),
    /// The request was seen. This is its stored operation. Do nothing.
    Replay(Operation),
}

/// Permission to perform one operation's effect, once.
/// Only `begin` makes one: the type is non-exhaustive.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Ticket {
    pub request: RequestId,
    pub principal: String,
    pub op: String,
    pub scope: Scope,
    pub incarnation: Option<IncarnationId>,
    pub expected_generation: Option<Generation>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Succeeded(Value),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventPage {
    Events {
        events: Vec<Event>,
        next: Cursor,
    },
    /// The subscriber lagged past retention. Reconcile a snapshot, then resume.
    Gap {
        snapshot_revision: u64,
        earliest_cursor: Cursor,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncarnationView {
    pub id: IncarnationId,
    pub principal: String,
    pub scope: Scope,
    pub generation: Generation,
    pub lifecycle: Lifecycle,
    pub identity: Option<ProcessIdentity>,
    pub exit: Option<ExitView>,
}

struct Inner {
    state: State,
    log: Log,
    opts: Options,
    dir: PathBuf,
    _lock: File,
    crashed: bool,
    degraded: Option<String>,
    undurable: Vec<Record>,
    /// Incarnations whose end could not be recorded, with the reason. See
    /// [`Journal::hold_unrecorded`]. Never written to disk.
    unrecorded: BTreeMap<String, String>,
    denials_written: BTreeMap<String, usize>,
    denials_suppressed: u64,
}

pub struct Journal {
    inner: Mutex<Inner>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Admission and authorization. Refused when space is short.
    Admission,
    /// Terminal events, denials and cleanup. May use the reserve.
    Terminal,
}

impl Journal {
    /// Open the journal under `dir`, replaying it. Takes the exclusive lock.
    pub fn open(dir: &Path, opts: Options) -> Result<(Journal, Recovery), JournalError> {
        std::fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("LOCK"))?;
        // A child forked by this process holds a copy of the lock until it execs. A
        // short grace rides out that window. A live competing daemon holds the lock
        // for good, so it is still refused.
        let started = std::time::Instant::now();
        loop {
            // SAFETY: flock on a descriptor this function owns.
            let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            if started.elapsed() > LOCK_GRACE {
                return Err(JournalError::Locked(dir.to_path_buf()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A stale temporary file is a crash leftover and holds nothing committed.
        for t in ["snapshot.json.tmp", "journal.log.tmp"] {
            let _ = std::fs::remove_file(dir.join(t));
        }
        let rep = replay(dir, opts.max_events)?;
        let fresh = rep.seq == 0;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(dir.join("journal.log"))?;
        if rep.torn_tail_bytes > 0 {
            file.set_len(rep.len)?;
            file.sync_all()?;
        }
        // The new directory entries (LOCK, journal.log) must survive a crash too.
        sync_dir(dir)?;
        let log = Log {
            file,
            len: rep.len,
            last_sum: rep.sum,
            next_seq: rep.seq + 1,
            records: rep.records,
        };
        let state = rep.state;
        let mut recovery = Recovery {
            replayed_records: rep.records,
            torn_tail_bytes: rep.torn_tail_bytes,
            ..Recovery::default()
        };
        let mut pending: Vec<Record> = vec![];
        if fresh {
            pending.push(Record::Init {
                root_id: fresh_uuid()?,
                cgroup_root: opts.cgroup_root.clone(),
                at_ms: opts.clock.now_ms(),
            });
        } else if state.cgroup_root != opts.cgroup_root {
            return Err(JournalError::RootMismatch(format!(
                "journal owns cgroup root {:?}, this daemon was given {:?}",
                state.cgroup_root, opts.cgroup_root
            )));
        }
        if !fresh && state.boot_id != opts.boot_id {
            recovery.previous_boot = Some(state.boot_id.clone());
        }
        pending.push(Record::Boot {
            boot_id: opts.boot_id.clone(),
            at_ms: opts.clock.now_ms(),
        });
        // Replay is finished. These writes go through the same checked path, faults included.
        let mut inner = Inner {
            state,
            log,
            opts,
            dir: dir.to_path_buf(),
            _lock: lock,
            crashed: false,
            degraded: None,
            undurable: vec![],
            unrecorded: BTreeMap::new(),
            denials_written: BTreeMap::new(),
            denials_suppressed: 0,
        };
        let reserve = inner.dir.join("reserve");
        if !reserve.exists() {
            inner.make_reserve()?;
        }
        for rec in pending {
            inner.append(&rec, Class::Admission)?;
        }
        // Every operation with intent and no result is now uncertain.
        let stuck: Vec<String> = inner
            .state
            .ops
            .values()
            .filter(|o| o.state == OperationState::Pending)
            .map(|o| o.request.clone())
            .collect();
        for request in stuck {
            let rec = Record::Result {
                request: request.clone(),
                state: OperationState::Unknown {
                    reason: "interrupted by a restart: the effect may or may not have happened"
                        .into(),
                },
                lifecycle: None,
                at_ms: inner.opts.clock.now_ms(),
            };
            inner.append(&rec, Class::Terminal)?;
            if let Ok(id) = RequestId::parse(&request) {
                recovery.interrupted.push(id);
            }
        }
        Ok((
            Journal {
                inner: Mutex::new(inner),
            },
            recovery,
        ))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn boot_id(&self) -> String {
        self.lock().state.boot_id.clone()
    }

    pub fn cgroup_root(&self) -> String {
        self.lock().state.cgroup_root.clone()
    }

    /// The reason new work is refused, when it is.
    pub fn degraded(&self) -> Option<String> {
        self.lock().degraded.clone()
    }

    /// Denial records written for a principal since the journal began.
    pub fn denial_count(&self, principal: &str) -> u64 {
        self.lock()
            .state
            .denials
            .get(principal)
            .copied()
            .unwrap_or(0)
    }

    /// Denials counted but not written because a principal passed its per-boot cap.
    pub fn denials_suppressed(&self) -> u64 {
        self.lock().denials_suppressed
    }

    /// Outcomes held only in memory.
    pub fn undurable_count(&self) -> usize {
        self.lock().undurable.len()
    }

    // ---- sessions ----------------------------------------------------------

    /// Open a client session for a principal. A retry by the same principal is
    /// harmless. A session of another principal, or a closed one, is refused.
    pub fn open_session(&self, principal: &str, session: &SessionId) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Admission)?;
        match g.state.sessions.get(session.as_str()) {
            Some(s) if s.principal != principal => return Err(JournalError::ForeignSession),
            Some(s) if s.closed_ms.is_some() => return Err(JournalError::SessionExpired),
            Some(s) if g.expired(s) => return Err(JournalError::SessionExpired),
            Some(_) => return Ok(()),
            None => {}
        }
        let rec = Record::SessionOpen {
            session: session.to_string(),
            principal: principal.to_owned(),
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, Class::Admission)
    }

    /// Close a session durably. No request is accepted from it afterwards.
    pub fn close_session(&self, principal: &str, session: &SessionId) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        let s = g
            .state
            .sessions
            .get(session.as_str())
            .ok_or(JournalError::SessionUnknown)?;
        if s.principal != principal {
            return Err(JournalError::ForeignSession);
        }
        if s.closed_ms.is_some() {
            return Ok(());
        }
        let rec = Record::SessionClose {
            session: session.to_string(),
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, Class::Terminal)
    }

    // ---- operations --------------------------------------------------------

    /// Record intent for one mutation, or return what is already known of it.
    /// The caller acts only on `Fresh`. A refusal that is an authority failure
    /// leaves an attributable denial record.
    pub fn begin(&self, principal: &str, env: &Envelope) -> Result<Begin, JournalError> {
        let mut g = self.lock();
        let r = g.begin(principal, env);
        if let Err(e) = &r {
            if e.is_denial() {
                g.record_denial(principal, env, e);
            }
        }
        r
    }

    /// Allocate the next immutable generation for a `create` or `replace`.
    /// A repeat for the same request returns the generation already allocated.
    pub fn allocate_generation(
        &self,
        ticket: &Ticket,
        spec: &ServiceSpec,
    ) -> Result<Generation, JournalError> {
        let mut g = self.lock();
        g.guard(Class::Admission)?;
        let op = g.pending_op(ticket)?;
        if ticket.op != "create" && ticket.op != "replace" {
            return Err(JournalError::WrongOperation("generation"));
        }
        if let Some(n) = op.generation {
            return Ok(Generation::new(n).expect("stored generations start at 1"));
        }
        let key = scope_key(&ticket.principal, &ticket.scope);
        let current = g.state.services.get(&key).map(|s| s.current);
        let next = match (ticket.op.as_str(), current) {
            ("create", None) => 1,
            // An empty scope of the same owner is adopted: the next generation continues it.
            ("create", Some(c)) if g.state.scope_is_empty(&key) => c + 1,
            ("create", Some(_)) => return Err(JournalError::AlreadyExists),
            ("replace", None) => return Err(JournalError::UnknownScope),
            ("replace", Some(c)) => {
                #[cfg(debug_assertions)]
                let compare = g.opts.defeat != Defeat::DisableGenerationCompare;
                #[cfg(not(debug_assertions))]
                let compare = true;
                // Compare and swap, under the lock, at the moment of allocation.
                if compare && ticket.expected_generation.map(Generation::get) != Some(c) {
                    return Err(JournalError::StaleGeneration { current: c });
                }
                c + 1
            }
            _ => unreachable!(),
        };
        let rec = Record::Generation {
            request: ticket.request.to_string(),
            scope_key: key,
            generation: next,
            spec_digest: spec_digest(spec),
        };
        g.append(&rec, Class::Admission)?;
        Ok(Generation::new(next).expect("next is at least 1"))
    }

    /// Allocate a fresh incarnation for a `prepare`. A previous incarnation of
    /// this request must be reconciled to a terminal state first.
    pub fn allocate_incarnation(&self, ticket: &Ticket) -> Result<IncarnationId, JournalError> {
        let mut g = self.lock();
        g.guard(Class::Admission)?;
        let op = g.pending_op(ticket)?;
        if ticket.op != "prepare" {
            return Err(JournalError::WrongOperation("incarnation"));
        }
        // A repeat for the same request returns the incarnation already allocated.
        if let Some(id) = op.incarnations.first() {
            return Ok(IncarnationId::parse(id).expect("stored ids parse"));
        }
        let key = scope_key(&ticket.principal, &ticket.scope);
        let svc = g
            .state
            .services
            .get(&key)
            .ok_or(JournalError::UnknownScope)?;
        let want = ticket.expected_generation.map(Generation::get);
        if want != Some(svc.current) {
            return Err(JournalError::StaleGeneration {
                current: svc.current,
            });
        }
        let generation = svc.current;
        if g.state
            .incarnations
            .values()
            .any(|i| i.scope_key == key && i.generation == generation && is_live(i.lifecycle))
        {
            return Err(JournalError::IncarnationLive);
        }
        let mut id = fresh_uuid()?;
        while g.state.incarnations.contains_key(&id) {
            id = fresh_uuid()?;
        }
        let rec = Record::Incarnation {
            request: ticket.request.to_string(),
            id: id.clone(),
            scope_key: key,
            generation,
        };
        g.append(&rec, Class::Admission)?;
        Ok(IncarnationId::parse(&id).expect("a fresh uuid parses"))
    }

    /// Make a process identity durable. The entry barrier is held until this returns.
    pub fn record_identity(
        &self,
        incarnation: &IncarnationId,
        identity: ProcessIdentity,
    ) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Admission)?;
        let inc = g
            .state
            .incarnations
            .get(incarnation.as_str())
            .ok_or(JournalError::UnknownIncarnation)?;
        if identity.boot_id != g.state.boot_id {
            return Err(JournalError::BadIdentity(
                "boot ID is not this boot's".into(),
            ));
        }
        let want = cgroup_name(incarnation);
        let base = identity.cgroup.rsplit('/').next().unwrap_or("");
        if base != want {
            return Err(JournalError::BadIdentity(format!(
                "cgroup {:?} is not the reserved {want}",
                identity.cgroup
            )));
        }
        if inc.identity.is_some()
            || !matches!(inc.lifecycle, Lifecycle::Created | Lifecycle::Preparing)
        {
            return Err(JournalError::IncarnationState(inc.lifecycle));
        }
        let rec = Record::Identity {
            incarnation: incarnation.to_string(),
            identity,
        };
        g.append(&rec, Class::Admission)
    }

    /// Move an incarnation along the lifecycle diagram, durably. A write the journal refuses for a
    /// live incarnation's move that is not an admission step leaves it shown `Uncertain`
    /// ([`Journal::hold_unrecorded`]), so no read shows `Running` for a job whose state could not be
    /// saved.
    pub fn transition(
        &self,
        incarnation: &IncarnationId,
        to: Lifecycle,
        exit: Option<ExitView>,
        note: Option<String>,
    ) -> Result<(), JournalError> {
        let moved = self.transition_write(incarnation, to, exit, note);
        if let Err(e) = &moved {
            self.hold_if_refused(incarnation, to, e);
        }
        moved
    }

    /// The one rule for every refused write of a job's move: the job reads `Uncertain` until a move
    /// is recorded. Only a refused write counts, never a refusal of the move itself. A step that
    /// admits a job (`Preparing`, `Activating`, `Prepared`) is not a change in a running job's state.
    fn hold_if_refused(&self, incarnation: &IncarnationId, to: Lifecycle, e: &JournalError) {
        if !matches!(
            e,
            JournalError::Io(_) | JournalError::Crashed | JournalError::Degraded(_)
        ) || matches!(
            to,
            Lifecycle::Preparing | Lifecycle::Activating | Lifecycle::Prepared
        ) {
            return;
        }
        let mut g = self.lock();
        #[cfg(debug_assertions)]
        if g.opts.defeat == Defeat::NoRefusedWriteHold {
            return;
        }
        let live = g
            .state
            .incarnations
            .get(incarnation.as_str())
            .is_some_and(|i| {
                is_live(i.lifecycle)
                    && !matches!(i.lifecycle, Lifecycle::Created | Lifecycle::Preparing)
            });
        if live {
            g.unrecorded
                .entry(incarnation.to_string())
                .or_insert_with(|| {
                    format!(
                        "the journal refused the record of the move to {to:?} and it is retried: {e}"
                    )
                });
        }
    }

    /// End a hold of an incarnation whose end is recorded.
    pub fn clear_hold(&self, incarnation: &IncarnationId) {
        self.lock().unrecorded.remove(incarnation.as_str());
    }

    /// The incarnations shown `Uncertain` because a move of theirs could not be recorded.
    pub fn unrecorded_ids(&self) -> Vec<String> {
        self.lock().unrecorded.keys().cloned().collect()
    }

    fn transition_write(
        &self,
        incarnation: &IncarnationId,
        to: Lifecycle,
        exit: Option<ExitView>,
        note: Option<String>,
    ) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        if matches!(
            to,
            Lifecycle::Preparing | Lifecycle::Activating | Lifecycle::Prepared
        ) {
            g.guard(Class::Admission)?;
        }
        let inc = g
            .state
            .incarnations
            .get(incarnation.as_str())
            .ok_or(JournalError::UnknownIncarnation)?;
        if !can_transition(inc.lifecycle, to) {
            return Err(JournalError::IllegalTransition {
                from: inc.lifecycle,
                to,
            });
        }
        if to == Lifecycle::Activating && inc.identity.is_none() {
            return Err(JournalError::IdentityNotDurable);
        }
        if to == Lifecycle::Removed && inc.lifecycle == Lifecycle::Uncertain {
            return Err(JournalError::IncarnationState(inc.lifecycle));
        }
        let class = if matches!(
            to,
            Lifecycle::Preparing | Lifecycle::Activating | Lifecycle::Prepared
        ) {
            Class::Admission
        } else {
            Class::Terminal
        };
        let rec = Record::Lifecycle {
            incarnation: incarnation.to_string(),
            mv: LifecycleMove {
                incarnation: incarnation.to_string(),
                to,
                exit,
                note,
            },
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, class)?;
        g.unrecorded.remove(incarnation.as_str());
        Ok(())
    }

    /// Show a live incarnation as `Uncertain`, with `why`, because the move that would end it could
    /// not be recorded. Nothing is written: the recorded state stays what it was, a restart decides
    /// again from it, and the next move the journal takes for the incarnation ends the hold. Every
    /// view but [`Journal::recorded`] shows it.
    pub fn hold_unrecorded(&self, incarnation: &IncarnationId, why: &str) {
        self.lock()
            .unrecorded
            .insert(incarnation.to_string(), why.to_owned());
    }

    /// One incarnation as the records have it, without any [`Journal::hold_unrecorded`].
    pub fn recorded(&self, id: &IncarnationId) -> Option<IncarnationView> {
        self.lock()
            .state
            .incarnations
            .get(id.as_str())
            .map(|i| inc_view(id.as_str(), i))
    }

    /// Record what an incarnation's declared readiness probe measured. Only a
    /// probe that ran calls this: an incarnation with no probe, or one whose
    /// probe never ran, keeps `unobserved`. The record is an event too, so a
    /// reader resuming from a cursor sees the change. It is terminal work: an
    /// observation, never an admission.
    pub fn record_health(
        &self,
        incarnation: &IncarnationId,
        health: HealthState,
        readiness: Option<Value>,
    ) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        if !g.state.incarnations.contains_key(incarnation.as_str()) {
            return Err(JournalError::UnknownIncarnation);
        }
        let rec = Record::Health {
            incarnation: incarnation.to_string(),
            health,
            readiness,
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, Class::Terminal)
    }

    /// Journal the result of an operation, with an optional lifecycle move in
    /// the same fsync. Only a pending operation completes, once.
    pub fn complete(
        &self,
        ticket: &Ticket,
        outcome: Outcome,
        lifecycle: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
    ) -> Result<Completed, JournalError> {
        self.complete_noted(ticket, outcome, lifecycle, None)
    }

    /// [`Journal::complete`], with the reason the incarnation's move is recorded with.
    pub fn complete_noted(
        &self,
        ticket: &Ticket,
        outcome: Outcome,
        lifecycle: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
        note: Option<String>,
    ) -> Result<Completed, JournalError> {
        let moves = lifecycle.as_ref().map(|(id, to, _)| (id.clone(), *to));
        let done = self.complete_write(ticket, outcome, lifecycle, note);
        if let (Err(e), Some((id, to))) = (&done, moves) {
            self.hold_if_refused(&id, to, e);
        }
        done
    }

    fn complete_write(
        &self,
        ticket: &Ticket,
        outcome: Outcome,
        lifecycle: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
        note: Option<String>,
    ) -> Result<Completed, JournalError> {
        let mut g = self.lock();
        if g.crashed {
            return Err(JournalError::Crashed);
        }
        g.pending_op(ticket)?;
        let mv = match lifecycle {
            Some((id, to, exit)) => {
                let inc = g
                    .state
                    .incarnations
                    .get(id.as_str())
                    .ok_or(JournalError::UnknownIncarnation)?;
                if !can_transition(inc.lifecycle, to) {
                    return Err(JournalError::IllegalTransition {
                        from: inc.lifecycle,
                        to,
                    });
                }
                Some(LifecycleMove {
                    incarnation: id.to_string(),
                    to,
                    exit,
                    note,
                })
            }
            None => None,
        };
        let state = match outcome {
            Outcome::Succeeded(result) => OperationState::Succeeded { result },
            Outcome::Failed(reason) => OperationState::Failed { reason },
        };
        let moved = mv.as_ref().map(|m| m.incarnation.clone());
        let rec = Record::Result {
            request: ticket.request.to_string(),
            state,
            lifecycle: mv,
            at_ms: g.opts.clock.now_ms(),
        };
        let durable = g.append_terminal(&rec)?;
        if let Some(id) = moved {
            g.unrecorded.remove(&id);
        }
        let operation = op_view(&g.state.ops[ticket.request.as_str()]);
        Ok(Completed { operation, durable })
    }

    /// Resolve an `unknown` operation, or abandon it. Both are audited.
    pub fn resolve(
        &self,
        principal: &str,
        request: &RequestId,
        outcome: ResolveOutcome,
        actor: &str,
        note: &str,
    ) -> Result<Operation, JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        if actor.trim().is_empty() {
            return Err(JournalError::BadIdentity(
                "an audited actor is required".into(),
            ));
        }
        let op = g
            .state
            .ops
            .get(request.as_str())
            .filter(|o| o.principal == principal)
            .ok_or(JournalError::UnknownRequest)?;
        if !matches!(op.state, OperationState::Unknown { .. }) {
            return Err(JournalError::NotUnknown);
        }
        let rec = Record::Resolve {
            request: request.to_string(),
            outcome,
            actor: actor.to_owned(),
            note: note.to_owned(),
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, Class::Terminal)?;
        Ok(op_view(&g.state.ops[request.as_str()]))
    }

    /// Query one request. Terminal results stay queryable until pruned.
    pub fn operation(&self, principal: &str, request: &RequestId) -> Option<Operation> {
        let g = self.lock();
        g.state
            .ops
            .get(request.as_str())
            .filter(|o| o.principal == principal)
            .map(op_view)
    }

    /// Close a pending operation as `unknown` without a restart. A provider uses
    /// this when its reply from the thing it acted on was lost after the request
    /// was sent. The operation is never retried. A reconciliation by an
    /// immutable identity may resolve it later (`resolve`).
    pub fn mark_unknown(&self, ticket: &Ticket, reason: &str) -> Result<Operation, JournalError> {
        let mut g = self.lock();
        if g.crashed {
            return Err(JournalError::Crashed);
        }
        g.pending_op(ticket)?;
        let rec = Record::Result {
            request: ticket.request.to_string(),
            state: OperationState::Unknown {
                reason: reason.to_owned(),
            },
            lifecycle: None,
            at_ms: g.opts.clock.now_ms(),
        };
        g.append_terminal(&rec)?;
        Ok(op_view(&g.state.ops[ticket.request.as_str()]))
    }

    /// What the journal recorded about one operation: its kind, target and the
    /// objects it allocated. A provider that reconciles an `unknown` operation
    /// against the world reads this, since the body is not stored.
    pub fn operation_detail(
        &self,
        principal: &str,
        request: &RequestId,
    ) -> Option<OperationDetail> {
        let g = self.lock();
        g.state
            .ops
            .get(request.as_str())
            .filter(|o| o.principal == principal)
            .map(op_detail)
    }

    /// Every operation of `principal` whose outcome is `unknown`, oldest first.
    pub fn unknown_operations(&self, principal: &str) -> Vec<OperationDetail> {
        let g = self.lock();
        let mut v: Vec<&OpRec> = g
            .state
            .ops
            .values()
            .filter(|o| {
                o.principal == principal && matches!(o.state, OperationState::Unknown { .. })
            })
            .collect();
        v.sort_by_key(|o| o.started_ms);
        v.into_iter().map(op_detail).collect()
    }

    /// The audit pair (actor, note) of a resolved operation.
    pub fn resolution(&self, request: &RequestId) -> Option<(String, String)> {
        self.lock()
            .state
            .ops
            .get(request.as_str())
            .and_then(|o| o.resolution.clone())
    }

    // ---- revocations -------------------------------------------------------

    /// Revoke a token durably. It answers `Ok` only after the record is fsynced. A record the disk
    /// refuses is applied in memory, so [`Journal::is_revoked`] holds from then on, and is kept to be
    /// written later. This call and every repeat of it answer `Degraded` until it is written.
    pub fn revoke_token(&self, token_id: &str, reason: &str) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        if !g.state.revoked.contains_key(token_id) {
            let rec = Record::Revoke {
                token: token_id.to_owned(),
                reason: reason.to_owned(),
                at_ms: g.opts.clock.now_ms(),
            };
            g.append(&rec, Class::Terminal)?;
        }
        // Revoked in memory is not durable: a repeat is asked this too.
        if g.undurable
            .iter()
            .any(|r| matches!(r, Record::Revoke { token, .. } if token == token_id))
        {
            return Err(JournalError::Degraded(
                "the revocation is not durable yet".into(),
            ));
        }
        Ok(())
    }

    pub fn is_revoked(&self, token_id: &str) -> bool {
        self.lock().state.revoked.contains_key(token_id)
    }

    /// Record that a token was issued. It returns only after the record is
    /// fsynced, so a caller hands out no token whose issue is not durable.
    /// The record holds the token ID, never the token.
    pub fn record_delegation(
        &self,
        token_id: &str,
        parent: Option<&str>,
        principal: &str,
        job: &str,
        expires_ms: u64,
    ) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Admission)?;
        let rec = Record::Delegate {
            token: token_id.to_owned(),
            parent: parent.map(str::to_owned),
            principal: principal.to_owned(),
            job: job.to_owned(),
            expires_ms,
            at_ms: g.opts.clock.now_ms(),
        };
        g.append(&rec, Class::Admission)?;
        if !g.undurable.is_empty() {
            return Err(JournalError::Degraded(
                "the delegation is not durable yet".into(),
            ));
        }
        Ok(())
    }

    /// The delegation record of a token ID: parent, principal, job, expiry.
    pub fn delegation(&self, token_id: &str) -> Option<(Option<String>, String, String, u64)> {
        self.lock().state.delegations.get(token_id).map(|d| {
            (
                d.parent.clone(),
                d.principal.clone(),
                d.job.clone(),
                d.expires_ms,
            )
        })
    }

    // ---- queries -----------------------------------------------------------

    pub fn incarnation(&self, id: &IncarnationId) -> Option<IncarnationView> {
        let g = self.lock();
        g.state
            .incarnations
            .get(id.as_str())
            .map(|i| g.shown(id.as_str(), i))
    }

    /// Incarnations that may still own a process.
    pub fn live_incarnations(&self) -> Vec<IncarnationView> {
        let g = self.lock();
        g.state
            .incarnations
            .iter()
            .filter(|(_, i)| is_live(i.lifecycle))
            .map(|(id, i)| g.shown(id, i))
            .collect()
    }

    pub fn all_incarnations(&self) -> Vec<IncarnationView> {
        let g = self.lock();
        g.state
            .incarnations
            .iter()
            .map(|(id, i)| g.shown(id, i))
            .collect()
    }

    pub fn current_generation(&self, principal: &str, scope: &Scope) -> Option<Generation> {
        self.lock()
            .state
            .services
            .get(&scope_key(principal, scope))
            .and_then(|s| Generation::new(s.current))
    }

    /// The immutable spec digest of one generation.
    pub fn spec_digest_of(&self, principal: &str, scope: &Scope, g: Generation) -> Option<String> {
        self.lock()
            .state
            .services
            .get(&scope_key(principal, scope))
            .and_then(|s| s.specs.get(&g.get()).cloned())
    }

    /// An authorized snapshot with its revision and event cursor.
    pub fn snapshot(&self, principal: &str) -> Snapshot {
        let g = self.lock();
        let mut services = vec![];
        for (key, svc) in g
            .state
            .services
            .iter()
            .filter(|(_, s)| s.principal == principal)
        {
            // The service's incarnation is the one it is running: the live
            // incarnation of the newest generation. With none live it is the
            // newest one allocated. An incarnation ID is a fresh UUID, so the
            // order is `seq`, never the ID.
            let latest = g
                .state
                .incarnations
                .iter()
                .filter(|(_, i)| &i.scope_key == key)
                .max_by_key(|(_, i)| (is_live(i.lifecycle), i.generation, i.seq));
            let held = latest
                .filter(|(_, i)| is_live(i.lifecycle))
                .and_then(|(id, _)| g.unrecorded.get(id));
            services.push(ServiceView {
                scope: svc.scope.clone(),
                generation: Generation::new(svc.current),
                incarnation: latest.and_then(|(id, _)| IncarnationId::parse(id).ok()),
                lifecycle: match held {
                    Some(_) => Lifecycle::Uncertain,
                    None => latest.map_or(Lifecycle::Created, |(_, i)| i.lifecycle),
                },
                health: latest.map_or(HealthState::Unobserved, |(_, i)| health_of(i)),
                exit: latest.and_then(|(_, i)| i.exit),
                note: held
                    .cloned()
                    .or_else(|| latest.and_then(|(_, i)| i.note.clone())),
                disk: None,
                root_pid: None,
            });
        }
        Snapshot {
            revision: g.log.next_seq - 1,
            cursor: Cursor(g.state.next_cursor),
            services,
        }
    }

    /// Replay events after `after` for one principal. At least once. A cursor
    /// older than retention is an explicit gap. A cursor from the future is refused.
    pub fn events(
        &self,
        principal: &str,
        after: Cursor,
        limit: usize,
    ) -> Result<EventPage, JournalError> {
        self.events_scoped(principal, None, None, after, limit)
    }

    /// As [`Journal::events`], narrowed to one service and, optionally, to one
    /// incarnation of it. The principal is the authenticated one and is never
    /// a request field; `scope` narrows what that principal already owns.
    ///
    /// `next` advances past every event of the principal that was examined,
    /// not only past the ones the narrowing delivered, so a reader of one
    /// scope makes progress through another scope's events instead of asking
    /// for the same page forever. An event the journal attributes to no scope
    /// (a revocation, a denial of a request that was refused before its scope
    /// was authorized) is delivered only to an unnarrowed reader.
    pub fn events_scoped(
        &self,
        principal: &str,
        scope: Option<&Scope>,
        incarnation: Option<&IncarnationId>,
        after: Cursor,
        limit: usize,
    ) -> Result<EventPage, JournalError> {
        let g = self.lock();
        if after.0 > g.state.next_cursor {
            return Err(JournalError::CursorAhead);
        }
        let earliest = g.state.earliest_cursor();
        if after.0 + 1 < earliest {
            return Ok(EventPage::Gap {
                snapshot_revision: g.log.next_seq - 1,
                earliest_cursor: Cursor(earliest),
            });
        }
        let examined: Vec<&StoredEvent> = g
            .state
            .events
            .iter()
            .filter(|e| e.event.cursor.0 > after.0 && e.principal == principal)
            .take(limit.max(1))
            .collect();
        let next = examined.last().map_or(after, |e| e.event.cursor);
        let events: Vec<Event> = examined
            .into_iter()
            .filter(|e| match scope {
                None => true,
                Some(want) => e.scope.as_ref() == Some(want),
            })
            .filter(|e| match incarnation {
                None => true,
                Some(want) => e.event.incarnation.as_ref() == Some(want),
            })
            .map(|e| e.event.clone())
            .collect();
        Ok(EventPage::Events { events, next })
    }

    /// Every event after `after`, whoever it belongs to and whatever scope it
    /// is about. Nothing serves this: it exists so a defeat run can show that
    /// the narrowing in [`Journal::events_scoped`] is what keeps one
    /// principal's events out of another principal's stream
    /// (`wire_streams::Defeat::NoScope`). It is compiled out of a release
    /// build.
    #[cfg(debug_assertions)]
    pub fn any_events(&self, after: Cursor, limit: usize) -> Result<EventPage, JournalError> {
        let g = self.lock();
        if after.0 > g.state.next_cursor {
            return Err(JournalError::CursorAhead);
        }
        let events: Vec<Event> = g
            .state
            .events
            .iter()
            .filter(|e| e.event.cursor.0 > after.0)
            .take(limit.max(1))
            .map(|e| e.event.clone())
            .collect();
        let next = events.last().map_or(after, |e| e.cursor);
        Ok(EventPage::Events { events, next })
    }

    // ---- maintenance -------------------------------------------------------

    /// Drop terminal results and dead sessions older than the retry window.
    /// Unknown and pending operations are kept until reconciled.
    pub fn prune(&self) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        let cutoff = g.opts.clock.now_ms().saturating_sub(g.opts.retry_window_ms);
        g.append(&Record::Prune { cutoff_ms: cutoff }, Class::Terminal)
    }

    /// Write an atomic snapshot of committed state, then drop the log it covers.
    pub fn compact(&self) -> Result<(), JournalError> {
        let mut g = self.lock();
        g.guard(Class::Terminal)?;
        g.compact()
    }

    /// Verify the whole history from disk without touching state.
    pub fn verify(&self) -> Result<usize, JournalError> {
        let g = self.lock();
        replay(&g.dir, g.opts.max_events).map(|r| r.records)
    }
}

impl Ticket {
    fn new(principal: &str, env: &Envelope) -> Ticket {
        Ticket {
            request: env.request.clone(),
            principal: principal.to_owned(),
            op: env.body.op().to_owned(),
            scope: env.scope.clone(),
            incarnation: env.incarnation.clone(),
            expected_generation: env.expected_generation,
        }
    }
}

fn intent_record(principal: &str, env: &Envelope, digest: &str, at_ms: u64) -> Record {
    Record::Intent {
        request: env.request.to_string(),
        session: env.session.to_string(),
        principal: principal.to_owned(),
        digest: digest.to_owned(),
        op: env.body.op().to_owned(),
        scope: env.scope.clone(),
        expected_generation: env.expected_generation.map(Generation::get),
        incarnation: env.incarnation.as_ref().map(IncarnationId::to_string),
        at_ms,
    }
}

/// The digest of an immutable service spec.
pub fn spec_digest(spec: &ServiceSpec) -> String {
    let v = serde_json::to_value(spec).expect("a spec serializes");
    let mut s = String::new();
    canonical_json(&v, &mut s);
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
}

/// What the journal knows of one operation. The request body is not stored.
#[derive(Debug, Clone, PartialEq)]
pub struct OperationDetail {
    pub request: RequestId,
    pub session: SessionId,
    /// The mutation name, as in `Mutation::op`.
    pub op: String,
    pub scope: Scope,
    pub expected_generation: Option<Generation>,
    /// The incarnation the request named.
    pub incarnation: Option<IncarnationId>,
    /// The generation this request allocated, if any.
    pub generation: Option<Generation>,
    /// The incarnations this request allocated, oldest first.
    pub incarnations: Vec<IncarnationId>,
    pub state: OperationState,
}

fn op_detail(o: &OpRec) -> OperationDetail {
    OperationDetail {
        request: RequestId::parse(&o.request).expect("stored ids parse"),
        session: SessionId::parse(&o.session).expect("stored ids parse"),
        op: o.op.clone(),
        scope: o.scope.clone(),
        expected_generation: o.expected_generation.and_then(Generation::new),
        incarnation: o
            .incarnation
            .as_deref()
            .and_then(|i| IncarnationId::parse(i).ok()),
        generation: o.generation.and_then(Generation::new),
        incarnations: o
            .incarnations
            .iter()
            .filter_map(|i| IncarnationId::parse(i).ok())
            .collect(),
        state: o.state.clone(),
    }
}

fn op_view(o: &OpRec) -> Operation {
    Operation {
        request: RequestId::parse(&o.request).expect("stored ids parse"),
        digest: o.digest.clone(),
        state: o.state.clone(),
    }
}

/// The health a snapshot reports for one incarnation: what its declared probe
/// measured, and only while it runs. An incarnation that was never probed, or
/// is not running, is `unobserved`: a provider never reports a process healthy
/// that it did not probe, nor one that is not there to answer.
fn health_of(i: &IncRec) -> HealthState {
    if i.lifecycle == Lifecycle::Running {
        i.health
    } else {
        HealthState::Unobserved
    }
}

fn inc_view(id: &str, i: &IncRec) -> IncarnationView {
    IncarnationView {
        id: IncarnationId::parse(id).expect("stored ids parse"),
        principal: i.principal.clone(),
        scope: i.scope.clone(),
        generation: Generation::new(i.generation).expect("stored generations start at 1"),
        lifecycle: i.lifecycle,
        identity: i.identity.clone(),
        exit: i.exit,
    }
}

impl Inner {
    /// An incarnation as a reader is shown it: a live one whose end could not be recorded is
    /// `Uncertain` ([`Journal::hold_unrecorded`]).
    fn shown(&self, id: &str, i: &IncRec) -> IncarnationView {
        let mut v = inc_view(id, i);
        if is_live(i.lifecycle) && self.unrecorded.contains_key(id) {
            v.lifecycle = Lifecycle::Uncertain;
        }
        v
    }

    /// Refuse a crashed instance. A degraded one first tries to heal. It still
    /// refuses admission work until a write goes through, and it lets terminal
    /// work (cleanup, revocation, denials) try.
    fn guard(&mut self, class: Class) -> Result<(), JournalError> {
        if self.crashed {
            return Err(JournalError::Crashed);
        }
        if self.degraded.is_some() {
            self.heal()?;
        }
        if class == Class::Admission {
            if let Some(m) = &self.degraded {
                return Err(JournalError::Degraded(m.clone()));
            }
        }
        Ok(())
    }

    /// Write what was held in memory, then prove the disk takes a record again.
    fn heal(&mut self) -> Result<(), JournalError> {
        self.flush_undurable()?;
        if !self.undurable.is_empty() {
            return Ok(());
        }
        let hook = self.opts.fault.clone();
        let probe = Record::Prune { cutoff_ms: 0 };
        match self.log.append(&probe, "probe", &hook, 0) {
            Ok(()) => {
                let _ = self.make_reserve();
                self.degraded = None;
                Ok(())
            }
            Err(AppendFail::Crashed) => {
                self.crashed = true;
                Err(JournalError::Crashed)
            }
            Err(AppendFail::Io(e)) => {
                self.degraded = Some(e.to_string());
                Ok(())
            }
            Err(AppendFail::Refused) => {
                self.degraded = Some(REFUSED.into());
                Ok(())
            }
        }
    }

    fn expired(&self, s: &SessionRec) -> bool {
        self.opts.clock.now_ms().saturating_sub(s.opened_ms) > self.opts.retry_window_ms
    }

    fn pending_op(&self, t: &Ticket) -> Result<&OpRec, JournalError> {
        match self.state.ops.get(t.request.as_str()) {
            Some(o) if o.state == OperationState::Pending && o.principal == t.principal => Ok(o),
            _ => Err(JournalError::NotPending),
        }
    }

    fn make_reserve(&mut self) -> Result<(), JournalError> {
        if self.opts.reserve_bytes == 0 {
            return Ok(());
        }
        let zeros = vec![0u8; self.opts.reserve_bytes as usize];
        write_atomic(&self.dir, "reserve", &zeros)?;
        Ok(())
    }

    fn release_reserve(&mut self) -> bool {
        let p = self.dir.join("reserve");
        if p.exists() && std::fs::remove_file(&p).is_ok() {
            let _ = sync_dir(&self.dir);
            return true;
        }
        false
    }

    fn begin(&mut self, principal: &str, env: &Envelope) -> Result<Begin, JournalError> {
        self.guard(Class::Admission)?;
        let digest = env.body_digest();
        let session = self
            .state
            .sessions
            .get(env.session.as_str())
            .ok_or(JournalError::SessionUnknown)?;
        if session.principal != principal {
            return Err(JournalError::ForeignSession);
        }
        if session.closed_ms.is_some() || self.expired(session) {
            return Err(JournalError::SessionExpired);
        }
        let req = env.request.to_string();
        #[cfg(debug_assertions)]
        if self.opts.defeat == Defeat::DisableDedup && self.state.ops.contains_key(&req) {
            // The defeated journal does not remember the request, so the caller acts again.
            return Ok(Begin::Fresh(Ticket::new(principal, env)));
        }
        if let Some(op) = self.state.ops.get(&req) {
            if op.principal != principal || op.session != env.session.as_str() {
                return Err(JournalError::RequestOwnedByOtherSession);
            }
            if op.digest != digest {
                return Err(JournalError::ChangedBody);
            }
            return Ok(Begin::Replay(op_view(op)));
        }
        self.validate_target(principal, env)?;
        let rec = intent_record(principal, env, &digest, self.opts.clock.now_ms());
        self.append(&rec, Class::Admission)?;
        Ok(Begin::Fresh(Ticket::new(principal, env)))
    }

    /// Leave an attributable record of a refused request. It holds no request
    /// body, no spec and no credential. Past a per-boot cap per principal only
    /// a counter moves, so a flood of refusals cannot grow the log without bound.
    fn record_denial(&mut self, principal: &str, env: &Envelope, e: &JournalError) {
        let n = self
            .denials_written
            .entry(principal.to_owned())
            .or_default();
        if *n >= MAX_DENIALS_PER_BOOT {
            self.denials_suppressed += 1;
            return;
        }
        *n += 1;
        let rec = Record::Denial {
            principal: principal.to_owned(),
            request: env.request.to_string(),
            session: env.session.to_string(),
            op: env.body.op().to_owned(),
            reason: e.refusal().map(|r| r.reason).unwrap_or_default(),
            at_ms: self.opts.clock.now_ms(),
        };
        // A denial may use the reserve. If it cannot be written the refusal still stands.
        let _ = self.append(&rec, Class::Terminal);
    }

    /// Check the target of a mutation against the journal.
    fn validate_target(&self, principal: &str, env: &Envelope) -> Result<(), JournalError> {
        let key = scope_key(principal, &env.scope);
        let svc = self.state.services.get(&key);
        let exp = env.expected_generation.map(Generation::get);
        #[cfg(debug_assertions)]
        if self.opts.defeat == Defeat::DisableIncarnationChecks {
            return Ok(());
        }
        match &env.body {
            Mutation::Pull { .. } => Ok(()),
            Mutation::Create { .. } => {
                if svc.is_some() && !self.state.scope_is_empty(&key) {
                    return Err(JournalError::AlreadyExists);
                }
                if exp.is_some() {
                    return Err(JournalError::StaleGeneration { current: 0 });
                }
                Ok(())
            }
            Mutation::Replace { .. } | Mutation::Prepare | Mutation::PrepareLaunch { .. } => {
                let svc = svc.ok_or(JournalError::UnknownScope)?;
                #[cfg(debug_assertions)]
                let compare = !(matches!(env.body, Mutation::Replace { .. })
                    && self.opts.defeat == Defeat::DisableGenerationCompare);
                #[cfg(not(debug_assertions))]
                let compare = true;
                if compare && exp != Some(svc.current) {
                    return Err(JournalError::StaleGeneration {
                        current: svc.current,
                    });
                }
                if matches!(env.body, Mutation::Prepare | Mutation::PrepareLaunch { .. })
                    && self.state.incarnations.values().any(|i| {
                        i.scope_key == key && i.generation == svc.current && is_live(i.lifecycle)
                    })
                {
                    return Err(JournalError::IncarnationLive);
                }
                Ok(())
            }
            Mutation::Activate
            | Mutation::Stop { .. }
            | Mutation::Signal { .. }
            | Mutation::Exec { .. }
            | Mutation::Remove => {
                // A name is a label. Only an exact incarnation is authority.
                let id = env
                    .incarnation
                    .as_ref()
                    .ok_or(JournalError::UnknownIncarnation)?;
                let inc = self
                    .state
                    .incarnations
                    .get(id.as_str())
                    .filter(|i| i.scope_key == key)
                    .ok_or(JournalError::UnknownIncarnation)?;
                if let Some(e) = exp {
                    if e != inc.generation {
                        return Err(JournalError::StaleGeneration {
                            current: inc.generation,
                        });
                    }
                }
                let l = inc.lifecycle;
                let ok = match env.body {
                    Mutation::Activate => l == Lifecycle::Prepared && inc.identity.is_some(),
                    Mutation::Stop { .. } => matches!(
                        l,
                        Lifecycle::Prepared
                            | Lifecycle::Activating
                            | Lifecycle::Running
                            | Lifecycle::Stopping
                            | Lifecycle::Uncertain
                    ),
                    Mutation::Signal { .. } | Mutation::Exec { .. } => l == Lifecycle::Running,
                    Mutation::Remove => matches!(l, Lifecycle::Exited | Lifecycle::Failed),
                    _ => true,
                };
                if !ok {
                    return Err(
                        if matches!(env.body, Mutation::Activate) && l == Lifecycle::Prepared {
                            JournalError::IdentityNotDurable
                        } else {
                            JournalError::IncarnationState(l)
                        },
                    );
                }
                Ok(())
            }
        }
    }

    /// Append one record through the fault hook, apply it, and compact when due.
    fn append(&mut self, rec: &Record, class: Class) -> Result<(), JournalError> {
        if self.crashed {
            return Err(JournalError::Crashed);
        }
        if !self.undurable.is_empty() {
            // Order on disk must be the order in memory.
            self.flush_undurable()?;
            if !self.undurable.is_empty() {
                if class == Class::Admission {
                    return Err(JournalError::Degraded(
                        "earlier outcomes are not durable yet".into(),
                    ));
                }
                self.state
                    .apply(self.opts.max_events, rec)
                    .map_err(|m| corrupt(format!("in-memory apply: {m}")))?;
                self.undurable.push(rec.clone());
                return Ok(());
            }
        }
        let kind = record_kind(rec);
        let mut attempt = 0u32;
        loop {
            let hook = self.opts.fault.clone();
            match self.log.append(rec, kind, &hook, attempt) {
                Ok(()) => break,
                Err(AppendFail::Crashed) => {
                    self.crashed = true;
                    return Err(JournalError::Crashed);
                }
                Err(AppendFail::Refused) => return Err(JournalError::Degraded(REFUSED.into())),
                Err(AppendFail::Io(e)) => {
                    let space = e.raw_os_error() == Some(libc::ENOSPC);
                    if space && class == Class::Terminal && attempt == 0 && self.release_reserve() {
                        attempt += 1;
                        continue;
                    }
                    self.degraded = Some(e.to_string());
                    if class == Class::Admission {
                        return Err(JournalError::Degraded(e.to_string()));
                    }
                    // A terminal outcome is kept so it can be reported and written later.
                    self.state
                        .apply(self.opts.max_events, rec)
                        .map_err(|m| corrupt(format!("in-memory apply: {m}")))?;
                    self.undurable.push(rec.clone());
                    return Ok(());
                }
            }
        }
        self.state
            .apply(self.opts.max_events, rec)
            .map_err(|m| corrupt(format!("apply: {m}")))?;
        if self.opts.compact_every > 0 && self.log.records >= self.opts.compact_every {
            self.compact()?;
        }
        Ok(())
    }

    /// Append a terminal record. Returns whether it is durable.
    fn append_terminal(&mut self, rec: &Record) -> Result<bool, JournalError> {
        self.append(rec, Class::Terminal)?;
        Ok(self.undurable.is_empty())
    }

    /// Write outcomes that were only in memory. Order is kept.
    fn flush_undurable(&mut self) -> Result<(), JournalError> {
        if self.undurable.is_empty() {
            return Ok(());
        }
        let queued = std::mem::take(&mut self.undurable);
        let mut it = queued.into_iter();
        while let Some(rec) = it.next() {
            let hook = self.opts.fault.clone();
            match self.log.append(&rec, record_kind(&rec), &hook, 0) {
                Ok(()) => {}
                Err(AppendFail::Crashed) => {
                    self.crashed = true;
                    return Err(JournalError::Crashed);
                }
                Err(AppendFail::Io(e)) => {
                    self.undurable.push(rec);
                    self.undurable.extend(it);
                    self.degraded = Some(e.to_string());
                    return Ok(());
                }
                Err(AppendFail::Refused) => {
                    self.undurable.push(rec);
                    self.undurable.extend(it);
                    self.degraded = Some(REFUSED.into());
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn compact(&mut self) -> Result<(), JournalError> {
        if !self.undurable.is_empty() {
            return Err(JournalError::Degraded(
                "outcomes are not durable yet".into(),
            ));
        }
        let seq = self.log.next_seq - 1;
        let sum = self.log.last_sum.clone();
        let snap = SnapshotFile {
            seq,
            sum: sum.clone(),
            check: snapshot_check(seq, &sum, &self.state),
            state: self.state.clone(),
        };
        let bytes = serde_json::to_vec(&snap).map_err(|e| corrupt(e.to_string()))?;
        let hook = self.opts.fault.clone();
        let fault = |p: Point| hook.as_ref().map_or(Fault::None, |f| f("snapshot", p, 0));
        if matches!(fault(Point::BeforeWrite), Fault::Crash | Fault::Torn) {
            self.crashed = true;
            return Err(JournalError::Crashed);
        }
        write_atomic(&self.dir, "snapshot.json", &bytes)?;
        if fault(Point::AfterSync) == Fault::Crash {
            self.crashed = true;
            return Err(JournalError::Crashed);
        }
        // Everything up to `seq` is in the snapshot. Replace the log with an empty one.
        let hook2 = self.opts.fault.clone();
        if hook2
            .as_ref()
            .map_or(Fault::None, |f| f("log-rewrite", Point::BeforeWrite, 0))
            == Fault::Crash
        {
            self.crashed = true;
            return Err(JournalError::Crashed);
        }
        write_atomic(&self.dir, "journal.log", b"")?;
        self.log.file = OpenOptions::new()
            .append(true)
            .read(true)
            .open(self.dir.join("journal.log"))?;
        self.log.len = 0;
        self.log.records = 0;
        Ok(())
    }
}

fn record_kind(r: &Record) -> &'static str {
    match r {
        Record::Init { .. } => "init",
        Record::Boot { .. } => "boot",
        Record::SessionOpen { .. } => "session-open",
        Record::SessionClose { .. } => "session-close",
        Record::Intent { .. } => "intent",
        Record::Result { .. } => "result",
        Record::Generation { .. } => "generation",
        Record::Incarnation { .. } => "incarnation",
        Record::Identity { .. } => "identity",
        Record::Lifecycle { .. } => "lifecycle",
        Record::Health { .. } => "health",
        Record::Resolve { .. } => "resolve",
        Record::Revoke { .. } => "revoke",
        Record::Delegate { .. } => "delegate",
        Record::Prune { .. } => "prune",
        Record::Denial { .. } => "denial",
    }
}
