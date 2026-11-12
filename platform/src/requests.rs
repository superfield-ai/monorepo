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
//! - Bounded content-verified result and artifact publication and retrieval are scoped to
//!   tenant/project/request/incarnation. Publication is durable and retries cannot attach another run output.
//! - Logs and results observe documented versioned retention (`artifact-retention/1`) with auditable
//!   deletion, safe cleanup, and explicit unavailable vs expired outcomes.
//! - Raw secrets and host paths are scrubbed and never returned in logs or metadata.
//! - A request for a repository outside the caller's tenant answers the same `404` as one that does not exist.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use http_body_util::BodyExt;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{header, Request, Response, StatusCode};
use melt_pg::Connection;
use melt_quic::{Call, TraceContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::wire::valid_component;
use crate::worker::Config;

/// The version of the record's shape. Every record carries it.
pub const REQUEST_VERSION: &str = "service-requests/1";
/// The retention policy version.
pub const RETENTION_POLICY_VERSION: &str = "artifact-retention/1";
/// The only remote a request may name: Platform's own Superfield remote.
pub const SOURCE_REMOTE: &str = "superfield";
/// The largest submission body the edge reads.
const MAX_BODY: usize = 64 * 1024;
/// The largest reply the edge reads from a worker that serves artifact bytes (32 MiB).
const MAX_ARTIFACT_BODY: usize = 32 * 1024 * 1024;
/// The largest call the worker reads for any request operation but an artifact upload.
const MAX_WORKER_CALL: usize = 2 * MAX_BODY;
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
            check (status in ('queued', 'running', 'succeeded', 'failed', 'expired')),
        created_at timestamptz not null default now(),
        unique (tenant_id, idempotency_key)
    )",
    "alter table service_requests add column if not exists project_id uuid references projects (project_id)",
    "alter table service_requests add column if not exists expires_at timestamptz",
    "alter table service_requests add column if not exists retention_policy_version text",
    "alter table service_requests add column if not exists price_version integer",
    "alter table service_requests add column if not exists usage_identity text",
    "do $$
    begin
        alter table service_requests drop constraint if exists service_requests_status_check;
        alter table service_requests add constraint service_requests_status_check
            check (status in ('queued', 'running', 'succeeded', 'failed', 'expired', 'canceled', 'unknown',
                'cancel_pending', 'cleanup_pending', 'interrupted'));
    exception when others then
        null;
    end $$",
    "create table if not exists source_snapshots (
        snapshot_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        project_id uuid references projects (project_id),
        repository text not null,
        commit_sha text not null check (commit_sha ~ '^[0-9a-f]{40}$'),
        tree_sha text not null check (tree_sha ~ '^[0-9a-f]{40}$'),
        manifest_digest text not null check (manifest_digest ~ '^[0-9a-f]{64}$'),
        content_manifest jsonb not null,
        pinned_ref text not null,
        size_bytes bigint not null default 0,
        status text not null default 'pinned' check (status in ('pinned', 'materialized', 'released', 'expired')),
        created_at timestamptz not null default now(),
        expires_at timestamptz,
        deleted_at timestamptz
    )",
    "alter table service_requests add column if not exists snapshot_id uuid references source_snapshots (snapshot_id)",
    "alter table service_requests add column if not exists manifest_digest text check (manifest_digest is null or manifest_digest ~ '^[0-9a-f]{64}$')",
    "create table if not exists service_request_artifacts (
        request_id uuid not null references service_requests (request_id),
        name text not null check (name ~ '^[A-Za-z0-9._-]{1,128}$'),
        sha256 text not null check (sha256 ~ '^[0-9a-f]{64}$'),
        primary key (request_id, name)
    )",
    "alter table service_request_artifacts add column if not exists tenant_id uuid references tenants (tenant_id)",
    "alter table service_request_artifacts add column if not exists project_id uuid references projects (project_id)",
    "alter table service_request_artifacts add column if not exists incarnation text check (incarnation is null or incarnation ~ '^[A-Za-z0-9._-]{1,64}$')",
    "alter table service_request_artifacts add column if not exists size_bytes bigint not null default 0",
    "alter table service_request_artifacts add column if not exists mime_type text not null default 'application/octet-stream'",
    "alter table service_request_artifacts add column if not exists retention_policy_version text",
    "alter table service_request_artifacts add column if not exists expires_at timestamptz",
    "alter table service_request_artifacts add column if not exists created_at timestamptz not null default now()",
    "alter table service_request_artifacts add column if not exists deleted_at timestamptz",
    "create table if not exists service_request_results (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        project_id uuid references projects (project_id),
        incarnation text not null check (incarnation ~ '^[A-Za-z0-9._-]{1,64}$'),
        status text not null check (status in ('succeeded', 'failed')),
        summary text,
        logs text not null default '',
        logs_sha256 text not null check (logs_sha256 ~ '^[0-9a-f]{64}$'),
        result_digest text not null,
        retention_policy_version text not null,
        expires_at timestamptz not null,
        created_at timestamptz not null default now()
    )",
    "do $$
    begin
        alter table service_request_results drop constraint if exists service_request_results_status_check;
        alter table service_request_results add constraint service_request_results_status_check
            check (status in ('succeeded', 'failed', 'canceled', 'unknown'));
    exception when others then
        null;
    end $$",
];

/// A single file in a source snapshot content manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    /// The Git executable bit (mode 100755). Absent in manifests recorded before it was kept, which means false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub executable: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl SnapshotFile {
    /// The line this file adds to the manifest digest. A file that is not executable adds the line it always
    /// did, so a manifest recorded before the bit was kept still recomputes to its recorded digest.
    pub fn digest_line(&self) -> String {
        let x = if self.executable { ":x" } else { "" };
        format!("{}:{}:{}{x}\n", self.path, self.size_bytes, self.sha256)
    }
}

/// The authorized immutable source snapshot metadata and content manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub snapshot_id: String,
    pub tenant_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub repository: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub manifest_digest: String,
    pub pinned_ref: String,
    pub size_bytes: u64,
    pub files: Vec<SnapshotFile>,
}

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
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Audit => "audit",
            Kind::Ci => "ci",
            Kind::Task => "task",
            Kind::Deployment => "deployment",
        }
    }

    pub fn billable_service(self) -> &'static str {
        match self {
            Kind::Audit => "audit",
            Kind::Ci => "ci",
            Kind::Task => "task",
            Kind::Deployment => "deployment",
        }
    }

    pub fn billable_unit(self) -> &'static str {
        match self {
            Kind::Audit => "run",
            Kind::Ci => "run",
            Kind::Task => "run",
            Kind::Deployment => "deploy",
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

    /// The kind a stored record names, or `None` for a name this source does not know.
    pub fn parse(name: &str) -> Option<Kind> {
        match name {
            "audit" => Some(Kind::Audit),
            "ci" => Some(Kind::Ci),
            "task" => Some(Kind::Task),
            "deployment" => Some(Kind::Deployment),
            _ => None,
        }
    }

    /// The executor tool version a request of this kind pins when it is admitted. Platform declares it, as it
    /// declares the policy version, and a change is a new version. The executor echoes it in a terminal report,
    /// and a result that ran under another tool version is refused (`dispatch.rs`).
    pub fn tool_version(self) -> &'static str {
        match self {
            Kind::Audit => "audit-tool/1",
            Kind::Ci => "ci-tool/1",
            Kind::Task => "task-tool/1",
            Kind::Deployment => "deployment-tool/1",
        }
    }

    /// The policy version a request of this kind pins. Platform declares it, and a change is a new version.
    pub fn policy_version(self) -> &'static str {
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
    /// A CI request's pinned workflow: the `sha256:` digest of the flowd execution manifest it expects
    /// (`ci_runs.rs`). Required for CI, and refused for every other kind.
    #[serde(default)]
    pub workflow_digest: Option<String>,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub caller_scopes: Vec<String>,
    /// A body-supplied tenant. The edge fills it only when the defeat hook `TrustBodyTenant` is armed, and the
    /// worker reads it only then. In the shipped build it is always `None` and never read.
    #[serde(default)]
    pub tenant_override: Option<String>,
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
        match (self.kind, &self.workflow_digest) {
            (Kind::Ci, Some(w)) if crate::ci_runs::valid_workflow_digest(w) => {}
            (Kind::Ci, _) => return Err("invalid_workflow_digest".into()),
            (_, Some(_)) => return Err("unknown_field".into()),
            (_, None) => {}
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
        // A CI request's workflow is part of what a retry must repeat. Other kinds' digests are unchanged.
        if let Some(w) = &self.workflow_digest {
            hasher.update(format!("\n{w}"));
        }
        hex::encode(hasher.finalize())
    }
}

fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

pub fn valid_artifact_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// An incarnation names a directory under `artifacts/<tenant>/<request>/`, so it is one safe path component: 1 to 64
/// of letters, digits, `.`, `_` and `-`, and never `.` or `..`.
pub fn valid_incarnation(inc: &str) -> bool {
    (1..=64).contains(&inc.len())
        && inc != "."
        && inc != ".."
        && inc
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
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

/// Scrubs raw secret material and host filesystem paths from text before storing or returning.
pub fn scrub_secrets_and_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    // 1. Scrub PEM private keys
    while let Some(start) = rest.find("-----BEGIN ") {
        if let Some(key_idx) = rest[start..].find("PRIVATE KEY-----") {
            let begin_end = start + key_idx + "PRIVATE KEY-----".len();
            if let Some(end_idx) = rest[begin_end..].find("-----END ") {
                if let Some(end_key) = rest[begin_end + end_idx..].find("PRIVATE KEY-----") {
                    let end_pos = begin_end + end_idx + end_key + "PRIVATE KEY-----".len();
                    out.push_str(&rest[..start]);
                    out.push_str("[REDACTED PRIVATE KEY]");
                    rest = &rest[end_pos..];
                    continue;
                }
            }
        }
        out.push_str(&rest[..=start]);
        rest = &rest[start + 1..];
    }
    out.push_str(rest);

    // 2. Line by line scrubbing for tokens, secrets, and host paths
    let mut final_out = String::with_capacity(out.len());
    for line in out.split_inclusive('\n') {
        let mut line_str = line.to_string();

        // Bearer tokens
        let mut cur = 0;
        while let Some(pos) = line_str[cur..].to_ascii_lowercase().find("bearer ") {
            let token_start = cur + pos + "bearer ".len();
            let token_end = line_str[token_start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';')
                .map(|p| token_start + p)
                .unwrap_or(line_str.len());
            if token_end > token_start {
                line_str.replace_range(token_start..token_end, "[REDACTED]");
                cur = token_start + "[REDACTED]".len();
            } else {
                cur = token_start;
            }
        }

        // Secret key assignments: key=..., password=..., secret=..., token=...
        for key in ["password", "secret", "token", "api_key", "apikey"] {
            let mut search_idx = 0;
            while let Some(pos) = line_str[search_idx..].to_ascii_lowercase().find(key) {
                let after_key = search_idx + pos + key.len();
                let remaining = &line_str[after_key..];
                let trimmed = remaining.trim_start();
                if trimmed.starts_with('=') || trimmed.starts_with(':') {
                    let sep_idx = remaining.len() - trimmed.len();
                    let after_sep = &remaining[sep_idx + 1..];
                    let after_sep_trimmed = after_sep.trim_start();
                    let val_offset =
                        after_key + sep_idx + 1 + (after_sep.len() - after_sep_trimmed.len());
                    let has_quote =
                        after_sep_trimmed.starts_with('"') || after_sep_trimmed.starts_with('\'');
                    let actual_start = if has_quote {
                        val_offset + 1
                    } else {
                        val_offset
                    };
                    let val_len = if has_quote {
                        let q = after_sep_trimmed.chars().next().unwrap();
                        line_str[actual_start..]
                            .find(q)
                            .unwrap_or(line_str[actual_start..].len())
                    } else {
                        line_str[actual_start..]
                            .find(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '&')
                            .unwrap_or(line_str[actual_start..].len())
                    };
                    if val_len > 0 {
                        line_str.replace_range(actual_start..actual_start + val_len, "[REDACTED]");
                        search_idx = actual_start + "[REDACTED]".len();
                        continue;
                    }
                }
                search_idx = after_key;
            }
        }

        // Host paths: words starting with /drive2/, /home/, /tmp/, /var/, /usr/, /etc/, /opt/
        let mut words_out = String::with_capacity(line_str.len());
        let mut idx = 0;
        let bytes = line_str.as_bytes();
        while idx < bytes.len() {
            if bytes[idx] == b'/' {
                let sub = &line_str[idx..];
                let host_prefix = [
                    "/drive2/", "/home/", "/tmp/", "/var/", "/usr/", "/etc/", "/opt/",
                ]
                .iter()
                .find(|p| sub.starts_with(**p));

                if host_prefix.is_some() {
                    let path_end = sub
                        .find(|c: char| {
                            c.is_whitespace()
                                || c == '"'
                                || c == '\''
                                || c == ')'
                                || c == ']'
                                || c == '}'
                        })
                        .unwrap_or(sub.len());
                    let mut trimmed_len = path_end;
                    while trimmed_len > 0
                        && matches!(bytes[idx + trimmed_len - 1], b'.' | b',' | b':' | b';')
                    {
                        trimmed_len -= 1;
                    }
                    words_out.push_str("[HOST_PATH]");
                    idx += trimmed_len;
                    continue;
                }
            }
            words_out.push(bytes[idx] as char);
            idx += 1;
        }

        final_out.push_str(&words_out);
    }

    final_out
}

// ---- Edge API Handlers ----

/// `POST /v1/audits`, `/v1/ci/runs`, `/v1/tasks`, and `/v1/deployments`.
pub async fn submit(api: Arc<Api>, req: Request, kind: Kind) -> Response {
    let (agent, caller_scopes) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let key = match req.header("idempotency-key") {
        None => return refuse(StatusCode::BAD_REQUEST, "idempotency_key_required"),
        Some(k) if valid_key(k) => k.to_string(),
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_idempotency_key"),
    };
    let trace = dave::trace_of(&req);
    // Always false in the shipped build (`defeat.rs`): a body tenant is then an unknown field.
    let trust_body_tenant = defeat::on(Hook::TrustBodyTenant);
    let origin = if api.origin.is_empty() {
        req.header("host")
            .map(|h| format!("http://{h}"))
            .unwrap_or_else(|| "http://127.0.0.1".into())
    } else {
        api.origin.clone()
    };
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let Some(fields) = doc.as_object() else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let known = |name: &str| {
        matches!(name, "repository" | "commit_sha")
            || name == kind.param()
            || (kind == Kind::Ci && name == crate::ci_runs::WORKFLOW_FIELD)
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
    let workflow_digest = text(crate::ci_runs::WORKFLOW_FIELD);
    if kind == Kind::Ci && workflow_digest.is_none() {
        return refuse(StatusCode::BAD_REQUEST, "missing_field");
    }
    let submission = Submission {
        agent,
        kind,
        idempotency_key: key,
        repository,
        commit_sha,
        param,
        workflow_digest,
        origin,
        caller_scopes,
        tenant_override,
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

/// `POST /v1/requests/:id/cancel`: cancel a queued or running request (`cancellation.rs`). The body may be empty,
/// or `{"incarnation": "<operation_id>"}` to cancel only that exact execution incarnation.
pub async fn cancel(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let Some(req_id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::BAD_REQUEST, "invalid_request_id");
    };
    let Some(Value::Object(body)) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "bad_request");
    };
    if body.keys().any(|k| k != "incarnation") {
        return refuse(StatusCode::BAD_REQUEST, "unknown_field");
    }
    let incarnation = match body.get("incarnation") {
        None => None,
        Some(Value::String(inc)) if valid_incarnation(inc) => Some(inc.clone()),
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_incarnation"),
    };
    dave::worker(
        &api,
        "request.cancel",
        &json!({ "agent": agent, "request_id": req_id, "incarnation": incarnation }),
        &trace,
    )
    .await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: caller-posted usage; delete with its route and the
// `request.usage` operation. Usage comes only from the dispatcher's completion.
/// `POST /v1/requests/:id/usage`: post usage idempotently using the request's pinned usage identity.
pub async fn usage(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let Some(req_id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::BAD_REQUEST, "invalid_request_id");
    };
    let body_json = dave::body_json(req, MAX_BODY).await.unwrap_or(json!({}));
    let quantity = body_json.get("quantity").and_then(Value::as_u64);
    let model = body_json
        .get("model")
        .and_then(|m| serde_json::from_value::<crate::billing::ModelUsage>(m.clone()).ok());
    let post = UsagePost {
        request_id: req_id,
        quantity,
        model,
    };
    dave::worker(
        &api,
        "request.usage",
        &json!({ "agent": agent, "post": post }),
        &trace,
    )
    .await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: caller artifact upload; delete with its route and the
// `request.artifact_upload` operation (the dispatcher calls `store_artifact` directly).
/// `PUT /v1/requests/:id/artifacts/:name`
///
/// A declared `content-length` over the artifact cap is refused before any body byte is read. Otherwise the body
/// streams once, frame by frame, into the worker call as base64, and the read stops at the cap.
pub async fn upload_artifact(api: Arc<Api>, req: Request) -> Response {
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
    let Some(name) = req.param("name") else {
        return refuse(StatusCode::BAD_REQUEST, "invalid_artifact_name");
    };
    if !valid_artifact_name(name) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_artifact_name");
    }
    let name = name.to_string();
    let trace = dave::trace_of(&req);
    let sha256_header = req
        .header("x-artifact-sha256")
        .or_else(|| req.header("digest"))
        .map(str::to_string);
    let incarnation = req.header("x-incarnation").unwrap_or("1").to_string();
    if !valid_incarnation(&incarnation) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_incarnation");
    }
    let mime_type = req
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();

    let (max_artifact, _, _) = crate::quota::artifact_limits();
    if declared_length(&req).is_some_and(|n| n > max_artifact) {
        return over_artifact_cap();
    }

    let head = json!({
        "agent": agent,
        "request_id": id,
        "name": name,
        "expected_sha256": sha256_header,
        "incarnation": incarnation,
        "mime_type": mime_type,
    });
    stream_upload(&api, &head, req.body, max_artifact, &trace).await
}

/// The `content-length` a request declares, when it declares one.
fn declared_length(req: &Request) -> Option<u64> {
    req.header("content-length")
        .and_then(|v| v.trim().parse().ok())
}

/// The bytes of standard base64 for `n` bytes.
fn base64_len(n: u64) -> u64 {
    n.div_ceil(3).saturating_mul(4)
}

/// The most bytes one artifact upload call to the worker carries: the artifact cap as base64, plus the JSON around it.
fn artifact_call_limit() -> usize {
    let (max_artifact, _, _) = crate::quota::artifact_limits();
    usize::try_from(base64_len(max_artifact))
        .unwrap_or(usize::MAX)
        .saturating_add(MAX_BODY)
}

fn over_artifact_cap() -> Response {
    dave::respond(
        StatusCode::PAYLOAD_TOO_LARGE,
        &json!({ "error": "quota_exceeded", "limit": "artifact_max_bytes" }),
    )
}

/// Send `head` with the upload body as its `content_base64` to the worker's `request.artifact_upload`. The body is
/// read once, frame by frame, and each frame is encoded and written on as it arrives, so the edge never holds the
/// whole artifact. A body past `cap` bytes stops the read and abandons the call, and the worker stores nothing.
async fn stream_upload(
    api: &Api,
    head: &Value,
    mut body: melt_http::Incoming,
    cap: u64,
    trace: &TraceContext,
) -> Response {
    enum Stop {
        OverCap,
        Body,
        Worker,
    }
    // `head` is a JSON object: open it again to append the content field, then close the string and the object.
    let mut prefix = head.to_string();
    prefix.pop();
    prefix.push_str(",\"content_base64\":\"");
    let answer = async {
        let mut call = api
            .link
            .start("request.artifact_upload", trace)
            .await
            .map_err(|_| Stop::Worker)?;
        call.request()
            .write_all(prefix.as_bytes())
            .await
            .map_err(|_| Stop::Worker)?;
        let mut read = 0u64;
        // Base64 encodes three bytes at a time. The one or two bytes a frame leaves over wait for the next frame.
        let mut carry: Vec<u8> = Vec::with_capacity(2);
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.map_err(|_| Stop::Body)?.into_data() else {
                continue;
            };
            read += data.len() as u64;
            if read > cap {
                return Err(Stop::OverCap);
            }
            let mut chunk = &data[..];
            if !carry.is_empty() {
                let take = (3 - carry.len()).min(chunk.len());
                carry.extend_from_slice(&chunk[..take]);
                chunk = &chunk[take..];
                if carry.len() < 3 {
                    continue;
                }
                let encoded = BASE64.encode(&carry);
                carry.clear();
                call.request()
                    .write_all(encoded.as_bytes())
                    .await
                    .map_err(|_| Stop::Worker)?;
            }
            let whole = chunk.len() / 3 * 3;
            if whole > 0 {
                let encoded = BASE64.encode(&chunk[..whole]);
                call.request()
                    .write_all(encoded.as_bytes())
                    .await
                    .map_err(|_| Stop::Worker)?;
            }
            carry.extend_from_slice(&chunk[whole..]);
        }
        let mut tail = BASE64.encode(&carry);
        tail.push_str("\"}");
        call.request()
            .write_all(tail.as_bytes())
            .await
            .map_err(|_| Stop::Worker)?;
        call.finish_request().map_err(|_| Stop::Worker)?;
        let status = call.status().await.map_err(|_| Stop::Worker)?;
        let reply = call
            .response()
            .read_to_end(1 << 20)
            .await
            .map_err(|_| Stop::Worker)?;
        let doc = serde_json::from_slice::<Value>(&reply).map_err(|_| Stop::Worker)?;
        Ok((status, doc))
    }
    .await;
    match answer {
        Ok((status, doc)) => dave::respond(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            &doc,
        ),
        Err(Stop::OverCap) => over_artifact_cap(),
        Err(Stop::Body) => refuse(StatusCode::BAD_REQUEST, "body_unreadable"),
        Err(Stop::Worker) => refuse(StatusCode::BAD_GATEWAY, "worker_unavailable"),
    }
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: caller JSON artifact upload; delete with its route.
/// `POST /v1/requests/:id/artifacts`: JSON upload helper
pub async fn upload_artifact_json(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    // The body carries the artifact as base64 inside JSON, so its bound is the artifact cap as base64 plus the JSON
    // around it. A declared length past that is refused before any body byte is read.
    let (max_artifact, _, _) = crate::quota::artifact_limits();
    let limit = artifact_call_limit();
    if declared_length(&req).is_some_and(|n| n > limit as u64) {
        return over_artifact_cap();
    }
    let Some(doc) = dave::body_json(req, limit).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let Some(name) = doc["name"].as_str() else {
        return refuse(StatusCode::BAD_REQUEST, "missing_name");
    };
    if !valid_artifact_name(name) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_artifact_name");
    }
    let content_base64 = if let Some(b64) = doc["content_base64"].as_str().or(doc["data"].as_str())
    {
        if b64.len() as u64 > base64_len(max_artifact) {
            return over_artifact_cap();
        }
        b64.to_string()
    } else if let Some(text) = doc["content"].as_str() {
        if text.len() as u64 > max_artifact {
            return over_artifact_cap();
        }
        BASE64.encode(text.as_bytes())
    } else {
        return refuse(StatusCode::BAD_REQUEST, "missing_content");
    };
    let expected_sha256 = doc["sha256"].as_str().map(str::to_string);
    let incarnation = doc["incarnation"].as_str().unwrap_or("1").to_string();
    if !valid_incarnation(&incarnation) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_incarnation");
    }
    let mime_type = doc["mime_type"]
        .as_str()
        .unwrap_or("application/octet-stream")
        .to_string();

    let payload = json!({
        "agent": agent,
        "request_id": id,
        "name": name,
        "expected_sha256": expected_sha256,
        "incarnation": incarnation,
        "mime_type": mime_type,
        "content_base64": content_base64,
    });
    dave::worker(&api, "request.artifact_upload", &payload, &trace).await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: a member session publishes its own request's result
// (PLAT-N-1, P1); delete with both routes and the `request.publish` operation.
/// `POST /v1/requests/:id/publish` or `POST /v1/requests/:id/results`
pub async fn publish(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    let Some(mut doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    doc["agent"] = agent.into();
    doc["request_id"] = id.into();
    dave::worker(&api, "request.publish", &doc, &trace).await
}

/// `GET /v1/requests/:id/artifacts/:name`
pub async fn download_artifact(api: Arc<Api>, req: Request) -> Response {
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
    let Some(name) = req.param("name") else {
        return refuse(StatusCode::NOT_FOUND, "artifact_not_found");
    };
    if !valid_artifact_name(name) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_artifact_name");
    }
    let trace = dave::trace_of(&req);
    let payload = json!({
        "agent": agent,
        "request_id": id,
        "name": name,
    });
    call_download_worker(&api, "request.artifact_download", &payload, &trace).await
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: served under two alias routes that both answer 403 in every
// shipped build; keep one route (or gate both behind the `defeat-hooks` cargo feature, which the runtime hook
// `Hook::AuthorizeByDigest` already needs) and update this doc line.
/// `GET /v1/artifacts/:digest` or `GET /v1/artifacts/by-digest/:digest`
pub async fn download_by_digest(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(digest) = req.param("digest") else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    if !is_lower_hex(digest, 64) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_digest");
    }
    // A digest alone never authorizes a download. Only the defeat build can arm the hook that lets it.
    if !defeat::on(Hook::AuthorizeByDigest) {
        return refuse(StatusCode::FORBIDDEN, "digest_authorization_forbidden");
    }
    let trace = dave::trace_of(&req);
    let payload = json!({
        "agent": agent,
        "digest": digest,
    });
    call_download_worker(&api, "request.digest_download", &payload, &trace).await
}

/// Helper to call the download operation on the worker and return bytes with proper headers.
async fn call_download_worker(api: &Api, op: &str, body: &Value, trace: &TraceContext) -> Response {
    let answer = async {
        let mut call = api.link.start(op, trace).await.ok()?;
        call.request()
            .write_all(body.to_string().as_bytes())
            .await
            .ok()?;
        call.finish_request().ok()?;
        let status = call.status().await.ok()?;
        let reply = call.response().read_to_end(MAX_ARTIFACT_BODY).await.ok()?;
        Some((status, reply))
    }
    .await;
    let (status, reply) = match answer {
        Some((s, r)) => (
            StatusCode::from_u16(s).unwrap_or(StatusCode::BAD_GATEWAY),
            r,
        ),
        None => return dave::refuse(StatusCode::BAD_GATEWAY, "worker_unavailable"),
    };
    if !status.is_success() {
        if let Ok(doc) = serde_json::from_slice::<Value>(&reply) {
            return dave::respond(status, &doc);
        }
        return dave::refuse(status, "download_failed");
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&reply) else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let Some(b64) = doc["content_base64"].as_str() else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let Ok(bytes) = BASE64.decode(b64) else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let sha256 = doc["sha256"].as_str().unwrap_or_default();
    let mime_type = doc["mime_type"]
        .as_str()
        .unwrap_or("application/octet-stream");

    let mut res = http::Response::new(melt_http::full(bytes));
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(mime_type)
            .unwrap_or(header::HeaderValue::from_static("application/octet-stream")),
    );
    if !sha256.is_empty() {
        if let Ok(hv) = header::HeaderValue::from_str(sha256) {
            h.insert(header::HeaderName::from_static("x-artifact-sha256"), hv);
        }
    }
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

/// `GET /v1/requests/:id/results`
pub async fn get_results(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent, "request_id": id });
    dave::worker(&api, "request.results_get", &payload, &trace).await
}

/// `GET /v1/requests/:id/logs`
pub async fn get_logs(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent, "request_id": id });
    dave::worker(&api, "request.logs_get", &payload, &trace).await
}

/// `POST /v1/requests/retention/cleanup`
pub async fn cleanup_retention(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent });
    dave::worker(&api, "request.retention_cleanup", &payload, &trace).await
}

/// `GET /v1/requests/:id/snapshot`
pub async fn get_snapshot(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    let expected_digest = req.header("x-expected-manifest-digest").map(str::to_string);
    let payload = json!({
        "agent": agent,
        "request_id": id,
        "expected_manifest_digest": expected_digest,
    });
    dave::worker(&api, "request.snapshot_get", &payload, &trace).await
}

/// `GET /v1/requests/:id/snapshot/files/*path`
pub async fn get_snapshot_file(api: Arc<Api>, req: Request) -> Response {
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
    let Some(path) = req.param("path") else {
        return refuse(StatusCode::BAD_REQUEST, "missing_path");
    };
    let trace = dave::trace_of(&req);
    let payload = json!({
        "agent": agent,
        "request_id": id,
        "path": path,
    });
    call_snapshot_file_worker(&api, "request.snapshot_file", &payload, &trace).await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: caller-as-executor `execute`; delete with its route and
// the `request.execute` operation (`execute_op`).
/// `POST /v1/requests/:id/execute`
pub async fn execute(api: Arc<Api>, req: Request) -> Response {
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
    let trace = dave::trace_of(&req);
    let expected_digest = req.header("x-expected-manifest-digest").map(str::to_string);
    let payload = json!({
        "agent": agent,
        "request_id": id,
        "expected_manifest_digest": expected_digest,
    });
    dave::worker(&api, "request.execute", &payload, &trace).await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: caller steps the dispatcher; delete (or require an
// executor principal no customer session holds) with the `request.dispatch` operation; `get_dispatch` stays.
/// `POST /v1/requests/:id/dispatch`: advance the request's dispatch by one step now, instead of waiting for the
/// worker's next sweep. Answers the dispatch record. `503 executor_unavailable` when no executor is configured.
pub async fn dispatch(api: Arc<Api>, req: Request) -> Response {
    dispatch_call(api, req, "request.dispatch").await
}

/// `GET /v1/requests/:id/dispatch`: the request's dispatch record: its operation ID, pinned versions, and state.
pub async fn get_dispatch(api: Arc<Api>, req: Request) -> Response {
    dispatch_call(api, req, "request.dispatch_get").await
}

async fn dispatch_call(api: Arc<Api>, req: Request, op: &str) -> Response {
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
    let trace = dave::trace_of(&req);
    dave::worker(
        &api,
        op,
        &json!({ "agent": agent, "request_id": id }),
        &trace,
    )
    .await
}

/// Helper to call the snapshot file download worker and return bytes with proper headers.
async fn call_snapshot_file_worker(
    api: &Api,
    op: &str,
    body: &Value,
    trace: &TraceContext,
) -> Response {
    let answer = async {
        let mut call = api.link.start(op, trace).await.ok()?;
        call.request()
            .write_all(body.to_string().as_bytes())
            .await
            .ok()?;
        call.finish_request().ok()?;
        let status = call.status().await.ok()?;
        let reply = call.response().read_to_end(MAX_ARTIFACT_BODY).await.ok()?;
        Some((status, reply))
    }
    .await;
    let (status, reply) = match answer {
        Some((s, r)) => (
            StatusCode::from_u16(s).unwrap_or(StatusCode::BAD_GATEWAY),
            r,
        ),
        None => return dave::refuse(StatusCode::BAD_GATEWAY, "worker_unavailable"),
    };
    if !status.is_success() {
        if let Ok(doc) = serde_json::from_slice::<Value>(&reply) {
            return dave::respond(status, &doc);
        }
        return dave::refuse(status, "download_failed");
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&reply) else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let Some(b64) = doc["content_base64"].as_str() else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let Ok(bytes) = BASE64.decode(b64) else {
        return dave::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_worker_response");
    };
    let sha256 = doc["sha256"].as_str().unwrap_or_default();

    let mut res = http::Response::new(melt_http::full(bytes));
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    if !sha256.is_empty() {
        if let Ok(hv) = header::HeaderValue::from_str(sha256) {
            h.insert(header::HeaderName::from_static("x-content-sha256"), hv);
        }
    }
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

// ---- The Worker ----

#[derive(Deserialize)]
struct GetInput {
    agent: String,
    request_id: String,
}

#[derive(Deserialize)]
struct SnapshotGetInput {
    agent: String,
    request_id: String,
    #[serde(default)]
    expected_manifest_digest: Option<String>,
}

#[derive(Deserialize)]
struct SnapshotFileInput {
    agent: String,
    request_id: String,
    path: String,
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: input of the deleted `request.execute` operation; the
// same goes for `ArtifactUploadInput`, `PublishInput` (and its item type), `UsagePost` and `UsageInput` below.
#[derive(Deserialize)]
struct ExecuteInput {
    agent: String,
    request_id: String,
    #[serde(default)]
    expected_manifest_digest: Option<String>,
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: input of the deleted `request.artifact_upload` op; `default_incarnation`
// and `default_mime_type` below go with it once `PublishInput` is gone too.
#[derive(Deserialize)]
struct ArtifactUploadInput {
    agent: String,
    request_id: String,
    name: String,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default = "default_incarnation")]
    incarnation: String,
    #[serde(default = "default_mime_type")]
    mime_type: String,
    content_base64: String,
}

fn default_incarnation() -> String {
    "1".into()
}

fn default_mime_type() -> String {
    "application/octet-stream".into()
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: item type of the deleted `request.publish` op's `PublishInput`.
#[derive(Clone, Deserialize)]
struct ArtifactPublishItem {
    name: String,
    sha256: String,
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: input of the deleted `request.publish` op; `default_retention_days` below
// goes with it.
#[derive(Deserialize)]
struct PublishInput {
    agent: String,
    request_id: String,
    #[serde(default = "default_incarnation")]
    incarnation: String,
    status: String,
    summary: Option<String>,
    #[serde(default)]
    logs: String,
    #[serde(default)]
    artifacts: Vec<ArtifactPublishItem>,
    #[serde(default = "default_retention_days")]
    retention_days: u64,
}

fn default_retention_days() -> u64 {
    30
}

#[derive(Deserialize)]
struct ArtifactDownloadInput {
    agent: String,
    request_id: String,
    name: String,
}

#[derive(Deserialize)]
struct DigestDownloadInput {
    #[allow(dead_code)]
    agent: String,
    digest: String,
}

#[derive(Deserialize)]
struct CleanupInput {
    agent: String,
}

#[derive(Deserialize)]
struct CancelInput {
    agent: String,
    request_id: String,
    #[serde(default)]
    incarnation: Option<String>,
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: body of the deleted caller-posted usage route (`request.usage`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsagePost {
    pub request_id: String,
    #[serde(default)]
    pub quantity: Option<u64>,
    #[serde(default)]
    pub model: Option<crate::billing::ModelUsage>,
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: input of the deleted `request.usage` op.
#[derive(Deserialize)]
struct UsageInput {
    agent: String,
    post: UsagePost,
}

/// The worker's side of the request operations.
pub async fn worker_op(config: &Config, mut call: Call) {
    let op = call.head.op.clone();
    // Only an artifact upload carries artifact bytes, bounded by the artifact cap as base64. Every other call is small.
    let upload = op == "request.artifact_upload";
    let limit = if upload {
        artifact_call_limit()
    } else {
        MAX_WORKER_CALL
    };
    let Ok(body) = call.read_body(limit).await else {
        return;
    };
    if upload {
        // Parsed straight into its input, with no `Value` copy of the bytes in between.
        let parsed = serde_json::from_slice::<ArtifactUploadInput>(&body);
        drop(body);
        let (status, doc) = match (config.billing.clone(), parsed) {
            (None, _) => (503, json!({ "error": "requests_unavailable" })),
            (Some(_), Err(_)) => (400, json!({ "error": "bad_request" })),
            (Some(ledger), Ok(up)) => artifact_upload_op(config, &ledger.pool, up)
                .await
                .unwrap_or_else(|e| e),
        };
        let _ = call.respond(status, doc.to_string().as_bytes()).await;
        return;
    }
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
        "request.cancel" => match serde_json::from_value::<CancelInput>(input) {
            Ok(c) => cancel_op(config, pool, &c.agent, &c.request_id, c.incarnation).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: the `request.usage` and `request.publish` arms (here),
        // the `request.artifact_upload` branch of `worker_op`, and `request.execute` and `request.dispatch` (below) go
        // with their routes.
        "request.usage" => match serde_json::from_value::<UsageInput>(input) {
            Ok(u) => usage_op(pool, &u.agent, u.post).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.publish" => match serde_json::from_value::<PublishInput>(input) {
            Ok(pub_in) => publish_op(config, pool, pub_in).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.artifact_download" => {
            match serde_json::from_value::<ArtifactDownloadInput>(input) {
                Ok(dl) => artifact_download_op(config, pool, dl).await,
                Err(_) => Err((400, json!({ "error": "bad_request" }))),
            }
        }
        "request.digest_download" => match serde_json::from_value::<DigestDownloadInput>(input) {
            Ok(ddl) => digest_download_op(config, pool, ddl).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.results_get" => match serde_json::from_value::<GetInput>(input) {
            Ok(g) => results_get_op(pool, &g.agent, &g.request_id).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.logs_get" => match serde_json::from_value::<GetInput>(input) {
            Ok(g) => logs_get_op(pool, &g.agent, &g.request_id).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.retention_cleanup" => match serde_json::from_value::<CleanupInput>(input) {
            Ok(c) => cleanup_retention_op(config, pool, &c.agent).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.snapshot_get" => match serde_json::from_value::<SnapshotGetInput>(input) {
            Ok(g) => {
                snapshot_get_op(
                    config,
                    pool,
                    &g.agent,
                    &g.request_id,
                    g.expected_manifest_digest.as_deref(),
                )
                .await
            }
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.snapshot_file" => match serde_json::from_value::<SnapshotFileInput>(input) {
            Ok(f) => snapshot_file_op(config, pool, &f.agent, &f.request_id, &f.path).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: `request.execute` and `request.dispatch` arms.
        "request.execute" => match serde_json::from_value::<ExecuteInput>(input) {
            Ok(ex) => execute_op(config, pool, ex).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.dispatch" => match serde_json::from_value::<GetInput>(input) {
            Ok(g) => dispatch_op(config, pool, &g.agent, &g.request_id, true).await,
            Err(_) => Err((400, json!({ "error": "bad_request" }))),
        },
        "request.dispatch_get" => match serde_json::from_value::<GetInput>(input) {
            Ok(g) => dispatch_op(config, pool, &g.agent, &g.request_id, false).await,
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
    let blueprint = config.blueprint.clone();
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        // The tenant comes from the authenticated agent. Only an armed defeat hook takes it from the body.
        let tenant = match &sub.tenant_override {
            Some(t) if defeat::on(Hook::TrustBodyTenant) => t.clone(),
            _ => dave::tenant(&mut c, &sub.agent)?,
        };
        // Verify caller grants: caller in tenant and scopes have agent:self if scopes provided
        if !sub.caller_scopes.is_empty()
            && !sub.caller_scopes.iter().any(|s| s == crate::edge::SCOPE_AGENT_SELF)
        {
            return Err((403, json!({ "error": "caller_grant_missing" })));
        }
        let digest = sub.digest();
        // A retry answers the stored record. Nothing is checked again, and nothing is recorded again.
        if let Some(mut doc) = by_key(&mut c, &tenant, &sub.idempotency_key, &digest)? {
            doc["replayed"] = true.into();
            return Ok((200, doc));
        }
        if !repository_exists(&mut c, &tenant, &sub.repository)? {
            return Err(dave::not_found());
        }
        if !defeat::on(Hook::SkipServiceEnablement)
            && !service_enabled(&mut c, &tenant, &sub.repository, sub.kind)?
        {
            return Err((403, json!({ "error": "service_disabled" })));
        }
        // A Blueprint audit pins the configured release and its profile's version. An unknown Blueprint profile,
        // or one with no release to run, is refused here, before any snapshot or payment work (`blueprint.rs`).
        let (tool_version, policy_version) =
            match crate::blueprint::pins(sub.kind, &sub.param, blueprint.as_deref())? {
                Some(pinned) => pinned,
                None => (
                    sub.kind.tool_version().to_string(),
                    sub.kind.policy_version().to_string(),
                ),
            };
        let repo = root
            .join("repos")
            .join(&tenant)
            .join(format!("{}.git", sub.repository));
        if !holds_commit(&repo, &sub.commit_sha) {
            return Err((422, json!({ "error": "commit_not_on_superfield_remote" })));
        }

        let id = uuid::Uuid::new_v4().to_string();
        // The quota count, the payment gate's reservation, and the record commit in one transaction. The
        // reservation takes a per-tenant lock (`payments::reserve`), so parallel submits of one tenant are counted
        // and charged one after another, and a submit that loses the idempotency race rolls its reservation back.
        c.batch_execute("begin").map_err(dave::pg)?;
        // The snapshot this admission materialized, if it got that far. A submit that is not recorded removes it.
        let mut materialized: Option<String> = None;
        let admitted = (|| -> Result<bool, Answer> {
            // Bounded concurrent work quota check
            let max_concurrent = crate::quota::tenant_concurrent_request_limit();
            let r_count = c
                .query(
                    &format!(
                        "select count(*)::text from service_requests where tenant_id = $1::uuid
                         and status in {}",
                        crate::payments::ACTIVE_REQUEST_STATES
                    ),
                    &[Some(&tenant)],
                )
                .map_err(dave::pg)?;
            let active_count: u64 = r_count
                .rows
                .first()
                .and_then(|row| row[0].as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if active_count >= max_concurrent {
                return Err((
                    429,
                    json!({
                        "error": "quota_exceeded",
                        "limit": "concurrent_requests"
                    }),
                ));
            }

            // 402 payment admission gate and price version pinning. With no price version loaded, or none for this
            // service, the request is refused before anything is written: a billable request never runs unbilled.
            let usage_identity = format!("usage:{id}");
            let price_version = if defeat::on(Hook::SkipPaymentGate) {
                None
            } else {
                let billable_service = sub.kind.billable_service();
                let default_unit = sub.kind.billable_unit();
                let not_priced = |unit: &str| {
                    (
                        503,
                        json!({
                            "error": "service_not_priced",
                            "service": billable_service,
                            "unit": unit,
                        }),
                    )
                };
                let max_v = c
                    .query("select max(version)::text from price_versions", &[])
                    .map_err(dave::pg)?;
                let Some(pv) = max_v
                    .rows
                    .first()
                    .and_then(|r| r[0].as_deref())
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    return Err(not_priced(default_unit));
                };
                let p_query = c
                    .query(
                        "select unit from prices
                         where price_version = $1 and service = $2
                         order by (unit = $3) desc limit 1",
                        &[Some(&pv.to_string()), Some(billable_service), Some(default_unit)],
                    )
                    .map_err(dave::pg)?;
                let Some(unit) = p_query.rows.first().and_then(|r| r[0].clone()) else {
                    return Err(not_priced(default_unit));
                };

                let origin = if sub.origin.is_empty() {
                    "http://127.0.0.1".to_string()
                } else {
                    sub.origin.clone()
                };
                match crate::payments::reserve(
                    &mut c,
                    &origin,
                    &tenant,
                    billable_service,
                    &unit,
                    &usage_identity,
                    crate::payments::Hold::Request(&id),
                ) {
                    Ok(crate::payments::Reserved::Held(_)) => {}
                    Ok(crate::payments::Reserved::PaymentRequired(p)) => {
                        return Err((402, p.body()));
                    }
                    Err(crate::payments::PaymentError::Billing(
                        crate::billing::BillingError::NotPriced { .. },
                    )) => return Err(not_priced(&unit)),
                    Err(e) => return Err(dave::pg(e)),
                }
                Some(pv)
            };

            let mut params = serde_json::Map::from_iter([(
                sub.kind.param().to_string(),
                Value::from(sub.param.as_str()),
            )]);
            // A CI request pins its workflow and the sandbox Platform selects for CI today (`ci_runs.rs`).
            if let Some(w) = &sub.workflow_digest {
                params.insert(crate::ci_runs::WORKFLOW_FIELD.into(), w.as_str().into());
                params.insert("sandbox".into(), crate::ci_runs::SANDBOX.into());
            }
            let params = Value::Object(params).to_string();

            let project_id: Option<String> = c
                .query(
                    "select project_id::text from repos where tenant_id = $1::uuid and name = $2",
                    &[Some(&tenant), Some(&sub.repository)],
                )
                .map_err(dave::pg)?
                .rows
                .first()
                .and_then(|row| row[0].clone());

            // Materialize or durably pin an authorized immutable source snapshot before accepting executable work.
            // The concurrency quota above bounds how many live requests hold one. A request that ends by a cancel
            // releases its snapshot (`release_due_snapshots`), and a submit that is not recorded removes it below.
            let snap_manifest = pin_and_materialize_snapshot(
                &root,
                &tenant,
                project_id.as_deref(),
                &sub.repository,
                &sub.commit_sha,
            )?;
            materialized = Some(snap_manifest.snapshot_id.clone());

            let content_manifest_json = serde_json::to_string(&snap_manifest.files)
                .unwrap_or_else(|_| "[]".to_string());
            let total_size_str = snap_manifest.size_bytes.to_string();
            c.query(
                "insert into source_snapshots (snapshot_id, tenant_id, project_id, repository, commit_sha,
                    tree_sha, manifest_digest, content_manifest, pinned_ref, size_bytes, status)
                 values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::jsonb, $9, $10, 'materialized')
                 on conflict (snapshot_id) do nothing",
                &[
                    Some(&snap_manifest.snapshot_id),
                    Some(&tenant),
                    project_id.as_deref(),
                    Some(&sub.repository),
                    Some(&sub.commit_sha),
                    Some(&snap_manifest.tree_sha),
                    Some(&snap_manifest.manifest_digest),
                    Some(&content_manifest_json),
                    Some(&snap_manifest.pinned_ref),
                    Some(&total_size_str),
                ],
            )
            .map_err(dave::pg)?;

            let pv_str = price_version.map(|v| v.to_string());
            // The record and its dispatch identity commit together. A request is never admitted without the one
            // executor operation ID every later attempt uses (`dispatch.rs`).
            let inserted = c
                .query(
                    "insert into service_requests (request_id, tenant_id, agent_id, idempotency_key, kind,
                        repository, commit_sha, params, request_digest, policy_version, request_version, project_id,
                        price_version, usage_identity, snapshot_id, manifest_digest)
                     values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::jsonb, $9, $10, $11, $12::uuid, $13::int, $14, $15::uuid, $16)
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
                        Some(&policy_version),
                        Some(REQUEST_VERSION),
                        project_id.as_deref(),
                        pv_str.as_deref(),
                        Some(&usage_identity),
                        Some(&snap_manifest.snapshot_id),
                        Some(&snap_manifest.manifest_digest),
                    ],
                )
                .map_err(dave::pg)?;
            if inserted.rows.is_empty() {
                return Ok(false);
            }
            crate::dispatch::admit(
                &mut c,
                &crate::dispatch::Admission {
                    request_id: &id,
                    tenant_id: &tenant,
                    tool_version: &tool_version,
                    policy_version: &policy_version,
                    commit_sha: &sub.commit_sha,
                    snapshot_id: &snap_manifest.snapshot_id,
                    manifest_digest: &snap_manifest.manifest_digest,
                },
            )?;
            Ok(true)
        })();
        // A submit that records nothing rolls back its `source_snapshots` row, so nothing would ever release the
        // snapshot directory and pin ref it made. Remove them here.
        let orphaned = |recorded: bool| {
            if !recorded {
                if let Some(snapshot_id) = &materialized {
                    remove_snapshot_files(&root, &tenant, &sub.repository, snapshot_id);
                }
            }
        };
        let is_new = match admitted {
            Ok(is_new) => {
                let ended = c.batch_execute(if is_new { "commit" } else { "rollback" });
                orphaned(is_new && ended.is_ok());
                ended.map_err(dave::pg)?;
                is_new
            }
            // A 402 wrote only the tenant's billing page link, which its answer names, so it commits. It holds no
            // reservation: `payments::reserve` reserves only when it admits.
            Err(e) if e.0 == 402 => {
                c.batch_execute("commit").map_err(dave::pg)?;
                orphaned(false);
                return Err(e);
            }
            Err(e) => {
                let _ = c.batch_execute("rollback");
                orphaned(false);
                return Err(e);
            }
        };
        if is_new {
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

async fn cancel_op(
    config: &Config,
    pool: &melt_pg::Pool,
    agent: &str,
    id: &str,
    incarnation: Option<String>,
) -> Result<Answer, Answer> {
    let (pool, agent, id) = (pool.clone(), agent.to_string(), id.to_string());
    let (dispatcher, audit) = (config.dispatcher.clone(), config.audit.clone());
    let root = config.root.clone();
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        let recorded =
            crate::cancellation::request(&mut c, &tenant, &agent, &id, incarnation.as_deref())?;
        if recorded.new {
            crate::cancellation::audit_requested(
                audit.as_deref(),
                &agent,
                &tenant,
                &id,
                &recorded.state,
            );
        }
        // Take one reconciliation step now, so the answer is as current as the executor allows. The dispatcher's
        // sweep keeps stepping until the cancel ends. Without a dispatcher the cancel waits for one.
        if crate::cancellation::pending(&recorded.state) {
            if let Some(d) = dispatcher.as_ref() {
                if let Err((status, e)) = d.reconcile_cancel(&mut c, &id) {
                    eprintln!("cancel: reconcile {id}: {status} {e}");
                }
            }
        }
        crate::cancellation::audit_outcomes(&mut c, audit.as_deref())?;
        // A cancel that ended made its snapshot due. Release it now rather than at the next sweep.
        if let Err((status, e)) = release_due_snapshots(&mut c, &root) {
            eprintln!("cancel: release snapshots: {status} {e}");
        }
        let mut doc = read(&mut c, "request_id = $1::uuid", &[Some(&id)])?
            .ok_or_else(|| dave::fail(500, "store_unavailable"))?;
        doc["replayed"] = (!recorded.new).into();
        let status = doc["status"].as_str().unwrap_or_default();
        // Accepted, not done: the executor has not confirmed the operation stopped and left nothing behind.
        let code = if crate::cancellation::pending(status) {
            202
        } else {
            200
        };
        Ok((code, doc))
    })
    .await
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: worker side of caller-posted usage; delete.
async fn usage_op(pool: &melt_pg::Pool, agent: &str, post: UsagePost) -> Result<Answer, Answer> {
    let (pool, agent, post) = (pool.clone(), agent.to_string(), post);
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        let r = c
            .query(
                "select kind, usage_identity, status from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&post.request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let kind_str = row[0].as_deref().unwrap_or_default();
        let default_uid = format!("usage:{}", post.request_id);
        let usage_id = row[1].as_deref().unwrap_or(&default_uid);
        let kind = match kind_str {
            "audit" => Kind::Audit,
            "ci" => Kind::Ci,
            "task" => Kind::Task,
            "deployment" => Kind::Deployment,
            _ => return Err(dave::fail(500, "unknown_kind")),
        };
        let key = if defeat::on(Hook::ChangeUsageIdentity) {
            format!("{}-defeat-duplicate-billing", usage_id)
        } else {
            usage_id.to_string()
        };
        let event = crate::billing::UsageEvent {
            idempotency_key: key,
            tenant_id: tenant,
            agent_id: agent,
            service: kind.billable_service().to_string(),
            unit: kind.billable_unit().to_string(),
            quantity: post.quantity.unwrap_or(1),
            model: post.model,
        };
        // The usage and the end of the request's admission reservation commit together.
        c.batch_execute("begin").map_err(dave::pg)?;
        let recorded = crate::billing::record(&mut c, &event).and_then(|rec| {
            crate::payments::reconcile_request(&mut c, &post.request_id)
                .map(|_| rec)
                .map_err(|e| match e {
                    crate::payments::PaymentError::Billing(b) => b,
                    other => crate::billing::BillingError::Invalid(other.to_string()),
                })
        });
        match &recorded {
            Ok(_) => {
                c.batch_execute("commit").map_err(dave::pg)?;
            }
            Err(_) => {
                let _ = c.batch_execute("rollback");
            }
        }
        match recorded {
            Ok(rec) => {
                let entry = match &rec {
                    crate::billing::Recorded::New(e) => e,
                    crate::billing::Recorded::Replayed(e) => e,
                };
                Ok((
                    200,
                    json!({
                        "recorded": true,
                        "replayed": matches!(rec, crate::billing::Recorded::Replayed(_)),
                        "entry_id": entry.entry_id,
                        "amount_minor": entry.amount_minor,
                        "currency": entry.currency,
                        "idempotency_key": entry.event.idempotency_key,
                    }),
                ))
            }
            Err(crate::billing::BillingError::NotPriced { service, unit }) => {
                Err((
                    503,
                    json!({
                        "error": "service_not_priced",
                        "service": service,
                        "unit": unit,
                    }),
                ))
            }
            Err(e) => Err(dave::pg(e)),
        }
    })
    .await
}

/// Record the usage event of a request whose dispatched run succeeded, under the usage identity admission pinned
/// (`billing.md`: every billable operation records one usage event, and a retry never bills twice). Admission
/// refuses a request when no price is in force, so only a request admitted under the `skip-payment-gate` defeat
/// hook carries no price version, and it records none. Runs inside the dispatcher's result transaction, which then
/// settles the request's admission reservation (`payments::reconcile_request`).
pub(crate) fn record_completion_usage(c: &mut Connection, request_id: &str) -> Result<(), Answer> {
    let r = c
        .query(
            "select tenant_id::text, agent_id::text, kind, usage_identity, price_version::text
             from service_requests where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(());
    };
    let (Some(tenant), Some(agent), Some(kind), Some(identity), Some(_)) = (
        row[0].clone(),
        row[1].clone(),
        row[2].as_deref().and_then(Kind::parse),
        row[3].clone(),
        row[4].as_deref(),
    ) else {
        return Ok(());
    };
    let event = crate::billing::UsageEvent {
        idempotency_key: identity,
        tenant_id: tenant,
        agent_id: agent,
        service: kind.billable_service().to_string(),
        unit: kind.billable_unit().to_string(),
        quantity: 1,
        model: None,
    };
    match crate::billing::record(c, &event) {
        // The identity already holds this run's usage, from an earlier step or from the caller.
        Ok(_) | Err(crate::billing::BillingError::KeyReused(_)) => Ok(()),
        // The price was withdrawn after admission. The result still stands, and the gap is logged.
        Err(crate::billing::BillingError::NotPriced { service, unit }) => {
            eprintln!("dispatch: request {request_id} finished but {service}/{unit} has no price");
            Ok(())
        }
        Err(e) => Err(dave::pg(e)),
    }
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

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: worker side of caller artifact upload; delete. It decodes
// base64 into a third copy before `store_artifact` checks the 10 MiB cap (PLAT-N-14 goes with it).
async fn artifact_upload_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: ArtifactUploadInput,
) -> Result<Answer, Answer> {
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &input.agent)?;
        if uuid_shape(&input.request_id).is_none() {
            return Err(dave::not_found());
        }
        if !valid_artifact_name(&input.name) {
            return Err((400, json!({ "error": "invalid_artifact_name" })));
        }
        if !valid_incarnation(&input.incarnation) {
            return Err((400, json!({ "error": "invalid_incarnation" })));
        }

        let r = c
            .query(
                "select status, project_id::text from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&input.request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let status = req_row[0].as_deref().unwrap_or("queued");
        let project_id = req_row[1].clone();
        if status == "expired" {
            return Err((410, json!({ "error": "request_expired" })));
        }
        // A canceled request takes no artifact: nothing of its run is published (`cancellation.rs`).
        if crate::cancellation::canceling_or_canceled(status) {
            return Err((409, json!({ "error": "request_canceled", "status": status })));
        }
        // A Blueprint audit's result comes only from its pinned release, through the dispatcher.
        crate::blueprint::refuse_caller_result(&mut c, &input.request_id)?;
        // A CI result comes only through the dispatcher, with a verified receipt.
        crate::ci_runs::refuse_caller_result(&mut c, &input.request_id)?;
        if status == "succeeded" || status == "failed" {
            return Err((409, json!({ "error": "result_already_published" })));
        }

        let bytes = BASE64
            .decode(&input.content_base64)
            .map_err(|_| (400, json!({ "error": "invalid_base64" })))?;
        let (actual_sha256, size_bytes) = store_artifact(
            &mut c,
            &root,
            &tenant,
            project_id.as_deref(),
            &input.request_id,
            &input.incarnation,
            &input.name,
            &input.mime_type,
            &bytes,
            input.expected_sha256.as_deref(),
        )?;

        Ok((
            201,
            json!({
                "request_id": input.request_id,
                "name": input.name,
                "sha256": actual_sha256,
                "size_bytes": size_bytes,
                "incarnation": input.incarnation,
            }),
        ))
    })
    .await
}

/// Check one artifact's bytes against its quotas and its expected digest, write them under
/// `artifacts/<tenant>/<request>/<incarnation>/<name>`, and record them. Answers the stored SHA-256 and size.
#[allow(clippy::too_many_arguments)]
pub(crate) fn store_artifact(
    c: &mut Connection,
    root: &Path,
    tenant: &str,
    project_id: Option<&str>,
    request_id: &str,
    incarnation: &str,
    name: &str,
    mime_type: &str,
    bytes: &[u8],
    expected_sha256: Option<&str>,
) -> Result<(String, i64), Answer> {
    // `incarnation` and `name` join the path. They are checked here, whoever the caller is, so no value places a file
    // outside this request's directory.
    if !valid_incarnation(incarnation) {
        return Err((400, json!({ "error": "invalid_incarnation" })));
    }
    if !valid_artifact_name(name) {
        return Err((400, json!({ "error": "invalid_artifact_name" })));
    }
    let (max_artifact, max_request, max_tenant) = crate::quota::artifact_limits();
    if bytes.len() as u64 > max_artifact {
        return Err((
            413,
            json!({ "error": "quota_exceeded", "limit": "artifact_max_bytes" }),
        ));
    }

    let req_usage: u64 = c
            .query(
                "select coalesce(sum(size_bytes), 0)::text from service_request_artifacts where request_id = $1::uuid and deleted_at is null and name != $2",
                &[Some(request_id), Some(name)],
            )
            .map_err(dave::pg)?
            .rows
            .first()
            .and_then(|r| r[0].as_deref())
            .unwrap_or("0")
            .parse()
            .unwrap_or(0);
    if req_usage + (bytes.len() as u64) > max_request {
        return Err((
            413,
            json!({ "error": "quota_exceeded", "limit": "request_max_bytes" }),
        ));
    }

    let tenant_usage: u64 = c
            .query(
                "select coalesce(sum(size_bytes), 0)::text from service_request_artifacts where tenant_id = $1::uuid and deleted_at is null and (request_id != $2::uuid or name != $3)",
                &[Some(tenant), Some(request_id), Some(name)],
            )
            .map_err(dave::pg)?
            .rows
            .first()
            .and_then(|r| r[0].as_deref())
            .unwrap_or("0")
            .parse()
            .unwrap_or(0);
    if tenant_usage + (bytes.len() as u64) > max_tenant {
        return Err((
            413,
            json!({ "error": "quota_exceeded", "limit": "tenant_max_bytes" }),
        ));
    }

    let actual_sha256 = hex::encode(Sha256::digest(bytes));
    if let Some(expected) = expected_sha256 {
        if !expected.eq_ignore_ascii_case(&actual_sha256) {
            return Err((
                422,
                json!({
                    "error": "checksum_mismatch",
                    "expected": expected,
                    "actual": actual_sha256
                }),
            ));
        }
    }

    let dir = root
        .join("artifacts")
        .join(tenant)
        .join(request_id)
        .join(incarnation);
    fs::create_dir_all(&dir).map_err(|_| dave::fail(500, "storage_failed"))?;
    let file_path = dir.join(name);
    fs::write(&file_path, bytes).map_err(|_| dave::fail(500, "storage_failed"))?;

    let size_bytes = bytes.len() as i64;
    c.query(
            "insert into service_request_artifacts (request_id, name, sha256, tenant_id, project_id, incarnation, size_bytes, mime_type, deleted_at)
             values ($1::uuid, $2, $3, $4::uuid, $5::uuid, $6, $7, $8, null)
             on conflict (request_id, name) do update set
                 sha256 = excluded.sha256,
                 tenant_id = excluded.tenant_id,
                 project_id = excluded.project_id,
                 incarnation = excluded.incarnation,
                 size_bytes = excluded.size_bytes,
                 mime_type = excluded.mime_type,
                 deleted_at = null",
            &[
                Some(request_id),
                Some(name),
                Some(&actual_sha256),
                Some(tenant),
                project_id,
                Some(incarnation),
                Some(&size_bytes.to_string()),
                Some(mime_type),
            ],
        )
        .map_err(dave::pg)?;

    Ok((actual_sha256, size_bytes))
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: `publish_op` and `publish_locked` below. Today they refuse
// only Blueprint and CI (`refuse_caller_result`) and record a task's or deployment's result from the caller.
async fn publish_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: PublishInput,
) -> Result<Answer, Answer> {
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &input.agent)?;
        if uuid_shape(&input.request_id).is_none() {
            return Err(dave::not_found());
        }
        if !valid_incarnation(&input.incarnation) {
            return Err((400, json!({ "error": "invalid_incarnation" })));
        }
        if input.status != "succeeded" && input.status != "failed" {
            return Err((400, json!({ "error": "invalid_status" })));
        }

        // The request row stays locked until the result commits, so a cancel and a publication cannot both win
        // (`cancellation.rs`).
        c.batch_execute("begin").map_err(dave::pg)?;
        let published = publish_locked(&mut c, &root, &tenant, &input);
        match published {
            Ok(answer) => {
                c.batch_execute("commit").map_err(dave::pg)?;
                Ok(answer)
            }
            Err(e) => {
                let _ = c.batch_execute("rollback");
                Err(e)
            }
        }
    })
    .await
}

fn publish_locked(
    c: &mut Connection,
    root: &Path,
    tenant: &str,
    input: &PublishInput,
) -> Result<Answer, Answer> {
    {
        let r = c
            .query(
                "select status, project_id::text from service_requests
                 where request_id = $1::uuid and tenant_id = $2::uuid for update",
                &[Some(&input.request_id), Some(tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let current_status = req_row[0].as_deref().unwrap_or("queued");
        let project_id = req_row[1].clone();
        if current_status == "expired" {
            return Err((410, json!({ "error": "request_expired" })));
        }
        if crate::cancellation::canceling_or_canceled(current_status) {
            return Err((
                409,
                json!({ "error": "request_canceled", "status": current_status }),
            ));
        }
        // A Blueprint audit's result comes only from its pinned release, through the dispatcher.
        crate::blueprint::refuse_caller_result(c, &input.request_id)?;
        // A CI result comes only through the dispatcher, with a verified receipt.
        crate::ci_runs::refuse_caller_result(c, &input.request_id)?;

        // Every published artifact's bytes must already be stored. Only an armed defeat hook skips the check.
        for item in &input.artifacts {
            if !valid_artifact_name(&item.name) {
                return Err((400, json!({ "error": "invalid_artifact_name" })));
            }
            if !is_lower_hex(&item.sha256, 64) {
                return Err((400, json!({ "error": "invalid_artifact_sha256" })));
            }

            if !defeat::on(Hook::PublishMetadataBeforeBytes) {
                let file_path = root
                    .join("artifacts")
                    .join(tenant)
                    .join(&input.request_id)
                    .join(&input.incarnation)
                    .join(&item.name);
                if !file_path.exists() {
                    return Err((
                        422,
                        json!({ "error": "artifact_bytes_missing", "name": item.name }),
                    ));
                }
                let bytes = fs::read(&file_path).map_err(|_| dave::fail(500, "storage_failed"))?;
                let actual_hash = hex::encode(Sha256::digest(&bytes));
                if !actual_hash.eq_ignore_ascii_case(&item.sha256) {
                    return Err((
                        422,
                        json!({ "error": "checksum_mismatch", "name": item.name }),
                    ));
                }
            }
        }

        let retention_days = input.retention_days.clamp(1, 90);
        let artifacts: Vec<(String, String)> = input
            .artifacts
            .iter()
            .map(|a| (a.name.clone(), a.sha256.clone()))
            .collect();
        record_result(
            c,
            tenant,
            project_id.as_deref(),
            &input.request_id,
            &input.incarnation,
            &input.status,
            input.summary.as_deref(),
            &input.logs,
            &artifacts,
            retention_days,
        )
    }
}

/// Record a run's result and its artifact list, and move the request to the result's status. The artifacts'
/// bytes are already stored and verified. A retry of the same result answers it with 200; another result answers
/// `409 result_already_published`. A new result answers 201.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_result(
    c: &mut Connection,
    tenant: &str,
    project_id: Option<&str>,
    request_id: &str,
    incarnation: &str,
    status: &str,
    summary: Option<&str>,
    logs: &str,
    artifacts: &[(String, String)],
    retention_days: u64,
) -> Result<Answer, Answer> {
    let scrubbed_logs = scrub_secrets_and_paths(logs);
    let scrubbed_summary = summary.map(scrub_secrets_and_paths);
    let logs_sha256 = hex::encode(Sha256::digest(scrubbed_logs.as_bytes()));

    let mut sorted_artifacts = artifacts.to_vec();
    sorted_artifacts.sort();
    let mut hasher = Sha256::new();
    hasher.update(status);
    hasher.update("\n");
    hasher.update(incarnation);
    hasher.update("\n");
    hasher.update(&logs_sha256);
    hasher.update("\n");
    for a in &sorted_artifacts {
        hasher.update(format!("{}:{}\n", a.0, a.1));
    }
    let result_digest = hex::encode(hasher.finalize());

    // Check if already published
    let existing = c
            .query(
                "select result_digest, status, summary, logs_sha256, retention_policy_version, expires_at::text, incarnation
                 from service_request_results where request_id = $1::uuid",
                &[Some(request_id)],
            )
            .map_err(dave::pg)?;
    if let Some(row) = existing.rows.first() {
        if row[0].as_deref() == Some(&result_digest) {
            // Idempotent replay
            let published = read_result_doc(c, request_id, tenant, project_id, true)?;
            return Ok((200, published));
        }
        // Retries cannot attach another run output
        return Err((409, json!({ "error": "result_already_published" })));
    }

    let expires_interval = format!("{retention_days} days");
    let rights_prov = crate::eula::current_rights_provenance(c, tenant).unwrap_or_else(|_| {
        json!({
            "tenant_id": tenant,
            "terms_version": null,
            "acceptance_id": null,
            "accepted_at": null,
            "recorded_training_permission": false,
            "training_permission": false,
            "data_grants": []
        })
    });
    let rights_prov_str = rights_prov.to_string();

    c.query(
            "insert into service_request_results (request_id, tenant_id, project_id, incarnation, status, summary, logs, logs_sha256, result_digest, retention_policy_version, expires_at, rights_provenance)
             values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8, $9, $10, now() + $11::interval, $12::jsonb)",
            &[
                Some(request_id),
                Some(tenant),
                project_id,
                Some(incarnation),
                Some(status),
                scrubbed_summary.as_deref(),
                Some(&scrubbed_logs),
                Some(&logs_sha256),
                Some(&result_digest),
                Some(RETENTION_POLICY_VERSION),
                Some(&expires_interval),
                Some(&rights_prov_str),
            ],
        )
        .map_err(dave::pg)?;

    c.query(
        "update service_requests
             set status = $1, expires_at = now() + $2::interval, retention_policy_version = $3
             where request_id = $4::uuid",
        &[
            Some(status),
            Some(&expires_interval),
            Some(RETENTION_POLICY_VERSION),
            Some(request_id),
        ],
    )
    .map_err(dave::pg)?;

    // A recorded result keeps its snapshot for the retention window. A cancel makes it due at once
    // (`expire_snapshot_of`). Either way `release_due_snapshots` frees it.
    c.query(
        "update source_snapshots
             set expires_at = now() + $1::interval
             where snapshot_id = (select snapshot_id from service_requests where request_id = $2::uuid)",
        &[Some(&expires_interval), Some(request_id)],
    )
    .map_err(dave::pg)?;

    for item in &sorted_artifacts {
        c.query(
                "insert into service_request_artifacts (request_id, name, sha256, tenant_id, project_id, incarnation, retention_policy_version, expires_at, deleted_at)
                 values ($1::uuid, $2, $3, $4::uuid, $5::uuid, $6, $7, now() + $8::interval, null)
                 on conflict (request_id, name) do update set
                     sha256 = excluded.sha256,
                     incarnation = excluded.incarnation,
                     retention_policy_version = excluded.retention_policy_version,
                     expires_at = excluded.expires_at,
                     deleted_at = null",
                &[
                    Some(request_id),
                    Some(&item.0),
                    Some(&item.1),
                    Some(tenant),
                    project_id,
                    Some(incarnation),
                    Some(RETENTION_POLICY_VERSION),
                    Some(&expires_interval),
                ],
            )
            .map_err(dave::pg)?;
    }

    let published = read_result_doc(c, request_id, tenant, project_id, false)?;
    Ok((201, published))
}

async fn artifact_download_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: ArtifactDownloadInput,
) -> Result<Answer, Answer> {
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &input.agent)?;
        if uuid_shape(&input.request_id).is_none() {
            return Err(dave::not_found());
        }

        let r = c
            .query(
                "select 1 from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&input.request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        if r.rows.is_empty() {
            return Err(dave::not_found());
        }

        let a = c
            .query(
                "select sha256, coalesce(incarnation, '1'), mime_type,
                        expires_at is not null and expires_at < now() as is_expired,
                        deleted_at is not null as is_deleted
                 from service_request_artifacts
                 where request_id = $1::uuid and name = $2",
                &[Some(&input.request_id), Some(&input.name)],
            )
            .map_err(dave::pg)?;
        let Some(row) = a.rows.first() else {
            return Err((404, json!({ "error": "artifact_not_found" })));
        };

        if row[3].as_deref() == Some("t") || row[4].as_deref() == Some("t") {
            return Err((410, json!({ "error": "artifact_expired" })));
        }

        let sha256 = row[0].as_deref().unwrap_or("");
        let incarnation = row[1].as_deref().unwrap_or("1");
        let mime_type = row[2].as_deref().unwrap_or("application/octet-stream");

        let file_path = root
            .join("artifacts")
            .join(&tenant)
            .join(&input.request_id)
            .join(incarnation)
            .join(&input.name);
        if !file_path.exists() {
            return Err((404, json!({ "error": "artifact_not_found" })));
        }
        let bytes = fs::read(&file_path).map_err(|_| dave::fail(500, "storage_failed"))?;

        // Content verification on download: corrupt object detection
        let actual_hash = hex::encode(Sha256::digest(&bytes));
        if !actual_hash.eq_ignore_ascii_case(sha256) {
            return Err((
                500,
                json!({
                    "error": "artifact_corrupted",
                    "expected": sha256,
                    "actual": actual_hash
                }),
            ));
        }

        Ok((
            200,
            json!({
                "name": input.name,
                "sha256": sha256,
                "mime_type": mime_type,
                "size_bytes": bytes.len(),
                "content_base64": BASE64.encode(&bytes),
            }),
        ))
    })
    .await
}

async fn digest_download_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: DigestDownloadInput,
) -> Result<Answer, Answer> {
    if !defeat::on(Hook::AuthorizeByDigest) {
        return Err((403, json!({ "error": "digest_authorization_forbidden" })));
    }
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let r = c
            .query(
                "select a.request_id::text, a.tenant_id::text, coalesce(a.incarnation, '1'), a.name, a.mime_type
                 from service_request_artifacts a
                 where a.sha256 = $1 and a.deleted_at is null
                 limit 1",
                &[Some(&input.digest)],
            )
            .map_err(dave::pg)?;
        let Some(row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let (req_id, tenant_id, incarnation, name, mime_type) = (
            row[0].as_deref().unwrap_or(""),
            row[1].as_deref().unwrap_or(""),
            row[2].as_deref().unwrap_or("1"),
            row[3].as_deref().unwrap_or(""),
            row[4].as_deref().unwrap_or("application/octet-stream"),
        );
        let file_path = root
            .join("artifacts")
            .join(tenant_id)
            .join(req_id)
            .join(incarnation)
            .join(name);
        if !file_path.exists() {
            return Err(dave::not_found());
        }
        let bytes = fs::read(&file_path).map_err(|_| dave::fail(500, "storage_failed"))?;
        Ok((
            200,
            json!({
                "name": name,
                "sha256": input.digest,
                "mime_type": mime_type,
                "size_bytes": bytes.len(),
                "content_base64": BASE64.encode(&bytes),
            }),
        ))
    })
    .await
}

async fn results_get_op(
    pool: &melt_pg::Pool,
    agent: &str,
    request_id: &str,
) -> Result<Answer, Answer> {
    let (pool, agent, request_id) = (pool.clone(), agent.to_string(), request_id.to_string());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&request_id).is_none() {
            return Err(dave::not_found());
        }

        let r = c
            .query(
                "select status from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        if req_row[0].as_deref() == Some("expired") {
            return Err((410, json!({ "error": "result_expired" })));
        }

        let res = c
            .query(
                "select status, summary, logs_sha256, retention_policy_version, expires_at::text,
                        incarnation, created_at::text, project_id::text,
                        expires_at < now() as is_expired,
                        rights_provenance::text
                 from service_request_results
                 where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(row) = res.rows.first() else {
            return Err((404, json!({ "error": "result_unavailable" })));
        };
        if row[8].as_deref() == Some("t") {
            return Err((410, json!({ "error": "result_expired" })));
        }

        let a = c
            .query(
                "select name, sha256, size_bytes from service_request_artifacts where request_id = $1::uuid and deleted_at is null order by name",
                &[Some(&request_id)],
            )
            .map_err(dave::pg)?;
        let artifacts: Vec<Value> = a
            .rows
            .iter()
            .map(|arow| {
                let mut obj = json!({ "name": arow[0], "sha256": arow[1] });
                if let Some(sz) = arow.get(2).and_then(|v| v.as_ref()).and_then(|s| s.parse::<u64>().ok()) {
                    if sz > 0 {
                        obj["size_bytes"] = sz.into();
                    }
                }
                obj
            })
            .collect();

        let live_rights = crate::eula::effective_rights_conn(&mut c, &tenant).ok();
        let mut prov_val = match row.get(9).and_then(|v| v.as_ref()) {
            Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
            None => json!({
                "tenant_id": tenant,
                "recorded_training_permission": false,
                "training_permission": false,
            }),
        };
        if let Some(r) = live_rights {
            prov_val["effective_training_permission"] = r.effective_training_permission.into();
            prov_val["withdrawn"] = r.withdrawn.into();
        } else {
            prov_val["effective_training_permission"] = false.into();
            prov_val["withdrawn"] = false.into();
        }

        let mut doc = json!({
            "request_id": request_id,
            "tenant_id": tenant,
            "status": row[0],
            "incarnation": row[5],
            "retention_policy_version": row[3],
            "expires_at": row[4],
            "created_at": row[6],
            "artifacts": artifacts,
            "rights_provenance": prov_val.clone(),
            "consent_lineage": prov_val,
        });
        if let Some(summary) = &row[1] {
            doc["summary"] = summary.as_str().into();
        }
        if let Some(pid) = &row[7] {
            doc["project_id"] = pid.as_str().into();
        }
        if let Some(ci) = ci_result_view(&mut c, &request_id, row[0].as_deref().unwrap_or(""))? {
            doc["ci"] = ci;
        }
        Ok((200, doc))
    })
    .await
}

async fn logs_get_op(
    pool: &melt_pg::Pool,
    agent: &str,
    request_id: &str,
) -> Result<Answer, Answer> {
    let (pool, agent, request_id) = (pool.clone(), agent.to_string(), request_id.to_string());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&request_id).is_none() {
            return Err(dave::not_found());
        }

        let r = c
            .query(
                "select status from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        if req_row[0].as_deref() == Some("expired") {
            return Err((410, json!({ "error": "logs_expired" })));
        }

        let res = c
            .query(
                "select logs, retention_policy_version, expires_at::text,
                        expires_at < now() as is_expired
                 from service_request_results
                 where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(row) = res.rows.first() else {
            return Err((404, json!({ "error": "logs_unavailable" })));
        };
        if row[3].as_deref() == Some("t") {
            return Err((410, json!({ "error": "logs_expired" })));
        }

        Ok((
            200,
            json!({
                "request_id": request_id,
                "logs": row[0],
                "retention_policy_version": row[1],
                "expires_at": row[2],
            }),
        ))
    })
    .await
}

/// Remove one snapshot's directory and its pin ref `refs/superfield/snapshots/<id>`. Either may be gone already.
pub(crate) fn remove_snapshot_files(
    root: &Path,
    tenant: &str,
    repository: &str,
    snapshot_id: &str,
) {
    if uuid_shape(snapshot_id).is_none() || !valid_component(tenant) || !valid_component(repository)
    {
        return;
    }
    let _ = fs::remove_dir_all(root.join("snapshots").join(tenant).join(snapshot_id));
    let repo = root
        .join("repos")
        .join(tenant)
        .join(format!("{repository}.git"));
    let _ = Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .args([
            "update-ref",
            "-d",
            &format!("refs/superfield/snapshots/{snapshot_id}"),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Make the snapshot of `request_id` due for release now. A cancel calls it in the transaction that ends the
/// request (`cancellation.rs`): nothing of a canceled run is published, so nothing reads its source again. The
/// request keeps its own status and no `expires_at`, so its cancel outcome stays.
pub(crate) fn expire_snapshot_of(c: &mut Connection, request_id: &str) -> Result<(), Answer> {
    if defeat::on(Hook::KeepSnapshotOnCancel) {
        return Ok(());
    }
    c.query(
        "update source_snapshots set expires_at = now()
         where deleted_at is null
           and (expires_at is null or expires_at > now())
           and snapshot_id = (select snapshot_id from service_requests where request_id = $1::uuid)",
        &[Some(request_id)],
    )
    .map_err(dave::pg)?;
    Ok(())
}

/// The most snapshots one sweep releases.
const RELEASE_BATCH: u32 = 200;

/// Release every snapshot that is due, across all tenants: remove its directory and pin ref, then mark its row
/// released. A snapshot a live request still names is kept. The files go first, so a crash between the two leaves
/// the row due and the next sweep finishes it. The cancel path and the dispatcher's loop call this, so a
/// submit-and-cancel loop never needs a caller to run the retention cleanup. Answers how many it released.
pub(crate) fn release_due_snapshots(c: &mut Connection, root: &Path) -> Result<usize, Answer> {
    let due = c
        .query(
            &format!(
                "select s.snapshot_id::text, s.tenant_id::text, s.repository from source_snapshots s
                 where s.deleted_at is null and s.expires_at is not null and s.expires_at <= now()
                   and not exists (select 1 from service_requests r
                       where r.snapshot_id = s.snapshot_id and r.status in {})
                 order by s.expires_at limit $1::int",
                crate::payments::ACTIVE_REQUEST_STATES
            ),
            &[Some(&RELEASE_BATCH.to_string())],
        )
        .map_err(dave::pg)?;
    let mut released = 0;
    for row in &due.rows {
        let (Some(snapshot_id), Some(tenant), Some(repository)) =
            (row[0].as_deref(), row[1].as_deref(), row[2].as_deref())
        else {
            continue;
        };
        remove_snapshot_files(root, tenant, repository, snapshot_id);
        c.query(
            "update source_snapshots set status = 'released', deleted_at = now()
             where snapshot_id = $1::uuid and deleted_at is null",
            &[Some(snapshot_id)],
        )
        .map_err(dave::pg)?;
        released += 1;
    }
    Ok(released)
}

async fn cleanup_retention_op(
    config: &Config,
    pool: &melt_pg::Pool,
    agent: &str,
) -> Result<Answer, Answer> {
    let (pool, root, audit) = (pool.clone(), config.root.clone(), config.audit.clone());
    let agent = agent.to_string();
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;

        // Find expired artifacts
        let a = c
            .query(
                "select request_id::text, coalesce(incarnation, '1'), name, coalesce(size_bytes, 0)::text
                 from service_request_artifacts
                 where tenant_id = $1::uuid and expires_at is not null and expires_at < now() and deleted_at is null",
                &[Some(&tenant)],
            )
            .map_err(dave::pg)?;

        let mut cleaned_artifacts = 0usize;
        let mut bytes_reclaimed = 0u64;
        for row in &a.rows {
            let req_id = row[0].as_deref().unwrap_or("");
            let inc = row[1].as_deref().unwrap_or("1");
            let name = row[2].as_deref().unwrap_or("");
            let sz: u64 = row[3].as_deref().unwrap_or("0").parse().unwrap_or(0);

            let file_path = root.join("artifacts").join(&tenant).join(req_id).join(inc).join(name);
            let _ = fs::remove_file(file_path);
            bytes_reclaimed += sz;
            cleaned_artifacts += 1;

            let _ = c.query(
                "update service_request_artifacts set deleted_at = now() where request_id = $1::uuid and name = $2",
                &[Some(req_id), Some(name)],
            );
        }

        // Find expired requests
        let r = c
            .query(
                "select request_id::text from service_requests
                 where tenant_id = $1::uuid and expires_at is not null and expires_at < now() and status != 'expired'",
                &[Some(&tenant)],
            )
            .map_err(dave::pg)?;

        let cleaned_requests = r.rows.len();
        for row in &r.rows {
            let req_id = row[0].as_deref().unwrap_or("");
            // Expiry leaves admission reservations alone. A request gets `expires_at` only once its result is
            // recorded or it is canceled, and both paths already ended its reservation.
            let _ = c.query(
                "update service_requests set status = 'expired' where request_id = $1::uuid",
                &[Some(req_id)],
            );
        }

        // Find expired snapshots. A request that ends by a cancel makes its snapshot due at once
        // (`expire_snapshot_of`), and the worker's own sweep (`release_due_snapshots`) releases those too.
        let snap_q = c
            .query(
                "select snapshot_id::text, repository, coalesce(size_bytes, 0)::text
                 from source_snapshots
                 where tenant_id = $1::uuid and (
                     (expires_at is not null and expires_at < now())
                     or (status != 'released' and snapshot_id in (
                         select snapshot_id from service_requests
                         where tenant_id = $1::uuid and expires_at is not null and expires_at < now()
                     ))
                 ) and deleted_at is null",
                &[Some(&tenant)],
            )
            .map_err(dave::pg)?;

        let mut cleaned_snapshots = 0usize;
        for row in &snap_q.rows {
            let snap_id = row[0].as_deref().unwrap_or("");
            let repo_name = row[1].as_deref().unwrap_or("");
            let sz: u64 = row[2].as_deref().unwrap_or("0").parse().unwrap_or(0);

            remove_snapshot_files(&root, &tenant, repo_name, snap_id);

            bytes_reclaimed += sz;
            cleaned_snapshots += 1;

            let _ = c.query(
                "update source_snapshots set status = 'released', deleted_at = now() where snapshot_id = $1::uuid",
                &[Some(snap_id)],
            );
        }

        if let Some(audit_log) = audit {
            let entry = AuditEntry {
                action: "artifact.retention_cleanup".to_string(),
                actor_id: format!("agent:{agent}"),
                actor_kind: ActorKind::Agent,
                resource_type: "service_requests".to_string(),
                resource_id: tenant.clone(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            let detail = json!({
                "tenant_id": tenant,
                "policy_version": RETENTION_POLICY_VERSION,
                "cleaned_requests": cleaned_requests,
                "cleaned_artifacts": cleaned_artifacts,
                "cleaned_snapshots": cleaned_snapshots,
                "bytes_reclaimed": bytes_reclaimed,
            });
            let _ = audit_log.record_with_detail(&entry, Some(&detail));
        }

        Ok((
            200,
            json!({
                "tenant_id": tenant,
                "cleaned_requests": cleaned_requests,
                "cleaned_artifacts": cleaned_artifacts,
                "cleaned_snapshots": cleaned_snapshots,
                "bytes_reclaimed": bytes_reclaimed,
                "policy_version": RETENTION_POLICY_VERSION,
            }),
        ))
    })
    .await
}

async fn snapshot_get_op(
    config: &Config,
    pool: &melt_pg::Pool,
    agent: &str,
    request_id: &str,
    expected_digest: Option<&str>,
) -> Result<Answer, Answer> {
    let (pool, root, agent, request_id, expected_digest) = (
        pool.clone(),
        config.root.clone(),
        agent.to_string(),
        request_id.to_string(),
        expected_digest.map(str::to_string),
    );
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&request_id).is_none() {
            return Err(dave::not_found());
        }
        let r = c
            .query(
                "select snapshot_id::text, manifest_digest, repository, commit_sha, project_id::text
                 from service_requests
                 where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let Some(snapshot_id) = req_row[0].as_deref() else {
            return Err((404, json!({ "error": "snapshot_not_found" })));
        };
        let manifest_digest = req_row[1].as_deref().unwrap_or_default();
        if let Some(expected) = &expected_digest {
            if !expected.eq_ignore_ascii_case(manifest_digest) {
                return Err((422, json!({ "error": "foreign_digest_rejected" })));
            }
        }
        let manifest_path = root
            .join("snapshots")
            .join(&tenant)
            .join(snapshot_id)
            .join("manifest.json");
        if !manifest_path.exists() {
            return Err((404, json!({ "error": "snapshot_not_found" })));
        }
        let bytes = fs::read(&manifest_path).map_err(|_| dave::fail(500, "storage_failed"))?;
        let manifest: Value =
            serde_json::from_slice(&bytes).map_err(|_| dave::fail(500, "corrupt_manifest"))?;
        Ok((200, manifest))
    })
    .await
}

fn percent_decode(input: &str) -> String {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn snapshot_file_op(
    config: &Config,
    pool: &melt_pg::Pool,
    agent: &str,
    request_id: &str,
    path: &str,
) -> Result<Answer, Answer> {
    let (pool, root, agent, request_id, path) = (
        pool.clone(),
        config.root.clone(),
        agent.to_string(),
        request_id.to_string(),
        path.to_string(),
    );
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&request_id).is_none() {
            return Err(dave::not_found());
        }
        let decoded = percent_decode(&path);
        // Traversal / malicious path check
        if path.starts_with('/')
            || path.starts_with('\\')
            || path.contains('\\')
            || decoded.starts_with('/')
            || decoded.starts_with('\\')
            || decoded.contains('\\')
        {
            return Err((400, json!({ "error": "invalid_path" })));
        }
        for comp in path.split('/').chain(decoded.split('/')) {
            if comp == ".." || comp == "." || comp == ".git" {
                return Err((400, json!({ "error": "invalid_path" })));
            }
        }
        let r = c
            .query(
                "select snapshot_id::text from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let Some(snapshot_id) = req_row[0].as_deref() else {
            return Err(dave::not_found());
        };
        let snap_dir = root.join("snapshots").join(&tenant).join(snapshot_id);
        let files_dir = snap_dir.join("files");
        let file_path = files_dir.join(&path);
        if !file_path.exists() || !file_path.starts_with(&files_dir) {
            return Err((404, json!({ "error": "file_not_found" })));
        }
        let bytes = fs::read(&file_path).map_err(|_| dave::fail(500, "storage_failed"))?;
        let actual_sha = hex::encode(Sha256::digest(&bytes));

        // Content verification against manifest
        let manifest_path = snap_dir.join("manifest.json");
        if manifest_path.exists() {
            if let Ok(manifest_bytes) = fs::read(&manifest_path) {
                if let Ok(manifest) = serde_json::from_slice::<SnapshotManifest>(&manifest_bytes) {
                    if let Some(entry) = manifest.files.iter().find(|f| f.path == path) {
                        if !entry.sha256.eq_ignore_ascii_case(&actual_sha) {
                            return Err((
                                500,
                                json!({
                                    "error": "file_corrupted",
                                    "expected": entry.sha256,
                                    "actual": actual_sha
                                }),
                            ));
                        }
                    }
                }
            }
        }

        Ok((
            200,
            json!({
                "path": path,
                "sha256": actual_sha,
                "size_bytes": bytes.len(),
                "content_base64": BASE64.encode(&bytes),
            }),
        ))
    })
    .await
}

// SCOUT(platform-remove-caller-as-executor-routes) EDIT: with POST /dispatch gone, `advance` is always false; drop the flag, the step
// branch and the `dispatcher` clone (unless an executor principal route is kept).
/// One request's dispatch record, after one step when `advance` is set. Scoped to the caller's tenant.
async fn dispatch_op(
    config: &Config,
    pool: &melt_pg::Pool,
    agent: &str,
    id: &str,
    advance: bool,
) -> Result<Answer, Answer> {
    let (pool, agent, id) = (pool.clone(), agent.to_string(), id.to_string());
    let dispatcher = config.dispatcher.clone();
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &agent)?;
        if uuid_shape(&id).is_none() {
            return Err(dave::not_found());
        }
        let owned = c
            .query(
                "select 1 from service_requests where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        if owned.rows.is_empty() {
            return Err(dave::not_found());
        }
        if advance {
            let Some(d) = dispatcher else {
                return Err((503, json!({ "error": "executor_unavailable" })));
            };
            if let Some(dispatch_id) = crate::dispatch::ensure(&mut c, &id)? {
                d.step(&mut c, &dispatch_id)?;
            }
        }
        let doc = crate::dispatch::doc(&mut c, &id, &tenant)?.ok_or_else(dave::not_found)?;
        Ok((200, doc))
    })
    .await
}

/// The retained source a request pinned at admission: its snapshot manifest on disk, and the Git pin ref that keeps
/// its commit alive. Execution and dispatch read this, never a branch, so a moved or deleted ref changes nothing.
pub(crate) fn verify_retained_source(
    root: &Path,
    tenant: &str,
    repository: &str,
    snapshot_id: &str,
) -> Result<SnapshotManifest, Answer> {
    let repo = root
        .join("repos")
        .join(tenant)
        .join(format!("{repository}.git"));
    // Verify snapshot on disk exists
    let snap_dir = root.join("snapshots").join(tenant).join(snapshot_id);
    let manifest_path = snap_dir.join("manifest.json");
    // SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: after a restore from a backup without `snapshots/`
    // every queued or running request lands here; either the backup copies snapshots, or this answer is the documented
    // restore behaviour named in architecture.md's backup scope.
    if !manifest_path.exists() {
        return Err((500, json!({ "error": "snapshot_storage_missing" })));
    }
    let manifest_bytes = fs::read(&manifest_path).map_err(|_| dave::fail(500, "storage_failed"))?;
    let manifest: SnapshotManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| dave::fail(500, "corrupt_manifest"))?;

    // Verify durable git pin ref exists
    let pin_check = Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .args(["rev-parse", "--verify", &manifest.pinned_ref])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output();
    if !matches!(pin_check, Ok(o) if o.status.success()) {
        return Err((500, json!({ "error": "pinned_ref_missing" })));
    }

    Ok(manifest)
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: worker side of the caller `execute` route; delete.
async fn execute_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: ExecuteInput,
) -> Result<Answer, Answer> {
    let (pool, root) = (pool.clone(), config.root.clone());
    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, &input.agent)?;
        if uuid_shape(&input.request_id).is_none() {
            return Err(dave::not_found());
        }
        let r = c
            .query(
                "select status, repository, commit_sha, snapshot_id::text, manifest_digest
                 from service_requests
                 where request_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&input.request_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(req_row) = r.rows.first() else {
            return Err(dave::not_found());
        };
        let status = req_row[0].as_deref().unwrap_or("queued");
        let repository = req_row[1].as_deref().unwrap_or("");
        let commit_sha = req_row[2].as_deref().unwrap_or("");
        let snapshot_id = req_row[3].as_deref().unwrap_or("");
        let manifest_digest = req_row[4].as_deref().unwrap_or("");

        if crate::cancellation::canceling_or_canceled(status) {
            return Err((
                409,
                json!({ "error": "request_canceled", "status": status }),
            ));
        }
        if status == "expired" {
            return Err((410, json!({ "error": "request_expired" })));
        }

        let repo = root
            .join("repos")
            .join(&tenant)
            .join(format!("{repository}.git"));

        // DEFEAT HOOK (test build only, `defeat.rs`): replace the retained snapshot with a later ref lookup.
        if defeat::on(Hook::LookupCurrentRef) {
            let ref_out = Command::new("git")
                .arg("--git-dir")
                .arg(&repo)
                .args(["rev-parse", "--verify", "refs/heads/main"])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output();
            let current_sha = match ref_out {
                Ok(o) if o.status.success() => {
                    String::from_utf8_lossy(&o.stdout).trim().to_string()
                }
                _ => {
                    return Err((
                        422,
                        json!({
                            "error": "source_lost",
                            "detail": "ref_lookup_failed",
                            "ref": "refs/heads/main"
                        }),
                    ));
                }
            };
            if current_sha != commit_sha {
                return Ok((
                    200,
                    json!({
                        "status": "running",
                        "request_id": input.request_id,
                        "source_changed": true,
                        "executed_commit": current_sha,
                        "original_commit": commit_sha,
                    }),
                ));
            }
        }

        // Standard execution from accepted snapshot
        if let Some(expected) = &input.expected_manifest_digest {
            if !expected.eq_ignore_ascii_case(manifest_digest) {
                return Err((422, json!({ "error": "foreign_digest_rejected" })));
            }
        }

        let manifest = verify_retained_source(&root, &tenant, repository, snapshot_id)?;

        // Transition status to running if queued
        if status == "queued" {
            c.query(
                "update service_requests set status = 'running' where request_id = $1::uuid",
                &[Some(&input.request_id)],
            )
            .map_err(dave::pg)?;
        }

        Ok((
            200,
            json!({
                "status": "running",
                "request_id": input.request_id,
                "snapshot_id": snapshot_id,
                "commit_sha": commit_sha,
                "tree_sha": manifest.tree_sha,
                "manifest_digest": manifest_digest,
                "files_count": manifest.files.len(),
                "retained_source": true,
            }),
        ))
    })
    .await
}

fn read_result_doc(
    c: &mut Connection,
    request_id: &str,
    tenant: &str,
    project_id: Option<&str>,
    replayed: bool,
) -> Result<Value, Answer> {
    let res = c
        .query(
            "select status, summary, logs_sha256, retention_policy_version, expires_at::text, incarnation, created_at::text, rights_provenance::text
             from service_request_results where request_id = $1::uuid and tenant_id = $2::uuid",
            &[Some(request_id), Some(tenant)],
        )
        .map_err(dave::pg)?;
    let row = res.rows.first().ok_or_else(dave::not_found)?;
    let a = c
        .query(
            "select name, sha256, size_bytes from service_request_artifacts where request_id = $1::uuid and deleted_at is null order by name",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let artifacts: Vec<Value> = a
        .rows
        .iter()
        .map(|arow| {
            let mut obj = json!({ "name": arow[0], "sha256": arow[1] });
            if let Some(sz) = arow
                .get(2)
                .and_then(|v| v.as_ref())
                .and_then(|s| s.parse::<u64>().ok())
            {
                if sz > 0 {
                    obj["size_bytes"] = sz.into();
                }
            }
            obj
        })
        .collect();

    let live_rights = crate::eula::effective_rights_conn(c, tenant).ok();
    let mut prov_val = match row.get(7).and_then(|v| v.as_ref()) {
        Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
        None => json!({
            "tenant_id": tenant,
            "recorded_training_permission": false,
            "training_permission": false,
        }),
    };
    if let Some(r) = live_rights {
        prov_val["effective_training_permission"] = r.effective_training_permission.into();
        prov_val["withdrawn"] = r.withdrawn.into();
    } else {
        prov_val["effective_training_permission"] = false.into();
        prov_val["withdrawn"] = false.into();
    }

    let mut doc = json!({
        "request_id": request_id,
        "tenant_id": tenant,
        "status": row[0],
        "incarnation": row[5],
        "retention_policy_version": row[3],
        "expires_at": row[4],
        "created_at": row[6],
        "artifacts": artifacts,
        "replayed": replayed,
        "rights_provenance": prov_val.clone(),
        "consent_lineage": prov_val,
    });
    if let Some(summary) = &row[1] {
        doc["summary"] = summary.as_str().into();
    }
    if let Some(pid) = project_id {
        doc["project_id"] = pid.into();
    }
    if let Some(ci) = ci_result_view(c, request_id, row[0].as_deref().unwrap_or(""))? {
        doc["ci"] = ci;
    }
    Ok(doc)
}

/// A CI result's view: whether it is green, and which receipt made it so (`ci_runs.rs`). `None` for other kinds.
fn ci_result_view(
    c: &mut Connection,
    request_id: &str,
    status: &str,
) -> Result<Option<Value>, Answer> {
    let k = c
        .query(
            "select kind, params::text from service_requests where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = k.rows.first().filter(|r| r[0].as_deref() == Some("ci")) else {
        return Ok(None);
    };
    let params: Value = row[1]
        .as_deref()
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or_default();
    crate::ci_runs::doc(c, request_id, status, &params).map(Some)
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

pub use crate::snapshot_admit::pin_and_materialize_snapshot;

/// Whether a ref of the repository reaches `sha`.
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
    request_version, status, agent_id::text, created_at::text, project_id::text,
    retention_policy_version, expires_at::text, price_version::text, usage_identity,
    snapshot_id::text, manifest_digest,
    (select d.operation_id from service_request_dispatches d where d.request_id = service_requests.request_id),
    (select d.tool_version from service_request_dispatches d where d.request_id = service_requests.request_id),
    (select d.status from service_request_dispatches d where d.request_id = service_requests.request_id)";

/// One record and its artifacts, or `None`.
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
            "select name, sha256, size_bytes from service_request_artifacts where request_id = $1::uuid and deleted_at is null order by name",
            &[Some(&id)],
        )
        .map_err(dave::pg)?;
    let artifacts: Vec<Value> = a
        .rows
        .iter()
        .map(|arow| {
            let mut obj = json!({ "name": arow[0], "sha256": arow[1] });
            if let Some(sz) = arow
                .get(2)
                .and_then(|v| v.as_ref())
                .and_then(|s| s.parse::<u64>().ok())
            {
                if sz > 0 {
                    obj["size_bytes"] = sz.into();
                }
            }
            obj
        })
        .collect();

    let mut doc = json!({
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
    });
    if let Some(pid) = &row[10] {
        doc["project_id"] = pid.as_str().into();
    }
    if let Some(rp) = &row[11] {
        doc["retention_policy_version"] = rp.as_str().into();
    }
    if let Some(exp) = &row[12] {
        doc["expires_at"] = exp.as_str().into();
    }
    if let Some(pv) = row.get(13).and_then(|v| v.as_ref()) {
        if let Ok(num) = pv.parse::<u32>() {
            doc["price_version"] = num.into();
        }
    }
    if let Some(uid) = row.get(14).and_then(|v| v.as_ref()) {
        doc["usage_identity"] = uid.as_str().into();
    }
    if let Some(sid) = row.get(15).and_then(|v| v.as_ref()) {
        doc["snapshot_id"] = sid.as_str().into();
    }
    if let Some(md) = row.get(16).and_then(|v| v.as_ref()) {
        doc["manifest_digest"] = md.as_str().into();
    }
    // The dispatch identity admission pinned (`dispatch.rs`), when the request has one.
    for (i, field) in [
        (17, "operation_id"),
        (18, "tool_version"),
        (19, "dispatch_status"),
    ] {
        if let Some(v) = row.get(i).and_then(|v| v.as_ref()) {
            doc[field] = v.as_str().into();
        }
    }
    // The request's cancel and how far it reconciled (`cancellation.rs`), when it has one.
    if let Some(k) = crate::cancellation::doc(c, &id)? {
        doc["cancellation"] = k;
    }
    // A CI request says whether it is green, and which receipt made it so (`ci_runs.rs`).
    if col(1) == "ci" {
        doc["ci"] = crate::ci_runs::doc(c, &id, &col(7), &params)?;
    }
    Ok(Some(doc))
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
            workflow_digest: (kind == Kind::Ci).then(|| format!("sha256:{}", "a".repeat(64))),
            tenant_override: None,
            origin: "http://localhost".into(),
            caller_scopes: vec!["agent:self".into()],
        }
    }

    #[test]
    fn a_ci_request_pins_a_workflow_digest_and_no_other_kind_takes_one() {
        let mut ci = sub(Kind::Ci, "unit");
        let pinned = ci.digest();
        ci.workflow_digest = Some(format!("sha256:{}", "b".repeat(64)));
        assert!(ci.check().is_ok());
        assert_ne!(ci.digest(), pinned, "another workflow is another request");
        ci.workflow_digest = Some("b".repeat(64));
        assert_eq!(ci.check(), Err("invalid_workflow_digest".into()));
        ci.workflow_digest = None;
        assert_eq!(ci.check(), Err("invalid_workflow_digest".into()));
        let mut task = sub(Kind::Task, "unit");
        task.workflow_digest = Some(format!("sha256:{}", "b".repeat(64)));
        assert_eq!(task.check(), Err("unknown_field".into()));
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

    #[test]
    fn scrubbing_removes_secrets_and_host_paths() {
        let input = "Build failed at /drive2/home/lucas/tmp/file.txt with Bearer secret-tok-123 and password=supersecret";
        let scrubbed = scrub_secrets_and_paths(input);
        assert!(!scrubbed.contains("/drive2/home/lucas"));
        assert!(!scrubbed.contains("secret-tok-123"));
        assert!(!scrubbed.contains("supersecret"));
        assert!(scrubbed.contains("[HOST_PATH]"));
        assert!(scrubbed.contains("[REDACTED]"));

        let pem = "Found key:\n-----BEGIN EC PRIVATE KEY-----\nABC123XYZ\n-----END EC PRIVATE KEY-----\nDone";
        let scrubbed_pem = scrub_secrets_and_paths(pem);
        assert!(!scrubbed_pem.contains("ABC123XYZ"));
        assert!(scrubbed_pem.contains("[REDACTED PRIVATE KEY]"));
    }

    #[test]
    fn artifact_and_incarnation_names_are_checked() {
        assert!(valid_artifact_name("report.json"));
        assert!(valid_artifact_name("test-output_1.txt"));
        assert!(!valid_artifact_name("../escape"));
        assert!(!valid_artifact_name("/root/file"));
        assert!(!valid_artifact_name("."));
        assert!(!valid_artifact_name(".."));
        assert!(valid_incarnation("1"));
        assert!(valid_incarnation("run-2"));
        assert!(!valid_incarnation("../bad"));
        assert!(!valid_incarnation("."));
        assert!(!valid_incarnation(".."));
        assert!(!valid_incarnation(""));
    }
}
