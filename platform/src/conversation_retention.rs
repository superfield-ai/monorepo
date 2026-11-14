//! Conversation retention, version 1 (`platform/docs/onboarding.md`, "Conversation retention"; PRD P18).
//!
//! - Retention is required. `Dave::from_env` always resolves a window, `PLATFORM_DAVE_RETENTION_DAYS` (default 30),
//!   and refuses to start with one outside 1 to 90 days. Dave never runs without a window.
//! - The window is per tenant: `GET /v1/dave/retention`, `POST /v1/dave/retention` with `{"days": 1..=90}`. A tenant
//!   that never set one gets the deployment's window, which is policy version 0.
//! - The policy is versioned. A change appends a version (`dave_retention`) and an audit entry. Each message records
//!   the version it was recorded under (`dave_turns.retention_version`), so a change applies only to later messages.
//! - Deletion is audited. `POST /v1/dave/retention/expire` runs it for the caller's tenant. The worker runs it for
//!   every tenant that has a conversation every `PLATFORM_DAVE_RETENTION_SWEEP_SECS` (default 3600). A run deletes the
//!   messages older than the window of the version each was kept under, and then the conversations that hold no
//!   message and are older than the tenant's current window. The deletes and the audit entry (tenant, policy version,
//!   count removed) commit in one transaction.
//! - Usage events stay. `usage_ledger` holds no reference to a turn, so a delete never reaches it.

use std::sync::Arc;
use std::time::Duration;

use melt_core::ActorKind;
use melt_http::{Request, Response, StatusCode};
use melt_pg::{Connection, PgError, Pool, Transaction};
use serde_json::{json, Value};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::edge::Api;
use crate::registry::AuditRow;
use crate::worker::Config;

/// The shortest window a tenant may set, in days.
pub const MIN_DAYS: i64 = 1;
/// The longest window a tenant may set, in days: the loop collector's cap, as for telemetry.
pub const MAX_DAYS: i64 = 90;
/// The window a tenant gets before it sets one, unless the deployment sets another.
pub const DEFAULT_DAYS: i64 = 30;
/// The deployment's window, in days. A tenant with no policy of its own keeps messages this long.
pub const WINDOW_ENV: &str = "PLATFORM_DAVE_RETENTION_DAYS";
/// How often the worker deletes expired messages, in seconds (1 to 86400, default 3600).
pub const SWEEP_ENV: &str = "PLATFORM_DAVE_RETENTION_SWEEP_SECS";

const MAX_BODY: usize = 4 * 1024;

/// The deployment's window, from [`WINDOW_ENV`]. Unset means [`DEFAULT_DAYS`], so a window always exists. A value
/// that is not a whole number of days from 1 to 90 is an error, so the server refuses to start.
pub fn window_from_env() -> Result<i64, String> {
    match std::env::var(WINDOW_ENV).ok().filter(|v| !v.is_empty()) {
        None => Ok(DEFAULT_DAYS),
        Some(v) => v
            .parse::<i64>()
            .ok()
            .filter(|d| (MIN_DAYS..=MAX_DAYS).contains(d))
            .ok_or_else(|| {
                format!("{WINDOW_ENV} must be a whole number of days from {MIN_DAYS} to {MAX_DAYS}")
            }),
    }
}

/// How often the worker's sweep runs, from [`SWEEP_ENV`].
pub fn sweep_interval() -> Result<Duration, String> {
    match std::env::var(SWEEP_ENV) {
        Err(_) => Ok(Duration::from_secs(3600)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=86_400).contains(&n) => Ok(Duration::from_secs(n)),
            _ => Err(format!(
                "{SWEEP_ENV} must be a whole number from 1 to 86400"
            )),
        },
    }
}

struct Policy {
    version: i64,
    days: i64,
}

/// A connection or a transaction on one.
trait Query {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<melt_pg::Rows, PgError>;
}

impl Query for Connection {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<melt_pg::Rows, PgError> {
        self.query(sql, params)
    }
}

impl Query for Transaction<'_> {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<melt_pg::Rows, PgError> {
        self.query(sql, params)
    }
}

fn current_policy(c: &mut impl Query, tenant: &str, window: i64) -> Result<Policy, PgError> {
    let r = c.run(
        "select version::text, days::text from dave_retention
         where tenant_id = $1::uuid order by version desc limit 1",
        &[Some(tenant)],
    )?;
    Ok(match r.rows.first() {
        Some(row) => Policy {
            version: row[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
            days: row[1]
                .as_deref()
                .and_then(|v| v.parse().ok())
                .unwrap_or(window),
        },
        None => Policy {
            version: 0,
            days: window,
        },
    })
}

// ---- Routes ----

/// `GET /v1/dave/retention`
pub async fn get(api: Arc<Api>, req: Request) -> Response {
    route(api, req, "dave.retention_get").await
}

/// `POST /v1/dave/retention` with `{"days": 1..=90}`: append a policy version.
pub async fn put(api: Arc<Api>, req: Request) -> Response {
    route(api, req, "dave.retention_put").await
}

/// `POST /v1/dave/retention/expire`: delete the caller's tenant's expired messages now.
pub async fn expire_now(api: Arc<Api>, req: Request) -> Response {
    route(api, req, "dave.retention_expire").await
}

async fn route(api: Arc<Api>, req: Request, op: &str) -> Response {
    let agent = match dave::caller(&req) {
        Ok((agent, _)) => agent,
        Err((s, c)) => return dave::refuse(s, c),
    };
    let trace = dave::trace_of(&req);
    let doc = if op == "dave.retention_put" {
        match dave::body_json(req, MAX_BODY).await {
            Some(d) => d,
            None => return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json"),
        }
    } else {
        json!({})
    };
    let payload = json!({ "agent": agent, "days": doc["days"] });
    dave::worker(&api, op, &payload, &trace).await
}

// ---- The worker ----

pub async fn worker_op(config: &Config, mut call: melt_quic::Call) {
    let Ok(body) = call.read_body(64 * 1024).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        config.dave.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (None, _, _) | (_, None, _) => dave::fail(503, "dave_unavailable"),
        (_, _, Err(_)) => dave::fail(400, "bad_request"),
        (Some(ledger), Some(d), Ok(input)) => {
            let pool = ledger.pool.clone();
            let window = d.retention_days;
            tokio::task::spawn_blocking(move || handle(&pool, window, &op, &input))
                .await
                .unwrap_or_else(|_| dave::fail(500, "internal"))
        }
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

fn handle(pool: &Pool, window: i64, op: &str, input: &Value) -> Answer {
    let result = match (op, input["agent"].as_str()) {
        (_, None) => Err(dave::not_found()),
        ("dave.retention_get", Some(agent)) => get_op(pool, window, agent),
        ("dave.retention_put", Some(agent)) => put_op(pool, agent, input),
        ("dave.retention_expire", Some(agent)) => expire_op(pool, window, agent),
        _ => Err(dave::fail(404, "unknown_operation")),
    };
    result.unwrap_or_else(|e| e)
}

fn get_op(pool: &Pool, window: i64, agent: &str) -> Result<Answer, Answer> {
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    let current = current_policy(&mut *c, &tenant, window).map_err(dave::pg)?;
    let history = c
        .query(
            "select version::text, days::text, set_by::text, set_at::text from dave_retention
             where tenant_id = $1::uuid order by version desc limit 50",
            &[Some(&tenant)],
        )
        .map_err(dave::pg)?
        .rows
        .into_iter()
        .map(|r| json!({ "version": r[0], "days": r[1], "set_by": r[2], "set_at": r[3] }))
        .collect::<Vec<_>>();
    Ok((
        200,
        json!({
            "tenant_id": tenant,
            "version": current.version,
            "days": current.days,
            "default": current.version == 0,
            "bounds": { "min_days": MIN_DAYS, "max_days": MAX_DAYS },
            "history": history,
        }),
    ))
}

fn put_op(pool: &Pool, agent: &str, input: &Value) -> Result<Answer, Answer> {
    let days = input["days"]
        .as_i64()
        .filter(|d| (MIN_DAYS..=MAX_DAYS).contains(d))
        .ok_or_else(|| {
            (
                400,
                json!({ "error": "retention_out_of_bounds",
                        "bounds": { "min_days": MIN_DAYS, "max_days": MAX_DAYS } }),
            )
        })?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    let version = c
        .transaction(|tx| -> Result<Option<String>, PgError> {
            let inserted = tx.query(
                "insert into dave_retention (tenant_id, version, days, set_by)
                 select $1::uuid, coalesce(max(version), 0) + 1, $2::int, $3::uuid
                 from dave_retention where tenant_id = $1::uuid
                 on conflict (tenant_id, version) do nothing returning version::text",
                &[Some(&tenant), Some(&days.to_string()), Some(agent)],
            )?;
            let Some(version) = inserted.rows.first().and_then(|r| r[0].clone()) else {
                return Ok(None);
            };
            AuditRow {
                action: "dave.retention.set".into(),
                actor_id: format!("agent:{agent}"),
                actor_kind: ActorKind::Agent,
                resource_type: "tenant".into(),
                resource_id: tenant.clone(),
                detail: Some(json!({ "tenant_id": tenant, "version": version, "days": days })),
            }
            .write(tx)?;
            Ok(Some(version))
        })
        .map_err(dave::pg)?;
    let Some(version) = version else {
        return Err(dave::fail(409, "retention_changed_retry"));
    };
    Ok((
        200,
        json!({ "version": version.parse::<i64>().unwrap_or(0), "days": days }),
    ))
}

fn expire_op(pool: &Pool, window: i64, agent: &str) -> Result<Answer, Answer> {
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    expire(
        &mut c,
        &tenant,
        window,
        (format!("agent:{agent}"), ActorKind::Agent),
    )
    .map_err(dave::pg)
}

/// Delete `tenant`'s expired messages and empty conversations and write the audit entry, in one transaction.
/// `window` is the deployment's, for messages kept under version 0. `actor` is who asked.
fn expire(
    c: &mut Connection,
    tenant: &str,
    window: i64,
    actor: (String, ActorKind),
) -> Result<Answer, PgError> {
    c.transaction(|tx| {
        let policy = current_policy(tx, tenant, window)?;
        if defeat::on(Hook::SkipConversationRetention) {
            return audited(tx, tenant, &policy, actor, 0, 0);
        }
        // A message is kept for the days of the policy version it was recorded under. Version 0 is the
        // deployment's window.
        let messages = tx
            .query(
                "delete from dave_turns t using dave_conversations c
                 where c.conversation_id = t.conversation_id and c.tenant_id = $1::uuid
                   and t.created_at < now() - make_interval(days => coalesce(
                       (select r.days from dave_retention r
                        where r.tenant_id = c.tenant_id and r.version = t.retention_version),
                       $2::int))
                 returning 1",
                &[Some(tenant), Some(&window.to_string())],
            )?
            .rows
            .len();
        let conversations = tx
            .query(
                "delete from dave_conversations c
                 where c.tenant_id = $1::uuid
                   and c.created_at < now() - make_interval(days => $2::int)
                   and not exists (select 1 from dave_turns t where t.conversation_id = c.conversation_id)
                 returning 1",
                &[Some(tenant), Some(&policy.days.to_string())],
            )?
            .rows
            .len();
        audited(tx, tenant, &policy, actor, messages, conversations)
    })
}

/// Write the run's audit entry on `tx` and answer what it removed.
fn audited(
    tx: &mut Transaction<'_>,
    tenant: &str,
    policy: &Policy,
    actor: (String, ActorKind),
    messages: usize,
    conversations: usize,
) -> Result<Answer, PgError> {
    AuditRow {
        action: "dave.retention.expire".into(),
        actor_id: actor.0,
        actor_kind: actor.1,
        resource_type: "tenant".into(),
        resource_id: tenant.to_string(),
        detail: Some(json!({ "tenant_id": tenant, "version": policy.version,
                             "days": policy.days, "removed": messages,
                             "conversations_removed": conversations })),
    }
    .write(tx)?;
    Ok((
        200,
        json!({ "version": policy.version, "days": policy.days,
                "removed": { "messages": messages, "conversations": conversations } }),
    ))
}

/// Expire every tenant that has a conversation, once. A tenant's failure is logged and does not stop the others.
pub fn sweep_once(pool: &Pool, window: i64) {
    let mut c = match pool.get(Duration::from_secs(5)) {
        Ok(c) => c,
        Err(e) => return eprintln!("dave: retention sweep: {e}"),
    };
    let tenants: Vec<String> = match c.query(
        "select distinct tenant_id::text from dave_conversations",
        &[],
    ) {
        Ok(r) => r.rows.into_iter().filter_map(|r| r[0].clone()).collect(),
        Err(e) => return eprintln!("dave: retention sweep: {e}"),
    };
    for tenant in tenants {
        if let Err(e) = expire(
            &mut c,
            &tenant,
            window,
            ("system:platform-retention".into(), ActorKind::System),
        ) {
            eprintln!("dave: retention sweep for {tenant}: {e}");
        }
    }
}

/// Run [`sweep_once`] every `every`, for as long as the worker lives.
pub fn spawn_sweep(pool: Pool, window: i64, every: Duration) {
    std::thread::spawn(move || loop {
        std::thread::sleep(every);
        sweep_once(&pool, window);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_bounded_and_defaults_to_thirty_days() {
        // One test owns the variable, so parallel tests cannot race it.
        std::env::remove_var(WINDOW_ENV);
        assert_eq!(window_from_env(), Ok(30));
        for (v, ok) in [
            ("1", true),
            ("90", true),
            ("0", false),
            ("91", false),
            ("-3", false),
            ("x", false),
        ] {
            std::env::set_var(WINDOW_ENV, v);
            assert_eq!(window_from_env().is_ok(), ok, "{v}");
        }
        std::env::remove_var(WINDOW_ENV);
    }
}
