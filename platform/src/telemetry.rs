//! Customer telemetry: a scoped collection, query and retention path (`platform/docs/prd.md` P8, `platform/docs/architecture.md`
//! "Customer telemetry", `docs/technical/runtime-architecture/08-telemetry-anomaly.md`).
//!
//! Platform is the enrolled collector. It stores what a workload or a deploy emitter sends in the `episodes` store
//! (`melt-telemetry`, which owns the OTLP model, the scrubber and the queries) in its own database.
//!
//! **Rules this module keeps.**
//! - Enrollment is an act of an authenticated agent for a project of its own tenant, with the `app` service enabled
//!   and the `collector` egress grant named. It records one deployment and one incarnation, and shows an ingest token
//!   once. Only the token's SHA-256 is stored. A request without `"egress": ["collector"]` mints nothing. Platform
//!   never adds the grant by itself, and no other egress is granted here.
//! - Attribution is a server record, never input. A token names one tenant, project, deployment and incarnation. The
//!   receiver stamps `tenant.id`. [`Attributing`] stamps `project`, `deployment.id` and `fastenv.incarnation`, and
//!   removes those keys, `melt.tenant`, `melt.project` and every `fastenv.` key from what the caller sent. A spoof is
//!   overwritten, never trusted, and each one is written to the audit log as a denial.
//! - A revoked grant, a project whose `app` service is off, and an unknown token deny the write. Each is audited.
//! - Reads come from the caller's own tenant (the agent's, looked up on every call) and one project of it. A project
//!   of another tenant answers the same 404 as one that does not exist, and the attempt is audited as a denial. A
//!   development token never reads (`dave::caller`).
//! - Retention is bounded (1 to 90 days, default 30) and versioned. A change appends a version, and the audit log keeps who set
//!   it and when. Expiry deletes one tenant's rows older than its current policy and is audited. A sweep in the worker
//!   runs it for every enrolled tenant.
//! - A store that is down answers the OTLP client 503 with `Retry-After` and writes nothing. It never fails a deploy.
//!
//! **Not covered here (recorded in `platform/docs/architecture.md`).** The `episodes` span key is
//! `(tenant, trace_id, span_id)`, so two tenants can hold the same OTLP ids and neither can pre-empt the other. Metrics carry `tenant.id` and `project` only (`deployment.id` is not an allowed metric label).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{header, Request, Response, StatusCode};
use melt_pg::Pool;
use melt_quic::Call;
use melt_telemetry::exporter::{Delivery, Sink};
use melt_telemetry::metrics::SeriesRequest;
use melt_telemetry::model::Row;
use melt_telemetry::query::{Caller, QueryError, READ_ROLE};
use melt_telemetry::receiver::{Credential, Receiver, ReceiverConfig, Request as OtlpRequest};
use melt_telemetry::store::{metric_query, trace_query, Store};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::wire::valid_component;
use crate::worker::Config;

/// The path an OTLP exporter's base endpoint points at. The exporter appends `/v1/traces`, `/v1/logs` or `/v1/metrics`.
pub const INGEST_BASE: &str = "/v1/telemetry";
/// Largest OTLP body, after decompression, in bytes.
pub const MAX_INGEST: usize = 2 * 1024 * 1024;
/// The longest retention a tenant may set, in days: the cap of the loop collector (`melt-telemetry`
/// `MAX_RETENTION`) and of conversation retention (`platform/docs/onboarding.md`).
pub const MAX_RETENTION_DAYS: i64 = 90;
/// The window of a tenant that has set none, in days.
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
/// The shortest retention a tenant may set, in days.
pub const MIN_RETENTION_DAYS: i64 = 1;
/// Longest window a log or metric query may span, in seconds.
const MAX_WINDOW_SECS: i64 = MAX_RETENTION_DAYS * 86_400;
/// Most records one log query returns.
const MAX_LOG_RECORDS: i64 = 1000;
const MAX_BODY: usize = 8 * 1024;
/// A token starts with this, so a leaked one is recognisable.
const TOKEN_PREFIX: &str = "pft_";

/// Resource and attribute keys a caller can never set. The server writes the first four.
const RESERVED: [&str; 6] = [
    "tenant.id",
    "project",
    "deployment.id",
    "fastenv.incarnation",
    "melt.tenant",
    "melt.project",
];

/// Telemetry tables. The `episodes` schema comes from `melt_telemetry::store::EPISODES_DDL` in the seed.
pub const DDL: &[&str] = &[
    "create table if not exists telemetry_deployments (
        deployment_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        project_id uuid not null references projects (project_id) on delete cascade,
        name text not null check (name ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$'),
        created_at timestamptz not null default now(),
        unique (project_id, name)
    )",
    "create table if not exists telemetry_collectors (
        collector_id uuid primary key,
        deployment_id uuid not null references telemetry_deployments (deployment_id) on delete cascade,
        tenant_id uuid not null,
        project_id uuid not null,
        incarnation text not null,
        token_hash text not null unique,
        created_at timestamptz not null default now(),
        revoked_at timestamptz,
        unique (deployment_id, incarnation)
    )",
    "create table if not exists telemetry_retention (
        tenant_id uuid not null references tenants (tenant_id),
        version integer not null check (version >= 1),
        days integer not null check (days between 1 and 90),
        set_by uuid not null,
        set_at timestamptz not null default now(),
        primary key (tenant_id, version)
    )",
];

/// What `melt_telemetry::store::grant_sql("platform_app")` returns, spelled out so the seed is a constant. A unit
/// test keeps the two equal.
pub const EPISODES_GRANTS: &[&str] = &[
    "GRANT USAGE ON SCHEMA episodes TO \"platform_app\"",
    "GRANT SELECT, INSERT, DELETE ON episodes.spans, episodes.logs, episodes.metrics TO \"platform_app\"",
    "GRANT SELECT, INSERT, UPDATE ON episodes.analysis_cursor TO \"platform_app\"",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON episodes.error_rollups TO \"platform_app\"",
    "GRANT USAGE ON SEQUENCE episodes.logs_id_seq TO \"platform_app\"",
];

/// The ingest routes authenticate themselves with the incarnation token, not the edge's bearer.
pub fn is_open_path(path: &str) -> bool {
    matches!(
        path.strip_prefix(INGEST_BASE),
        Some("/v1/traces" | "/v1/logs" | "/v1/metrics")
    )
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn new_token() -> Result<String, Answer> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|_| dave::fail(500, "no_randomness"))?;
    Ok(format!("{TOKEN_PREFIX}{}", hex::encode(raw)))
}

// ---- Audit ----

struct Audit<'a>(Option<&'a Arc<melt_data::audit::AuditLog>>);

impl Audit<'_> {
    /// Record one entry. A lifecycle entry that cannot be written fails the request, so the act never happens
    /// without its record. A denial that cannot be written is logged.
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        action: &str,
        actor: String,
        kind: ActorKind,
        resource_type: &str,
        resource_id: &str,
        result: AuditResult,
        detail: Value,
    ) -> Result<(), Answer> {
        let Some(log) = self.0 else {
            return Err(dave::fail(503, "audit_unavailable"));
        };
        let entry = AuditEntry {
            action: action.to_string(),
            actor_id: actor,
            actor_kind: kind,
            resource_type: resource_type.to_string(),
            resource_id: resource_id.to_string(),
            result,
            justification: None,
            on_behalf_of: None,
        };
        log.record_with_detail(&entry, Some(&detail)).map_err(|e| {
            eprintln!("telemetry: audit write failed: {e}");
            dave::fail(503, "audit_unavailable")
        })
    }

    fn deny(
        &self,
        action: &str,
        actor: String,
        kind: ActorKind,
        resource_type: &str,
        resource_id: &str,
        detail: Value,
    ) {
        let _ = self.put(
            action,
            actor,
            kind,
            resource_type,
            resource_id,
            AuditResult::Denied,
            detail,
        );
    }
}

// ---- Edge handlers ----

fn caller_or_refuse(req: &Request) -> Result<String, Box<Response>> {
    let (agent, _) = dave::caller(req).map_err(|(s, c)| Box::new(dave::refuse(s, c)))?;
    Ok(agent)
}

fn project_param(req: &Request) -> Option<String> {
    req.param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
}

fn query_param(req: &Request, name: &str) -> Option<String> {
    req.head
        .uri
        .query()?
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// `POST /v1/projects/:id/deployments` (a new deployment and its first incarnation) or
/// `POST /v1/projects/:id/deployments/:dep/incarnations` (a new incarnation). Body: `{"name", "egress": ["collector"]}`.
pub async fn enroll(api: Arc<Api>, req: Request) -> Response {
    let agent = match caller_or_refuse(&req) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let Some(project) = project_param(&req) else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let deployment = match req.param("dep") {
        Some(d) if uuid_shape(d).is_some() => Some(d.to_ascii_lowercase()),
        Some(_) => return dave::refuse(StatusCode::NOT_FOUND, "not_found"),
        None => None,
    };
    let trace = dave::trace_of(&req);
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let payload = json!({
        "agent": agent,
        "project_id": project,
        "deployment_id": deployment,
        "name": doc["name"],
        "egress": doc["egress"],
    });
    dave::worker(&api, "telemetry.enroll", &payload, &trace).await
}

/// `POST /v1/projects/:id/deployments/:dep/incarnations/:inc/revoke`: revoke the collector grant of one incarnation.
pub async fn revoke(api: Arc<Api>, req: Request) -> Response {
    let agent = match caller_or_refuse(&req) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let (Some(project), Some(dep), Some(inc)) = (
        project_param(&req),
        req.param("dep").filter(|d| uuid_shape(d).is_some()),
        req.param("inc").filter(|i| valid_component(i)),
    ) else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let payload = json!({
        "agent": agent,
        "project_id": project,
        "deployment_id": dep.to_ascii_lowercase(),
        "incarnation": inc,
    });
    let trace = dave::trace_of(&req);
    dave::worker(&api, "telemetry.revoke", &payload, &trace).await
}

/// `POST /v1/telemetry/v1/{traces,logs,metrics}`: OTLP/HTTP, protobuf or JSON, optionally gzip. The bearer is an
/// incarnation token from [`enroll`].
pub async fn ingest(api: Arc<Api>, req: Request) -> Response {
    let Some(signal) = req
        .path()
        .strip_prefix(INGEST_BASE)
        .filter(|p| matches!(*p, "/v1/traces" | "/v1/logs" | "/v1/metrics"))
        .map(str::to_string)
    else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let token = req
        .header("authorization")
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim().to_string())
        .unwrap_or_default();
    let text = |name: &str| req.header(name).unwrap_or("").to_string();
    let (content_type, content_encoding) = (text("content-type"), text("content-encoding"));
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: gate the forwarded `x-telemetry-tenant` and
    // `x-telemetry-project` headers behind the `defeat-hooks` cargo feature, so the shipped edge never forwards them.
    // Read only by the defeat build (`Hook::TrustCallerTelemetryScope`). The shipped worker never looks at them.
    let (claimed_tenant, claimed_project) =
        (text("x-telemetry-tenant"), text("x-telemetry-project"));
    let trace = dave::trace_of(&req);
    let body: Bytes = match Limited::new(req.body, MAX_INGEST).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return dave::refuse(StatusCode::PAYLOAD_TOO_LARGE, "request_body_too_large"),
    };
    let payload = json!({
        "token": token,
        "path": signal,
        "content_type": content_type,
        "content_encoding": content_encoding,
        "claimed_tenant": claimed_tenant,
        "claimed_project": claimed_project,
        "body_b64": B64.encode(&body),
    });
    let answer = async {
        let mut call = api.link.start("telemetry.ingest", &trace).await.ok()?;
        call.request()
            .write_all(payload.to_string().as_bytes())
            .await
            .ok()?;
        call.finish_request().ok()?;
        let status = call.status().await.ok()?;
        let reply = call.response().read_to_end(1 << 20).await.ok()?;
        Some((status, serde_json::from_slice::<Value>(&reply).ok()?))
    }
    .await;
    let Some((status, doc)) = answer else {
        return dave::refuse(StatusCode::SERVICE_UNAVAILABLE, "worker_unavailable");
    };
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    // The receiver's own answer, byte for byte, so an OTLP client reads a partial success or a retry hint.
    let Some(raw) = doc["otlp_b64"].as_str().and_then(|b| B64.decode(b).ok()) else {
        return dave::respond(status, &doc);
    };
    let mut res = http::Response::new(melt_http::full(raw));
    *res.status_mut() = status;
    let h = res.headers_mut();
    if let Some(ct) = doc["content_type"]
        .as_str()
        .and_then(|c| header::HeaderValue::from_str(c).ok())
    {
        h.insert(header::CONTENT_TYPE, ct);
    }
    if let Some(r) = doc["retry_after"]
        .as_str()
        .and_then(|c| header::HeaderValue::from_str(c).ok())
    {
        h.insert(header::RETRY_AFTER, r);
    }
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

/// `GET /v1/projects/:id/telemetry/traces/:trace_id`
pub async fn trace(api: Arc<Api>, req: Request) -> Response {
    read(api, req, "telemetry.trace").await
}

/// `GET /v1/projects/:id/telemetry/logs?deployment=&min_severity=&since_secs=&limit=`
pub async fn logs(api: Arc<Api>, req: Request) -> Response {
    read(api, req, "telemetry.logs").await
}

/// `GET /v1/projects/:id/telemetry/metrics?name=&since_secs=`
pub async fn metrics(api: Arc<Api>, req: Request) -> Response {
    read(api, req, "telemetry.metrics").await
}

async fn read(api: Arc<Api>, req: Request, op: &str) -> Response {
    let agent = match caller_or_refuse(&req) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let Some(project) = project_param(&req) else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let payload = json!({
        "agent": agent,
        "project_id": project,
        "trace_id": req.param("trace_id"),
        "deployment": query_param(&req, "deployment"),
        "name": query_param(&req, "name"),
        "min_severity": query_param(&req, "min_severity"),
        "since_secs": query_param(&req, "since_secs"),
        "limit": query_param(&req, "limit"),
    });
    let trace = dave::trace_of(&req);
    dave::worker(&api, op, &payload, &trace).await
}

/// `GET /v1/telemetry/retention`
pub async fn retention_get(api: Arc<Api>, req: Request) -> Response {
    retention(api, req, "telemetry.retention_get").await
}

/// `POST /v1/telemetry/retention` with `{"days": 1..=90}`: append a policy version.
pub async fn retention_put(api: Arc<Api>, req: Request) -> Response {
    retention(api, req, "telemetry.retention_put").await
}

/// `POST /v1/telemetry/retention/expire`: delete the caller's telemetry older than its current policy.
pub async fn retention_expire(api: Arc<Api>, req: Request) -> Response {
    retention(api, req, "telemetry.retention_expire").await
}

async fn retention(api: Arc<Api>, req: Request, op: &str) -> Response {
    let agent = match caller_or_refuse(&req) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let trace = dave::trace_of(&req);
    let doc = if op == "telemetry.retention_put" {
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

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(4 * MAX_INGEST).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (None, _) => (503, json!({ "error": "telemetry_unavailable" })),
        (Some(_), Err(_)) => (400, json!({ "error": "bad_request" })),
        (Some(ledger), Ok(input)) => {
            let pool = ledger.pool.clone();
            let audit = config.audit.clone();
            tokio::task::spawn_blocking(move || handle(&pool, audit, &op, input))
                .await
                .unwrap_or_else(|_| dave::fail(500, "internal"))
        }
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

fn handle(
    pool: &Pool,
    audit: Option<Arc<melt_data::audit::AuditLog>>,
    op: &str,
    input: Value,
) -> Answer {
    let audit = Audit(audit.as_ref());
    let result = match op {
        "telemetry.enroll" => enroll_op(pool, &audit, &input),
        "telemetry.revoke" => revoke_op(pool, &audit, &input),
        "telemetry.ingest" => ingest_op(pool, &audit, &input),
        "telemetry.trace" | "telemetry.logs" | "telemetry.metrics" => {
            read_op(pool, &audit, op, &input)
        }
        "telemetry.retention_get" => retention_get_op(pool, &input),
        "telemetry.retention_put" => retention_put_op(pool, &audit, &input),
        "telemetry.retention_expire" => retention_expire_op(pool, &audit, &input),
        _ => Err(dave::fail(404, "unknown_operation")),
    };
    result.unwrap_or_else(|e| e)
}

fn text<'a>(input: &'a Value, key: &str) -> Result<&'a str, Answer> {
    input[key].as_str().ok_or_else(dave::not_found)
}

/// The project, when it is in `tenant` and has the `app` service on. A project of another tenant is audited as a
/// denial and answers the same 404 as one that does not exist.
fn own_project(
    c: &mut melt_pg::Connection,
    audit: &Audit,
    agent: &str,
    tenant: &str,
    project: &str,
    action: &str,
    need_app: bool,
) -> Result<(), Answer> {
    let r = c
        .query(
            "select tenant_id::text from projects where project_id = $1::uuid",
            &[Some(project)],
        )
        .map_err(dave::pg)?;
    match r.rows.first().and_then(|row| row[0].as_deref()) {
        Some(owner) if owner == tenant => {}
        Some(_) => {
            audit.deny(
                action,
                format!("agent:{agent}"),
                ActorKind::Agent,
                "project",
                project,
                json!({ "tenant_id": tenant, "reason": "project_of_another_tenant" }),
            );
            return Err(dave::not_found());
        }
        None => return Err(dave::not_found()),
    }
    if need_app && !app_enabled(c, project)? {
        return Err(dave::fail(409, "service_not_enabled"));
    }
    Ok(())
}

fn app_enabled(c: &mut melt_pg::Connection, project: &str) -> Result<bool, Answer> {
    let r = c
        .query(
            "select bool_or(enabled)::text from project_services
             where project_id = $1::uuid and service in ('app', 'deployment')",
            &[Some(project)],
        )
        .map_err(dave::pg)?;
    Ok(r.rows
        .first()
        .and_then(|row| row[0].as_deref())
        .is_some_and(|v| v == "true"))
}

fn enroll_op(pool: &Pool, audit: &Audit, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let project = text(input, "project_id")?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    own_project(
        &mut c,
        audit,
        agent,
        &tenant,
        project,
        "telemetry.collector.enroll_denied",
        true,
    )?;
    // The grant is explicit. Only `collector` is understood here, and no other egress is granted by this call.
    let egress: Vec<&str> = input["egress"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if egress.iter().any(|e| *e != "collector") {
        return Err(dave::fail(400, "unsupported_egress"));
    }
    if !egress.contains(&"collector") {
        audit.deny(
            "telemetry.collector.enroll_denied",
            format!("agent:{agent}"),
            ActorKind::Agent,
            "project",
            project,
            json!({ "tenant_id": tenant, "reason": "collector_egress_not_granted" }),
        );
        return Err(dave::fail(409, "collector_egress_not_granted"));
    }
    let deployment = match input["deployment_id"].as_str() {
        Some(dep) => {
            let r = c
                .query(
                    "select 1 from telemetry_deployments
                     where deployment_id = $1::uuid and project_id = $2::uuid and tenant_id = $3::uuid",
                    &[Some(dep), Some(project), Some(&tenant)],
                )
                .map_err(dave::pg)?;
            if r.rows.is_empty() {
                return Err(dave::not_found());
            }
            dep.to_string()
        }
        None => {
            let name = input["name"]
                .as_str()
                .filter(|n| valid_component(n))
                .ok_or_else(|| dave::fail(400, "invalid_deployment_name"))?;
            let id = uuid::Uuid::new_v4().to_string();
            let r = c
                .query(
                    "insert into telemetry_deployments (deployment_id, tenant_id, project_id, name)
                     values ($1::uuid, $2::uuid, $3::uuid, $4)
                     on conflict (project_id, name) do nothing returning deployment_id::text",
                    &[Some(&id), Some(&tenant), Some(project), Some(name)],
                )
                .map_err(dave::pg)?;
            if r.rows.is_empty() {
                return Err(dave::fail(409, "deployment_already_exists"));
            }
            id
        }
    };
    let incarnation = uuid::Uuid::new_v4().simple().to_string();
    let token = new_token()?;
    c.query(
        "insert into telemetry_collectors
            (collector_id, deployment_id, tenant_id, project_id, incarnation, token_hash)
         values (gen_random_uuid(), $1::uuid, $2::uuid, $3::uuid, $4, $5)",
        &[
            Some(&deployment),
            Some(&tenant),
            Some(project),
            Some(&incarnation),
            Some(&sha256_hex(&token)),
        ],
    )
    .map_err(dave::pg)?;
    audit.put(
        "telemetry.collector.enroll",
        format!("agent:{agent}"),
        ActorKind::Agent,
        "telemetry_deployment",
        &deployment,
        AuditResult::Allowed,
        json!({
            "tenant_id": tenant, "project_id": project, "deployment_id": deployment,
            "incarnation": incarnation, "egress": ["collector"],
        }),
    )?;
    Ok((
        201,
        json!({
            "tenant_id": tenant,
            "project_id": project,
            "deployment_id": deployment,
            "incarnation": incarnation,
            "egress": ["collector"],
            "ingest": { "base_path": INGEST_BASE, "token": token, "token_shown": "once" },
        }),
    ))
}

fn revoke_op(pool: &Pool, audit: &Audit, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let project = text(input, "project_id")?;
    let deployment = text(input, "deployment_id")?;
    let incarnation = text(input, "incarnation")?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    own_project(
        &mut c,
        audit,
        agent,
        &tenant,
        project,
        "telemetry.collector.revoke_denied",
        false,
    )?;
    let r = c
        .query(
            "update telemetry_collectors set revoked_at = coalesce(revoked_at, now())
             where deployment_id = $1::uuid and incarnation = $2 and project_id = $3::uuid and tenant_id = $4::uuid
             returning 1",
            &[Some(deployment), Some(incarnation), Some(project), Some(&tenant)],
        )
        .map_err(dave::pg)?;
    if r.rows.is_empty() {
        return Err(dave::not_found());
    }
    audit.put(
        "telemetry.collector.revoke",
        format!("agent:{agent}"),
        ActorKind::Agent,
        "telemetry_deployment",
        deployment,
        AuditResult::Allowed,
        json!({ "tenant_id": tenant, "project_id": project, "incarnation": incarnation }),
    )?;
    Ok((
        200,
        json!({ "deployment_id": deployment, "incarnation": incarnation, "revoked": true }),
    ))
}

/// Who a token names. Read from the database, never from the request.
struct Attribution {
    tenant: String,
    project: String,
    deployment: String,
    incarnation: String,
}

/// Stamps the server's attribution on every row and removes the caller's claims to it, then writes to the store.
struct Attributing {
    store: Store,
    att: Attribution,
    /// Reserved keys a caller sent with a value other than the server's.
    spoofed: Arc<Mutex<BTreeSet<String>>>,
    /// The defeat build only: take the scope from the caller's claim.
    trust_caller: bool,
}

fn is_reserved(key: &str) -> bool {
    RESERVED.contains(&key) || key.starts_with("fastenv.")
}

impl Attributing {
    fn scrub(&self, map: &mut Map<String, Value>, ours: &[(&str, &str)]) {
        let keys: Vec<String> = map.keys().filter(|k| is_reserved(k)).cloned().collect();
        for key in keys {
            let ours_value = ours.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
            let differs = map.get(&key).and_then(Value::as_str) != ours_value;
            if differs {
                self.spoofed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key.clone());
            }
            map.remove(&key);
        }
    }

    fn stamp(&self, row: &mut Row) {
        let a = &self.att;
        let ours = [
            ("tenant.id", a.tenant.as_str()),
            ("project", a.project.as_str()),
            ("deployment.id", a.deployment.as_str()),
            ("fastenv.incarnation", a.incarnation.as_str()),
        ];
        let is_metric = matches!(row, Row::Metric(_));
        let (resource, attributes) = match row {
            Row::Span(s) => (&mut s.resource, Some(&mut s.attributes)),
            Row::Log(l) => (&mut l.resource, Some(&mut l.attributes)),
            // A metric's labels hold the resource and point keys together, already cut to the allowed few.
            Row::Metric(m) => (&mut m.labels, None),
        };
        for value in std::iter::once(&mut *resource).chain(attributes) {
            if !value.is_object() {
                *value = Value::Object(Map::new());
            }
            if let (Value::Object(map), false) = (value, self.trust_caller) {
                self.scrub(map, &ours);
            }
        }
        if let Value::Object(map) = resource {
            for (key, value) in ours {
                // `deployment.id` is not an allowed metric label (`METRIC_LABELS`), so a series has none.
                if is_metric && !matches!(key, "tenant.id" | "project") {
                    continue;
                }
                if self.trust_caller && map.contains_key(key) {
                    continue;
                }
                map.insert(key.to_string(), Value::String(value.to_string()));
            }
        }
    }
}

impl Sink for Attributing {
    fn write(&self, mut rows: Vec<Row>) -> Delivery {
        for row in &mut rows {
            self.stamp(row);
        }
        match self.store.write(&rows) {
            Ok((written, rejected)) => Delivery {
                written,
                rejected,
                ..Delivery::default()
            },
            Err(e) => Delivery::failed(rows, e.to_string()),
        }
    }
}

fn ingest_op(pool: &Pool, audit: &Audit, input: &Value) -> Result<Answer, Answer> {
    let token = input["token"].as_str().unwrap_or("");
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let found = if token.is_empty() {
        None
    } else {
        c.query(
            "select tenant_id::text, project_id::text, deployment_id::text, incarnation,
                    (revoked_at is not null)::text
             from telemetry_collectors where token_hash = $1",
            &[Some(&sha256_hex(token))],
        )
        .map_err(dave::pg)?
        .rows
        .into_iter()
        .next()
    };
    let Some(row) = found else {
        audit.deny(
            "telemetry.ingest.denied",
            "collector:unknown".into(),
            ActorKind::System,
            "telemetry_ingest",
            "unknown",
            json!({ "reason": "unknown_token" }),
        );
        return Err(dave::fail(401, "unauthorized"));
    };
    let cell = |i: usize| row[i].clone().unwrap_or_default();
    let att = Attribution {
        tenant: cell(0),
        project: cell(1),
        deployment: cell(2),
        incarnation: cell(3),
    };
    let actor = format!("collector:{}:{}", att.deployment, att.incarnation);
    let deny = |reason: &str, extra: Value| {
        audit.deny(
            "telemetry.ingest.denied",
            actor.clone(),
            ActorKind::System,
            "telemetry_deployment",
            &att.deployment,
            json!({ "tenant_id": att.tenant, "project_id": att.project, "incarnation": att.incarnation,
                    "reason": reason, "detail": extra }),
        )
    };
    if cell(4) == "true" {
        deny("collector_grant_revoked", Value::Null);
        return Err(dave::fail(403, "collector_grant_revoked"));
    }
    if !app_enabled(&mut c, &att.project)? && !defeat::on(Hook::SkipServiceEnablement) {
        deny("service_not_enabled", Value::Null);
        return Err(dave::fail(403, "service_not_enabled"));
    }
    drop(c);
    let trust_caller = defeat::on(Hook::TrustCallerTelemetryScope);
    let claimed = |key: &str, enrolled: &str| {
        input[key]
            .as_str()
            .filter(|v| trust_caller && !v.is_empty())
            .unwrap_or(enrolled)
            .to_string()
    };
    let scope = Attribution {
        tenant: claimed("claimed_tenant", &att.tenant),
        project: claimed("claimed_project", &att.project),
        deployment: att.deployment.clone(),
        incarnation: att.incarnation.clone(),
    };
    let spoofed = Arc::new(Mutex::new(BTreeSet::new()));
    let sink = Attributing {
        store: Store::new(pool.clone()),
        att: scope,
        spoofed: spoofed.clone(),
        trust_caller,
    };
    // The receiver authenticates the one token the lookup already matched. It overwrites `tenant.id` with the
    // tenant the credential names.
    let mut cfg = ReceiverConfig::new(vec![Credential::new(sink.att.tenant.clone(), token)]);
    cfg.max_body_bytes = MAX_INGEST;
    cfg.workers = 1;
    let receiver = Receiver::new(sink, cfg).map_err(|e| {
        eprintln!("telemetry: receiver: {e}");
        dave::fail(500, "internal")
    })?;
    let body = B64
        .decode(input["body_b64"].as_str().unwrap_or(""))
        .map_err(|_| dave::fail(400, "bad_request"))?;
    let mut headers = vec![("authorization".to_string(), format!("Bearer {token}"))];
    for (name, key) in [
        ("content-type", "content_type"),
        ("content-encoding", "content_encoding"),
    ] {
        if let Some(v) = input[key].as_str().filter(|v| !v.is_empty()) {
            headers.push((name.to_string(), v.to_string()));
        }
    }
    let response = receiver.handle(&OtlpRequest {
        method: "POST".into(),
        path: input["path"].as_str().unwrap_or("").to_string(),
        headers,
        body,
    });
    let spoofed: Vec<String> = spoofed
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .cloned()
        .collect();
    if !spoofed.is_empty() {
        deny("reserved_attributes_overwritten", json!(spoofed));
    }
    let content_type = response
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone());
    let retry_after = response
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("retry-after"))
        .map(|(_, v)| v.clone());
    Ok((
        response.status,
        json!({
            "otlp_b64": B64.encode(&response.body),
            "content_type": content_type,
            "retry_after": retry_after,
        }),
    ))
}

fn query_error(e: QueryError) -> Answer {
    match e {
        QueryError::Forbidden(_) => dave::fail(403, "forbidden"),
        QueryError::InvalidTraceId(_) => dave::fail(400, "invalid_trace_id"),
        QueryError::InvalidQuery(p) | QueryError::Caller(p) => {
            (400, json!({ "error": "invalid_query", "problems": p }))
        }
        QueryError::Store(e) => {
            eprintln!("telemetry: store: {e}");
            dave::fail(503, "telemetry_store_unavailable")
        }
        QueryError::MalformedRow(m) => {
            eprintln!("telemetry: malformed row: {m}");
            dave::fail(500, "internal")
        }
    }
}

/// The caller of every read: bound to its tenant. Only the defeat build reads across tenants.
fn read_caller(tenant: &str) -> Caller {
    if defeat::on(Hook::TelemetryQueryAnyTenant) {
        return Caller::operator([READ_ROLE]);
    }
    Caller::tenant(tenant, [READ_ROLE])
}

fn in_project(resource: &Value, project: &str, deployment: Option<&str>) -> bool {
    resource["project"].as_str() == Some(project)
        && deployment.is_none_or(|d| resource["deployment.id"].as_str() == Some(d))
}

fn read_op(pool: &Pool, audit: &Audit, op: &str, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let project = text(input, "project_id")?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    own_project(
        &mut c,
        audit,
        agent,
        &tenant,
        project,
        "telemetry.query_denied",
        false,
    )?;
    let deployment = input["deployment"].as_str().filter(|d| !d.is_empty());
    if deployment.is_some_and(|d| uuid_shape(d).is_none()) {
        return Err(dave::fail(400, "invalid_deployment"));
    }
    let since_secs = match input["since_secs"].as_str() {
        None => 3600,
        Some(s) => s
            .parse::<i64>()
            .ok()
            .filter(|n| (1..=MAX_WINDOW_SECS).contains(n))
            .ok_or_else(|| dave::fail(400, "invalid_since_secs"))?,
    };
    let caller = read_caller(&tenant);
    match op {
        "telemetry.trace" => {
            let id = input["trace_id"].as_str().unwrap_or("");
            let mut trace = trace_query(pool.clone())
                .trace(&caller, id)
                .map_err(query_error)?;
            let project_scoped = !defeat::on(Hook::TelemetryQueryAnyTenant);
            if project_scoped {
                trace
                    .spans
                    .retain(|s| in_project(&s.resource, project, deployment));
                trace
                    .logs
                    .retain(|l| in_project(&l.resource, project, deployment));
            }
            if trace.is_empty() {
                return Err(dave::not_found());
            }
            Ok((200, trace.to_json()))
        }
        "telemetry.metrics" => {
            let name = input["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .ok_or_else(|| dave::fail(400, "name_required"))?;
            let now = now_nanos();
            let req = SeriesRequest {
                name: name.to_string(),
                labels: vec![("project".into(), project.to_string())],
                from_unix_nano: now.saturating_sub(since_secs.saturating_mul(1_000_000_000)),
                to_unix_nano: now,
            };
            let result = metric_query(pool.clone())
                .series(&caller, &req)
                .map_err(query_error)?;
            Ok((
                200,
                json!({
                    "truncated": result.truncated,
                    "series": result.series.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
                }),
            ))
        }
        _ => {
            let min_severity = match input["min_severity"].as_str() {
                None => 1,
                Some(s) => s
                    .parse::<i64>()
                    .ok()
                    .filter(|n| (1..=24).contains(n))
                    .ok_or_else(|| dave::fail(400, "invalid_min_severity"))?,
            };
            let limit = match input["limit"].as_str() {
                None => 100,
                Some(s) => s
                    .parse::<i64>()
                    .ok()
                    .filter(|n| (1..=MAX_LOG_RECORDS).contains(n))
                    .ok_or_else(|| dave::fail(400, "invalid_limit"))?,
            };
            let from = now_nanos().saturating_sub(since_secs.saturating_mul(1_000_000_000));
            // `episodes.logs` has no reader for a project's records in `anomaly`, so this is the one query written here.
            // It keeps the tenant column and the project in the WHERE clause, and it is bounded.
            let rows = c
                .query(
                    "select time_unix_nano::text, severity_number::text, severity_text, body, trace_id, span_id,
                            attributes::text, resource::text
                     from episodes.logs
                     where tenant = $1 and resource->>'project' = $2
                       and ($3::text is null or resource->>'deployment.id' = $3::text)
                       and severity_number >= $4::smallint and time_unix_nano >= $5::bigint
                     order by time_unix_nano desc, id desc limit $6::bigint",
                    &[
                        Some(&tenant),
                        Some(project),
                        deployment,
                        Some(&min_severity.to_string()),
                        Some(&from.to_string()),
                        Some(&(limit + 1).to_string()),
                    ],
                )
                .map_err(dave::pg)?
                .rows;
            let truncated = rows.len() as i64 > limit;
            let records: Vec<Value> = rows
                .iter()
                .take(limit as usize)
                .map(|r| {
                    let cell = |i: usize| r[i].clone();
                    let json_cell = |i: usize| {
                        r[i].as_deref()
                            .and_then(|t| serde_json::from_str::<Value>(t).ok())
                            .unwrap_or(Value::Null)
                    };
                    json!({
                        "time_unix_nano": cell(0).and_then(|t| t.parse::<i64>().ok()),
                        "severity_number": cell(1).and_then(|t| t.parse::<i64>().ok()),
                        "severity_text": cell(2),
                        "body": cell(3),
                        "trace_id": cell(4),
                        "span_id": cell(5),
                        "attributes": json_cell(6),
                        "resource": json_cell(7),
                    })
                })
                .collect();
            Ok((200, json!({ "truncated": truncated, "logs": records })))
        }
    }
}

// ---- Retention ----

struct Policy {
    version: i64,
    days: i64,
}

fn current_policy(c: &mut melt_pg::Connection, tenant: &str) -> Result<Policy, Answer> {
    let r = c
        .query(
            "select version::text, days::text from telemetry_retention
             where tenant_id = $1::uuid order by version desc limit 1",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?;
    Ok(match r.rows.first() {
        Some(row) => Policy {
            version: row[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
            days: row[1]
                .as_deref()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_RETENTION_DAYS),
        },
        None => Policy {
            version: 0,
            days: DEFAULT_RETENTION_DAYS,
        },
    })
}

fn retention_get_op(pool: &Pool, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    let current = current_policy(&mut c, &tenant)?;
    let history = c
        .query(
            "select version::text, days::text, set_by::text, set_at::text from telemetry_retention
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
            "bounds": { "min_days": MIN_RETENTION_DAYS, "max_days": MAX_RETENTION_DAYS },
            "history": history,
        }),
    ))
}

fn retention_put_op(pool: &Pool, audit: &Audit, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let days = input["days"]
        .as_i64()
        .filter(|d| (MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(d))
        .ok_or_else(|| {
            (
                400,
                json!({ "error": "retention_out_of_bounds",
                        "bounds": { "min_days": MIN_RETENTION_DAYS, "max_days": MAX_RETENTION_DAYS } }),
            )
        })?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    let inserted = c
        .query(
            "insert into telemetry_retention (tenant_id, version, days, set_by)
             select $1::uuid, coalesce(max(version), 0) + 1, $2::int, $3::uuid
             from telemetry_retention where tenant_id = $1::uuid
             on conflict (tenant_id, version) do nothing returning version::text",
            &[Some(&tenant), Some(&days.to_string()), Some(agent)],
        )
        .map_err(dave::pg)?;
    let Some(version) = inserted.rows.first().and_then(|r| r[0].clone()) else {
        return Err(dave::fail(409, "retention_changed_retry"));
    };
    audit.put(
        "telemetry.retention.set",
        format!("agent:{agent}"),
        ActorKind::Agent,
        "tenant",
        &tenant,
        AuditResult::Allowed,
        json!({ "tenant_id": tenant, "version": version, "days": days }),
    )?;
    Ok((
        200,
        json!({ "version": version.parse::<i64>().unwrap_or(0), "days": days }),
    ))
}

/// Delete `tenant`'s telemetry older than its current policy and record it. `actor` is who asked.
fn expire(
    pool: &Pool,
    audit: &Audit,
    tenant: &str,
    actor: (String, ActorKind),
    record_empty: bool,
) -> Result<Answer, Answer> {
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let policy = current_policy(&mut c, tenant)?;
    drop(c);
    let cutoff = now_nanos().saturating_sub(policy.days.saturating_mul(86_400 * 1_000_000_000));
    let written = Store::new(pool.clone())
        .prune_tenant_before(tenant, cutoff)
        .map_err(|e| {
            eprintln!("telemetry: expire: {e}");
            dave::fail(503, "telemetry_store_unavailable")
        })?;
    let removed =
        json!({ "spans": written.spans, "logs": written.logs, "metrics": written.metrics });
    if record_empty || written.spans + written.logs + written.metrics > 0 {
        audit.put(
            "telemetry.retention.expire",
            actor.0,
            actor.1,
            "tenant",
            tenant,
            AuditResult::Allowed,
            json!({ "tenant_id": tenant, "version": policy.version, "days": policy.days,
                    "cutoff_unix_nano": cutoff, "removed": removed }),
        )?;
    }
    Ok((
        200,
        json!({ "version": policy.version, "days": policy.days,
                "cutoff_unix_nano": cutoff, "removed": removed }),
    ))
}

fn retention_expire_op(pool: &Pool, audit: &Audit, input: &Value) -> Result<Answer, Answer> {
    let agent = text(input, "agent")?;
    let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
    let tenant = dave::tenant(&mut c, agent)?;
    drop(c);
    expire(
        pool,
        audit,
        &tenant,
        (format!("agent:{agent}"), ActorKind::Agent),
        true,
    )
}

/// Expire every enrolled tenant once.
pub fn sweep_once(pool: &Pool, audit: &Arc<melt_data::audit::AuditLog>) {
    let audit = Audit(Some(audit));
    let tenants: Vec<String> = match pool.get(Duration::from_secs(5)).and_then(|mut c| {
        c.query(
            "select distinct tenant_id::text from telemetry_deployments",
            &[],
        )
    }) {
        Ok(r) => r.rows.into_iter().filter_map(|r| r[0].clone()).collect(),
        Err(e) => {
            eprintln!("telemetry: retention sweep: {e}");
            return;
        }
    };
    for tenant in tenants {
        if let Err((status, doc)) = expire(
            pool,
            &audit,
            &tenant,
            ("system:platform-retention".into(), ActorKind::System),
            false,
        ) {
            eprintln!("telemetry: retention sweep for {tenant}: {status} {doc}");
        }
    }
}

/// How often the worker's retention sweep runs, from `PLATFORM_TELEMETRY_RETENTION_SWEEP_SECS` (default 3600).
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

pub const SWEEP_ENV: &str = "PLATFORM_TELEMETRY_RETENTION_SWEEP_SECS";

/// Run [`sweep_once`] every `every`, for as long as the worker lives.
pub fn spawn_sweep(pool: Pool, audit: Arc<melt_data::audit::AuditLog>, every: Duration) {
    std::thread::spawn(move || loop {
        std::thread::sleep(every);
        sweep_once(&pool, &audit);
    });
}

/// Enrolls and revokes the incarnations of deployed customer services (`deploy_executor/live.rs`). It is Platform's
/// own act, not an agent's: the grant is the `collector` egress the manifest declared and the operator's policy
/// offered. The audit entry names the system actor.
pub struct DeployEnroller {
    pub pool: Pool,
    pub audit: Arc<melt_data::audit::AuditLog>,
}

const DEPLOY_ACTOR: &str = "system:deploy-executor";

impl crate::deploy_executor::TelemetryEnroller for DeployEnroller {
    fn enroll(
        &self,
        tenant: &str,
        project: &str,
        deployment: &str,
        incarnation: &str,
        token_sha256: &str,
    ) -> Result<(), String> {
        if !valid_component(deployment) {
            return Err("invalid_deployment_name".into());
        }
        let mut c = self
            .pool
            .get(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let id = uuid::Uuid::new_v4().to_string();
        c.query(
            "insert into telemetry_deployments (deployment_id, tenant_id, project_id, name)
             values ($1::uuid, $2::uuid, $3::uuid, $4)
             on conflict (project_id, name) do nothing",
            &[Some(&id), Some(tenant), Some(project), Some(deployment)],
        )
        .map_err(|e| e.to_string())?;
        let r = c
            .query(
                "select deployment_id::text from telemetry_deployments
                 where project_id = $1::uuid and tenant_id = $2::uuid and name = $3",
                &[Some(project), Some(tenant), Some(deployment)],
            )
            .map_err(|e| e.to_string())?;
        let dep = r
            .rows
            .first()
            .and_then(|row| row[0].clone())
            .ok_or("telemetry deployment missing")?;
        c.query(
            "insert into telemetry_collectors
                (collector_id, deployment_id, tenant_id, project_id, incarnation, token_hash)
             values (gen_random_uuid(), $1::uuid, $2::uuid, $3::uuid, $4, $5)
             on conflict (deployment_id, incarnation) do update set token_hash = excluded.token_hash",
            &[
                Some(&dep),
                Some(tenant),
                Some(project),
                Some(incarnation),
                Some(token_sha256),
            ],
        )
        .map_err(|e| e.to_string())?;
        Audit(Some(&self.audit))
            .put(
                "telemetry.collector.enroll",
                DEPLOY_ACTOR.into(),
                ActorKind::System,
                "telemetry_deployment",
                &dep,
                AuditResult::Allowed,
                json!({
                    "tenant_id": tenant, "project_id": project, "deployment_id": dep,
                    "incarnation": incarnation, "egress": ["collector"], "by": "deploy_executor",
                }),
            )
            .map_err(|(_, doc)| doc.to_string())
    }

    fn revoke(
        &self,
        tenant: &str,
        project: &str,
        deployment: &str,
        incarnation: &str,
    ) -> Result<(), String> {
        let mut c = self
            .pool
            .get(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let r = c
            .query(
                "update telemetry_collectors set revoked_at = coalesce(revoked_at, now())
                 where incarnation = $1 and project_id = $2::uuid and tenant_id = $3::uuid
                   and deployment_id in (select deployment_id from telemetry_deployments
                                         where project_id = $2::uuid and name = $4)
                 returning deployment_id::text",
                &[
                    Some(incarnation),
                    Some(project),
                    Some(tenant),
                    Some(deployment),
                ],
            )
            .map_err(|e| e.to_string())?;
        if let Some(dep) = r.rows.first().and_then(|row| row[0].clone()) {
            Audit(Some(&self.audit))
                .put(
                    "telemetry.collector.revoke",
                    DEPLOY_ACTOR.into(),
                    ActorKind::System,
                    "telemetry_deployment",
                    &dep,
                    AuditResult::Allowed,
                    json!({ "tenant_id": tenant, "project_id": project, "incarnation": incarnation }),
                )
                .map_err(|(_, doc)| doc.to_string())?;
        }
        Ok(())
    }

    fn project_exists(&self, tenant: &str, project: &str) -> Result<bool, String> {
        let mut c = self
            .pool
            .get(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let r = c
            .query(
                "select 1 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(project), Some(tenant)],
            )
            .map_err(|e| e.to_string())?;
        Ok(!r.rows.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seed_grants_match_the_stores_own() {
        let theirs = melt_telemetry::store::grant_sql("platform_app").unwrap();
        assert_eq!(EPISODES_GRANTS.to_vec(), theirs);
    }

    #[test]
    fn only_the_three_signal_paths_are_open() {
        assert!(is_open_path("/v1/telemetry/v1/traces"));
        assert!(is_open_path("/v1/telemetry/v1/logs"));
        assert!(is_open_path("/v1/telemetry/v1/metrics"));
        assert!(!is_open_path("/v1/telemetry/retention"));
        assert!(!is_open_path("/v1/telemetry/v1/other"));
        assert!(!is_open_path("/v1/projects/x/telemetry/logs"));
    }

    #[test]
    fn a_token_is_stored_only_as_a_hash() {
        let t = new_token().unwrap();
        assert!(t.starts_with(TOKEN_PREFIX) && t.len() == TOKEN_PREFIX.len() + 64);
        assert_ne!(sha256_hex(&t), t);
        assert_ne!(new_token().unwrap(), t);
    }

    fn sink(trust_caller: bool) -> (Attributing, Arc<Mutex<BTreeSet<String>>>) {
        let spoofed = Arc::new(Mutex::new(BTreeSet::new()));
        let pool = Pool::new(
            melt_pg::ConnectOptions {
                host: "127.0.0.1".into(),
                port: 1,
                user: "x".into(),
                password: melt_core::Redacted::new("x".into()),
                database: "x".into(),
                timeout: Some(Duration::from_millis(10)),
                statement_timeout: None,
            },
            1,
        );
        (
            Attributing {
                store: Store::new(pool),
                att: Attribution {
                    tenant: "t-real".into(),
                    project: "p-real".into(),
                    deployment: "d-real".into(),
                    incarnation: "i-real".into(),
                },
                spoofed: spoofed.clone(),
                trust_caller,
            },
            spoofed,
        )
    }

    fn span(resource: Value, attributes: Value) -> Row {
        Row::Span(melt_telemetry::model::SpanRow {
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
            parent_span_id: None,
            name: "x.y".into(),
            kind: 1,
            start_unix_nano: 1,
            end_unix_nano: 2,
            status_code: 0,
            status_message: None,
            attributes,
            resource,
            events: json!([]),
        })
    }

    #[test]
    fn a_caller_cannot_set_the_attribution() {
        let (sink, spoofed) = sink(false);
        let mut row = span(
            json!({ "tenant.id": "t-real", "project": "p-other", "deployment.id": "d-other",
                    "fastenv.incarnation": "i-other", "service.name": "shop" }),
            json!({ "melt.tenant": "t-other", "fastenv.principal": "root", "http.route": "/x" }),
        );
        sink.stamp(&mut row);
        let Row::Span(s) = row else { unreachable!() };
        assert_eq!(s.resource["project"], "p-real");
        assert_eq!(s.resource["deployment.id"], "d-real");
        assert_eq!(s.resource["fastenv.incarnation"], "i-real");
        assert_eq!(s.resource["tenant.id"], "t-real");
        assert_eq!(s.resource["service.name"], "shop");
        assert!(s.attributes.get("melt.tenant").is_none());
        assert!(s.attributes.get("fastenv.principal").is_none());
        assert_eq!(s.attributes["http.route"], "/x");
        let spoofed = spoofed.lock().unwrap().clone();
        assert!(spoofed.contains("project") && spoofed.contains("fastenv.principal"));
        assert!(spoofed.contains("melt.tenant") && !spoofed.contains("tenant.id"));
    }

    #[test]
    fn a_metric_carries_the_project_and_no_deployment_label() {
        let (sink, _) = sink(false);
        let mut row = Row::Metric(melt_telemetry::model::MetricRow {
            name: "m.x".into(),
            unit: "1".into(),
            kind: melt_telemetry::model::MetricKind::Gauge,
            monotonic: false,
            temporality: 0,
            start_unix_nano: 1,
            time_unix_nano: 2,
            value: 1.0,
            histogram: Value::Null,
            labels: json!({ "project": "p-other", "tenant.id": "t-real" }),
            exemplars: vec![],
        });
        sink.stamp(&mut row);
        let Row::Metric(m) = row else { unreachable!() };
        assert_eq!(m.labels["project"], "p-real");
        assert!(m.labels.get("deployment.id").is_none());
    }
}
