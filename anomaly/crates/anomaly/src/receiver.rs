//! OTLP/HTTP receiver (blueprint OBS-P-001, OBS-P-003, OBS-D-001). Accepts standard OTLP traces, logs and metrics over
//! HTTP, as protobuf or JSON, and hands them to a [`Sink`] such as the episodes [`Store`](crate::store::Store).
//! Any tool that speaks OTLP can report into a Melt app with no collector in between.
//!
//! The wire types are the OTLP messages that prost-build generates from the pinned .proto files ([`crate::proto`]).
//! `prost` and `serde_json` decode them. The HTTP server is `tiny_http`. Nothing of either is rewritten here.
//! [`Receiver::handle`] is transport-agnostic, so another HTTP server can route a request to it.
//!
//! Every request needs `Authorization: Bearer <token>` with a configured token. Anything else is refused with 401
//! before the body is looked at. [`Receiver::serve`] checks the token from the headers alone, before it reads any
//! body byte (tiny_http itself buffers a body of at most 1024 bytes on its own connection thread before the request
//! is handed over, so no larger body is read). Each token belongs to one tenant, and every row the request carries is stamped
//! with that tenant (the [`TENANT_KEY`] resource attribute) before it reaches the sink. A tenant named in the
//! payload is overwritten, so a client can only ever write under the tenant its credential names. A malformed request is refused: unknown path 404, wrong method 405, unsupported
//! content type or encoding 415, oversized body 413, undecodable body 400. A well formed request whose records
//! cannot become valid rows is answered 200 with a partial success count, as the OTLP specification asks. When
//! the sink cannot take the rows the answer is 503 with `Retry-After`, which an OTLP client treats as retryable,
//! and nothing is written. The sink scrubs PII before it writes; the receiver stores nothing itself.
//!
//! [`Receiver::serve`] runs a fixed pool of worker threads, and no worker ever blocks on a client. The body is read
//! on a thread of its own, and a worker waits for it at most [`ReceiverConfig::read_timeout`] (default
//! [`DEFAULT_READ_TIMEOUT`]). A body that is not in by then is dropped: the worker returns to the pool at once, and
//! the client is answered 408 if its bytes ever arrive. A refusal (401, 413) is written on a thread of its own as
//! well, because tiny_http reads the rest of a declared body when a request is dropped. tiny_http 0.12 never hands
//! out its sockets, so the stalled socket itself stays open on that thread until the client sends or closes, and
//! tiny_http reads the request line and headers on its own per-connection threads with no deadline. Neither holds a
//! worker, so stalled uploads never stop ingestion.

use crate::exporter::Sink;
use crate::model::{
    filter_labels, Exemplar, LogRow, MetricKind, MetricRow, Row, SpanRow, MAX_EXEMPLARS, MAX_TENANT,
};
use crate::proto::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use crate::proto::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use crate::proto::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use crate::proto::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use crate::proto::logs::v1::{LogRecord, SeverityNumber};
use crate::proto::metrics::v1::{
    exemplar, metric, number_data_point, Exemplar as WireExemplar, NumberDataPoint,
};
use crate::proto::trace::v1::Span;
use prost::Message;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

pub use crate::otlp::{LOGS_PATH, METRICS_PATH, TRACES_PATH};

pub const PROTOBUF: &str = "application/x-protobuf";
pub const JSON: &str = "application/json";
/// Largest request body, after decompression, that is accepted.
pub const DEFAULT_MAX_BODY: usize = 4 * 1024 * 1024;
/// How long a worker waits for a request body before it drops the upload. A full 4 MiB body needs about
/// 1.1 Mbit/s to arrive in time.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// One bearer token and the tenant it writes for. A tenant may hold several tokens, so one can be rotated
/// while the other still works. A token belongs to exactly one tenant.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    pub tenant: String,
    pub token: String,
}

impl Credential {
    pub fn new(tenant: impl Into<String>, token: impl Into<String>) -> Credential {
        Credential {
            tenant: tenant.into(),
            token: token.into(),
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("tenant", &self.tenant)
            .field("token", &"[redacted]")
            .finish()
    }
}

fn plain_ascii(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    /// Credentials that may write. At least one.
    pub credentials: Vec<Credential>,
    /// Largest body, decompressed, in bytes.
    pub max_body_bytes: usize,
    /// Threads that take requests when the receiver serves its own listener.
    pub workers: usize,
    /// How long a worker waits for a request body. A body that is not in by then is dropped, and the worker returns
    /// to the pool.
    pub read_timeout: Duration,
}

impl ReceiverConfig {
    pub fn new(credentials: Vec<Credential>) -> ReceiverConfig {
        ReceiverConfig {
            credentials,
            max_body_bytes: DEFAULT_MAX_BODY,
            workers: 4,
            read_timeout: DEFAULT_READ_TIMEOUT,
        }
    }

    /// Why this configuration cannot be used, or nothing.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.credentials.is_empty() {
            problems.push("at least one credential is required".into());
        }
        if self.credentials.iter().any(|c| c.token.is_empty()) {
            problems.push("a bearer token must not be empty".into());
        }
        if self
            .credentials
            .iter()
            .any(|c| !c.token.is_empty() && !plain_ascii(&c.token))
        {
            problems.push("a bearer token must be printable ASCII without spaces or quotes".into());
        }
        if self.credentials.iter().any(|c| c.tenant.is_empty()) {
            problems.push("a tenant name must not be empty".into());
        }
        if self.credentials.iter().any(|c| {
            !c.tenant.is_empty() && (!plain_ascii(&c.tenant) || c.tenant.len() > MAX_TENANT)
        }) {
            problems.push(format!(
                "a tenant name must be printable ASCII without spaces or quotes, at most {MAX_TENANT} bytes"
            ));
        }
        for (i, a) in self.credentials.iter().enumerate() {
            if self.credentials[..i]
                .iter()
                .any(|b| b.token == a.token && b.tenant != a.tenant)
            {
                problems.push("a bearer token must belong to exactly one tenant".into());
                break;
            }
        }
        if self.max_body_bytes == 0 {
            problems.push("max_body_bytes must be larger than zero".into());
        }
        if self.workers == 0 {
            problems.push("workers must be at least one".into());
        }
        if self.read_timeout.is_zero() {
            problems.push("read_timeout must be larger than zero".into());
        }
        problems
    }
}

/// One HTTP request, as any server can present it. Header names are matched case-insensitively.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    /// Path with or without a query string.
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    fn refuse(status: u16, message: &str) -> Response {
        Response {
            status,
            headers: vec![("Content-Type", JSON.into())],
            body: json!({ "code": status, "message": message })
                .to_string()
                .into_bytes(),
        }
    }

    fn with(mut self, name: &'static str, value: impl Into<String>) -> Response {
        self.headers.push((name, value.into()));
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Traces,
    Logs,
    Metrics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Protobuf,
    Json,
}

impl Encoding {
    fn content_type(self) -> &'static str {
        match self {
            Encoding::Protobuf => PROTOBUF,
            Encoding::Json => JSON,
        }
    }
}

/// The receiver. Share it across threads behind an `Arc`, or let [`Receiver::serve`] run it.
pub struct Receiver {
    sink: Mutex<Box<dyn Sink>>,
    credentials: Vec<Credential>,
    max_body: usize,
    read_timeout: Duration,
    workers: usize,
    label_drops: Mutex<LabelDrops>,
}

/// Metric attribute keys the receiver dropped because they are not allowed on a series (see
/// [`crate::conventions::METRIC_LABELS`]). Counted once per point and key. At most [`MAX_DROP_KEYS`] distinct
/// keys are named, so a client cannot grow this map. Further keys count under `__other__`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelDrops {
    pub total: u64,
    pub by_key: std::collections::BTreeMap<String, u64>,
}

/// Distinct dropped keys [`LabelDrops::by_key`] names.
pub const MAX_DROP_KEYS: usize = 64;

impl LabelDrops {
    fn add(&mut self, key: &str) {
        self.total += 1;
        let key = if self.by_key.contains_key(key) || self.by_key.len() < MAX_DROP_KEYS {
            key.chars().take(128).collect()
        } else {
            "__other__".to_string()
        };
        *self.by_key.entry(key).or_default() += 1;
    }
}

impl Receiver {
    pub fn new(sink: impl Sink, cfg: ReceiverConfig) -> Result<Receiver, String> {
        let problems = cfg.problems();
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        Ok(Receiver {
            sink: Mutex::new(Box::new(sink)),
            credentials: cfg.credentials,
            max_body: cfg.max_body_bytes,
            read_timeout: cfg.read_timeout,
            workers: cfg.workers,
            label_drops: Mutex::new(LabelDrops::default()),
        })
    }

    /// The metric attribute keys dropped so far.
    pub fn label_drops(&self) -> LabelDrops {
        self.label_drops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn max_body_bytes(&self) -> usize {
        self.max_body
    }

    /// The tenant whose token the request carries, or nothing.
    fn authorized(&self, req: &Request) -> Option<&str> {
        self.authorized_header(req.header("authorization"))
    }

    /// The tenant whose token an `Authorization` header value carries, or nothing. Reads no body, so a transport can
    /// call it before the body arrives.
    fn authorized_header(&self, value: Option<&str>) -> Option<&str> {
        let value = value?.trim();
        let (scheme, token) = value.split_once(char::is_whitespace)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        let token = token.trim().as_bytes();
        // Every token is compared, so timing does not say which one matched or how far it got.
        let mut hit = None;
        for c in &self.credentials {
            let matched = bool::from(c.token.as_bytes().ct_eq(token));
            hit = hit.or(matched.then_some(c.tenant.as_str()));
        }
        hit
    }

    /// Answer one request. Never panics on hostile input.
    pub fn handle(&self, req: &Request) -> Response {
        let Some(tenant) = self.authorized(req) else {
            return unauthorized();
        };
        let path = req.path.split(['?', '#']).next().unwrap_or("");
        let signal = match path {
            TRACES_PATH => Signal::Traces,
            LOGS_PATH => Signal::Logs,
            METRICS_PATH => Signal::Metrics,
            _ => {
                return Response::refuse(
                    404,
                    "only /v1/traces, /v1/logs and /v1/metrics are served",
                )
            }
        };
        if !req.method.eq_ignore_ascii_case("POST") {
            return Response::refuse(405, "only POST is accepted").with("Allow", "POST");
        }
        let media = req
            .header("content-type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let encoding = match media.as_str() {
            PROTOBUF => Encoding::Protobuf,
            JSON => Encoding::Json,
            _ => {
                return Response::refuse(
                    415,
                    "Content-Type must be application/x-protobuf or application/json",
                )
            }
        };
        if req.body.len() > self.max_body {
            return Response::refuse(413, "request body is too large");
        }
        let body = match req
            .header("content-encoding")
            .unwrap_or("identity")
            .to_ascii_lowercase()
            .as_str()
        {
            "identity" | "" => std::borrow::Cow::Borrowed(req.body.as_slice()),
            "gzip" | "x-gzip" => {
                let mut out = Vec::new();
                let mut reader = flate2::read::GzDecoder::new(req.body.as_slice())
                    .take(self.max_body as u64 + 1);
                if reader.read_to_end(&mut out).is_err() {
                    return Response::refuse(400, "body is not valid gzip");
                }
                if out.len() > self.max_body {
                    return Response::refuse(413, "request body is too large");
                }
                std::borrow::Cow::Owned(out)
            }
            _ => return Response::refuse(415, "Content-Encoding must be gzip or absent"),
        };
        let decoded = match signal {
            Signal::Traces => decode::<ExportTraceServiceRequest>(encoding, &body).map(|r| {
                let mut rows = Rows::default();
                rows.spans(&r);
                rows
            }),
            Signal::Logs => decode::<ExportLogsServiceRequest>(encoding, &body).map(|r| {
                let mut rows = Rows::default();
                rows.logs(&r);
                rows
            }),
            Signal::Metrics => decode::<ExportMetricsServiceRequest>(encoding, &body).map(|r| {
                let mut rows = Rows::default();
                rows.metrics(&r);
                rows
            }),
        };
        let mut rows = match decoded {
            Ok(rows) => rows,
            Err(error) => return Response::refuse(400, &format!("body is not OTLP: {error}")),
        };
        if !rows.dropped.is_empty() {
            let mut drops = self.label_drops.lock().unwrap_or_else(|p| p.into_inner());
            for key in &rows.dropped {
                drops.add(key);
            }
        }
        // The credential decides the tenant. Whatever the payload claimed under `tenant.id` is replaced.
        for row in &mut rows.rows {
            row.set_tenant(tenant);
        }
        let delivery = {
            let sink = self.sink.lock().unwrap_or_else(|p| p.into_inner());
            sink.write(std::mem::take(&mut rows.rows))
        };
        if !delivery.retry.is_empty() {
            let why = delivery.error.unwrap_or_else(|| "sink unavailable".into());
            return Response::refuse(503, &format!("telemetry store unavailable: {why}"))
                .with("Retry-After", "1");
        }
        if delivery.rejected > 0 {
            rows.rejected += delivery.rejected;
            rows.reason("the store refused the row");
        }
        let (rejected, message) = (rows.rejected as i64, rows.reasons.join("; "));
        let body = match (signal, encoding) {
            (Signal::Traces, _) => {
                let resp = ExportTraceServiceResponse {
                    partial_success: (rejected > 0).then_some(ExportTracePartialSuccess {
                        rejected_spans: rejected,
                        error_message: message,
                    }),
                };
                match encoding {
                    Encoding::Protobuf => resp.encode_to_vec(),
                    Encoding::Json => json_body(&resp, resp.partial_success.is_some()),
                }
            }
            (Signal::Metrics, _) => {
                let resp = ExportMetricsServiceResponse {
                    partial_success: (rejected > 0).then_some(ExportMetricsPartialSuccess {
                        rejected_data_points: rejected,
                        error_message: message,
                    }),
                };
                match encoding {
                    Encoding::Protobuf => resp.encode_to_vec(),
                    Encoding::Json => json_body(&resp, resp.partial_success.is_some()),
                }
            }
            (Signal::Logs, _) => {
                let resp = ExportLogsServiceResponse {
                    partial_success: (rejected > 0).then_some(ExportLogsPartialSuccess {
                        rejected_log_records: rejected,
                        error_message: message,
                    }),
                };
                match encoding {
                    Encoding::Protobuf => resp.encode_to_vec(),
                    Encoding::Json => json_body(&resp, resp.partial_success.is_some()),
                }
            }
        };
        Response {
            status: 200,
            headers: vec![("Content-Type", encoding.content_type().into())],
            body,
        }
    }

    /// Serve this receiver on `listener` with the configured worker threads. Dropping the [`Server`] stops it. The
    /// token is checked before any body byte is read, and a worker waits for a body at most the read timeout (see
    /// the module doc).
    pub fn serve(self, listener: TcpListener) -> Result<Server, String> {
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let server =
            Arc::new(tiny_http::Server::from_listener(listener, None).map_err(|e| e.to_string())?);
        let workers = self.workers;
        let receiver = Arc::new(self);
        let threads = (0..workers)
            .map(|_| {
                let server = server.clone();
                let receiver = receiver.clone();
                std::thread::spawn(move || {
                    while let Ok(request) = server.recv() {
                        receiver.respond(request);
                    }
                })
            })
            .collect();
        Ok(Server {
            server,
            threads,
            addr,
        })
    }

    fn respond(&self, request: tiny_http::Request) {
        let headers: Vec<(String, String)> = request
            .headers()
            .iter()
            .map(|h| (h.field.as_str().to_string(), h.value.to_string()))
            .collect();
        let authorization = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.as_str());
        // The token first, from the headers alone. No body byte has been read yet.
        if self.authorized_header(authorization).is_none() {
            return detach(move || answer(request, unauthorized()));
        }
        if request.body_length().is_some_and(|len| len > self.max_body) {
            return detach(move || {
                answer(request, Response::refuse(413, "request body is too large"))
            });
        }
        let (method, path) = (
            request.method().as_str().to_string(),
            request.url().to_string(),
        );
        // The body is read on a thread of its own, so a stalled upload never holds this worker past the deadline.
        let (body_tx, body_rx) = mpsc::sync_channel::<Vec<u8>>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Response>(1);
        let max_body = self.max_body;
        detach(move || {
            let mut request = request;
            let mut body = Vec::new();
            let read = request
                .as_reader()
                .take(max_body as u64 + 1)
                .read_to_end(&mut body);
            let response = match read {
                Err(_) => Response::refuse(400, "request body could not be read"),
                Ok(_) if body.len() > max_body => {
                    Response::refuse(413, "request body is too large")
                }
                Ok(_) => match body_tx.send(body).ok().and_then(|()| reply_rx.recv().ok()) {
                    Some(response) => response,
                    None => Response::refuse(408, "the request body did not arrive in time"),
                },
            };
            answer(request, response);
        });
        // Dropping `reply_tx` on a timeout tells the reading thread the upload was dropped.
        if let Ok(body) = body_rx.recv_timeout(self.read_timeout) {
            let response = self.handle(&Request {
                method,
                path,
                headers,
                body,
            });
            let _ = reply_tx.send(response);
        }
    }
}

fn unauthorized() -> Response {
    Response::refuse(401, "a valid bearer token is required").with("WWW-Authenticate", "Bearer")
}

/// Run `f` on a thread of its own. A request that must still be read or answered goes there, because tiny_http
/// blocks on the client both while reading a body and while dropping a request whose declared body is unread.
fn detach(f: impl FnOnce() + Send + 'static) {
    // If no thread can be made, `f` is dropped here: tiny_http then answers 500 on this thread.
    let _ = std::thread::Builder::new()
        .name("otlp-receiver-io".into())
        .spawn(f);
}

/// Write `response` and close the connection.
fn answer(request: tiny_http::Request, response: Response) {
    let mut out = tiny_http::Response::from_data(response.body)
        .with_status_code(response.status)
        .with_header(tiny_http::Header::from_bytes("Connection", "close").expect("static header"));
    for (name, value) in response.headers {
        if let Ok(header) = tiny_http::Header::from_bytes(name, value) {
            out = out.with_header(header);
        }
    }
    let _ = request.respond(out);
}

/// A running receiver. Stops when dropped.
pub struct Server {
    server: Arc<tiny_http::Server>,
    threads: Vec<JoinHandle<()>>,
    addr: SocketAddr,
}

impl Server {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `http://host:port`, ready for an [`OtlpHttpConfig`](crate::otlp::OtlpHttpConfig) endpoint.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for _ in &self.threads {
            self.server.unblock();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// A full success is `{}` in JSON, as the OTLP specification shows it, never `{"partialSuccess": null}`.
fn json_body<T: serde::Serialize>(resp: &T, partial: bool) -> Vec<u8> {
    if partial {
        serde_json::to_vec(resp).unwrap_or_default()
    } else {
        b"{}".to_vec()
    }
}

fn decode<T: Message + Default + serde::de::DeserializeOwned>(
    encoding: Encoding,
    body: &[u8],
) -> Result<T, String> {
    match encoding {
        Encoding::Protobuf => T::decode(body).map_err(|e| e.to_string()),
        Encoding::Json => serde_json::from_slice(body).map_err(|e| e.to_string()),
    }
}

/// Rows built from one request, with how many records could not become valid rows and why.
#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
    rejected: usize,
    reasons: Vec<String>,
    /// Metric attribute keys dropped, one entry per point and key.
    dropped: Vec<String>,
}

impl Rows {
    fn reason(&mut self, why: &str) {
        if self.reasons.len() < 5 && !self.reasons.iter().any(|r| r == why) {
            self.reasons.push(why.to_string());
        }
    }

    fn push(&mut self, row: Row) {
        match row.validate() {
            Ok(()) => self.rows.push(row),
            Err(invalid) => {
                self.rejected += 1;
                self.reason(invalid.0);
            }
        }
    }

    fn spans(&mut self, req: &ExportTraceServiceRequest) {
        for rs in &req.resource_spans {
            let resource = resource_json(rs.resource.as_ref().map(|r| r.attributes.as_slice()));
            for ss in &rs.scope_spans {
                let scope = scope_attributes(ss.scope.as_ref());
                for span in &ss.spans {
                    self.push(Row::Span(span_row(span, &resource, &scope)));
                }
            }
        }
    }

    fn metrics(&mut self, req: &ExportMetricsServiceRequest) {
        for rm in &req.resource_metrics {
            let resource = rm
                .resource
                .as_ref()
                .map(|r| attributes_map(&r.attributes))
                .unwrap_or_default();
            for sm in &rm.scope_metrics {
                for m in &sm.metrics {
                    match &m.data {
                        Some(metric::Data::Gauge(g)) => {
                            for p in &g.data_points {
                                self.number(m, MetricKind::Gauge, false, 0, p, &resource);
                            }
                        }
                        Some(metric::Data::Sum(s)) => {
                            for p in &s.data_points {
                                let t = small(s.aggregation_temporality);
                                self.number(m, MetricKind::Sum, s.is_monotonic, t, p, &resource);
                            }
                        }
                        Some(metric::Data::Histogram(h)) => {
                            for p in &h.data_points {
                                let t = small(h.aggregation_temporality);
                                self.histogram(m, t, p, &resource);
                            }
                        }
                        Some(metric::Data::ExponentialHistogram(e)) => {
                            self.refuse_points(e.data_points.len());
                        }
                        Some(metric::Data::Summary(s)) => self.refuse_points(s.data_points.len()),
                        None => self.refuse_points(1),
                    }
                }
            }
        }
    }

    fn refuse_points(&mut self, n: usize) {
        self.rejected += n;
        self.reason("only gauge, sum and histogram points are stored");
    }

    /// The labels of one point: resource attributes, then point attributes over them, restricted to the
    /// allowed keys. Every dropped key is recorded.
    fn labels(&mut self, resource: &Map<String, Value>, point: &[KeyValue]) -> Value {
        let point = attributes_map(point);
        let (labels, dropped) = filter_labels(
            resource
                .iter()
                .chain(point.iter())
                .map(|(k, v)| (k.as_str(), v)),
        );
        // A point attribute that replaced a resource attribute is one key, not two.
        let mut dropped = dropped;
        dropped.sort();
        dropped.dedup();
        self.dropped.extend(dropped);
        labels
    }

    fn number(
        &mut self,
        m: &crate::proto::metrics::v1::Metric,
        kind: MetricKind,
        monotonic: bool,
        temporality: i16,
        p: &NumberDataPoint,
        resource: &Map<String, Value>,
    ) {
        let value = match p.value {
            Some(number_data_point::Value::AsDouble(v)) => v,
            Some(number_data_point::Value::AsInt(v)) => v as f64,
            None => {
                self.rejected += 1;
                self.reason("a number point has no value");
                return;
            }
        };
        if p.flags & 1 != 0 {
            self.rejected += 1;
            self.reason("a point flagged as having no recorded value");
            return;
        }
        let labels = self.labels(resource, &p.attributes);
        self.push(Row::Metric(MetricRow {
            name: m.name.clone(),
            unit: m.unit.clone(),
            kind,
            monotonic,
            temporality,
            start_unix_nano: nanos(p.start_time_unix_nano),
            time_unix_nano: nanos(p.time_unix_nano),
            value,
            histogram: Value::Null,
            labels,
            exemplars: exemplars(&p.exemplars),
        }));
    }

    fn histogram(
        &mut self,
        m: &crate::proto::metrics::v1::Metric,
        temporality: i16,
        p: &crate::proto::metrics::v1::HistogramDataPoint,
        resource: &Map<String, Value>,
    ) {
        let (Some(sum), true) = (p.sum, p.count > 0) else {
            self.rejected += 1;
            self.reason("a histogram point needs a sum and a count above zero");
            return;
        };
        if p.flags & 1 != 0 {
            self.rejected += 1;
            self.reason("a point flagged as having no recorded value");
            return;
        }
        let labels = self.labels(resource, &p.attributes);
        let histogram = json!({
            "count": p.count,
            "sum": sum,
            "min": p.min,
            "max": p.max,
            "bounds": p.explicit_bounds,
            "buckets": p.bucket_counts,
        });
        self.push(Row::Metric(MetricRow {
            name: m.name.clone(),
            unit: m.unit.clone(),
            kind: MetricKind::Histogram,
            monotonic: false,
            temporality,
            start_unix_nano: nanos(p.start_time_unix_nano),
            time_unix_nano: nanos(p.time_unix_nano),
            value: sum / p.count as f64,
            histogram,
            labels,
            exemplars: exemplars(&p.exemplars),
        }));
    }

    fn logs(&mut self, req: &ExportLogsServiceRequest) {
        for rl in &req.resource_logs {
            let resource = resource_json(rl.resource.as_ref().map(|r| r.attributes.as_slice()));
            for sl in &rl.scope_logs {
                let scope = scope_attributes(sl.scope.as_ref());
                for record in &sl.log_records {
                    self.push(Row::Log(log_row(record, &resource, &scope)));
                }
            }
        }
    }
}

/// The exemplars a point keeps: those with a trace id, at most [`MAX_EXEMPLARS`]. Their filtered attributes
/// are not stored, so an exemplar can never add a label.
fn exemplars(list: &[WireExemplar]) -> Vec<Exemplar> {
    list.iter()
        .filter(|e| e.trace_id.len() == 16 && e.trace_id.iter().any(|b| *b != 0))
        .take(MAX_EXEMPLARS)
        .map(|e| Exemplar {
            trace_id: hex::encode(&e.trace_id),
            span_id: if e.span_id.len() == 8 && e.span_id.iter().any(|b| *b != 0) {
                hex::encode(&e.span_id)
            } else {
                String::new()
            },
            time_unix_nano: nanos(e.time_unix_nano),
            value: match e.value {
                Some(exemplar::Value::AsDouble(v)) => v,
                Some(exemplar::Value::AsInt(v)) => v as f64,
                None => 0.0,
            },
        })
        .collect()
}

fn resource_json(attributes: Option<&[KeyValue]>) -> Value {
    attributes.map(attributes_json).unwrap_or_else(|| json!({}))
}

/// `otel.scope.name` and `otel.scope.version`, the way the collector flattens an instrumentation scope.
fn scope_attributes(scope: Option<&InstrumentationScope>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(scope) = scope {
        if !scope.name.is_empty() {
            out.insert("otel.scope.name".into(), json!(scope.name));
        }
        if !scope.version.is_empty() {
            out.insert("otel.scope.version".into(), json!(scope.version));
        }
        for (k, v) in attributes_map(&scope.attributes) {
            out.entry(k).or_insert(v);
        }
    }
    out
}

fn optional_id(bytes: &[u8]) -> Option<String> {
    (!bytes.is_empty()).then(|| hex::encode(bytes))
}

fn small(n: i32) -> i16 {
    i16::try_from(n).unwrap_or(i16::MAX)
}

fn nanos(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The OTLP `AnyValue` as JSON. Bytes travel as base64, the way the OTLP JSON mapping encodes them.
pub fn any_value_json(v: &AnyValue) -> Value {
    use base64::Engine as _;
    match &v.value {
        // A string-table index only means something inside a profiles dictionary, which traces and logs never carry.
        None | Some(any_value::Value::StringValueStrindex(_)) => Value::Null,
        Some(any_value::Value::StringValue(s)) => json!(s),
        Some(any_value::Value::BoolValue(b)) => json!(b),
        Some(any_value::Value::IntValue(i)) => json!(i),
        Some(any_value::Value::DoubleValue(d)) => json!(d),
        Some(any_value::Value::ArrayValue(a)) => {
            Value::Array(a.values.iter().map(any_value_json).collect())
        }
        Some(any_value::Value::KvlistValue(kv)) => attributes_json(&kv.values),
        Some(any_value::Value::BytesValue(b)) => {
            json!(base64::engine::general_purpose::STANDARD.encode(b))
        }
    }
}

fn attributes_map(kvs: &[KeyValue]) -> Map<String, Value> {
    kvs.iter()
        .map(|kv| {
            (
                kv.key.clone(),
                kv.value.as_ref().map(any_value_json).unwrap_or(Value::Null),
            )
        })
        .collect()
}

/// An OTLP attribute list as one JSON object. A repeated key keeps its last value.
pub fn attributes_json(kvs: &[KeyValue]) -> Value {
    Value::Object(attributes_map(kvs))
}

fn with_scope(mut attrs: Map<String, Value>, scope: &Map<String, Value>) -> Value {
    for (k, v) in scope {
        attrs.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Value::Object(attrs)
}

fn span_row(span: &Span, resource: &Value, scope: &Map<String, Value>) -> SpanRow {
    let mut attrs = attributes_map(&span.attributes);
    if !span.links.is_empty() {
        let links: Vec<Value> = span
            .links
            .iter()
            .map(|l| {
                json!({
                    "trace_id": hex::encode(&l.trace_id),
                    "span_id": hex::encode(&l.span_id),
                    "attributes": attributes_json(&l.attributes),
                })
            })
            .collect();
        attrs.insert("otel.links".into(), Value::Array(links));
    }
    let events: Vec<Value> = span
        .events
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "time_unix_nano": nanos(e.time_unix_nano),
                "attributes": attributes_json(&e.attributes),
            })
        })
        .collect();
    let status = span.status.as_ref();
    SpanRow {
        trace_id: hex::encode(&span.trace_id),
        span_id: hex::encode(&span.span_id),
        parent_span_id: optional_id(&span.parent_span_id),
        name: span.name.clone(),
        kind: small(span.kind),
        start_unix_nano: nanos(span.start_time_unix_nano),
        end_unix_nano: nanos(span.end_time_unix_nano),
        status_code: small(status.map(|s| s.code).unwrap_or(0)),
        status_message: status.map(|s| s.message.clone()).filter(|m| !m.is_empty()),
        attributes: with_scope(attrs, scope),
        resource: resource.clone(),
        events: Value::Array(events),
    }
}

/// `SEVERITY_NUMBER_WARN2` becomes `WARN2`.
fn severity_name(n: i32) -> String {
    SeverityNumber::try_from(n)
        .map(|s| {
            s.as_str_name()
                .trim_start_matches("SEVERITY_NUMBER_")
                .to_string()
        })
        .unwrap_or_default()
}

fn log_row(record: &LogRecord, resource: &Value, scope: &Map<String, Value>) -> LogRow {
    let mut attrs = attributes_map(&record.attributes);
    if !record.event_name.is_empty() {
        attrs
            .entry("event.name".to_string())
            .or_insert_with(|| json!(record.event_name));
    }
    let time = match (record.time_unix_nano, record.observed_time_unix_nano) {
        (0, 0) => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| nanos(d.as_nanos().min(u64::MAX as u128) as u64))
            .unwrap_or(0),
        (0, observed) => nanos(observed),
        (time, _) => nanos(time),
    };
    // An unspecified severity is stored as INFO, so the row stays within the OTLP range the store accepts.
    let severity_number = if record.severity_number == 0 {
        SeverityNumber::Info as i32
    } else {
        record.severity_number
    };
    let severity_text = if record.severity_text.is_empty() {
        severity_name(severity_number)
    } else {
        record.severity_text.clone()
    };
    let body = match record.body.as_ref().map(|b| &b.value) {
        None | Some(None) => String::new(),
        Some(Some(any_value::Value::StringValue(s))) => s.clone(),
        Some(Some(_)) => any_value_json(record.body.as_ref().expect("checked")).to_string(),
    };
    LogRow {
        time_unix_nano: time,
        severity_number: small(severity_number),
        severity_text,
        body,
        trace_id: optional_id(&record.trace_id),
        span_id: optional_id(&record.span_id),
        attributes: with_scope(attrs, scope),
        resource: resource.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exporter::Delivery;
    use crate::model::TENANT_KEY;
    use crate::proto::common::v1::{AnyValue, ArrayValue, KeyValueList};
    use crate::proto::trace::v1::{span, Status};

    struct Discard;
    impl Sink for Discard {
        fn write(&self, _rows: Vec<Row>) -> Delivery {
            Delivery::default()
        }
    }

    fn kv(key: &str, value: any_value::Value) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    #[test]
    fn any_values_map_to_json() {
        use any_value::Value as V;
        assert_eq!(any_value_json(&AnyValue { value: None }), Value::Null);
        assert_eq!(
            any_value_json(&AnyValue {
                value: Some(V::BytesValue(vec![0xff, 0x00]))
            }),
            json!("/wA=")
        );
        let nested = AnyValue {
            value: Some(V::KvlistValue(KeyValueList {
                values: vec![kv(
                    "list",
                    V::ArrayValue(ArrayValue {
                        values: vec![
                            AnyValue {
                                value: Some(V::IntValue(-3)),
                            },
                            AnyValue {
                                value: Some(V::DoubleValue(0.5)),
                            },
                            AnyValue {
                                value: Some(V::BoolValue(true)),
                            },
                        ],
                    }),
                )],
            })),
        };
        assert_eq!(any_value_json(&nested), json!({ "list": [-3, 0.5, true] }));
        assert_eq!(
            attributes_json(&[kv("a", V::IntValue(1)), kv("a", V::IntValue(2))]),
            json!({ "a": 2 })
        );
    }

    #[test]
    fn log_defaults_follow_the_collector() {
        let record = LogRecord {
            observed_time_unix_nano: 77,
            body: Some(AnyValue {
                value: Some(any_value::Value::IntValue(4)),
            }),
            event_name: "boot".into(),
            ..LogRecord::default()
        };
        let row = log_row(&record, &json!({}), &Map::new());
        assert_eq!(row.time_unix_nano, 77);
        assert_eq!(row.severity_number, 9);
        assert_eq!(row.severity_text, "INFO");
        assert_eq!(row.body, "4");
        assert_eq!(row.attributes, json!({ "event.name": "boot" }));
        assert_eq!(row.trace_id, None);
        assert!(row.validate().is_ok());
        let now = log_row(&LogRecord::default(), &json!({}), &Map::new());
        assert!(now.time_unix_nano > 1_600_000_000_000_000_000);
        assert_eq!(severity_name(18), "ERROR2");
        assert_eq!(severity_name(99), "");
    }

    #[test]
    fn span_rows_keep_ids_scope_links_and_events() {
        let span = Span {
            trace_id: vec![0xab; 16],
            span_id: vec![0x01; 8],
            parent_span_id: vec![],
            name: "GET /".into(),
            kind: 2,
            start_time_unix_nano: 10,
            end_time_unix_nano: 20,
            status: Some(Status {
                code: 2,
                message: "boom".into(),
            }),
            links: vec![span::Link {
                trace_id: vec![0xcd; 16],
                span_id: vec![0x02; 8],
                ..Default::default()
            }],
            events: vec![span::Event {
                time_unix_nano: 15,
                name: "retry".into(),
                attributes: vec![kv("n", any_value::Value::IntValue(1))],
                dropped_attributes_count: 0,
            }],
            attributes: vec![kv(
                "otel.scope.name",
                any_value::Value::StringValue("mine".into()),
            )],
            ..Default::default()
        };
        let mut scope = Map::new();
        scope.insert("otel.scope.name".into(), json!("lib"));
        scope.insert("otel.scope.version".into(), json!("1"));
        let row = span_row(&span, &json!({ "service.name": "t" }), &scope);
        assert_eq!(row.trace_id, "ab".repeat(16));
        assert_eq!(row.span_id, "01".repeat(8));
        assert_eq!(row.parent_span_id, None);
        assert_eq!(row.status_code, 2);
        assert_eq!(row.status_message.as_deref(), Some("boom"));
        assert_eq!(
            row.attributes["otel.scope.name"],
            json!("mine"),
            "the span's own attribute wins"
        );
        assert_eq!(row.attributes["otel.scope.version"], json!("1"));
        assert_eq!(
            row.attributes["otel.links"][0]["trace_id"],
            json!("cd".repeat(16))
        );
        assert_eq!(
            row.events,
            json!([{ "name": "retry", "time_unix_nano": 15, "attributes": { "n": 1 } }])
        );
        assert!(row.validate().is_ok());
        let huge = Span {
            start_time_unix_nano: u64::MAX,
            kind: 70_000,
            ..span.clone()
        };
        let row = span_row(&huge, &json!({}), &Map::new());
        assert_eq!(row.start_unix_nano, i64::MAX);
        assert!(
            row.validate().is_err(),
            "out of range values are rejected, never wrapped"
        );
    }

    #[test]
    fn bad_configuration_is_refused() {
        let mut cfg = ReceiverConfig::new(vec![]);
        assert!(!cfg.problems().is_empty());
        assert!(Receiver::new(Discard, cfg.clone()).is_err());
        cfg.credentials = vec![Credential::new("t", "")];
        assert!(cfg
            .problems()
            .iter()
            .any(|p| p.contains("token must not be empty")));
        cfg.credentials = vec![Credential::new("t", "has space")];
        assert!(cfg.problems().iter().any(|p| p.contains("printable")));
        cfg.credentials = vec![Credential::new("", "ok-token")];
        assert!(cfg
            .problems()
            .iter()
            .any(|p| p.contains("tenant name must not be empty")));
        cfg.credentials = vec![Credential::new("two words", "ok-token")];
        assert!(cfg
            .problems()
            .iter()
            .any(|p| p.contains("tenant name must be printable")));
        cfg.credentials = vec![Credential::new("x".repeat(MAX_TENANT + 1), "ok-token")];
        assert!(cfg
            .problems()
            .iter()
            .any(|p| p.contains("tenant name must be printable")));
        cfg.credentials = vec![
            Credential::new("a", "shared"),
            Credential::new("b", "shared"),
        ];
        assert!(cfg
            .problems()
            .iter()
            .any(|p| p.contains("exactly one tenant")));
        cfg.credentials = vec![Credential::new("a", "one"), Credential::new("a", "two")];
        assert!(cfg.problems().is_empty(), "one tenant may hold two tokens");
        cfg.credentials = vec![Credential::new("t", "ok-token")];
        cfg.max_body_bytes = 0;
        assert!(cfg.problems().iter().any(|p| p.contains("max_body")));
        cfg.max_body_bytes = 10;
        cfg.workers = 0;
        assert!(cfg.problems().iter().any(|p| p.contains("workers")));
        cfg.workers = 1;
        cfg.read_timeout = Duration::ZERO;
        assert!(cfg.problems().iter().any(|p| p.contains("read_timeout")));
        cfg.read_timeout = Duration::from_millis(1);
        assert!(cfg.problems().is_empty());
        assert!(Receiver::new(Discard, cfg).is_ok());
    }

    #[test]
    fn authorization_header_forms() {
        let r = Receiver::new(
            Discard,
            ReceiverConfig::new(vec![
                Credential::new("acme", "a1"),
                Credential::new("bolt", "b2"),
            ]),
        )
        .unwrap();
        let req = |value: &str| Request {
            method: "POST".into(),
            path: TRACES_PATH.into(),
            headers: vec![("Authorization".into(), value.into())],
            body: vec![],
        };
        assert_eq!(r.authorized(&req("Bearer a1")), Some("acme"));
        assert_eq!(r.authorized(&req("bearer  b2 ")), Some("bolt"));
        assert_eq!(r.authorized(&req("Bearer a")), None);
        assert_eq!(r.authorized(&req("Bearer a1x")), None);
        assert_eq!(r.authorized(&req("Basic a1")), None);
        assert_eq!(r.authorized(&req("a1")), None);
        assert_eq!(r.authorized(&Request::default()), None);
        // The header-only check `serve` uses before any body byte is read gives the same answers.
        assert_eq!(r.authorized_header(Some("Bearer a1")), Some("acme"));
        assert_eq!(r.authorized_header(Some(" bearer  b2 ")), Some("bolt"));
        assert_eq!(r.authorized_header(Some("Bearer a1x")), None);
        assert_eq!(r.authorized_header(Some("Basic a1")), None);
        assert_eq!(r.authorized_header(None), None);
    }

    #[test]
    fn the_credential_names_the_tenant_not_the_payload() {
        struct Keep(Arc<Mutex<Vec<Row>>>);
        impl Sink for Keep {
            fn write(&self, rows: Vec<Row>) -> Delivery {
                self.0.lock().unwrap().extend(rows);
                Delivery::default()
            }
        }
        let kept = Arc::new(Mutex::new(Vec::new()));
        let r = Receiver::new(
            Keep(kept.clone()),
            ReceiverConfig::new(vec![Credential::new("acme", "a1")]),
        )
        .unwrap();
        let body = json!({
            "resourceLogs": [{
                "resource": { "attributes": [{ "key": TENANT_KEY, "value": { "stringValue": "someone-else" } }] },
                "scopeLogs": [{ "logRecords": [{ "body": { "stringValue": "hi" } }] }]
            }]
        });
        let resp = r.handle(&Request {
            method: "POST".into(),
            path: LOGS_PATH.into(),
            headers: vec![
                ("Authorization".into(), "Bearer a1".into()),
                ("Content-Type".into(), JSON.into()),
            ],
            body: body.to_string().into_bytes(),
        });
        assert_eq!(resp.status, 200);
        let kept = kept.lock().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].tenant(), "acme");
        assert!(format!("{:?}", Credential::new("acme", "a1")).contains("[redacted]"));
    }
}
