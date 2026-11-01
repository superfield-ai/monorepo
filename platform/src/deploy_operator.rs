//! The operator API for deployments (feature `platform-deploy-database-and-volumes`;
//! `platform/docs/architecture.md`, "Customer deployments on the native provider").
//!
//! - `PUT /v1/operator/deployments/:digest/provenance`: the body is a signed build provenance statement,
//!   `{"payload": {...}, "signature": "<hex>"}`.
//! - `PUT /v1/operator/deployments/:digest/approval`: the body is `{"proof": "<melt-runbook approval proof>"}`.
//!
//! `:digest` is the artifact digest, `sha256:<hex>` or the bare hex. The caller is the operator: a token with the
//! `deploy:operate` scope, which only the bootstrap token can mint. A claimed agent's session never carries it, and
//! a token that carries `agent:self` is refused even if it names the scope, so a tenant cannot approve its own
//! production promotion. The rule and the audit trail are in `deploy_executor/operator.rs`.

use std::sync::Arc;

use melt_http::{Method, Request, Response, Router, StatusCode};
use melt_quic::Call;
use serde_json::{json, Value};

use crate::dave;
use crate::edge::{record_refusal, require_scope, Api, SCOPE_AGENT_SELF, SCOPE_DEPLOY_OPERATE};
use crate::worker::Config;

const MAX_BODY: usize = 32 * 1024;

pub fn routes(router: Router, api: &Arc<Api>) -> Router {
    let (a, b) = (api.clone(), api.clone());
    router
        .route(
            Method::PUT,
            "/v1/operator/deployments/:digest/provenance",
            move |req| submit(a.clone(), req, "deploy.operator_provenance"),
        )
        .route(
            Method::PUT,
            "/v1/operator/deployments/:digest/approval",
            move |req| submit(b.clone(), req, "deploy.operator_approval"),
        )
}

fn digest_hex(raw: &str) -> Option<String> {
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    (hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| hex.to_string())
}

async fn submit(api: Arc<Api>, req: Request, op: &'static str) -> Response {
    if let Some(denied) = require_scope(&api, &req, SCOPE_DEPLOY_OPERATE).await {
        return denied;
    }
    let claims = req.ctx.claims.clone();
    let Some(claims) = claims.filter(|c| !c.scopes.iter().any(|s| s == SCOPE_AGENT_SELF)) else {
        let status = StatusCode::FORBIDDEN;
        record_refusal(api.audit.as_ref(), &req, status, "operator_only").await;
        return dave::refuse(status, "operator_only");
    };
    let Some(digest) = req.param("digest").and_then(digest_hex) else {
        return dave::refuse(StatusCode::BAD_REQUEST, "deploy_artifact_digest_invalid");
    };
    let trace = dave::trace_of(&req);
    let Some(body) = dave::body_json(req, MAX_BODY).await else {
        return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let payload = json!({
        "actor": format!("operator:{}", claims.sub),
        "digest": digest,
        "body": body,
    });
    dave::worker(&api, op, &payload, &trace).await
}

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY + 4096).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.deploys.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (_, Err(_)) => (400, json!({"error": "bad_request"})),
        (None, _) => (503, json!({"error": "deploy_unavailable"})),
        (Some(deploys), Ok(input)) => tokio::task::spawn_blocking(move || {
            let actor = input["actor"].as_str().unwrap_or("operator:unknown");
            let digest = input["digest"].as_str().unwrap_or("");
            let answer = match op.as_str() {
                "deploy.operator_provenance" => {
                    deploys.submit_provenance(digest, &input["body"], actor)
                }
                "deploy.operator_approval" => match input["body"]["proof"].as_str() {
                    Some(proof) => deploys.submit_approval(digest, proof, actor),
                    None => Err((400, "deploy_approval_proof_required".to_string())),
                },
                _ => Err((404, "unknown_operation".to_string())),
            };
            match answer {
                Ok(doc) => (200, doc),
                Err((status, code)) => (status, json!({"error": code})),
            }
        })
        .await
        .unwrap_or_else(|_| (500, json!({"error": "internal"}))),
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}
