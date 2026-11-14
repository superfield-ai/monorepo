//! The customer edge and the public API of live customer deployments (feature
//! `platform-deploy-live-traffic-and-health`; `platform/docs/architecture.md`, "Live traffic, telemetry and health
//! of customer deployments").
//!
//! **The customer edge.** A second melt-http listener, `PLATFORM_CUSTOMER_BIND`, that carries a request for a customer
//! domain to the upstream of the promoted route. Platform's own API listener never serves customer domains, and
//! this listener serves no Platform route. For every request it reads the route record, the domain claim and the
//! upstream (`deploy_executor::resolve`), so a rollback, a suspension and a released claim take effect at once. One
//! organisation owns a domain: a route whose claim is missing or held by another application is refused (421).
//! The proxy is melt-http's own client and server (buy versus build: melt-http is the HTTP building block Melt
//! already ships, so no proxy was written). Plain HTTP is served on loopback only, as the API listener is.
//!
//! **The API.** `GET /v1/projects/:id/applications`, `GET /v1/projects/:id/applications/:name/health` and
//! `DELETE /v1/projects/:id/applications/:name`, all for a claimed agent of the project's tenant. The tenant comes
//! from the agent record on every call. A project of another tenant answers the same 404 as one that does not
//! exist, and the attempt is audited.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{
    header, text, BoxFuture, Client, Method, Middleware, Next, Request, Response, Router, Server,
    StatusCode,
};
use melt_quic::Call;
use serde_json::{json, Value};

use crate::dave::{self, Answer};
use crate::deploy_executor::resolve;
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::wire::valid_component;
use crate::worker::Config;

/// The address the customer edge listens on. Unset means no customer traffic is carried.
pub const BIND_ENV: &str = "PLATFORM_CUSTOMER_BIND";
/// Where the operator's relay or the provider records the address behind a promoted service. One file per provider
/// service, holding `host:port`.
pub const UPSTREAMS_ENV: &str = "PLATFORM_DEPLOY_UPSTREAMS_DIR";
/// The worker's monitor interval, in seconds.
pub const MONITOR_ENV: &str = "PLATFORM_DEPLOY_MONITOR_SECS";

/// `PLATFORM_CUSTOMER_BIND`, checked before anything binds. Plain HTTP is loopback only.
pub fn bind_from_env(tls: bool) -> Result<Option<SocketAddr>, String> {
    let Ok(text) = std::env::var(BIND_ENV) else {
        return Ok(None);
    };
    let bind: SocketAddr = text
        .parse()
        .map_err(|_| format!("{BIND_ENV} is not an address and port: {text}"))?;
    if !tls && !bind.ip().is_loopback() {
        return Err(format!(
            "{bind} is not a loopback address. Plain HTTP is served on loopback only. Set PLATFORM_TLS_CERT and PLATFORM_TLS_KEY to serve TLS"
        ));
    }
    Ok(Some(bind))
}

/// The directory of upstream addresses.
pub fn upstreams_dir(root: &Path) -> PathBuf {
    std::env::var(UPSTREAMS_ENV)
        .map(|p| melt_core::mount::host_path_env(Path::new(&p)))
        .unwrap_or_else(|_| root.join("deployments").join("upstreams"))
}

/// The monitor interval, from `PLATFORM_DEPLOY_MONITOR_SECS` (default 5).
pub fn monitor_interval() -> Result<Duration, String> {
    match std::env::var(MONITOR_ENV) {
        Err(_) => Ok(Duration::from_secs(5)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=3600).contains(&n) => Ok(Duration::from_secs(n)),
            _ => Err(format!(
                "{MONITOR_ENV} must be a whole number from 1 to 3600"
            )),
        },
    }
}

// ---- The customer edge ----

struct CustomerEdge {
    root: PathBuf,
    upstreams: PathBuf,
    client: Client,
}

/// Hop-by-hop headers a proxy never forwards (RFC 9110, section 7.6.1).
fn hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            // The client layer sets these for the hop it makes.
            | "traceparent"
            | "x-request-id"
    )
}

impl CustomerEdge {
    async fn handle(&self, req: Request) -> Response {
        let host = req
            .header("host")
            .map(str::to_string)
            .or_else(|| req.head.uri.host().map(str::to_string))
            .unwrap_or_default();
        let up = match resolve(&self.root, &self.upstreams, &host) {
            Ok(up) => up,
            Err((status, code)) => {
                return text(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                    code,
                )
            }
        };
        let Request { head, body, ctx } = req;
        let target = head.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
        let mut builder = http::Request::builder()
            .method(head.method.clone())
            .uri(format!("http://{}{target}", up.addr));
        // The edge speaks for the client's address and host: it drops any client-sent `x-forwarded-*` and
        // `forwarded` header before it adds its own.
        for (name, value) in head.headers.iter() {
            let n = name.as_str();
            if !hop_by_hop(n)
                && name != header::HOST
                && !n.starts_with("x-forwarded-")
                && n != "forwarded"
            {
                builder = builder.header(name, value);
            }
        }
        builder = builder.header(header::HOST, host.as_str());
        builder = builder.header("x-forwarded-host", host.as_str());
        if let Some(peer) = ctx.peer {
            builder = builder.header("x-forwarded-for", peer.ip().to_string());
        }
        let Ok(forwarded) = builder.body(melt_http::stream(body)) else {
            return text(StatusCode::BAD_REQUEST, "bad_request");
        };
        let sent = self.client.send(forwarded, Some(&ctx)).await;
        let reply = match sent {
            Ok(r) => r,
            Err(melt_http::ClientError::Timeout) => {
                return text(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout")
            }
            Err(_) => return text(StatusCode::BAD_GATEWAY, "upstream_unreachable"),
        };
        let (parts, incoming) = reply.response.into_parts();
        let mut out = http::Response::new(melt_http::stream(incoming));
        *out.status_mut() = parts.status;
        for (name, value) in parts.headers.iter() {
            if !hop_by_hop(name.as_str()) {
                out.headers_mut().append(name, value.clone());
            }
        }
        out
    }
}

/// The customer listener's server. Every request, whatever its path, goes to the route of its Host.
pub fn server(root: &Path) -> Server {
    let edge = Arc::new(CustomerEdge {
        root: root.to_path_buf(),
        upstreams: upstreams_dir(root),
        client: Client::builder().timeout(Duration::from_secs(30)).build(),
    });
    let layer: Middleware = Arc::new(move |req: Request, _next: Next| -> BoxFuture<Response> {
        let edge = edge.clone();
        Box::pin(async move { edge.handle(req).await })
    });
    Server::new(Router::new()).layer(layer)
}

// ---- The API ----

fn caller_or_refuse(req: &Request) -> Result<String, Box<Response>> {
    let (agent, _) = dave::caller(req).map_err(|(s, c)| Box::new(dave::refuse(s, c)))?;
    Ok(agent)
}

async fn call_worker(api: &Api, req: Request, op: &str, with_name: bool) -> Response {
    let agent = match caller_or_refuse(&req) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let project = match req.param("id") {
        Some(p) if uuid_shape(p).is_some() => p.to_ascii_lowercase(),
        _ => return dave::refuse(StatusCode::NOT_FOUND, "not_found"),
    };
    let name = if with_name {
        match req.param("name") {
            Some(n) if valid_component(n) => Some(n.to_string()),
            _ => return dave::refuse(StatusCode::NOT_FOUND, "not_found"),
        }
    } else {
        None
    };
    let trace = dave::trace_of(&req);
    let payload = json!({"agent": agent, "project_id": project, "name": name});
    dave::worker(api, op, &payload, &trace).await
}

/// `GET /v1/projects/:id/applications`
pub async fn list(api: Arc<Api>, req: Request) -> Response {
    call_worker(&api, req, "deploy.list", false).await
}

/// `GET /v1/projects/:id/applications/:name/health`
pub async fn health(api: Arc<Api>, req: Request) -> Response {
    call_worker(&api, req, "deploy.health", true).await
}

/// `DELETE /v1/projects/:id/applications/:name`
pub async fn remove(api: Arc<Api>, req: Request) -> Response {
    call_worker(&api, req, "deploy.remove", true).await
}

/// Register the three routes.
pub fn routes(router: Router, api: &Arc<Api>) -> Router {
    let (a, b, c) = (api.clone(), api.clone(), api.clone());
    router
        .get("/v1/projects/:id/applications", move |req| {
            list(a.clone(), req)
        })
        .get("/v1/projects/:id/applications/:name/health", move |req| {
            health(b.clone(), req)
        })
        .route(
            Method::DELETE,
            "/v1/projects/:id/applications/:name",
            move |req| remove(c.clone(), req),
        )
}

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(16 * 1024).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        config.deploys.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (_, _, Err(_)) => (400, json!({"error": "bad_request"})),
        (Some(ledger), Some(deploys), Ok(input)) => {
            let audit = config.audit.clone();
            tokio::task::spawn_blocking(move || handle(&ledger.pool, &deploys, audit, &op, &input))
                .await
                .unwrap_or_else(|_| dave::fail(500, "internal"))
        }
        _ => (503, json!({"error": "deploy_unavailable"})),
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

fn handle(
    pool: &melt_pg::Pool,
    deploys: &crate::deploy_executor::DeployExecutor,
    audit: Option<Arc<melt_data::audit::AuditLog>>,
    op: &str,
    input: &Value,
) -> Answer {
    let result = (|| -> Result<Answer, Answer> {
        let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
        let project = input["project_id"].as_str().ok_or_else(dave::not_found)?;
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = dave::tenant(&mut c, agent)?;
        let r = c
            .query(
                "select tenant_id::text from projects where project_id = $1::uuid",
                &[Some(project)],
            )
            .map_err(dave::pg)?;
        let record = |action: &str, result: AuditResult, detail: Value| {
            if let Some(log) = &audit {
                let entry = AuditEntry {
                    action: action.to_string(),
                    actor_id: format!("agent:{agent}"),
                    actor_kind: ActorKind::Agent,
                    resource_type: "project".into(),
                    resource_id: project.to_string(),
                    result,
                    justification: None,
                    on_behalf_of: None,
                };
                if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
                    eprintln!("deploy api: audit write failed: {e}");
                }
            }
        };
        match r.rows.first().and_then(|row| row[0].as_deref()) {
            Some(owner) if owner == tenant => {}
            Some(_) => {
                record(
                    "deploy.application.denied",
                    AuditResult::Denied,
                    json!({"tenant_id": tenant, "op": op, "reason": "project_of_another_tenant"}),
                );
                return Err(dave::not_found());
            }
            None => return Err(dave::not_found()),
        }
        let name = input["name"].as_str();
        match (op, name) {
            ("deploy.list", _) => Ok((
                200,
                json!({"project_id": project, "applications": deploys.list_apps(&tenant, project)}),
            )),
            ("deploy.health", Some(name)) => deploys
                .health_doc(&tenant, project, name)
                .map(|doc| (200, doc))
                .ok_or_else(dave::not_found),
            ("deploy.remove", Some(name)) => {
                let doc = deploys
                    .remove_app(&tenant, project, name)
                    .map_err(|(status, code)| dave::fail(status, &code))?;
                record(
                    "deploy.application.remove",
                    AuditResult::Allowed,
                    json!({"tenant_id": tenant, "application": name, "removed": doc["removed"]}),
                );
                Ok((200, doc))
            }
            _ => Err(dave::fail(404, "unknown_operation")),
        }
    })();
    result.unwrap_or_else(|e| e)
}
