//! A single-table Postgres task queue (blueprint TASK-QUEUE, TQ-A-001).
//!
//! The API server is the only process that talks to this table. Workers never touch the database: they
//! learn of work from the API and report back through it (WORKER-P-001). Everything here therefore takes an
//! app-role pool and runs inside the API process.
//!
//! - Exactly one winner per claim, by `FOR UPDATE SKIP LOCKED` inside a single `UPDATE ... RETURNING` (TQ-P-001).
//! - Payloads hold opaque ids only. A denylist of personal-data keys is enforced on enqueue (TQ-P-002, TQ-C-004).
//! - A caller-supplied idempotency key makes a duplicate enqueue return the existing task (TQ-P-003).
//! - Bounded retries with exponential backoff, then `dead`. Dead rows are kept (TQ-P-004).
//! - A claim expires. A sweep returns expired claims to the queue and each reset is audited (TQ-D-003).
//! - Every claim carries a token that changes on each claim, so a worker whose claim was swept cannot finish
//!   the task after someone else took it (TQ-T-001).
//! - A registered worker claims only while its registry row says `accepting`. Draining closes that gate atomically (registry.rs).
//! - Inserting a pending task notifies the channel for its agent type. Polling stays the source of truth (TQ-P-005, TQ-X-004).
//! - A recurring schedule is a `cron_schedules` row a person writes. The API server's sweep fires it with that
//!   person's `created_by` on the task, once per window (schedules.rs, TQ-P-006, TQ-D-010).
//! - A claimed task may park: its claim ends, it waits as `pending` until its wake time, and the park does not use
//!   its failure budget. The queue counts parks in `parks`, apart from `attempts`, because `attempts` is also the
//!   claim fence and must keep rising ([`Queue::park`]).
//! - The failure budget is consecutive: `failures` counts the failed claims since the last park, and a park resets it.
//!   A task dies when that count reaches `max_attempts`, so a long parked batch survives transient errors spread
//!   across its wakes ([`Queue::fail`]).
//! - A worker's large output streams to the API server under its live claim token (`worker.payload`). The row
//!   never holds it: the app's sink does (payload.rs, [`Queue::payload_claim_live`]).

pub mod api;
pub mod payload;
pub mod registry;
pub mod schedules;
pub mod telemetry;
pub mod views;

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::escape::quote_ident;
use melt_pg::{Connection, PgError, Pool, Rows, Transaction};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

pub const QUEUE_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS task_queue (
        id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        agent_type       TEXT NOT NULL CHECK (agent_type ~ '^[a-z0-9_]{1,40}$'),
        job_type         TEXT NOT NULL CHECK (job_type ~ '^[a-z0-9_.-]{1,64}$'),
        payload          JSONB NOT NULL DEFAULT '{}',
        idempotency_key  TEXT NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 256),
        status           TEXT NOT NULL DEFAULT 'pending'
                         CHECK (status IN ('pending', 'claimed', 'running', 'submitting', 'completed', 'failed', 'dead')),
        priority         SMALLINT NOT NULL DEFAULT 100 CHECK (priority BETWEEN 0 AND 1000),
        attempts         INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
        max_attempts     INTEGER NOT NULL DEFAULT 5 CHECK (max_attempts BETWEEN 1 AND 20),
        run_after        TIMESTAMPTZ NOT NULL DEFAULT now(),
        claimed_by       TEXT,
        claimed_at       TIMESTAMPTZ,
        claim_expires_at TIMESTAMPTZ,
        claim_token      UUID,
        last_error       TEXT,
        created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
        completed_at     TIMESTAMPTZ
    )",
    "ALTER TABLE task_queue DROP CONSTRAINT IF EXISTS task_queue_idempotency_key_key",
    "CREATE UNIQUE INDEX IF NOT EXISTS task_queue_agent_idempotency ON task_queue (agent_type, idempotency_key)",
    "CREATE INDEX IF NOT EXISTS task_queue_pending ON task_queue (agent_type, priority, created_at) WHERE status = 'pending'",
    "CREATE INDEX IF NOT EXISTS task_queue_claimed ON task_queue (claim_expires_at) WHERE status IN ('claimed', 'running', 'submitting')",
    "CREATE INDEX IF NOT EXISTS task_queue_dead ON task_queue (agent_type, job_type) WHERE status = 'dead'",
    // A delayed retry gets no immediate wakeup. Workers poll for it when run_after arrives;
    // Postgres has no trigger at the future timestamp.
    "CREATE OR REPLACE FUNCTION task_queue_notify() RETURNS trigger AS $$
     BEGIN
       IF NEW.status = 'pending' AND NEW.run_after <= now() THEN
         PERFORM pg_notify('task_queue_' || NEW.agent_type, NEW.id::text);
       END IF;
       RETURN NEW;
     END $$ LANGUAGE plpgsql",
    "CREATE OR REPLACE TRIGGER task_queue_notify_trg AFTER INSERT OR UPDATE OF status ON task_queue FOR EACH ROW EXECUTE FUNCTION task_queue_notify()",
    registry::REGISTRY_DDL,
    registry::REGISTRY_INDEX_DDL,
    // The person a task acts for (TQ-P-006): a schedule's, an enqueuer's, or a parent task's. Null when no person
    // caused the task. Added, not created,
    // so a database that already holds task_queue gains it on the next apply.
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS created_by TEXT",
    // The W3C `traceparent` of the span that enqueued the task: a request span, the schedule sweep's span, or a
    // parent task's. The worker starts its task span as that span's child, so one trace runs from the request or
    // schedule through the queue to the worker. Null when the enqueuer had no span or sent a malformed one.
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS traceparent TEXT",
    schedules::SCHEDULE_DDL,
    schedules::SCHEDULE_INDEX_DDL,
    // How many claims of this task ended in a park (`Queue::park`). `attempts` still counts every claim, so it
    // stays the fence. Added, not created, so a database that already holds task_queue gains it on the next apply,
    // at 0 for every row.
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS parks INTEGER NOT NULL DEFAULT 0 CHECK (parks >= 0)",
    // The failure budget: how many claims in a row ended in a failure (`Queue::fail`) or an expired claim
    // (`Queue::sweep`) since the task was enqueued or last parked. A park resets it to 0. The dead check and the
    // backoff read it. Added, not created, at 0 for every existing row: the seed never rewrites row data, so a task
    // in flight when the column arrives starts a fresh budget of `max_attempts` failures.
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS failures INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0)",
    // The dead-task notice: one row per task that went dead, written in the same transaction as the dead
    // transition by `Queue::fail` and `Queue::sweep`. A product reads it only through `Queue::take_dead_tasks` or
    // `Queue::take_dead_tasks_in`, never `task_queue` itself. The primary key makes a second notice for a task
    // impossible. `taken_at` marks the notice a product has taken; a taken notice is never handed out again.
    "CREATE TABLE IF NOT EXISTS task_dead_notices (
        task_id     UUID PRIMARY KEY,
        agent_type  TEXT NOT NULL,
        job_type    TEXT NOT NULL,
        created_by  TEXT,
        cause       TEXT NOT NULL CHECK (cause IN ('failed', 'terminal', 'claim_expired')),
        dead_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
        taken_at    TIMESTAMPTZ
    )",
    "CREATE INDEX IF NOT EXISTS task_dead_notices_untaken ON task_dead_notices (agent_type, dead_at, task_id) WHERE taken_at IS NULL",
];

/// Layer-two DDL. Run as the admin in the app database. The app role gets the default table privileges from
/// `melt_data::init`. The trigger function runs as its owner, so no extra grant is needed.
pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in QUEUE_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// Sensitive field names forbidden in task payloads, at any depth (TQ-C-004).
pub const PAYLOAD_DENYLIST: &[&str] = &[
    "email",
    "name",
    "address",
    "phone",
    "ssn",
    "content",
    "body",
    "message",
    "password",
    "token",
    "secret",
    "apikey",
    "authorization",
];
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024;
/// The longest wake delay [`Queue::park`] accepts: one day. A handler that must wait longer parks again when it wakes.
pub const MAX_PARK_SECS: u32 = 86_400;
const MAX_DEPTH: usize = 16;

#[derive(Debug)]
pub enum QueueError {
    Pg(PgError),
    /// The input is wrong. Nothing was written.
    Invalid(String),
    /// The transition is not allowed from the task's current state or with this token.
    InvalidTransition(&'static str),
    AuditUnavailable(AuditError),
    /// The worker's registration does not allow this: not registered, another incarnation, draining, or stopped.
    NotAccepting(&'static str),
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueueError::Pg(e) => write!(f, "{e}"),
            QueueError::Invalid(m) => write!(f, "invalid task: {m}"),
            QueueError::InvalidTransition(m) => write!(f, "invalid transition: {m}"),
            QueueError::NotAccepting(m) => write!(f, "worker refused: {m}"),
            QueueError::AuditUnavailable(e) => {
                write!(f, "sweep refused because it could not be audited: {e}")
            }
        }
    }
}

impl std::error::Error for QueueError {}

impl From<PgError> for QueueError {
    fn from(e: PgError) -> Self {
        QueueError::Pg(e)
    }
}

fn find_denied_key(v: &Value, depth: usize) -> Result<Option<String>, QueueError> {
    if depth > MAX_DEPTH {
        return Err(QueueError::Invalid("payload nested too deeply".into()));
    }
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                if denied_payload_key(k) {
                    return Ok(Some(k.clone()));
                }
                if let Some(bad) = find_denied_key(val, depth + 1)? {
                    return Ok(Some(bad));
                }
            }
            Ok(None)
        }
        Value::Array(a) => {
            for val in a {
                if let Some(bad) = find_denied_key(val, depth + 1)? {
                    return Ok(Some(bad));
                }
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn denied_payload_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let joined = parts.concat();
    PAYLOAD_DENYLIST.contains(&joined.as_str())
        || parts.iter().any(|part| PAYLOAD_DENYLIST.contains(part))
}

/// Check a payload before it is stored. Opaque ids and routing data only.
pub fn validate_payload(payload: &Value) -> Result<(), QueueError> {
    if !payload.is_object() {
        return Err(QueueError::Invalid("payload must be a JSON object".into()));
    }
    if payload.to_string().len() > MAX_PAYLOAD_BYTES {
        return Err(QueueError::Invalid(format!(
            "payload larger than {MAX_PAYLOAD_BYTES} bytes"
        )));
    }
    if let Some(bad) = find_denied_key(payload, 0)? {
        return Err(QueueError::Invalid(format!(
            "payload key {bad:?} is not allowed. Store an id, not the data"
        )));
    }
    Ok(())
}

pub fn valid_agent_type(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn valid_job_type(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn valid_idempotency_key(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 256
}

/// `created_by` names the person a task acts for (TQ-P-006): 1 to 256 characters, not blank, no control characters.
/// One rule for a schedule row, a task enqueued directly and a task inherited from its parent.
pub(crate) fn valid_created_by(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 256 && !s.chars().any(char::is_control)
}

/// A `traceparent` the queue will store or hand out: a well-formed W3C version 00 value, rewritten in its
/// canonical form. Anything else is `None`, so a malformed value is dropped and never trusted. The task is still
/// enqueued, and its worker starts a new trace.
pub fn valid_traceparent(s: &str) -> Option<String> {
    melt_quic::TraceContext::parse(s).map(|t| t.traceparent())
}

fn require_uuid(s: &str) -> Result<(), QueueError> {
    let bytes = s.as_bytes();
    if bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        Ok(())
    } else {
        Err(QueueError::Invalid(
            "id and claim token must be UUIDs".into(),
        ))
    }
}

/// The LISTEN channel for an agent type. One channel per type keeps a worker of one type from hearing another's work (TQ-C-006).
pub fn channel_for(agent_type: &str) -> Result<String, QueueError> {
    if !valid_agent_type(agent_type) {
        return Err(QueueError::Invalid(
            "agent type must be 1 to 40 characters of a-z, 0-9, and _".into(),
        ));
    }
    Ok(format!("task_queue_{agent_type}"))
}

/// Start listening for new work of one type. The API server holds this connection (TQ-P-005).
pub fn listen(conn: &mut Connection, agent_type: &str) -> Result<String, QueueError> {
    let channel = channel_for(agent_type)?;
    let quoted = quote_ident(&channel).map_err(|_| QueueError::Invalid("bad channel".into()))?;
    conn.batch_execute(&format!("listen {quoted}"))?;
    Ok(channel)
}

#[derive(Debug, Clone)]
pub struct NewTask<'a> {
    pub agent_type: &'a str,
    pub job_type: &'a str,
    pub payload: &'a Value,
    /// Chosen by the caller so a retry or a double click cannot make two tasks (TQ-P-003, TQ-D-008).
    pub idempotency_key: &'a str,
    /// Lower runs first. Default 100.
    pub priority: u16,
    pub max_attempts: u8,
    /// The person this task acts for (TQ-P-006), from the caller's authenticated user session or, for a task a
    /// claimed task causes, from the parent task row ([`Queue::enqueue_for_task`], [`api::AppOpCall::created_by`]).
    /// None for a task no person caused. Never a platform, root or scheduler identity. A blank value is refused.
    pub created_by: Option<&'a str>,
    /// The W3C `traceparent` of the enqueuer's current span, such as the API request span. The worker's task span
    /// becomes its child. A malformed value is dropped, not refused: the task is enqueued without one.
    pub traceparent: Option<&'a str>,
}

impl<'a> NewTask<'a> {
    pub fn new(
        agent_type: &'a str,
        job_type: &'a str,
        payload: &'a Value,
        idempotency_key: &'a str,
    ) -> NewTask<'a> {
        NewTask {
            agent_type,
            job_type,
            payload,
            idempotency_key,
            priority: 100,
            max_attempts: 5,
            created_by: None,
            traceparent: None,
        }
    }

    /// Set [`NewTask::created_by`].
    pub fn with_created_by(mut self, created_by: Option<&'a str>) -> NewTask<'a> {
        self.created_by = created_by;
        self
    }

    /// Set [`NewTask::traceparent`].
    pub fn with_traceparent(mut self, traceparent: Option<&'a str>) -> NewTask<'a> {
        self.traceparent = traceparent;
        self
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Enqueued {
    pub id: String,
    /// False when the idempotency key already existed and the existing task was returned.
    pub created: bool,
}

/// One `task_queue` row of a claim's `returning` list (or the same columns of a read) as a [`Claimed`].
fn claimed_from_row(row: &[Option<String>]) -> Result<Claimed, QueueError> {
    let col = |i: usize| {
        row[i]
            .clone()
            .ok_or_else(|| QueueError::Invalid("null column".into()))
    };
    Ok(Claimed {
        id: col(0)?,
        job_type: col(1)?,
        payload: serde_json::from_str(&col(2)?)
            .map_err(|_| QueueError::Invalid("stored payload is not JSON".into()))?,
        attempt: col(3)?
            .parse()
            .map_err(|_| QueueError::Invalid("bad attempts".into()))?,
        max_attempts: col(4)?
            .parse()
            .map_err(|_| QueueError::Invalid("bad max attempts".into()))?,
        token: col(5)?,
        idempotency_key: col(6)?,
        created_by: row[7].clone(),
        // Checked again on the way out: a value written around this crate is dropped, never handed on.
        traceparent: row[8].as_deref().and_then(valid_traceparent),
    })
}

/// The task [`Queue::peek_runnable`] saw: its id, the byte size of its row payload (never the payload) and whether
/// the replica holds it already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peeked {
    pub id: String,
    pub payload_bytes: usize,
    /// The replica already holds this task as a live pre-claim (a retried launch).
    pub held: bool,
}

/// A task a worker holds. `token` proves the claim and changes on every claim.
#[derive(Debug, Clone, PartialEq)]
pub struct Claimed {
    pub id: String,
    pub job_type: String,
    pub payload: Value,
    /// The caller's key from [`NewTask::idempotency_key`]. It is the same on every attempt of this task, so an
    /// effect store can dedupe on it.
    pub idempotency_key: String,
    /// Counts claims of this task, 1 for the first. It only rises, so an effect store that remembers the highest
    /// value it has seen can refuse a writer from an older claim. It is a fencing generation for the destination
    /// only. The queue enforces fencing of its own state with `token`.
    pub attempt: u32,
    pub max_attempts: u32,
    pub token: String,
    /// The person the task acts for (TQ-P-006): the schedule's or the enqueuer's `created_by`. None when no person
    /// caused it. An app passes it on to a task this one enqueues with [`Queue::enqueue_for_task`].
    pub created_by: Option<String>,
    /// The W3C `traceparent` of the span that enqueued the task, in canonical form. The worker starts its task
    /// span as its child. None when the enqueuer gave none or the stored value is malformed.
    pub traceparent: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Tasks returned to `pending` with a backoff.
    pub requeued: usize,
    /// Tasks that had used all their attempts and are now `dead`.
    pub dead: usize,
}

enum SweepOutcome {
    Requeued,
    Dead,
}

impl TryFrom<&str> for SweepOutcome {
    type Error = PgError;

    fn try_from(status: &str) -> Result<Self, Self::Error> {
        match status {
            "pending" => Ok(Self::Requeued),
            "dead" => Ok(Self::Dead),
            _ => Err(PgError::Protocol("unexpected task sweep status".into())),
        }
    }
}

/// Defeat hooks of the enqueue insert. Both false on every real path.
#[derive(Debug, Default, Clone, Copy)]
struct EnqueueDefeats {
    /// [`Queue::defeat_enqueue_created_by_for_test`]: the insert leaves the `created_by` column out.
    created_by: bool,
    /// [`Queue::defeat_enqueue_traceparent_for_test`]: the insert leaves the `traceparent` column out.
    traceparent: bool,
}

/// The one enqueue implementation. `run` executes a statement on whichever connection or transaction the caller holds.
/// A claimed task's row, read in the claim-proof query ([`Queue::live_claim_task`]).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveTask {
    pub created_by: Option<String>,
    pub job_type: String,
    pub payload: Value,
}

/// Why a task went dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadCause {
    /// [`Queue::fail`] with attempts used up.
    Failed,
    /// [`Queue::fail`] with `terminal` set.
    Terminal,
    /// [`Queue::sweep`] found the claim expired with attempts used up.
    ClaimExpired,
}

/// The dead-task notice: one per task that went dead, from a failure or a claim expiry. The product interface for
/// dead tasks. `task_queue` columns are not.
#[derive(Debug, Clone, PartialEq)]
pub struct DeadTask {
    pub task_id: String,
    pub agent_type: String,
    pub job_type: String,
    pub created_by: Option<String>,
    pub cause: DeadCause,
    /// When the task went dead, RFC 3339 in UTC.
    pub dead_at: String,
}

fn take_dead_with(
    agent_type: &str,
    limit: u32,
    mut query: impl FnMut(&str, &[Option<&str>]) -> Result<Rows, PgError>,
) -> Result<Vec<DeadTask>, QueueError> {
    if !valid_agent_type(agent_type) {
        return Err(QueueError::Invalid("bad agent type".into()));
    }
    if limit == 0 || limit > 500 {
        return Err(QueueError::Invalid("limit must be 1 to 500".into()));
    }
    let limit = limit.to_string();
    let r = query(
        "update task_dead_notices set taken_at = now()
         where task_id in (
             select task_id from task_dead_notices
             where agent_type = $1 and taken_at is null
             order by dead_at, task_id
             for update skip locked limit $2::int)
         returning task_id::text, agent_type, job_type, created_by, cause,
                   to_char(dead_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
        &[Some(agent_type), Some(&limit)],
    )?;
    let mut out = Vec::with_capacity(r.rows.len());
    for row in r.rows {
        let col = |i: usize| {
            row[i]
                .clone()
                .ok_or_else(|| QueueError::Invalid("null column".into()))
        };
        let cause = match col(4)?.as_str() {
            "failed" => DeadCause::Failed,
            "terminal" => DeadCause::Terminal,
            "claim_expired" => DeadCause::ClaimExpired,
            _ => return Err(QueueError::Invalid("unknown dead cause".into())),
        };
        out.push(DeadTask {
            task_id: col(0)?,
            agent_type: col(1)?,
            job_type: col(2)?,
            created_by: row[3].clone(),
            cause,
            dead_at: col(5)?,
        });
    }
    out.sort_by(|a, b| (&a.dead_at, &a.task_id).cmp(&(&b.dead_at, &b.task_id)));
    Ok(out)
}

fn enqueue_with(
    t: &NewTask<'_>,
    defeats: EnqueueDefeats,
    mut run: impl FnMut(&str, &[Option<&str>]) -> Result<Rows, PgError>,
) -> Result<Enqueued, QueueError> {
    if !valid_agent_type(t.agent_type) {
        return Err(QueueError::Invalid(
            "agent type must be 1 to 40 characters of a-z, 0-9, and _".into(),
        ));
    }
    if !valid_job_type(t.job_type) {
        return Err(QueueError::Invalid(
            "job type must be 1 to 64 characters of a-z, 0-9, _, ., and -".into(),
        ));
    }
    if !valid_idempotency_key(t.idempotency_key) {
        return Err(QueueError::Invalid(
            "idempotency key must be 1 to 256 characters".into(),
        ));
    }
    if t.priority > 1000 || t.max_attempts == 0 || t.max_attempts > 20 {
        return Err(QueueError::Invalid(
            "priority must be 0 to 1000 and max attempts 1 to 20".into(),
        ));
    }
    if let Some(by) = t.created_by {
        if !valid_created_by(by) {
            return Err(QueueError::Invalid(
                "created_by must be 1 to 256 characters, not blank".into(),
            ));
        }
    }
    validate_payload(t.payload)?;
    let payload = t.payload.to_string();
    let (priority, max) = (t.priority.to_string(), t.max_attempts.to_string());
    // An insert names no optional column it does not set, so a caller on a database not yet upgraded by `apply`
    // enqueues as before.
    let created_by = t.created_by.filter(|_| !defeats.created_by);
    // A malformed traceparent is dropped here, never stored.
    let traceparent = t
        .traceparent
        .and_then(valid_traceparent)
        .filter(|_| !defeats.traceparent);
    let mut columns =
        String::from("agent_type, job_type, payload, idempotency_key, priority, max_attempts");
    let mut values = String::from("$1, $2, $3::jsonb, $4, $5::smallint, $6::int");
    let mut params: Vec<Option<&str>> = vec![
        Some(t.agent_type),
        Some(t.job_type),
        Some(&payload),
        Some(t.idempotency_key),
        Some(&priority),
        Some(&max),
    ];
    for (column, value) in [
        ("created_by", created_by),
        ("traceparent", traceparent.as_deref()),
    ] {
        if value.is_some() {
            params.push(value);
            columns.push_str(&format!(", {column}"));
            values.push_str(&format!(", ${}", params.len()));
        }
    }
    let r = run(
        &format!("insert into task_queue ({columns}) values ({values}) on conflict (agent_type, idempotency_key) do nothing returning id::text"),
        &params,
    )?;
    if let Some(id) = r.rows.first().and_then(|row| row[0].clone()) {
        return Ok(Enqueued { id, created: true });
    }
    let existing = run(
        "select id::text from task_queue where agent_type = $1 and idempotency_key = $2",
        &[Some(t.agent_type), Some(t.idempotency_key)],
    )?;
    let id = existing
        .rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or_else(|| QueueError::Invalid("idempotency key vanished".into()))?;
    Ok(Enqueued { id, created: false })
}

pub struct Queue {
    pool: Pool,
    wait: Duration,
    sweep_hooks: schedules::SweepHooks,
    defeats: EnqueueDefeats,
    /// [`Queue::defeat_park_counter_for_test`]: a park is charged as a failure. False on every real path.
    defeat_park_counter: bool,
    /// [`Queue::defeat_failure_reset_for_test`]: a park keeps `failures`. False on every real path.
    defeat_failure_reset: bool,
    /// [`Queue::defeat_sweep_dead_notice_for_test`]: a sweep that kills a task writes no notice. False on every real path.
    defeat_sweep_dead_notice: bool,
}

impl Queue {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> Queue {
        Queue {
            pool,
            wait: Duration::from_secs(5),
            sweep_hooks: schedules::SweepHooks::default(),
            defeats: EnqueueDefeats::default(),
            defeat_park_counter: false,
            defeat_failure_reset: false,
            defeat_sweep_dead_notice: false,
        }
    }

    /// Defeat testing only: a park releases the claim but does not count itself in `parks`, and the claim it ended
    /// counts against the failure budget, as a retry's does. A test that expects a parked task to keep its full
    /// budget must then fail.
    pub fn defeat_park_counter_for_test(&mut self) {
        self.defeat_park_counter = true;
    }

    /// Defeat testing only: a park keeps `failures` instead of resetting it, so the budget counts failures over the
    /// task's whole life. A test that expects a long parked task to survive failures spread across its wakes must
    /// then fail.
    pub fn defeat_failure_reset_for_test(&mut self) {
        self.defeat_failure_reset = true;
    }

    /// Defeat testing only: a sweep that moves an expired claim to `dead` writes no dead-task notice, so a test that
    /// expects the claim-expiry path to emit one must fail.
    pub fn defeat_sweep_dead_notice_for_test(&mut self) {
        self.defeat_sweep_dead_notice = true;
    }

    /// Defeat testing only: every enqueue leaves `created_by` out of its insert, so a test that expects the
    /// column written must fail.
    pub fn defeat_enqueue_created_by_for_test(&mut self) {
        self.defeats.created_by = true;
    }

    /// Defeat testing only: every enqueue and every schedule fire leaves `traceparent` out of its insert, so a
    /// test that expects the worker's span to join the enqueuer's trace must fail.
    pub fn defeat_enqueue_traceparent_for_test(&mut self) {
        self.defeats.traceparent = true;
    }

    pub(crate) fn defeat_traceparent(&self) -> bool {
        self.defeats.traceparent
    }

    /// Enqueue on a pooled connection of its own, committed alone. An app that writes rows the task depends on
    /// uses [`Queue::enqueue_in`] instead, so the rows and the task commit or roll back together.
    pub fn enqueue(&self, t: &NewTask<'_>) -> Result<Enqueued, QueueError> {
        let mut c = self.pool.get(self.wait)?;
        enqueue_with(t, self.defeats, |sql, params| c.query(sql, params))
    }

    /// Enqueue on the caller's open transaction. Validation, idempotency-key handling and the notify
    /// are those of [`Queue::enqueue`]: both run one implementation. The insert fires the notify trigger inside
    /// `tx`, and Postgres delivers a NOTIFY only when its transaction commits, so a rolled-back transaction leaves
    /// no task and wakes no worker. A key already enqueued earlier in the same transaction returns that task.
    pub fn enqueue_in(
        &self,
        tx: &mut Transaction<'_>,
        t: &NewTask<'_>,
    ) -> Result<Enqueued, QueueError> {
        enqueue_with(t, self.defeats, |sql, params| tx.query(sql, params))
    }

    /// Enqueue a task that the claimed task `parent_id` causes, such as a per-item download a poll task fans out.
    /// The child carries the parent's `created_by`, read from the parent task row under the parent's live claim
    /// (`parent_token`), never from the caller (TQ-P-006). A `t.created_by` set by the caller is refused. A wrong
    /// token, an expired claim or a task not in flight is refused with [`QueueError::InvalidTransition`] and
    /// nothing is written. A parent with no `created_by` gives a child with none.
    ///
    /// The child's `traceparent` is the caller's [`NewTask::traceparent`] when it is well formed, such as the span
    /// of the request the parent's worker made. Otherwise it is the parent row's, so the child stays in the trace
    /// that enqueued its parent.
    pub fn enqueue_for_task(
        &self,
        parent_id: &str,
        parent_token: &str,
        t: &NewTask<'_>,
    ) -> Result<Enqueued, QueueError> {
        require_uuid(parent_id)?;
        require_uuid(parent_token)?;
        if t.created_by.is_some() {
            return Err(QueueError::Invalid(
                "created_by of a child task is taken from its parent task, not the caller".into(),
            ));
        }
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let result = (|| {
            let parent = c.query(
                "select created_by, traceparent from task_queue where id = $1::uuid and claim_token = $2::uuid
                   and status in ('claimed', 'running', 'submitting') and claim_expires_at > now() for share",
                &[Some(parent_id), Some(parent_token)],
            )?;
            let Some(row) = parent.rows.first() else {
                return Err(QueueError::InvalidTransition(
                    "wrong parent token, expired claim, or the parent task is not in flight",
                ));
            };
            let created_by = row[0].clone();
            let traceparent = t
                .traceparent
                .and_then(valid_traceparent)
                .or_else(|| row[1].as_deref().and_then(valid_traceparent));
            let child = t
                .clone()
                .with_created_by(created_by.as_deref())
                .with_traceparent(traceparent.as_deref());
            enqueue_with(&child, self.defeats, |sql, params| c.query(sql, params))
        })();
        match result {
            Ok(e) => {
                c.batch_execute("commit")?;
                Ok(e)
            }
            Err(e) => {
                let _ = c.batch_execute("rollback");
                Err(e)
            }
        }
    }

    /// Take the next runnable task of `agent_type`, or None. Exactly one caller gets each task.
    /// A worker ID that is registered must use [`Queue::claim_as`] with its incarnation. This entry point
    /// serves an unregistered worker ID only and refuses a registered one.
    pub fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Claimed>, QueueError> {
        self.claim_as(agent_type, worker_id, None, claim_secs)
    }

    /// Claim as a registered incarnation. The claim holds a share lock on the worker's registry row until it
    /// commits, so a concurrent [`Queue::begin_drain`] either waits for it and lists its task, or closes the gate first
    /// and the claim is refused with [`QueueError::NotAccepting`].
    pub fn claim_as(
        &self,
        agent_type: &str,
        worker_id: &str,
        incarnation: Option<&str>,
        claim_secs: u32,
    ) -> Result<Option<Claimed>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        if worker_id.is_empty() || worker_id.len() > 128 || claim_secs == 0 || claim_secs > 3600 {
            return Err(QueueError::Invalid(
                "worker id must be 1 to 128 characters and the claim 1 to 3600 seconds".into(),
            ));
        }
        let secs = claim_secs.to_string();
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let result = (|| {
            let gate = c.query(
                "select agent_type, incarnation, state from worker_registry where worker_id = $1 for share",
                &[Some(worker_id)],
            )?;
            match (gate.rows.first(), incarnation) {
                (None, None) => {}
                (None, Some(_)) => {
                    return Err(QueueError::NotAccepting("worker is not registered"))
                }
                (Some(_), None) => {
                    return Err(QueueError::NotAccepting(
                        "registered worker must claim with its incarnation",
                    ))
                }
                (Some(row), Some(inc)) => {
                    if row[1].as_deref() != Some(inc) || row[0].as_deref() != Some(agent_type) {
                        return Err(QueueError::NotAccepting(
                            "wrong incarnation or agent type for this worker",
                        ));
                    }
                    if row[2].as_deref() != Some("accepting") {
                        return Err(QueueError::NotAccepting("worker is not accepting claims"));
                    }
                }
            }
            c.query(
                "update task_queue set status = 'claimed', claimed_by = $2, claimed_at = now(),
                        claim_expires_at = now() + make_interval(secs => $3::int),
                        claim_token = gen_random_uuid(), attempts = attempts + 1, updated_at = now()
                 where id = (
                     select id from task_queue
                     where status = 'pending' and agent_type = $1 and run_after <= now()
                     order by priority asc, created_at asc
                     for update skip locked limit 1)
                   and status = 'pending'
                 returning id::text, job_type, payload::text, attempts::text, max_attempts::text, claim_token::text, idempotency_key, created_by, traceparent",
                &[Some(agent_type), Some(worker_id), Some(&secs)],
            )
            .map_err(QueueError::from)
        })();
        let r = match result {
            Ok(r) => {
                c.batch_execute("commit")?;
                r
            }
            Err(e) => {
                let _ = c.batch_execute("rollback");
                return Err(e);
            }
        };
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        claimed_from_row(row).map(Some)
    }

    /// What a launch for the replica `worker_id` would hand it, by id, without claiming anything: the pre-claim the
    /// replica already holds (`held`), else the oldest task of `agent_type` a claim would take now. A launch reads it
    /// to resolve the task's payload before it claims, so a refused payload leaves the task pending and untouched.
    /// One read.
    pub fn peek_runnable(
        &self,
        agent_type: &str,
        worker_id: &str,
    ) -> Result<Option<Peeked>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        let r = self.pool.get(self.wait)?.query(
            "(select id::text, octet_length(payload::text)::text, 'held' from task_queue
              where status = 'claimed' and agent_type = $1 and claimed_by = $2 and claim_expires_at > now()
              order by claimed_at limit 1)
             union all
             (select id::text, octet_length(payload::text)::text, 'new' from task_queue
              where status = 'pending' and agent_type = $1 and run_after <= now()
              order by priority asc, created_at asc limit 1)",
            &[Some(agent_type), Some(worker_id)],
        )?;
        let pick = r
            .rows
            .iter()
            .find(|row| row[2].as_deref() == Some("held"))
            .or_else(|| r.rows.first());
        let Some(row) = pick else {
            return Ok(None);
        };
        Ok(Some(Peeked {
            id: row[0]
                .clone()
                .ok_or_else(|| QueueError::Invalid("null column".into()))?,
            payload_bytes: row[1]
                .as_deref()
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| QueueError::Invalid("bad payload size".into()))?,
            held: row[2].as_deref() == Some("held"),
        }))
    }

    /// Claim the one named pending task for `worker_id` before that replica registers: the guarded update of
    /// [`Queue::claim_as`] (status, owner, lease, a fresh token, one more attempt), keyed by the task id, in one
    /// statement. Used by a launch (`melt-initial-task-payload-at-launch`) so the worker starts with its first task
    /// in hand. `Ok(None)` when the task is no longer pending, such as one another worker took in between, and when
    /// `worker_id` is registered already (it claims with its incarnation, [`Queue::claim_as`]). No column is added and
    /// no payload byte is stored (TQ-P-002).
    pub fn preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
        task_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Claimed>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        require_uuid(task_id)?;
        if worker_id.is_empty() || worker_id.len() > 128 || !(5..=3600).contains(&claim_secs) {
            return Err(QueueError::Invalid(
                "worker id must be 1 to 128 characters and the pre-claim 5 to 3600 seconds".into(),
            ));
        }
        let secs = claim_secs.to_string();
        let r = self.pool.get(self.wait)?.query(
            "update task_queue set status = 'claimed', claimed_by = $2, claimed_at = now(),
                    claim_expires_at = now() + make_interval(secs => $3::int),
                    claim_token = gen_random_uuid(), attempts = attempts + 1, updated_at = now()
             where id = (
                 select id from task_queue
                 where id = $4::uuid and status = 'pending' and agent_type = $1 and run_after <= now()
                   and not exists (select 1 from worker_registry where worker_id = $2)
                 for update skip locked)
               and status = 'pending'
             returning id::text, job_type, payload::text, attempts::text, max_attempts::text, claim_token::text, idempotency_key, created_by, traceparent",
            &[Some(agent_type), Some(worker_id), Some(&secs), Some(task_id)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        claimed_from_row(row).map(Some)
    }

    /// The live pre-claim `worker_id` holds: its one task still `claimed` (not started) with an unexpired lease.
    /// A launch that is retried reads it again instead of pre-claiming a second task, so one replica holds at
    /// most one pre-claim and the bundle it carries is the same on every retry.
    pub fn held_preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
    ) -> Result<Option<Claimed>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        let r = self.pool.get(self.wait)?.query(
            "select id::text, job_type, payload::text, attempts::text, max_attempts::text, claim_token::text, idempotency_key, created_by, traceparent
             from task_queue
             where claimed_by = $2 and agent_type = $1 and status = 'claimed' and claim_expires_at > now()
             order by claimed_at limit 1",
            &[Some(agent_type), Some(worker_id)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        claimed_from_row(row).map(Some)
    }

    /// Move a live claim from `from` to `to`. Fails if the token is wrong, the claim expired, or the task is not in `from`.
    fn advance(
        &self,
        id: &str,
        token: &str,
        from: &str,
        to: &str,
        done: bool,
    ) -> Result<(), QueueError> {
        require_uuid(id)?;
        require_uuid(token)?;
        let mut c = self.pool.get(self.wait)?;
        let sql = if done {
            "update task_queue set status = $4, claim_token = null, claim_expires_at = null, completed_at = now(), updated_at = now() where id = $1::uuid and claim_token = $2::uuid and status = $3 and claim_expires_at > now()"
        } else {
            "update task_queue set status = $4, updated_at = now() where id = $1::uuid and claim_token = $2::uuid and status = $3 and claim_expires_at > now()"
        };
        let r = c.query(sql, &[Some(id), Some(token), Some(from), Some(to)])?;
        if r.affected() == Some(1) {
            Ok(())
        } else {
            Err(QueueError::InvalidTransition(
                "wrong token, expired claim, or the task is not in the expected state",
            ))
        }
    }

    pub fn start(&self, id: &str, token: &str) -> Result<(), QueueError> {
        self.advance(id, token, "claimed", "running", false)
    }

    /// The worker has a result and is sending it.
    pub fn submitting(&self, id: &str, token: &str) -> Result<(), QueueError> {
        self.advance(id, token, "running", "submitting", false)
    }

    pub fn complete(&self, id: &str, token: &str) -> Result<(), QueueError> {
        self.advance(id, token, "submitting", "completed", true)
    }

    /// Push a live claim's expiry out for a long task. Only the holder of the token can.
    pub fn heartbeat(&self, id: &str, token: &str, extend_secs: u32) -> Result<(), QueueError> {
        require_uuid(id)?;
        require_uuid(token)?;
        if extend_secs == 0 || extend_secs > 3600 {
            return Err(QueueError::Invalid(
                "extension must be 1 to 3600 seconds".into(),
            ));
        }
        let secs = extend_secs.to_string();
        let r = self.pool.get(self.wait)?.query(
            "update task_queue set claim_expires_at = now() + make_interval(secs => $3::int), updated_at = now() where id = $1::uuid and claim_token = $2::uuid and status in ('claimed', 'running', 'submitting') and claim_expires_at > now()",
            &[Some(id), Some(token), Some(&secs)],
        )?;
        if r.affected() == Some(1) {
            Ok(())
        } else {
            Err(QueueError::InvalidTransition(
                "wrong token or the claim already expired",
            ))
        }
    }

    /// Report a failure. A `terminal` failure (a client error that retrying cannot fix) goes straight to `dead`.
    /// Otherwise the task returns to `pending` after a backoff until it has failed `max_attempts` times in a row,
    /// then goes to `dead`. The count is `failures`, which a park resets, so the budget and the backoff count only
    /// the failures since the last park.
    /// Returns true if the task is now dead.
    pub fn fail(
        &self,
        id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<bool, QueueError> {
        require_uuid(id)?;
        require_uuid(token)?;
        let terminal = terminal.to_string();
        let error: String = error.chars().filter(|c| *c != '\0').take(2000).collect();
        // One statement: the dead transition and its notice commit together or not at all.
        let r = self.pool.get(self.wait)?.query(
            "with moved as (
                 update task_queue set
                     failures = failures + 1,
                     status = case when $4::boolean or failures + 1 >= max_attempts then 'dead' else 'pending' end,
                     run_after = case when $4::boolean or failures + 1 >= max_attempts then run_after
                                      else now() + make_interval(secs => least(power(2, failures + 1), 900)::int) end,
                     last_error = $3, claim_token = null, claim_expires_at = null, claimed_by = null, updated_at = now()
                 where id = $1::uuid and claim_token = $2::uuid and status in ('claimed', 'running', 'submitting') and claim_expires_at > now()
                 returning id, agent_type, job_type, created_by, status),
             notice as (
                 insert into task_dead_notices (task_id, agent_type, job_type, created_by, cause)
                 select id, agent_type, job_type, created_by, case when $4::boolean then 'terminal' else 'failed' end
                 from moved where status = 'dead'
                 on conflict (task_id) do nothing)
             select (status = 'dead')::text from moved",
            &[Some(id), Some(token), Some(&error), Some(&terminal)],
        )?;
        match r.rows.first() {
            Some(row) => Ok(row[0].as_deref() == Some("true")),
            None => Err(QueueError::InvalidTransition(
                "wrong token, expired claim, or the task is not in flight",
            )),
        }
    }

    /// End a live claim with a park: the task goes back to `pending` with `run_after` at now plus `wake_after_secs`,
    /// so no worker can claim it before then, and the normal poll or wake path claims it after. Its id, payload,
    /// idempotency key, `created_by` and `traceparent` stay as they are. The park counts in `parks` and resets
    /// `failures` to 0: a park is the handler's success, so the failure budget starts again in full. The next claim
    /// still raises `attempts`, the fence. The guard is that of
    /// [`Queue::fail`]: a wrong token, an expired claim or a task not in flight is refused with
    /// [`QueueError::InvalidTransition`], and a delay above [`MAX_PARK_SECS`] with [`QueueError::Invalid`]. A refused
    /// park changes nothing.
    pub fn park(&self, id: &str, token: &str, wake_after_secs: u32) -> Result<(), QueueError> {
        require_uuid(id)?;
        require_uuid(token)?;
        if wake_after_secs > MAX_PARK_SECS {
            return Err(QueueError::Invalid(format!(
                "a park waits 0 to {MAX_PARK_SECS} seconds"
            )));
        }
        let secs = wake_after_secs.to_string();
        let counted = if self.defeat_park_counter { "0" } else { "1" };
        // What a park leaves in `failures`: 0 on every real path.
        let failures = if self.defeat_park_counter {
            "failures + 1"
        } else if self.defeat_failure_reset {
            "failures"
        } else {
            "0"
        };
        let sql = format!(
            "update task_queue set status = 'pending', run_after = now() + make_interval(secs => $3::int),
                 parks = parks + $4::int, failures = {failures},
                 claim_token = null, claim_expires_at = null, claimed_by = null, updated_at = now()
             where id = $1::uuid and claim_token = $2::uuid and status in ('claimed', 'running', 'submitting')
               and claim_expires_at > now()"
        );
        let r = self
            .pool
            .get(self.wait)?
            .query(&sql, &[Some(id), Some(token), Some(&secs), Some(counted)])?;
        if r.affected() == Some(1) {
            Ok(())
        } else {
            Err(QueueError::InvalidTransition(
                "wrong token, expired claim, or the task is not in flight",
            ))
        }
    }

    /// Return expired claims to the queue. Each guarded reset is audited before its transaction commits;
    /// if the audit store is down, the reset rolls back (TQ-D-003).
    pub fn sweep(&self, audit: &AuditLog) -> Result<SweepReport, QueueError> {
        let mut c = self.pool.get(self.wait)?;
        let stale = c.query("select id::text from task_queue where status in ('claimed', 'running', 'submitting') and claim_expires_at < now() order by claim_expires_at limit 500", &[])?;
        drop(c);
        let mut report = SweepReport::default();
        for row in &stale.rows {
            let Some(id) = row[0].clone() else {
                continue;
            };
            let mut c = self.pool.get(self.wait)?;
            c.batch_execute("begin")?;
            // The guarded update is the source of truth: a heartbeat or completion that won the race changes no row.
            let changed = c.query(
                "update task_queue set
                     failures = failures + 1,
                     status = case when failures + 1 >= max_attempts then 'dead' else 'pending' end,
                     run_after = case when failures + 1 >= max_attempts then run_after else now() + make_interval(secs => least(power(2, failures + 1), 900)::int) end,
                     last_error = 'claim expired', claim_token = null, claim_expires_at = null, claimed_by = null, updated_at = now()
                 where id = $1::uuid and status in ('claimed', 'running', 'submitting') and claim_expires_at < now()
                 returning status",
                &[Some(&id)],
            )?;
            let Some(status) = changed.rows.first().and_then(|r| r[0].as_deref()) else {
                c.batch_execute("rollback")?;
                continue;
            };
            let outcome = SweepOutcome::try_from(status)?;
            if matches!(outcome, SweepOutcome::Dead) && !self.defeat_sweep_dead_notice {
                // The notice commits with the dead transition and its audit row, or rolls back with them.
                c.query(
                    "insert into task_dead_notices (task_id, agent_type, job_type, created_by, cause)
                     select id, agent_type, job_type, created_by, 'claim_expired' from task_queue
                     where id = $1::uuid and status = 'dead'
                     on conflict (task_id) do nothing",
                    &[Some(&id)],
                )?;
            }
            if let Err(e) = audit.record(&AuditEntry {
                action: if matches!(outcome, SweepOutcome::Dead) {
                    "task.sweep_dead"
                } else {
                    "task.sweep_requeue"
                }
                .into(),
                actor_id: "queue-sweeper".into(),
                actor_kind: ActorKind::System,
                resource_type: "task".into(),
                resource_id: id,
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            }) {
                c.batch_execute("rollback")?;
                return Err(QueueError::AuditUnavailable(e));
            }
            c.batch_execute("commit")?;
            if matches!(outcome, SweepOutcome::Dead) {
                report.dead += 1;
            } else {
                report.requeued += 1;
            }
        }
        Ok(report)
    }

    /// Whether `token` is the live claim of `task_id`, held by `worker_id` (and `incarnation`, when it is not
    /// empty) for `agent_type`: one guarded query, the proof `worker.payload` runs at open, at every re-check and
    /// after the last byte. False for a wrong or malformed token, a token of an earlier attempt, a completed or
    /// requeued task, an expired lease, and a claim of another worker.
    pub fn payload_claim_live(
        &self,
        task_id: &str,
        token: &str,
        agent_type: &str,
        worker_id: &str,
        incarnation: &str,
    ) -> Result<bool, QueueError> {
        Ok(self
            .live_claim_created_by(task_id, token, agent_type, worker_id, incarnation)?
            .is_some())
    }

    /// The proof of [`Queue::payload_claim_live`], in the same one query, that also returns the claimed task's
    /// `created_by` from its row: `None` when the claim is not live, `Some(None)` for a live task no person caused.
    /// An app op hands it to the app as [`api::AppOpCall::created_by`], so a child task inherits the person from the
    /// proven parent row and never from a request body.
    pub fn live_claim_created_by(
        &self,
        task_id: &str,
        token: &str,
        agent_type: &str,
        worker_id: &str,
        incarnation: &str,
    ) -> Result<Option<Option<String>>, QueueError> {
        Ok(self
            .live_claim_task(task_id, token, agent_type, worker_id, incarnation)?
            .map(|t| t.created_by))
    }

    /// The proof of [`Queue::payload_claim_live`], in the same one query, that also returns the claimed task's
    /// `created_by`, `job_type` and `payload` from its row. `None` when the claim is not live. An app op hands them to
    /// the app as [`api::AppOpCall`] fields, so the app needs no SQL against `task_queue`.
    pub fn live_claim_task(
        &self,
        task_id: &str,
        token: &str,
        agent_type: &str,
        worker_id: &str,
        incarnation: &str,
    ) -> Result<Option<LiveTask>, QueueError> {
        if require_uuid(task_id).is_err() || require_uuid(token).is_err() {
            return Ok(None);
        }
        let r = self.pool.get(self.wait)?.query(
            "select t.created_by, t.job_type, t.payload::text from task_queue t
             where t.id = $1::uuid and t.claim_token = $2::uuid and t.agent_type = $3 and t.claimed_by = $4
               and t.status in ('claimed', 'running', 'submitting') and t.claim_expires_at > now()
               and ($5 = '' or exists (select 1 from worker_registry r
                                       where r.worker_id = $4 and r.incarnation = $5 and r.agent_type = $3))",
            &[Some(task_id), Some(token), Some(agent_type), Some(worker_id), Some(incarnation)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let job_type = row[1]
            .clone()
            .ok_or_else(|| QueueError::Invalid("null column".into()))?;
        let payload = serde_json::from_str(row[2].as_deref().unwrap_or(""))
            .map_err(|_| QueueError::Invalid("stored payload is not JSON".into()))?;
        Ok(Some(LiveTask {
            created_by: row[0].clone(),
            job_type,
            payload,
        }))
    }

    /// Take up to `limit` (1 to 500) dead-task notices of `agent_type` that no one has taken, oldest first, on a
    /// pooled connection committed alone. Each notice is handed out once: a taken notice is never returned again. A
    /// product whose cleanup writes rows should use [`Queue::take_dead_tasks_in`] instead, so the take and the
    /// cleanup commit or roll back together.
    pub fn take_dead_tasks(
        &self,
        agent_type: &str,
        limit: u32,
    ) -> Result<Vec<DeadTask>, QueueError> {
        let mut c = self.pool.get(self.wait)?;
        take_dead_with(agent_type, limit, |sql, params| c.query(sql, params))
    }

    /// [`Queue::take_dead_tasks`] inside the caller's transaction on its app-role connection. The notices count as
    /// taken only if that transaction commits. A rolled-back transaction leaves them for the next take. Two
    /// concurrent takes get disjoint notices (`FOR UPDATE SKIP LOCKED`).
    pub fn take_dead_tasks_in(
        &self,
        tx: &mut Transaction<'_>,
        agent_type: &str,
        limit: u32,
    ) -> Result<Vec<DeadTask>, QueueError> {
        take_dead_with(agent_type, limit, |sql, params| tx.query(sql, params))
    }

    /// Dead tasks per agent type and job type, for the `task_queue_dead_total` alert (TQ-C-003).
    pub fn dead_counts(&self) -> Result<Vec<(String, String, u64)>, QueueError> {
        let r = self.pool.get(self.wait)?.query("select agent_type, job_type, count(*)::text from task_queue where status = 'dead' group by 1, 2 order by 1, 2", &[])?;
        Ok(r.rows
            .into_iter()
            .filter_map(|row| {
                Some((
                    row[0].clone()?,
                    row[1].clone()?,
                    row[2].as_deref()?.parse().ok()?,
                ))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idempotency_key_limit_matches_postgres_character_length() {
        assert!(valid_idempotency_key(&"é".repeat(256)));
        assert!(!valid_idempotency_key(&"é".repeat(257)));
        assert!(!valid_idempotency_key(""));
    }

    #[test]
    fn created_by_is_one_to_256_characters_and_not_blank() {
        assert!(valid_created_by("user-1"));
        assert!(valid_created_by(&"é".repeat(256)));
        for bad in ["", " ", "\t\n", &"é".repeat(257), "a\u{0}b"] {
            assert!(!valid_created_by(bad), "{bad:?}");
        }
    }

    #[test]
    fn malformed_claim_identifiers_are_rejected_before_sql() {
        assert!(require_uuid("550e8400-e29b-41d4-a716-446655440000").is_ok());
        for bad in ["", "not-a-uuid", "550e8400-e29b-41d4-a716-44665544000g"] {
            assert!(matches!(require_uuid(bad), Err(QueueError::Invalid(_))));
        }
    }

    #[test]
    fn payloads_hold_ids_not_personal_data() {
        assert!(validate_payload(&json!({"document_id": "d-1", "tenant": "t-9"})).is_ok());
        for bad in [
            json!({"email": "a@b.c"}),
            json!({"Email": "x"}),
            json!({"nested": {"deeper": {"ssn": "1"}}}),
            json!({"list": [{"body": "text"}]}),
            json!({"NAME": "n"}),
            json!({"password": "p"}),
        ] {
            assert!(
                matches!(validate_payload(&bad), Err(QueueError::Invalid(_))),
                "{bad}"
            );
        }
        for key in [
            "user_email",
            "e-mail",
            "first_name",
            "api_key",
            "authorization",
        ] {
            assert!(validate_payload(&json!({(key): "x"})).is_err(), "{key}");
        }
        // Similar but unrelated field names remain valid.
        assert!(validate_payload(
            &json!({"filename_id": "f", "renamed": true, "messages_count": 3})
        )
        .is_ok());
    }

    #[test]
    fn payload_shape_and_size_are_limited() {
        for bad in [json!("string"), json!([1]), json!(null), json!(3)] {
            assert!(validate_payload(&bad).is_err());
        }
        assert!(validate_payload(&json!({"blob_id": "x".repeat(MAX_PAYLOAD_BYTES)})).is_err());
        let mut deep = json!({"x": 1});
        for _ in 0..40 {
            deep = json!({ "n": deep });
        }
        assert!(
            validate_payload(&deep).is_err(),
            "deep nesting is refused, not walked forever"
        );
    }

    #[test]
    fn channels_are_per_type_and_safe() {
        assert_eq!(channel_for("coder").unwrap(), "task_queue_coder");
        for bad in ["", "Coder", "a-b", "a b", "x\"; drop", &"a".repeat(41)] {
            assert!(channel_for(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ddl_is_idempotent() {
        for sql in QUEUE_DDL {
            let u = sql.to_uppercase();
            assert!(
                u.contains("IF NOT EXISTS")
                    || u.contains("OR REPLACE")
                    || u.contains("DROP CONSTRAINT IF EXISTS")
                    || u.contains("DROP TRIGGER IF EXISTS")
                    || u.contains("CREATE TRIGGER"),
                "{sql}"
            );
        }
    }
}
