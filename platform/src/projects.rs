//! Project lifecycle and service enablement (`platform/docs/prd.md`, `platform/docs/architecture.md`).
//!
//! A project is the basic unit of code and services in Superfield. It belongs to one tenant, contains
//! one or more repositories on the Superfield remote, and allows independent enablement of services
//! (`audit`, `ci`, `task`, `app`).
//!
//! **Rules this module keeps:**
//! - Tenant-scoped project identity: each project belongs to the caller's tenant.
//! - Repository association: repositories in the tenant can be attached to a project. Old Git URLs
//!   (`/git/<tenant_id>/<name>.git`) and source identity are preserved.
//! - Explicit service enablement: services start disabled until explicitly enabled by an authorized caller.
//! - Attributable audit: project creation, repository attachment, service enablement, and disablement
//!   produce immutable audit log entries.
//! - Refuses cross-tenant requests and disabled-service requests before any expensive work.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{Request, Response, StatusCode};
use melt_pg::Connection;
use melt_quic::Call;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::wire::valid_component;
use crate::worker::Config;

const MAX_BODY: usize = 8 * 1024;

pub fn normalize_service(service: &str) -> Option<&'static str> {
    match service {
        "audit" => Some("audit"),
        "ci" => Some("ci"),
        "task" => Some("task"),
        "app" | "deployment" => Some("app"),
        _ => None,
    }
}

pub fn valid_project_name(name: &str) -> bool {
    valid_component(name)
}

fn refuse(status: StatusCode, code: &str) -> Response {
    dave::refuse(status, code)
}

// ---- Edge API Handlers ----

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: the body `tenant`, `tenant_id` and `owner` fields here and in
// `ProjectAttachReq` and `ServiceEnableReq` exist only for the defeat build (`Hook::TrustBodyTenant`); gate them, and
// the `tenant_override` path in `resolve_tenant`, behind the same `defeat-hooks` cargo feature.
#[derive(Deserialize, Serialize)]
struct ProjectCreateReq {
    name: Option<String>,
    tenant: Option<String>,
    tenant_id: Option<String>,
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: gate `tenant`, `tenant_id` and `owner` behind the `defeat-hooks` cargo
// feature (see the marker on ProjectCreateReq).
#[derive(Deserialize, Serialize)]
struct ProjectAttachReq {
    repository: Option<String>,
    name: Option<String>,
    tenant: Option<String>,
    tenant_id: Option<String>,
    owner: Option<String>,
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: gate `tenant` and `tenant_id` behind the `defeat-hooks` cargo feature.
#[derive(Deserialize, Serialize)]
struct ServiceEnableReq {
    service: Option<String>,
    tenant: Option<String>,
    tenant_id: Option<String>,
}

/// `POST /v1/projects`: Create a project in the caller's tenant.
pub async fn create(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let doc = dave::body_json(req, MAX_BODY).await.unwrap_or(json!({}));
    let parsed: ProjectCreateReq = match serde_json::from_value(doc) {
        Ok(p) => p,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_body"),
    };
    let name = parsed.name.unwrap_or_else(|| "default".to_string());
    if !valid_project_name(&name) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_project_name");
    }
    let body_tenant = parsed.tenant.or(parsed.tenant_id);
    let tenant_override = body_tenant;

    let payload = json!({
        "agent": agent,
        "name": name,
        "tenant_override": tenant_override,
    });
    dave::worker(&api, "project.create", &payload, &trace).await
}

/// `GET /v1/projects/:id`: Get project details.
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
    let trace = dave::trace_of(&req);
    let payload = json!({
        "agent": agent,
        "project_id": id,
    });
    dave::worker(&api, "project.get", &payload, &trace).await
}

/// `GET /v1/projects`: List projects for caller's tenant.
pub async fn list(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let payload = json!({
        "agent": agent,
    });
    dave::worker(&api, "project.list", &payload, &trace).await
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: drop the `/attach` alias spelling from this doc line.
/// `POST /v1/projects/:id/repos` or `POST /v1/projects/:id/attach`: Attach a repository to project.
pub async fn attach(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(project_id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let trace = dave::trace_of(&req);
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let parsed: ProjectAttachReq = match serde_json::from_value(doc) {
        Ok(p) => p,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_body"),
    };
    let Some(repo) = parsed.repository.or(parsed.name) else {
        return refuse(StatusCode::BAD_REQUEST, "repository_required");
    };
    if !valid_component(&repo) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_repository");
    }
    let body_tenant = parsed.tenant.or(parsed.tenant_id).or(parsed.owner);
    let tenant_override = body_tenant;

    let payload = json!({
        "agent": agent,
        "project_id": project_id,
        "repository": repo,
        "tenant_override": tenant_override,
    });
    dave::worker(&api, "project.attach", &payload, &trace).await
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: drop the `:id/enable` alias spelling from this doc line.
/// `POST /v1/projects/:id/enable` or `POST /v1/projects/:id/services/:service/enable`: Enable a service.
pub async fn enable(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(project_id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let trace = dave::trace_of(&req);
    let service_from_param = req.param("service").and_then(normalize_service);
    let (service, body_tenant) = if let Some(s) = service_from_param {
        (s.to_string(), None)
    } else {
        let Some(doc) = dave::body_json(req, MAX_BODY).await else {
            return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
        };
        let parsed: ServiceEnableReq = match serde_json::from_value(doc) {
            Ok(p) => p,
            Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_body"),
        };
        let Some(s) = parsed.service.as_deref().and_then(normalize_service) else {
            return refuse(StatusCode::BAD_REQUEST, "invalid_service");
        };
        (s.to_string(), parsed.tenant.or(parsed.tenant_id))
    };

    let payload = json!({
        "agent": agent,
        "project_id": project_id,
        "service": service,
        "tenant_override": body_tenant,
    });
    dave::worker(&api, "project.enable", &payload, &trace).await
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: drop the `:id/disable` alias spelling from this doc line.
/// `POST /v1/projects/:id/disable` or `POST /v1/projects/:id/services/:service/disable`: Disable a service.
pub async fn disable(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(project_id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let trace = dave::trace_of(&req);
    let service_from_param = req.param("service").and_then(normalize_service);
    let (service, body_tenant) = if let Some(s) = service_from_param {
        (s.to_string(), None)
    } else {
        let Some(doc) = dave::body_json(req, MAX_BODY).await else {
            return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
        };
        let parsed: ServiceEnableReq = match serde_json::from_value(doc) {
            Ok(p) => p,
            Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_body"),
        };
        let Some(s) = parsed.service.as_deref().and_then(normalize_service) else {
            return refuse(StatusCode::BAD_REQUEST, "invalid_service");
        };
        (s.to_string(), parsed.tenant.or(parsed.tenant_id))
    };

    let payload = json!({
        "agent": agent,
        "project_id": project_id,
        "service": service,
        "tenant_override": body_tenant,
    });
    dave::worker(&api, "project.disable", &payload, &trace).await
}

// ---- The Worker Op ----

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (None, _) => (503, json!({ "error": "projects_unavailable" })),
        (Some(_), Err(_)) => (400, json!({ "error": "bad_request" })),
        (Some(ledger), Ok(input)) => handle(config, &ledger.pool, &op, input).await,
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

async fn handle(config: &Config, pool: &melt_pg::Pool, op: &str, input: Value) -> Answer {
    let result = match op {
        "project.create" => create_op(config, pool, input).await,
        "project.get" => get_op(pool, input).await,
        "project.list" => list_op(pool, input).await,
        "project.attach" => attach_op(config, pool, input).await,
        "project.enable" => enable_op(config, pool, input).await,
        "project.disable" => disable_op(config, pool, input).await,
        _ => Err((404, json!({ "error": "unknown_operation" }))),
    };
    result.unwrap_or_else(|e| e)
}

/// The caller's tenant, from its authenticated agent. A body-supplied tenant must name that same tenant, or the
/// answer is 404. Only an armed defeat hook trusts the body instead (`defeat.rs`), which the shipped build lacks.
fn resolve_tenant(
    c: &mut Connection,
    agent: &str,
    tenant_override: Option<&str>,
) -> Result<String, Answer> {
    let actual_tenant = dave::tenant(c, agent)?;
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: gate this `tenant_override` path (the hook and the 404 branch)
    // behind the `defeat-hooks` cargo feature, with the `tenant_override` payload keys the edge handlers send (create, attach,
    // enable, disable) and the `input["tenant_override"]` reads in the worker ops.
    if let Some(t_over) = tenant_override {
        if defeat::on(Hook::TrustBodyTenant) {
            return Ok(t_over.to_string());
        }
        if t_over != actual_tenant {
            return Err((404, json!({ "error": "not_found" })));
        }
    }
    Ok(actual_tenant)
}

async fn create_op(config: &Config, pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    let pool = pool.clone();
    let audit = config.audit.clone();
    dave::blocking(move || {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let name = input["name"].as_str().ok_or_else(dave::not_found)?;
        let tenant_over = input["tenant_override"].as_str();

        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = resolve_tenant(&mut c, agent, tenant_over)?;

        let project_id = uuid::Uuid::new_v4().to_string();
        let inserted = c
            .query(
                "insert into projects (project_id, tenant_id, name)
                 values ($1::uuid, $2::uuid, $3)
                 on conflict (tenant_id, name) do nothing
                 returning project_id::text, created_at::text",
                &[Some(&project_id), Some(&tenant), Some(name)],
            )
            .map_err(dave::pg)?;

        if inserted.rows.is_empty() {
            return Err((409, json!({ "error": "project_already_exists" })));
        }

        let created_at = inserted.rows[0][1].clone().unwrap_or_default();
        let detail = json!({
            "tenant_id": tenant,
            "project_id": project_id,
            "name": name,
        });

        Ok((
            (
                201,
                json!({
                    "project_id": project_id,
                    "tenant_id": tenant,
                    "name": name,
                    "services": {
                        "audit": false,
                        "ci": false,
                        "task": false,
                        "app": false,
                    },
                    "created_at": created_at,
                }),
            ),
            audit,
            "project.create",
            agent.to_string(),
            project_id,
            detail,
        ))
    })
    .await
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: `project.create` commits above, then this audit is written
    // with its error discarded; write it in the create transaction, or refuse when it cannot be written.
    .map(|(res, audit, action, agent, project_id, detail)| {
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: action.to_string(),
                actor_id: format!("agent:{agent}"),
                actor_kind: ActorKind::Agent,
                resource_type: "project".to_string(),
                resource_id: project_id,
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            let _ = log.record_with_detail(&entry, Some(&detail));
        }
        res
    })
}

async fn get_op(pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    let pool = pool.clone();
    dave::blocking(move || {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let project_id = input["project_id"].as_str().ok_or_else(dave::not_found)?;
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, agent)?;

        let r = c
            .query(
                "select project_id::text, tenant_id::text, name, created_at::text
                 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(project_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        let Some(row) = r.rows.first() else {
            return Err(dave::not_found());
        };

        let repos = c
            .query(
                "select name from repos where project_id = $1::uuid and tenant_id = $2::uuid order by name",
                &[Some(project_id), Some(&tenant)],
            )
            .map_err(dave::pg)?
            .rows
            .into_iter()
            .filter_map(|r| r[0].clone())
            .collect::<Vec<_>>();

        let mut services: HashMap<String, bool> = HashMap::from([
            ("audit".to_string(), false),
            ("ci".to_string(), false),
            ("task".to_string(), false),
            ("app".to_string(), false),
        ]);
        let s_rows = c
            .query(
                "select service, enabled from project_services where project_id = $1::uuid",
                &[Some(project_id)],
            )
            .map_err(dave::pg)?;
        for s in s_rows.rows {
            if let (Some(name), Some(enabled)) = (s[0].as_deref(), s[1].as_deref()) {
                let norm = if name == "deployment" { "app" } else { name };
                services.insert(norm.to_string(), enabled == "t");
            }
        }

        Ok((200, json!({
            "project_id": row[0],
            "tenant_id": row[1],
            "name": row[2],
            "created_at": row[3],
            "repositories": repos,
            "services": services,
        })))
    })
    .await
}

async fn list_op(pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    let pool = pool.clone();
    dave::blocking(move || {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, agent)?;

        let r = c
            .query(
                "select project_id::text, tenant_id::text, name, created_at::text
                 from projects where tenant_id = $1::uuid order by created_at",
                &[Some(&tenant)],
            )
            .map_err(dave::pg)?;

        let mut list = Vec::new();
        for row in r.rows {
            let pid = row[0].as_deref().unwrap_or_default();
            let repos = c
                .query(
                    "select name from repos where project_id = $1::uuid and tenant_id = $2::uuid order by name",
                    &[Some(pid), Some(&tenant)],
                )
                .map_err(dave::pg)?
                .rows
                .into_iter()
                .filter_map(|r| r[0].clone())
                .collect::<Vec<_>>();

            let mut services: HashMap<String, bool> = HashMap::from([
                ("audit".to_string(), false),
                ("ci".to_string(), false),
                ("task".to_string(), false),
                ("app".to_string(), false),
            ]);
            let s_rows = c
                .query(
                    "select service, enabled from project_services where project_id = $1::uuid",
                    &[Some(pid)],
                )
                .map_err(dave::pg)?;
            for s in s_rows.rows {
                if let (Some(name), Some(enabled)) = (s[0].as_deref(), s[1].as_deref()) {
                    let norm = if name == "deployment" { "app" } else { name };
                    services.insert(norm.to_string(), enabled == "t");
                }
            }

            list.push(json!({
                "project_id": row[0],
                "tenant_id": row[1],
                "name": row[2],
                "created_at": row[3],
                "repositories": repos,
                "services": services,
            }));
        }

        Ok((200, json!(list)))
    })
    .await
}

async fn attach_op(config: &Config, pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    let pool = pool.clone();
    let audit = config.audit.clone();
    dave::blocking(move || {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let project_id = input["project_id"].as_str().ok_or_else(dave::not_found)?;
        let repository = input["repository"].as_str().ok_or_else(dave::not_found)?;
        let tenant_over = input["tenant_override"].as_str();

        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = resolve_tenant(&mut c, agent, tenant_over)?;

        // Verify project exists in tenant
        let p_check = c
            .query(
                "select 1 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(project_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        if p_check.rows.is_empty() {
            return Err(dave::not_found());
        }

        // Verify repository exists in tenant
        let r_check = c
            .query(
                "select 1 from repos where tenant_id = $1::uuid and name = $2",
                &[Some(&tenant), Some(repository)],
            )
            .map_err(dave::pg)?;
        if r_check.rows.is_empty() {
            return Err(dave::not_found());
        }

        c.query(
            "update repos set project_id = $1::uuid where tenant_id = $2::uuid and name = $3",
            &[Some(project_id), Some(&tenant), Some(repository)],
        )
        .map_err(dave::pg)?;

        let detail = json!({
            "tenant_id": tenant,
            "project_id": project_id,
            "repository": repository,
        });

        Ok((
            (
                200,
                json!({
                    "project_id": project_id,
                    "repository": repository,
                    "attached": true,
                }),
            ),
            audit,
            "project.attach_repo",
            agent.to_string(),
            project_id.to_string(),
            detail,
        ))
    })
    .await
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: `project.attach_repo` audit is best effort; write it in the
    // attach transaction, or refuse.
    .map(|(res, audit, action, agent, project_id, detail)| {
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: action.to_string(),
                actor_id: format!("agent:{agent}"),
                actor_kind: ActorKind::Agent,
                resource_type: "project".to_string(),
                resource_id: project_id,
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            let _ = log.record_with_detail(&entry, Some(&detail));
        }
        res
    })
}

async fn enable_op(config: &Config, pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    set_service_op(config, pool, input, true).await
}

async fn disable_op(config: &Config, pool: &melt_pg::Pool, input: Value) -> Result<Answer, Answer> {
    set_service_op(config, pool, input, false).await
}

async fn set_service_op(
    config: &Config,
    pool: &melt_pg::Pool,
    input: Value,
    enabled: bool,
) -> Result<Answer, Answer> {
    let pool = pool.clone();
    let audit = config.audit.clone();
    let action_name = if enabled {
        "project.enable_service"
    } else {
        "project.disable_service"
    };
    dave::blocking(move || {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let project_id = input["project_id"].as_str().ok_or_else(dave::not_found)?;
        let service = input["service"].as_str().ok_or_else(dave::not_found)?;
        let tenant_over = input["tenant_override"].as_str();

        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = resolve_tenant(&mut c, agent, tenant_over)?;

        // Verify project exists in tenant
        let p_check = c
            .query(
                "select 1 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(project_id), Some(&tenant)],
            )
            .map_err(dave::pg)?;
        if p_check.rows.is_empty() {
            return Err(dave::not_found());
        }

        let norm = normalize_service(service).unwrap_or(service);
        let enabled_str = if enabled { "true" } else { "false" };
        c.query(
            "insert into project_services (project_id, service, enabled, updated_at)
             values ($1::uuid, $2, $3::boolean, now())
             on conflict (project_id, service) do update set enabled = $3::boolean, updated_at = now()",
            &[Some(project_id), Some(norm), Some(enabled_str)],
        )
        .map_err(dave::pg)?;

        let detail = json!({
            "tenant_id": tenant,
            "project_id": project_id,
            "service": norm,
            "enabled": enabled,
        });

        Ok(((200, json!({
            "project_id": project_id,
            "service": norm,
            "enabled": enabled,
        })), audit, action_name, agent.to_string(), project_id.to_string(), detail))
    })
    .await
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: service enable/disable audit is best effort; write it in the
    // same transaction as the service change, or refuse.
    .map(|(res, audit, action, agent, project_id, detail)| {
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: action.to_string(),
                actor_id: format!("agent:{agent}"),
                actor_kind: ActorKind::Agent,
                resource_type: "project".to_string(),
                resource_id: project_id,
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            let _ = log.record_with_detail(&entry, Some(&detail));
        }
        res
    })
}
