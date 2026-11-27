//! The API server half of the product's event log: the `flow.log.append` and `flow.log.replay` app ops over the
//! `flow_events` table. Behind the `api-server` feature, so a worker never links it.
//!
//! The queue API proves the caller's live claim of `task_id` before either op runs (`409 invalid_token` otherwise),
//! so a worker that lost its claim stores nothing. The execution is the proven task: the ops read its id from the
//! call, never from the body, and key every row by the caller's tenant.
//!
//! `flow.log.append` takes `flow_digest` and `records`, each one line of the event log (`encode_line`).
//!
//! * A record whose `seq` is already stored is a no-op when it equals the stored record (`200`, one row), and
//!   `409 seq_conflict` when it differs. The log is append-only.
//! * A record past the next `seq` is `409 seq_gap`. The log has no holes.
//! * A digest other than the one the execution began with is `409 flow_digest_mismatch`.
//! * A request that stores nothing on refusal: the whole call runs in one transaction.
//!
//! `flow.log.replay` answers every stored record in order, with the digest the execution began with.
//!
//! Every error answer of both ops is `{"error": code, "message": text, "request_id": id}` and nothing else, as the
//! queue API's own are. The code and the text are constants of this module, so no database, seal, vault or parser
//! error text can reach a caller. An underlying error, or the detail of a refusal, goes to the server log (standard
//! error) only, on one line that starts `melt-flow: request <id>:` with the answer's request id.
//!
//! A step reply is never stored in the clear. `register` takes the product's [`ReplyProtection`]: each
//! `step_finished` record is sealed before insert and opened on replay (and before the `seq_conflict` comparison),
//! so the worker sends and receives plain `encode_line` text. See `reply_protection` for the stored format.

use std::sync::Arc;
use std::time::Duration;

use forge_flow_model::event_log::{decode_line, LogRecord};
use melt_pg::escape::quote_ident;
use melt_pg::{Connection, PgError, Pool};
use melt_queue::api::{AppOpCall, AppOpError, WorkerApiHandler};
use melt_quic::TraceContext;
use serde_json::{json, Value};

use crate::log_store::{OP_APPEND, OP_REPLAY};
use crate::reply_protection::{ReplyProtection, SealError};

/// How long an op waits for a pooled connection.
const POOL_WAIT: Duration = Duration::from_secs(10);

/// Create `flow_events` and grant `app_role` the rights the ops need. Idempotent. Run it as the administrator in the
/// product's schema step, never at startup.
pub fn apply(admin: &mut Connection, app_role: &str) -> Result<(), PgError> {
    let role = quote_ident(app_role).map_err(|_| PgError::Protocol("NUL in role name".into()))?;
    admin.batch_execute(&format!(
        "CREATE TABLE IF NOT EXISTS flow_events (\n\
           tenant text NOT NULL,\n\
           execution_id text NOT NULL,\n\
           seq bigint NOT NULL CHECK (seq >= 0),\n\
           flow_digest text NOT NULL,\n\
           record jsonb NOT NULL,\n\
           recorded_at timestamptz NOT NULL DEFAULT now(),\n\
           PRIMARY KEY (tenant, execution_id, seq)\n\
         );\n\
         GRANT SELECT, INSERT ON flow_events TO {role};"
    ))?;
    Ok(())
}

/// Register both ops for `agent_types`, storing step replies as `replies` says. Call it before the server serves.
/// There is no plaintext choice: take [`ReplyProtection::encrypted`] unless the product keeps replies in its own
/// store.
pub fn register(
    handler: &WorkerApiHandler,
    pool: Pool,
    agent_types: &[&str],
    replies: ReplyProtection,
) -> Result<(), AppOpError> {
    let append_pool = pool.clone();
    let append_replies = replies.clone();
    handler.register_app_op(
        OP_APPEND,
        agent_types,
        Arc::new(move |call: &AppOpCall| answer(append(&append_pool, &append_replies, call))),
    )?;
    handler.register_app_op(
        OP_REPLAY,
        agent_types,
        Arc::new(move |call: &AppOpCall| answer(replay(&pool, &replies, call))),
    )
}

/// Why an op answered other than `200`.
struct Refusal {
    status: u16,
    code: &'static str,
    /// The whole text the caller reads. It is `&'static str`, so no error text can be put in it.
    message: &'static str,
    /// The underlying error, or what varied in this refusal. It goes to the server log only.
    cause: Option<String>,
}

impl Refusal {
    fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Refusal {
            status,
            code,
            message,
            cause: None,
        }
    }

    fn because(mut self, cause: impl Into<String>) -> Self {
        self.cause = Some(cause.into());
        self
    }
}

impl From<PgError> for Refusal {
    fn from(e: PgError) -> Self {
        Refusal::new(
            500,
            "store_failed",
            "the event log is unavailable, retry later",
        )
        .because(e.to_string())
    }
}

impl From<SealError> for Refusal {
    fn from(e: SealError) -> Self {
        Refusal::new(
            500,
            "reply_protection_failed",
            "a step reply could not be sealed or opened",
        )
        .because(e.to_string())
    }
}

fn answer(r: Result<Value, Refusal>) -> (u16, Value) {
    let refusal = match r {
        Ok(v) => return (200, v),
        Err(refusal) => refusal,
    };
    let Refusal {
        status,
        code,
        message,
        cause,
    } = refusal;
    // 32 random hex characters chosen by the server, as for the queue API's own error answers.
    let request_id = TraceContext::new_root().trace_id;
    if let Some(cause) = cause {
        // The cause is escaped, so text it quotes from a caller cannot start a second log line.
        eprintln!("melt-flow: request {request_id}: {status} {code}: {cause:?}");
    }
    (
        status,
        json!({ "error": code, "message": message, "request_id": request_id }),
    )
}

fn bad(message: &'static str) -> Refusal {
    Refusal::new(400, "invalid", message)
}

fn append(pool: &Pool, replies: &ReplyProtection, call: &AppOpCall) -> Result<Value, Refusal> {
    let digest = call
        .body
        .get("flow_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("flow_digest must be text"))?;
    let mut incoming = Vec::new();
    for line in call
        .body
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("records must be a list"))?
    {
        let text = line.as_str().ok_or_else(|| bad("a record must be text"))?;
        let record = decode_line(text).map_err(|e| {
            bad("a record is not a line of the event log").because(format!("{e:?}"))
        })?;
        incoming.push((text, record));
    }
    let tenant = call.binding.tenant.as_str();
    let execution = call.task_id.as_str();
    let mut conn = pool.get(POOL_WAIT)?;
    conn.transaction(|tx| {
        let lock = format!("{tenant}/{execution}");
        tx.query("select pg_advisory_xact_lock(hashtext($1))", &[Some(&lock)])?;
        let held = tx.query(
            "select flow_digest from flow_events where tenant = $1 and execution_id = $2 limit 1",
            &[Some(tenant), Some(execution)],
        )?;
        if let Some(row) = held.rows.first() {
            if row[0].as_deref() != Some(digest) {
                return Err(Refusal::new(
                    409,
                    "flow_digest_mismatch",
                    "the execution began with another flow",
                ));
            }
        }
        let count = tx.query(
            "select count(*)::text from flow_events where tenant = $1 and execution_id = $2",
            &[Some(tenant), Some(execution)],
        )?;
        let mut next: u64 = count.rows[0][0]
            .as_deref()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let mut stored = 0u64;
        for (text, record) in &incoming {
            if record.seq < next {
                let seq = record.seq.to_string();
                let existing = tx.query(
                    "select record::text from flow_events \
                     where tenant = $1 and execution_id = $2 and seq = $3::bigint",
                    &[Some(tenant), Some(execution), Some(&seq)],
                )?;
                let stored = existing.rows[0][0].as_deref().unwrap_or_default();
                let have: Result<LogRecord, _> =
                    decode_line(&replies.open(tenant, execution, stored)?);
                if !have.as_ref().is_ok_and(|have| have == record) {
                    let why = match have {
                        Ok(_) => "holds another event".to_string(),
                        Err(e) => format!("does not decode: {e:?}"),
                    };
                    return Err(Refusal::new(
                        409,
                        "seq_conflict",
                        "that seq is already stored with another event",
                    )
                    .because(format!("the stored seq {} {why}", record.seq)));
                }
            } else if record.seq == next {
                let seq = record.seq.to_string();
                let sealed = replies.seal(tenant, execution, text)?;
                tx.query(
                    "insert into flow_events (tenant, execution_id, seq, flow_digest, record) \
                     values ($1, $2, $3::bigint, $4, $5::jsonb)",
                    &[
                        Some(tenant),
                        Some(execution),
                        Some(&seq),
                        Some(digest),
                        Some(&sealed),
                    ],
                )?;
                next += 1;
                stored += 1;
            } else {
                return Err(
                    Refusal::new(409, "seq_gap", "a record would leave a hole in the log").because(
                        format!(
                            "seq {} would leave a hole: the next seq is {next}",
                            record.seq
                        ),
                    ),
                );
            }
        }
        Ok(json!({ "stored": stored, "next_seq": next }))
    })
}

fn replay(pool: &Pool, replies: &ReplyProtection, call: &AppOpCall) -> Result<Value, Refusal> {
    let tenant = call.binding.tenant.as_str();
    let execution = call.task_id.as_str();
    let mut conn = pool.get(POOL_WAIT)?;
    let rows = conn.query(
        "select flow_digest, record::text from flow_events \
         where tenant = $1 and execution_id = $2 order by seq",
        &[Some(tenant), Some(execution)],
    )?;
    let digest = rows.rows.first().and_then(|r| r[0].clone());
    let records = rows
        .rows
        .iter()
        .map(|r| {
            replies
                .open(tenant, execution, r[1].as_deref().unwrap_or_default())
                .map(Value::String)
        })
        .collect::<Result<Vec<Value>, SealError>>()?;
    Ok(json!({ "flow_digest": digest, "records": records }))
}
