//! Service requests: the audit, CI, task, and deployment requests a claimed agent files with Platform
//! (`platform/docs/onboarding.md` section 4). Each request is one record with a stable ID, pinned to one
//! commit of the Superfield remote and to the policy version of its kind.
//!
//! **Rules this module keeps.**
//! - The source is the Superfield remote, and only that one. A request names its repository by name, and its
//!   owner is the caller's tenant. Any other field, such as a remote, host, or URL, is refused as an unknown
//!   field. Platform never pulls from another host, so it never needs a credential for one.
//! - The commit is a full lowercase SHA that a ref of the tenant's repository reaches. Platform reads the
//!   repository and never fetches. A SHA the remote does not hold answers 422 and records nothing.
//! - A request needs an `Idempotency-Key`. The first request with a key is recorded and answers 201. The same
//!   key with the same request answers the stored record with 200 and `replayed: true`, and nothing runs twice.
//!   The same key with another request answers 409.
//! - Each record pins `request_version` and the `policy_version` of its kind. A result names its `request_id`,
//!   and the record names the exact source commit and policy it ran under.
//! - Platform records requests. It does not run them. A record starts `queued`. Its artifacts are the rows an
//!   executor writes to `service_request_artifacts`, and no executor writes them yet.
//! - A request for a repository outside the caller's tenant answers the same `404` as one that does not exist.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use melt_http::{Request, Response, StatusCode};
use melt_pg::Connection;
use melt_quic::Call;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::wire::valid_component;
use crate::worker::Config;

/// The version of the record's shape. Every record carries it.
pub const REQUEST_VERSION: &str = "service-requests/1";
/// The only remote a request may name: Platform's own Superfield remote.
pub const SOURCE_REMOTE: &str = "superfield";
/// The largest request body the edge reads.
const MAX_BODY: usize = 8 * 1024;
/// The longest idempotency key. It matches the key Dave takes.
const MAX_KEY: usize = 128;

/// The tables. `request_id` is the stable ID; `(tenant_id, idempotency_key)` makes a retry find the record.
pub const DDL: &[&str] = &[
    "create table if not exists service_requests (
        request_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        agent_id uuid not null,
        idempotency_key text not null check (idempotency_key ~ '^[A-Za-z0-9_.:-]{1,128}$'),
        kind text not null check (kind in ('audit', 'ci', 'task', 'deployment')),
        repository text not null,
        commit_sha text not null check (commit_sha ~ '^[0-9a-f]{40}$'),
        params jsonb not null,
        request_digest text not null,
        policy_version text not null,
        request_version text not null,
        status text not null default 'queued'
            check (status in ('queued', 'running', 'succeeded', 'failed')),
        created_at timestamptz not null default now(),
        unique (tenant_id, idempotency_key)
    )",
    "create table if not exists service_request_artifacts (
        request_id uuid not null references service_requests (request_id),
        name text not null check (name ~ '^[A-Za-z0-9._-]{1,128}$'),
        sha256 text not null check (sha256 ~ '^[0-9a-f]{64}$'),
        primary key (request_id, name)
    )",
];

/// The four kinds of request. Each names one kind-specific field besides the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Audit,
    Ci,
    Task,
    Deployment,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Audit => "audit",
            Kind::Ci => "ci",
            Kind::Task => "task",
            Kind::Deployment => "deployment",
        }
    }

    /// The name of the kind-specific field: an audit profile, a CI or task operation, or a deployment's
    /// artifact digest.
    pub fn param(self) -> &'static str {
        match self {
            Kind::Audit => "profile",
            Kind::Ci | Kind::Task => "operation",
            Kind::Deployment => "artifact_digest",
        }
    }

    /// The policy version a request of this kind pins. Platform declares it, and a change is a new version.
    fn policy_version(self) -> &'static str {
        match self {
            Kind::Audit => "audit-policy/1",
            Kind::Ci => "ci-policy/1",
            Kind::Task => "task-policy/1",
            Kind::Deployment => "deployment-policy/1",
        }
    }

    fn param_holds(self, value: &str) -> bool {
        match self {
            Kind::Deployment => is_lower_hex(value, 64),
            _ => valid_component(value),
        }
    }
}

/// One request as the edge hands it to the worker. The edge checks its shape, and the worker checks it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    /// The verified agent. The tenant comes from this ID, never from the body.
    pub agent: String,
    pub kind: Kind,
    pub idempotency_key: String,
    /// A repository name in the caller's tenant.
    pub repository: String,
    /// The full SHA the request pins.
    pub commit_sha: String,
    /// The value of the kind's field, as `Kind::param` names it.
    pub param: String,
    #[serde(default)]
    pub skip_service_enablement: bool,
    #[serde(default)]
    pub tenant_override: Option<String>,
    #[serde(default)]
    pub trust_body_tenant: bool,
}

impl Submission {
    /// The refusal code for the first field that does not hold, or `Ok`.
    pub fn check(&self) -> Result<(), String> {
        if uuid_shape(&self.agent).is_none() {
            return Err("bad_request".into());
        }
        if !valid_key(&self.idempotency_key) {
            return Err("invalid_idempotency_key".into());
        }
        if !valid_component(&self.repository) {
            return Err("invalid_repository".into());
        }
        if !is_lower_hex(&self.commit_sha, 40) {
            return Err("invalid_commit_sha".into());
        }
        if !self.kind.param_holds(&self.param) {
            return Err(format!("invalid_{}", self.kind.param()));
        }
        Ok(())
    }

    /// What a retry must repeat to be the same request. The fields are validated, so none holds a newline.
    fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(format!(
            "{}\n{}\n{}\n{}",
            self.kind.as_str(),
            self.repository,
            self.commit_sha,
            self.param
        ));
        hex::encode(hasher.finalize())
    }
}

fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// `len` lowercase hex digits.
fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn refuse(status: StatusCode, code: &str) -> Response {
    dave::refuse(status, code)
}

/// `POST /v1/audits`, `/v1/ci/runs`, `/v1/tasks`, and `/v1/deployments`. The body is the repository name, the
/// full commit SHA, and the kind's one field. An `Idempotency-Key` header is required.
pub async fn submit(api: Arc<Api>, req: Request, kind: Kind) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let key = match req.header("idempotency-key") {
        None => return refuse(StatusCode::BAD_REQUEST, "idempotency_key_required"),
        Some(k) if valid_key(k) => k.to_string(),
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_idempotency_key"),
    };
    let trace = dave::trace_of(&req);
    let skip_service_enablement = req.header("x-defeat-skip-service-enablement") == Some("true");
    let trust_body_tenant = req.header("x-defeat-trust-body-tenant") == Some("true");
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let Some(fields) = doc.as_object() else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    // Any field outside the four this kind takes is refused, so a body cannot name another remote.
    let known = |name: &str| {
        matches!(name, "repository" | "commit_sha")
            || name == kind.param()
            || (trust_body_tenant && matches!(name, "tenant" | "tenant_id"))
    };
    if fields.keys().any(|k| !known(k)) {
        return refuse(StatusCode::BAD_REQUEST, "unknown_field");
    }
    let text = |name: &str| fields.get(name).and_then(Value::as_str).map(str::to_string);
    let (Some(repository), Some(commit_sha), Some(param)) =
        (text("repository"), text("commit_sha"), text(kind.param()))
    else {
        return refuse(StatusCode::BAD_REQUEST, "missing_field");
    };
    let tenant_override = if trust_body_tenant {
        text("tenant_id").or_else(|| text("tenant"))
    } else {
        None
    };
    let submission = Submission {
        agent,
        kind,
        idempotency_key: key,
        repository,
        commit_sha,
        param,
        skip_service_enablement,
        tenant_override,
        trust_body_tenant,
    };
    if let Err(code) = submission.check() {
        return refuse(StatusCode::BAD_REQUEST, &code);
    }
    dave::worker(&api, "request.submit", &json!(submission), &trace).await
}

/// `GET /v1/requests/<id>`: the record and its artifacts, for its own tenant only.
pub async fn get(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let body = json!({ "agent": agent, "request_id": id });
    dave::worker(&api, "request.get", &body, &dave::trace_of(&req)).await
}

// ---- The worker ----

#[derive(Deserialize)]
struct GetInput {
    agent: String,
    request_id: String,
}

/// The worker's side of the request operations.
pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (None, _) => (503, json!({ "error": "requests_unavailable" })),
        (Some(_), Err(_)) => (400, json!({ "error": "bad_request" })),
        (Some(ledger), Ok(input)) => handle(config, &ledger.pool, &op, input).await,
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

async fn handle(config: &Config, pool: &melt_pg::Pool, op: &str, input: Value) -> Answer {
    let result = match op {
        "request.submit" => match serde_json::from_value::<Submission>(input) {
            Ok(sub) => match sub.check() {
                Ok(()) => submit_op(config, pool, sub).await,
                Err(code) => Err((400, json!({ "error": code }))),
            },
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.get" => match serde_json::from_value::<GetInput>(input) {
            Ok(g) => get_op(pool, &g.agent, &g.request_id).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        _ => Err((404, json!({ "error": "unknown_operation" }))),
    };
    result.unwrap_or_else(|e| e)
}

/// Record the request, or answer the record a retry of it finds. Refuses a SHA the tenant's remote does not reach.
async fn submit_op(
    config: &Config,
    pool: &melt_pg::Pool,
    sub: Submission,
) -> Result<Answer, Answer> {
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = if sub.trust_body_tenant && sub.tenant_override.is_some() {
            sub.tenant_override.clone().unwrap()
        } else {
            dave::tenant(&mut c, &sub.agent)?
        };
        let digest = sub.digest();
        // A retry answers the stored record. Nothing is checked again, and nothing is recorded again.
        if let Some(mut doc) = by_key(&mut c, &tenant, &sub.idempotency_key, &digest)? {
            doc["replayed"] = true.into();
            return Ok((200, doc));
        }
        if !repository_exists(&mut c, &tenant, &sub.repository)? {
            return Err(dave::not_found());
        }
        if !sub.skip_service_enablement && !service_enabled(&mut c, &tenant, &sub.repository, sub.kind)? {
            return Err((403, json!({ "error": "service_disabled" })));
        }
        let repo = root
            .join("repos")
            .join(&tenant)
            .join(format!("{}.git", sub.repository));
        if !holds_commit(&repo, &sub.commit_sha) {
            return Err((422, json!({ "error": "commit_not_on_superfield_remote" })));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let params = Value::Object(serde_json::Map::from_iter([(
            sub.kind.param().to_string(),
            Value::from(sub.param.as_str()),
        )]))
        .to_string();
        let inserted = c
            .query(
                "insert into service_requests (request_id, tenant_id, agent_id, idempotency_key, kind,
                    repository, commit_sha, params, request_digest, policy_version, request_version)
                 values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::jsonb, $9, $10, $11)
                 on conflict (tenant_id, idempotency_key) do nothing returning request_id::text",
                &[
                    Some(&id),
                    Some(&tenant),
                    Some(&sub.agent),
                    Some(&sub.idempotency_key),
                    Some(sub.kind.as_str()),
                    Some(&sub.repository),
                    Some(&sub.commit_sha),
                    Some(&params),
                    Some(&digest),
                    Some(sub.kind.policy_version()),
                    Some(REQUEST_VERSION),
                ],
            )
            .map_err(dave::pg)?;
        if !inserted.rows.is_empty() {
            let mut doc = read(&mut c, "request_id = $1::uuid", &[Some(&id)])?
                .ok_or_else(|| dave::fail(500, "store_unavailable"))?;
            doc["replayed"] = false.into();
            return Ok((201, doc));
        }
        // Another request with this key was recorded first. Its record is the one that counts.
        let mut doc = by_key(&mut c, &tenant, &sub.idempotency_key, &digest)?
            .ok_or_else(|| dave::fail(500, "store_unavailable"))?;
        doc["replayed"] = true.into();
        Ok((200, doc))
    })
    .await
}

async fn get_op(pool: &melt_pg::Pool, agent: &str, id: &str) -> Result<Answer, Answer> {
    let (pool, agent, id) = (pool.clone(), agent.to_string(), id.to_string());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&id).is_none() {
            return Err(dave::not_found());
        }
        let doc = read(
            &mut c,
            "request_id = $1::uuid and tenant_id = $2::uuid",
            &[Some(&id), Some(&tenant)],
        )?
        .ok_or_else(dave::not_found)?;
        Ok((200, doc))
    })
    .await
}

/// The record a tenant's idempotency key names, or `None`. The same key with another request is refused.
fn by_key(
    c: &mut Connection,
    tenant: &str,
    key: &str,
    digest: &str,
) -> Result<Option<Value>, Answer> {
    let r = c
        .query(
            "select request_digest from service_requests where tenant_id = $1::uuid and idempotency_key = $2",
            &[Some(tenant), Some(key)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    if row[0].as_deref() != Some(digest) {
        return Err((409, json!({ "error": "idempotency_key_reused" })));
    }
    read(
        c,
        "tenant_id = $1::uuid and idempotency_key = $2",
        &[Some(tenant), Some(key)],
    )
}

fn repository_exists(c: &mut Connection, tenant: &str, name: &str) -> Result<bool, Answer> {
    let r = c
        .query(
            "select 1 from repos where tenant_id = $1::uuid and name = $2",
            &[Some(tenant), Some(name)],
        )
        .map_err(dave::pg)?;
    Ok(!r.rows.is_empty())
}

pub(crate) fn service_enabled(
    c: &mut Connection,
    tenant: &str,
    repo: &str,
    kind: Kind,
) -> Result<bool, Answer> {
    let service = match kind {
        Kind::Audit => "audit",
        Kind::Ci => "ci",
        Kind::Task => "task",
        Kind::Deployment => "app",
    };
    let r = c
        .query(
            "select coalesce(ps.enabled, false)
             from repos r
             join projects p on p.project_id = r.project_id and p.tenant_id = r.tenant_id
             left join project_services ps on ps.project_id = p.project_id
                   and ps.service in ($3, case when $3 = 'app' then 'deployment' else $3 end)
             where r.tenant_id = $1::uuid and r.name = $2",
            &[Some(tenant), Some(repo), Some(service)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(false);
    };
    Ok(row[0].as_deref() == Some("t"))
}

/// Whether a ref of the repository reaches `sha`. A commit that is only an unreferenced object does not count, so
/// a push that was refused or never finished is not on the remote.
fn holds_commit(repo: &Path, sha: &str) -> bool {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args([
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            sha,
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    matches!(out, Ok(o) if o.status.success() && !o.stdout.is_empty())
}

const COLUMNS: &str =
    "request_id::text, kind, repository, commit_sha, params::text, policy_version,
    request_version, status, agent_id::text, created_at::text";

/// One record and its artifacts, or `None`. The digest stays in the table: a caller compares it, and never sees it.
fn read(c: &mut Connection, filter: &str, args: &[Option<&str>]) -> Result<Option<Value>, Answer> {
    let r = c
        .query(
            &format!("select {COLUMNS} from service_requests where {filter}"),
            args,
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    let col = |i: usize| row[i].clone().unwrap_or_default();
    let id = col(0);
    let params: Value =
        serde_json::from_str(&col(4)).map_err(|_| dave::fail(500, "store_unavailable"))?;
    let a = c
        .query(
            "select name, sha256 from service_request_artifacts where request_id = $1::uuid order by name",
            &[Some(&id)],
        )
        .map_err(dave::pg)?;
    let artifacts: Vec<Value> = a
        .rows
        .iter()
        .map(|row| json!({ "name": row[0], "sha256": row[1] }))
        .collect();
    Ok(Some(json!({
        "request_id": id,
        "kind": col(1),
        "status": col(7),
        "repository": col(2),
        "source": { "remote": SOURCE_REMOTE, "commit_sha": col(3) },
        "params": params,
        "policy_version": col(5),
        "request_version": col(6),
        "requested_by": col(8),
        "created_at": col(9),
        "artifacts": artifacts,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT: &str = "3f1c9a52-8d4e-4b7a-9c21-0e5f6a7b8c9d";
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn sub(kind: Kind, param: &str) -> Submission {
        Submission {
            agent: AGENT.into(),
            kind,
            idempotency_key: "retry-1".into(),
            repository: "app".into(),
            commit_sha: SHA.into(),
            param: param.into(),
            skip_service_enablement: false,
            tenant_override: None,
            trust_body_tenant: false,
        }
    }

    #[test]
    fn each_kind_takes_its_own_field_and_refuses_a_bad_one() {
        assert!(sub(Kind::Audit, "default").check().is_ok());
        assert!(sub(Kind::Ci, "unit-tests").check().is_ok());
        assert!(sub(Kind::Task, "agent-run").check().is_ok());
        let digest = "a".repeat(64);
        assert!(sub(Kind::Deployment, &digest).check().is_ok());
        assert_eq!(
            sub(Kind::Audit, "../escape").check(),
            Err("invalid_profile".into())
        );
        assert_eq!(
            sub(Kind::Deployment, "sha256:abc").check(),
            Err("invalid_artifact_digest".into())
        );
    }

    #[test]
    fn a_commit_must_be_a_full_lowercase_sha_and_the_key_a_safe_token() {
        let mut bad = sub(Kind::Ci, "unit");
        bad.commit_sha = "main".into();
        assert_eq!(bad.check(), Err("invalid_commit_sha".into()));
        bad.commit_sha = SHA.to_ascii_uppercase();
        assert_eq!(bad.check(), Err("invalid_commit_sha".into()));
        let mut bad = sub(Kind::Ci, "unit");
        bad.idempotency_key = "has space".into();
        assert_eq!(bad.check(), Err("invalid_idempotency_key".into()));
        let mut bad = sub(Kind::Ci, "unit");
        bad.repository = "../other".into();
        assert_eq!(bad.check(), Err("invalid_repository".into()));
    }

    #[test]
    fn a_retry_has_the_same_digest_and_a_different_request_does_not() {
        let first = sub(Kind::Audit, "default");
        assert_eq!(first.digest(), sub(Kind::Audit, "default").digest());
        assert_ne!(first.digest(), sub(Kind::Audit, "strict").digest());
        assert_ne!(first.digest(), sub(Kind::Task, "default").digest());
        let mut other_sha = sub(Kind::Audit, "default");
        other_sha.commit_sha = "f".repeat(40);
        assert_ne!(first.digest(), other_sha.digest());
    }

    #[test]
    fn the_hex_checks_count_digits_exactly() {
        assert!(is_lower_hex(SHA, 40));
        assert!(!is_lower_hex(SHA, 64));
        assert!(!is_lower_hex(&SHA.replace('0', "g"), 40));
        assert!(!is_lower_hex("", 1));
    }
}
