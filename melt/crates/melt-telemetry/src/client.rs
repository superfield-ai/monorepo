//! The client tier: browser spans into the anomaly receiver. Blueprint domains: OBS, SEC.
//!
//! A Melt page loads `assets/melt-telemetry.js` and posts OTLP/HTTP JSON to the same-origin
//! [`TRACES_ROUTE`]. This module is that endpoint. The browser is untrusted, so the endpoint never forwards its
//! payload. It rebuilds each span from an allowlist of fields:
//!
//! - The tenant and the principal come from the session ([`Session`]), never from the body. The body's resource,
//!   scope, and every attribute outside [`ALLOWED_ATTRIBUTES`] are dropped. The principal reaches the store only
//!   as a salted pseudonym (`enduser.pseudo.id`). The receiver stamps the tenant from the credential the
//!   forward uses, so a forged `tenant.id` has no path into a row.
//! - The body is bounded by size ([`ClientTelemetryConfig::max_body_bytes`]), by span count, by attribute count
//!   and by text length, and each principal has a token bucket.
//! - Every text field (span name, status message, attribute value) goes through [`scrub::scrub_str`] here, before
//!   the forward, besides the scrub the store applies.
//! - Trace context is kept. The page's `fetch` sends `traceparent`, so the server span of an API call carries the
//!   browser span as its parent and shares its trace id.

use crate::scrub::scrub_str;
use anomaly::conventions as conv;
use melt_auth::ratelimit::{BucketConfig, Decision, RateLimiter};
use melt_http::{header, Body, Client, Method, Request, Response, Router, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The same-origin path the browser module posts to.
pub const TRACES_ROUTE: &str = "/telemetry/v1/traces";
/// The path that serves the browser module.
pub const SCRIPT_ROUTE: &str = "/telemetry/melt-telemetry.js";
/// The browser module. It is served as is: no build step.
pub const SCRIPT: &str = include_str!("../assets/melt-telemetry.js");

/// Largest body the endpoint reads.
pub const DEFAULT_MAX_BODY: usize = 64 * 1024;
/// Most spans kept from one body.
pub const MAX_SPANS: usize = 64;
const MAX_ATTRIBUTES: usize = 16;
const MAX_NAME: usize = 128;
const MAX_TEXT: usize = 512;

/// The span attributes a browser may set. Anything else is dropped.
pub const ALLOWED_ATTRIBUTES: [&str; 8] = [
    "url.path",
    conv::HTTP_REQUEST_METHOD,
    conv::HTTP_RESPONSE_STATUS_CODE,
    conv::EXCEPTION_TYPE,
    conv::EXCEPTION_MESSAGE,
    conv::CLIENT_PAGE,
    conv::CLIENT_ACTION,
    "browser.navigation.type",
];

/// Who the session says is calling. The app's resolver builds it from its own session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub tenant: String,
    pub principal: String,
}

/// Why a body was refused. `status` is the HTTP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClientTelemetryConfig {
    /// The anomaly receiver, such as `http://127.0.0.1:4318`. The signal path is appended.
    pub endpoint: String,
    /// Receiver credentials as `(tenant, token)`. A session whose tenant has none is refused.
    pub credentials: Vec<(String, String)>,
    /// The `project` resource attribute of browser spans.
    pub project: String,
    /// The `service.version` resource attribute of browser spans.
    pub version: String,
    pub max_body_bytes: usize,
    pub rate: BucketConfig,
    /// Deadline of the forward to the receiver.
    pub forward_timeout: Duration,
}

impl ClientTelemetryConfig {
    pub fn new(endpoint: &str, credentials: Vec<(String, String)>) -> ClientTelemetryConfig {
        ClientTelemetryConfig {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            credentials,
            project: "melt".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            max_body_bytes: DEFAULT_MAX_BODY,
            // A page sends about one body a second. A burst of 20 then 5 a second per principal.
            rate: BucketConfig {
                capacity: 20,
                refill_per_sec: 5.0,
                max_keys: 10_000,
            },
            forward_timeout: Duration::from_secs(5),
        }
    }
}

/// The endpoint. Build it once, then [`ClientTelemetry::mount`] it on the app's router.
pub struct ClientTelemetry {
    clients: HashMap<String, Client>,
    endpoint: String,
    project: String,
    version: String,
    max_body: usize,
    limiter: RateLimiter,
}

impl ClientTelemetry {
    pub fn new(cfg: ClientTelemetryConfig) -> Result<ClientTelemetry, String> {
        if !crate::exporter::endpoint_is_safe(&cfg.endpoint) {
            return Err(format!(
                "{}: a plain http receiver is accepted only on loopback, so a token never crosses a network in the clear",
                cfg.endpoint
            ));
        }
        if cfg.credentials.is_empty() {
            return Err("at least one receiver credential is required".into());
        }
        if cfg.max_body_bytes == 0 {
            return Err("max_body_bytes must be larger than zero".into());
        }
        let clients = cfg
            .credentials
            .iter()
            .map(|(tenant, token)| {
                (
                    tenant.clone(),
                    Client::builder()
                        .timeout(cfg.forward_timeout)
                        .bearer(token.clone())
                        .build(),
                )
            })
            .collect();
        Ok(ClientTelemetry {
            clients,
            endpoint: cfg.endpoint,
            project: cfg.project,
            version: cfg.version,
            max_body: cfg.max_body_bytes,
            limiter: RateLimiter::new(cfg.rate),
        })
    }

    /// Mount the module and the endpoint. `session` resolves the caller from the request (its cookie), or nothing
    /// for an anonymous caller, who is refused with 401.
    pub fn mount<S>(self: Arc<Self>, router: Router, session: S) -> Router
    where
        S: Fn(&Request) -> Option<Session> + Send + Sync + 'static,
    {
        let session = Arc::new(session);
        router
            .get(SCRIPT_ROUTE, |_| async {
                let mut res = http::Response::new(melt_http::full(SCRIPT));
                res.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/javascript; charset=utf-8"),
                );
                res
            })
            .post(TRACES_ROUTE, move |req| {
                let me = self.clone();
                let session = session.clone();
                async move {
                    let who = session(&req);
                    me.handle(req, who).await
                }
            })
    }

    async fn handle(&self, req: Request, who: Option<Session>) -> Response {
        let Some(who) = who else {
            return text(401, "a session is required");
        };
        if let Decision::Denied { retry_after } = self
            .limiter
            .check(&format!("principal:{}", who.principal), Instant::now())
        {
            let mut res = text(429, "rate limited");
            let secs = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
            if let Ok(v) = header::HeaderValue::from_str(&secs.max(1).to_string()) {
                res.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return res;
        }
        let media = req
            .header("content-type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media != "application/json" {
            return text(415, "Content-Type must be application/json");
        }
        let body = match req.read_body(self.max_body).await {
            Ok(b) => b,
            Err(e) => {
                return text(
                    e.status().as_u16(),
                    "request body is too large or unreadable",
                )
            }
        };
        let clean = match self.sanitize(&who, &body) {
            Ok(c) => c,
            Err(r) => return text(r.status, &r.message),
        };
        let Some(client) = self.clients.get(&who.tenant) else {
            return text(403, "no telemetry credential for this tenant");
        };
        let mut forward = match melt_http::request(
            Method::POST,
            &format!("{}{}", self.endpoint, anomaly::otlp::TRACES_PATH),
            melt_http::full(clean),
        ) {
            Ok(r) => r,
            Err(_) => return text(502, "telemetry receiver address is invalid"),
        };
        forward.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        match client.send(forward, None).await {
            Ok(r) if r.status().is_success() => {
                let mut res = http::Response::new(empty_body());
                *res.status_mut() = StatusCode::NO_CONTENT;
                res
            }
            Ok(_) | Err(_) => text(502, "telemetry receiver refused or is unavailable"),
        }
    }

    /// Rebuild the browser's OTLP/JSON body for the receiver. The session fixes the principal, the tenant is the
    /// credential's, and only allowlisted, scrubbed, bounded fields survive.
    pub fn sanitize(&self, who: &Session, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        if body.len() > self.max_body {
            return Err(Refusal::new(413, "request body is too large"));
        }
        let doc: Value = serde_json::from_slice(body)
            .map_err(|_| Refusal::new(400, "body is not OTLP/HTTP JSON"))?;
        let resource_spans = doc
            .get("resourceSpans")
            .and_then(Value::as_array)
            .ok_or_else(|| Refusal::new(400, "body has no resourceSpans"))?;
        let mut spans: Vec<Value> = Vec::new();
        'all: for rs in resource_spans {
            for ss in rs
                .get("scopeSpans")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                for s in ss
                    .get("spans")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if spans.len() >= MAX_SPANS {
                        break 'all;
                    }
                    if let Some(span) = rebuild_span(s) {
                        spans.push(span);
                    }
                }
            }
        }
        if spans.is_empty() {
            return Err(Refusal::new(400, "body holds no valid span"));
        }
        let resource =
            conv::Resource::new("melt-browser", &self.version, &who.tenant, &self.project)
                .with_tier(conv::TIER_CLIENT);
        let pseudo = resource.pseudonymize(&who.principal);
        Ok(json!({ "resourceSpans": [{
            "resource": { "attributes": [
                string_attr(conv::SERVICE_NAME, "melt-browser"),
                string_attr(conv::SERVICE_VERSION, &self.version),
                string_attr(conv::PROJECT, &self.project),
                string_attr(conv::MELT_TIER, conv::TIER_CLIENT),
                string_attr(conv::ENDUSER_PSEUDO_ID, &pseudo),
            ]},
            "scopeSpans": [{ "scope": { "name": "melt-telemetry.js" }, "spans": spans }],
        }]})
        .to_string()
        .into_bytes())
    }
}

fn empty_body() -> Body {
    melt_http::empty()
}

fn text(status: u16, msg: &str) -> Response {
    melt_http::text(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        msg,
    )
}

fn string_attr(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

fn hex_id(v: Option<&Value>, len: usize) -> Option<String> {
    let s = v?.as_str()?;
    let ok = s.len() == len
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && s.bytes().any(|b| b != b'0');
    ok.then(|| s.to_string())
}

fn nanos(v: Option<&Value>) -> Option<u64> {
    let n = match v? {
        Value::String(s) => s.parse::<u64>().ok()?,
        Value::Number(n) => n.as_u64()?,
        _ => return None,
    };
    (n <= i64::MAX as u64).then_some(n)
}

/// Scrub free text, then bound it. The scrub runs first so a redaction marker is never cut in half.
fn clean_text(s: &str, max: usize) -> String {
    scrub_str(s).chars().take(max).collect()
}

fn rebuild_span(s: &Value) -> Option<Value> {
    let trace_id = hex_id(s.get("traceId"), 32)?;
    let span_id = hex_id(s.get("spanId"), 16)?;
    let start = nanos(s.get("startTimeUnixNano"))?;
    let end = nanos(s.get("endTimeUnixNano"))?;
    if end < start {
        return None;
    }
    let name = clean_text(s.get("name")?.as_str()?, MAX_NAME);
    if name.is_empty() {
        return None;
    }
    let kind = s
        .get("kind")
        .and_then(Value::as_u64)
        .filter(|k| (1..=3).contains(k))
        .unwrap_or(1);
    let mut out = Map::new();
    out.insert("traceId".into(), json!(trace_id));
    out.insert("spanId".into(), json!(span_id));
    if let Some(parent) = hex_id(s.get("parentSpanId"), 16) {
        out.insert("parentSpanId".into(), json!(parent));
    }
    out.insert("name".into(), json!(name));
    out.insert("kind".into(), json!(kind));
    out.insert("startTimeUnixNano".into(), json!(start.to_string()));
    out.insert("endTimeUnixNano".into(), json!(end.to_string()));
    let mut attributes: Vec<Value> = Vec::new();
    for kv in s
        .get("attributes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if attributes.len() >= MAX_ATTRIBUTES {
            break;
        }
        let Some(key) = kv.get("key").and_then(Value::as_str) else {
            continue;
        };
        if !ALLOWED_ATTRIBUTES.contains(&key) {
            continue;
        }
        let value = kv.get("value");
        if let Some(text) = value
            .and_then(|v| v.get("stringValue"))
            .and_then(Value::as_str)
        {
            attributes.push(string_attr(key, &clean_text(text, MAX_TEXT)));
        } else if let Some(n) = value.and_then(|v| v.get("intValue")).and_then(|v| match v {
            Value::String(s) => s.parse::<i64>().ok(),
            Value::Number(n) => n.as_i64(),
            _ => None,
        }) {
            attributes.push(json!({ "key": key, "value": { "intValue": n.to_string() } }));
        }
    }
    out.insert("attributes".into(), Value::Array(attributes));
    let status = s.get("status");
    let code = status
        .and_then(|v| v.get("code"))
        .and_then(Value::as_u64)
        .filter(|c| (0..=2).contains(c))
        .unwrap_or_default();
    let mut st = Map::new();
    st.insert("code".into(), json!(code));
    if let Some(m) = status
        .and_then(|v| v.get("message"))
        .and_then(Value::as_str)
    {
        st.insert("message".into(), json!(clean_text(m, MAX_TEXT)));
    }
    out.insert("status".into(), Value::Object(st));
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> ClientTelemetry {
        ClientTelemetry::new(ClientTelemetryConfig::new(
            "http://127.0.0.1:1",
            vec![("t".into(), "tok".into())],
        ))
        .unwrap()
    }

    fn session() -> Session {
        Session {
            tenant: "t".into(),
            principal: "ada".into(),
        }
    }

    fn body(name: &str, extra: Value) -> Vec<u8> {
        let mut span = json!({
            "traceId": "0123456789abcdef0123456789abcdef", "spanId": "0123456789abcdef",
            "name": name, "kind": 3, "startTimeUnixNano": "10", "endTimeUnixNano": "20",
            "attributes": [{"key": "url.path", "value": {"stringValue": "/x"}}],
        });
        if let (Some(m), Some(e)) = (span.as_object_mut(), extra.as_object()) {
            m.extend(e.clone());
        }
        json!({"resourceSpans": [{"resource": {"attributes": [
            {"key": "tenant.id", "value": {"stringValue": "victim"}}]},
            "scopeSpans": [{"spans": [span]}]}]})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn the_browser_resource_and_unknown_attributes_are_dropped() {
        let extra = json!({"attributes": [
            {"key": "tenant.id", "value": {"stringValue": "victim"}},
            {"key": "enduser.pseudo.id", "value": {"stringValue": "forged"}},
            {"key": "url.path", "value": {"stringValue": "/ok"}}]});
        let out = endpoint().sanitize(&session(), &body("p", extra)).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("victim") && !out.contains("forged"), "{out}");
        assert!(out.contains("/ok"));
    }

    #[test]
    fn an_email_in_a_name_or_attribute_is_scrubbed() {
        let extra = json!({"attributes": [{"key": "exception.message",
            "value": {"stringValue": "bad ada.lovelace@example.com"}}],
            "status": {"code": 2, "message": "ada.lovelace@example.com"}});
        let out = endpoint()
            .sanitize(&session(), &body("open ada.lovelace@example.com", extra))
            .unwrap();
        assert!(!String::from_utf8(out).unwrap().contains("ada.lovelace"));
    }

    #[test]
    fn a_body_over_the_cap_is_refused() {
        let big = vec![b' '; DEFAULT_MAX_BODY + 1];
        assert_eq!(
            endpoint().sanitize(&session(), &big).unwrap_err().status,
            413
        );
    }

    #[test]
    fn malformed_spans_are_dropped() {
        let bad = json!({"traceId": "0".repeat(32)});
        assert_eq!(
            endpoint()
                .sanitize(&session(), &body("p", bad))
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn a_remote_plain_http_receiver_is_refused() {
        assert!(ClientTelemetry::new(ClientTelemetryConfig::new(
            "http://example.com",
            vec![("t".into(), "x".into())]
        ))
        .is_err());
    }
}
