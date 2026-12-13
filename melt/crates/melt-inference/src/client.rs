//! `InferenceClient`: admission, credential, transport, decode, settlement and telemetry for single calls and
//! batches. The order of steps is the contract (`melt/docs/design/inference.md`):
//!
//! check the request -> reserve -> load the key -> send through melt-http -> decode -> settle and release -> span.
//!
//! A step that fails releases what the earlier steps took, so a refused or failed call leaves the ledger as it was,
//! apart from usage the provider reported.
//!
//! A batch submission can be taken in two parts: [`InferenceClient::prepare_batch`] stops after the key is loaded,
//! and [`PreparedBatch::send`] does the rest. A caller writes its own record of a send between the two.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anomaly::conventions::Resource;
use melt_http::header::{HeaderName, HeaderValue};
use melt_http::{ClientError, Ctx, Method, TraceContext};
use serde_json::Value;

use crate::accounting::{Rates, Usage};
use crate::batch::{BatchHandle, BatchItemResult, BatchRecord, BatchResults, ItemError};
use crate::cap::{Ledger, LedgerSnapshot, OutstandingReservation, OverCap, ReservationId};
use crate::citations::Citation;
use crate::credential::{ApiKey, CredentialSource};
use crate::document::{DocumentSource, UploadedFile, CONTAINER_UPLOAD};
use crate::error::InferenceError;
use crate::grounding::{check_quotes, GroundingReport};
use crate::provider::{
    malformed, Auth, BatchStatus, ItemOutcome, ListedBatch, Provider, WireRequest,
};
use crate::request::{InferenceRequest, RequestMode, RequestSpec};
use crate::span::{self, LogSink, OpenSpan, SpanSink};
use crate::stop::StopReason;

/// How many times a call is tried, and how long it waits between tries. 429, 5xx, timeouts and transport failures
/// are retried. Any other 4xx and a malformed body are not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, at least one.
    pub max_attempts: u32,
    /// The first backoff. Each retry doubles it, up to `max_delay`.
    pub base_delay: Duration,
    /// The longest wait, including a `retry-after` hint.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

#[derive(Clone)]
pub struct ClientConfig {
    /// The provider's base URL, such as `https://api.example.com`. Paths are joined to it.
    pub base_url: String,
    pub cap_micros: u64,
    pub rates: Rates,
    pub retry: RetryPolicy,
    /// How long `wait_batch` sleeps between polls.
    pub poll_interval: Duration,
    /// The most polls `wait_batch` makes before it gives up.
    pub max_polls: u32,
    /// The largest response body read, in bytes.
    pub max_body_bytes: usize,
    pub resource: Resource,
    pub on_span: Option<SpanSink>,
    pub on_log: Option<LogSink>,
    /// The caller's trace context. When set, every span this client emits is a child of it, in its trace, and every
    /// outgoing request's `traceparent` carries that trace. `None` starts a new trace per operation. A worker sets it
    /// per task with `InferenceClient::with_parent`, and `span::parent_from_traceparent` reads a stored
    /// `traceparent`.
    pub parent: Option<TraceContext>,
}

impl ClientConfig {
    pub fn new(
        base_url: impl Into<String>,
        cap_micros: u64,
        rates: Rates,
        resource: Resource,
    ) -> Self {
        ClientConfig {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            cap_micros,
            rates,
            retry: RetryPolicy::default(),
            poll_interval: Duration::from_secs(30),
            max_polls: 24 * 120,
            max_body_bytes: 64 << 20,
            resource,
            on_span: None,
            on_log: None,
            parent: None,
        }
    }
}

/// One answer. `structured` is set in `Structured` mode, `citations` in `Citations` mode.
#[derive(Clone, PartialEq, Eq)]
pub struct Completion {
    pub id: Option<String>,
    pub text: String,
    pub structured: Option<Value>,
    pub citations: Vec<Citation>,
    pub usage: Usage,
    pub cost_micros: u64,
    pub reserved_micros: u64,
    pub over_cap: Option<OverCap>,
    /// Why the model stopped. A refusal is `Some(StopReason::Refused)`: its text is the provider's explanation and
    /// `structured` is `None`.
    pub stop_reason: Option<StopReason>,
}

impl Completion {
    /// The model declined to answer.
    pub fn refused(&self) -> bool {
        self.stop_reason
            .as_ref()
            .is_some_and(StopReason::is_refused)
    }
}

impl fmt::Debug for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completion")
            .field("id", &self.id)
            .field("text_bytes", &self.text.len())
            .field("structured", &self.structured.is_some())
            .field("citations", &self.citations.len())
            .field("usage", &self.usage)
            .field("cost_micros", &self.cost_micros)
            .field("over_cap", &self.over_cap)
            .field("stop_reason", &self.stop_reason)
            .finish()
    }
}

/// A structured output with its quote-grounding report. Ungrounded quotes are in the report, never removed from
/// `output`. The caller decides whether to reject.
#[derive(Debug, Clone)]
pub struct GroundedOutput {
    pub output: Value,
    pub report: GroundingReport,
    pub completion: Completion,
}

pub struct InferenceClient {
    http: melt_http::Client,
    provider: Arc<dyn Provider>,
    credentials: Arc<dyn CredentialSource>,
    ledger: Arc<Ledger>,
    config: ClientConfig,
}

impl fmt::Debug for InferenceClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InferenceClient")
            .field("provider", &self.provider.name())
            .field("base_url", &self.config.base_url)
            .field("ledger", &self.ledger.snapshot())
            .field("credentials", &"<redacted>")
            .finish()
    }
}

struct Sent {
    body: melt_http::Bytes,
    attempts: u32,
}

/// A reservation that is released when dropped, unless the batch goes out.
struct Hold<'a> {
    ledger: &'a Ledger,
    reservation: ReservationId,
    armed: bool,
}

impl Hold<'_> {
    /// Keep the reservation: the send is about to begin.
    fn keep(mut self) -> ReservationId {
        self.armed = false;
        self.reservation
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.ledger.release(self.reservation);
        }
    }
}

/// What a submission holds between its checks and its send.
struct ReadyBatch<'a> {
    items: Vec<(String, InferenceRequest)>,
    wire: WireRequest,
    reserved: BTreeMap<String, u64>,
    hold: Hold<'a>,
    key: ApiKey,
}

/// A batch that is checked, reserved and has its key, and is not sent yet ([`InferenceClient::prepare_batch`]).
/// [`PreparedBatch::send`] sends it. Dropping it sends nothing and releases the reservation.
#[must_use = "a prepared batch is sent only by `send`"]
pub struct PreparedBatch<'a> {
    client: &'a InferenceClient,
    ready: ReadyBatch<'a>,
    open: OpenSpan,
}

impl PreparedBatch<'_> {
    /// Send the batch with the key loaded at preparation, and emit the submit span.
    pub async fn send(self) -> Result<BatchHandle, InferenceError> {
        let PreparedBatch {
            client,
            ready,
            mut open,
        } = self;
        let result = client.send_ready(ready, &mut open).await;
        client.emit(open, result.as_ref().err());
        result
    }
}

impl fmt::Debug for PreparedBatch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedBatch")
            .field("items", &self.ready.items.len())
            .finish_non_exhaustive()
    }
}

/// The Files API's published largest file, 500 MB (the claude-api Files API reference, read 21 November 2026).
pub const FILES_API_MAX_BYTES: u64 = 500_000_000;

/// The `multipart/form-data` body of one file upload: one part named `file` with the file name and media type, and
/// the bytes unchanged. Written here, so no crate is added. The boundary is random and checked absent from the bytes.
/// In the file name `"`, CR and LF are percent-encoded, as browsers do. A media type with a control character or a
/// `"` is refused. Returns the `content-type` header value and the body.
fn multipart_file(
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> Result<(String, Vec<u8>), InferenceError> {
    if media_type.is_empty()
        || media_type
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'"')
    {
        return Err(InferenceError::InvalidRequest(
            "the file's media type is empty or holds a control character or a quote".into(),
        ));
    }
    let name = name
        .replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    let mut boundary;
    let mut n = 0u32;
    loop {
        boundary = format!(
            "melt-inference-{}",
            anomaly::trace::random_hex(16).unwrap_or_else(|| format!("{n:032x}"))
        );
        let delimiter = format!("--{boundary}");
        if !bytes
            .windows(delimiter.len())
            .any(|w| w == delimiter.as_bytes())
        {
            break;
        }
        n += 1;
    }
    let head = format!(
        "--{boundary}\r\ncontent-disposition: form-data; name=\"file\"; filename=\"{name}\"\r\ncontent-type: {media_type}\r\n\r\n"
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let mut body = Vec::with_capacity(head.len() + bytes.len() + tail.len());
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(tail.as_bytes());
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl InferenceClient {
    pub fn new(
        http: melt_http::Client,
        provider: impl Provider,
        credentials: impl CredentialSource + 'static,
        config: ClientConfig,
    ) -> InferenceClient {
        let ledger = Arc::new(Ledger::new(config.cap_micros, config.rates));
        InferenceClient {
            http,
            provider: Arc::new(provider),
            credentials: Arc::new(credentials),
            ledger,
            config,
        }
    }

    /// The same client in `parent`'s trace: every span it emits is a child of `parent`, and every request it sends
    /// carries `parent`'s trace in its `traceparent`. It shares this client's ledger, cap, provider, credentials and
    /// HTTP client, so a worker makes one per task and the spend cap still holds across them.
    pub fn with_parent(&self, parent: TraceContext) -> InferenceClient {
        let mut config = self.config.clone();
        config.parent = Some(parent);
        InferenceClient {
            http: self.http.clone(),
            provider: self.provider.clone(),
            credentials: self.credentials.clone(),
            ledger: self.ledger.clone(),
            config,
        }
    }

    fn open(&self, name: &'static str, operation: &str) -> OpenSpan {
        OpenSpan::start(
            name,
            operation,
            self.provider.name(),
            self.config.parent.as_ref(),
        )
    }

    pub fn ledger(&self) -> LedgerSnapshot {
        self.ledger.snapshot()
    }

    /// Every reservation still held: batches not yet fetched or cancelled (including dropped handles), and single
    /// calls in flight.
    pub fn outstanding_reservations(&self) -> Vec<OutstandingReservation> {
        self.ledger.outstanding()
    }

    fn emit(&self, open: OpenSpan, err: Option<&InferenceError>) {
        let (row, log) = open.finish(&self.config.resource, err);
        if let Some(sink) = &self.config.on_span {
            sink(row);
        }
        if let (Some(sink), Some(log)) = (&self.config.on_log, log) {
            sink(log);
        }
    }

    /// The checks `call` and `submit_batch` run on every request before anything is reserved, loaded or sent: the
    /// request is well formed, the provider declares its mode, and its base64 documents fit the provider's configured
    /// limits (`Capabilities::base64_documents`). It is this exact check, so an app can pre-screen one request, or
    /// each batch item, without repeating the counting rule. It touches no ledger, key or network.
    pub fn check(&self, req: &InferenceRequest) -> Result<(), InferenceError> {
        req.validate()?;
        let caps = self.provider.capabilities();
        let supported = match req.mode {
            RequestMode::Text => true,
            RequestMode::Structured(_) => caps.structured,
            RequestMode::Citations => caps.citations,
        };
        if !supported {
            return Err(InferenceError::UnsupportedMode {
                provider: self.provider.name(),
                mode: req.mode.name(),
            });
        }
        for d in &req.documents {
            let refused = match &d.source {
                DocumentSource::Base64 { media_type, .. } if media_type.is_image() => {
                    (!caps.images).then_some(media_type.as_str())
                }
                DocumentSource::ContainerUpload { .. } => (!caps.files).then_some(CONTAINER_UPLOAD),
                _ => None,
            };
            if let Some(media_type) = refused {
                return Err(InferenceError::UnsupportedDocument {
                    provider: self.provider.name(),
                    media_type,
                });
            }
        }
        req.check_documents(self.provider.name(), caps.base64_documents)?;
        Ok(())
    }

    fn estimate(&self, req: &InferenceRequest) -> u64 {
        self.ledger
            .rates()
            .estimate(req.estimated_input_tokens(), req.max_output_tokens)
    }

    fn ctx(open: &OpenSpan) -> Ctx {
        Ctx::new(
            format!("inference-{}", open.span_id),
            TraceContext {
                trace_id: open.trace_id.clone(),
                span_id: open.span_id.clone(),
                parent_span_id: open.parent_span_id.clone(),
                sampled: open.sampled,
            },
            None,
        )
    }

    /// Send one request through melt-http with the retry budget. Returns the 2xx body.
    async fn send(
        &self,
        method: Method,
        wire: &WireRequest,
        key: &ApiKey,
        ctx: &Ctx,
    ) -> Result<Sent, InferenceError> {
        let url = format!("{}{}", self.config.base_url, wire.path);
        let retry = self.config.retry;
        let attempts_allowed = retry.max_attempts.max(1);
        let http = match self.provider.auth() {
            Auth::Bearer => self.http.with_bearer(key.expose()),
            Auth::Header(_) => self.http.clone(),
        };
        let mut delay = retry.base_delay;
        let mut last = InferenceError::Timeout { attempts: 0 };
        for attempt in 1..=attempts_allowed {
            let body = if method == Method::GET {
                melt_http::empty()
            } else {
                melt_http::full(wire.body.clone())
            };
            let mut req = melt_http::request(method.clone(), &url, body)
                .map_err(|e| InferenceError::InvalidRequest(e.to_string()))?;
            let headers = req.headers_mut();
            for (k, v) in &wire.headers {
                let name = HeaderName::from_bytes(k.as_bytes())
                    .map_err(|_| InferenceError::InvalidRequest("bad header name".into()))?;
                let value = HeaderValue::from_str(v)
                    .map_err(|_| InferenceError::InvalidRequest("bad header value".into()))?;
                headers.insert(name, value);
            }
            if let Auth::Header(name) = self.provider.auth() {
                let mut value = HeaderValue::from_str(key.expose()).map_err(|_| {
                    InferenceError::InvalidRequest("the key is not a valid header".into())
                })?;
                value.set_sensitive(true);
                headers.insert(HeaderName::from_static(name), value);
            }
            let mut wait = delay;
            match http.send(req, Some(ctx)).await {
                Err(ClientError::Timeout) => last = InferenceError::Timeout { attempts: attempt },
                Err(ClientError::TooLarge) => return Err(InferenceError::TooLarge),
                // An outside egress refusal (melt/docs/design/http.md, "Client") is the config's, so it is not retried.
                Err(
                    e @ (ClientError::BadRequest(_)
                    | ClientError::NoTrust
                    | ClientError::BadTrust(_)
                    | ClientError::EgressNotDeclared { .. }
                    | ClientError::Egress(_)),
                ) => return Err(InferenceError::InvalidRequest(e.to_string())),
                Err(e) => {
                    last = InferenceError::Transport {
                        message: e.to_string(),
                        attempts: attempt,
                    }
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after = resp
                        .header("retry-after")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    match status {
                        200..=299 => match resp.bytes(self.config.max_body_bytes).await {
                            Ok(body) => {
                                return Ok(Sent {
                                    body,
                                    attempts: attempt,
                                })
                            }
                            Err(ClientError::Timeout) => {
                                last = InferenceError::Timeout { attempts: attempt }
                            }
                            Err(ClientError::TooLarge) => return Err(InferenceError::TooLarge),
                            Err(e) => {
                                last = InferenceError::Transport {
                                    message: e.to_string(),
                                    attempts: attempt,
                                }
                            }
                        },
                        429 => {
                            if let Some(ra) = retry_after {
                                wait = ra;
                            }
                            last = InferenceError::RateLimited {
                                retry_after,
                                attempts: attempt,
                            };
                        }
                        500..=599 => {
                            last = InferenceError::Server {
                                status,
                                attempts: attempt,
                            }
                        }
                        _ => return Err(InferenceError::Rejected { status }),
                    }
                }
            }
            if attempt < attempts_allowed {
                tokio::time::sleep(wait.min(retry.max_delay)).await;
                delay = (delay * 2).min(retry.max_delay);
            }
        }
        Err(last)
    }

    /// Upload a file to the Files API unchanged, for a container upload (`Document::container_upload`). It sends
    /// `POST {files_root}` as `multipart/form-data` with one part named `file` carrying `name`, `media_type` and the
    /// bytes. A file over `FILES_API_MAX_BYTES` is refused with `FileTooLarge` before anything is loaded or sent.
    /// Upload is free, so nothing is reserved. The bytes are never logged.
    pub async fn upload_file(
        &self,
        name: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<UploadedFile, InferenceError> {
        let open = self.open("melt.inference.file.upload", "file.upload");
        let result = self.upload_inner(name, media_type, bytes, &open).await;
        self.emit(open, result.as_ref().err());
        result
    }

    async fn upload_inner(
        &self,
        name: &str,
        media_type: &str,
        bytes: &[u8],
        open: &OpenSpan,
    ) -> Result<UploadedFile, InferenceError> {
        if bytes.len() as u64 > FILES_API_MAX_BYTES {
            return Err(InferenceError::FileTooLarge {
                bytes: bytes.len() as u64,
                limit: FILES_API_MAX_BYTES,
            });
        }
        if !self.provider.capabilities().files {
            return Err(InferenceError::UnsupportedDocument {
                provider: self.provider.name(),
                media_type: CONTAINER_UPLOAD,
            });
        }
        let (content_type, body) = multipart_file(name, media_type, bytes)?;
        let mut headers = self.provider.file_headers();
        headers.push(("content-type".into(), content_type));
        let wire = WireRequest {
            path: self.provider.files_root().to_string(),
            headers,
            body,
        };
        let key = self.credentials.load()?;
        let sent = self
            .send(Method::POST, &wire, &key, &Self::ctx(open))
            .await?;
        #[derive(serde::Deserialize)]
        struct Wire {
            id: String,
            size_bytes: u64,
        }
        let w: Wire = serde_json::from_slice(&sent.body).map_err(|e| malformed(&e))?;
        Ok(UploadedFile {
            id: w.id,
            size_bytes: w.size_bytes,
        })
    }

    /// Delete a file from the Files API: `DELETE {files_root}/{id}`. Any 2xx answer is success. A 404 is
    /// `FileNotFound`, so a caller cleaning up after a restart can treat it as already done.
    pub async fn delete_file(&self, id: &str) -> Result<(), InferenceError> {
        let open = self.open("melt.inference.file.delete", "file.delete");
        let result = self.delete_inner(id, &open).await;
        self.emit(open, result.as_ref().err());
        result
    }

    async fn delete_inner(&self, id: &str, open: &OpenSpan) -> Result<(), InferenceError> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(InferenceError::InvalidRequest(
                "a file id is letters, digits, `_` and `-`".into(),
            ));
        }
        let wire = WireRequest {
            path: format!("{}/{id}", self.provider.files_root()),
            headers: self.provider.file_headers(),
            body: Vec::new(),
        };
        let key = self.credentials.load()?;
        match self
            .send(Method::DELETE, &wire, &key, &Self::ctx(open))
            .await
        {
            Ok(_) => Ok(()),
            Err(InferenceError::Rejected { status: 404 }) => {
                Err(InferenceError::FileNotFound { id: id.to_string() })
            }
            Err(e) => Err(e),
        }
    }

    /// One call. See the module docs for the order of steps.
    pub async fn call(&self, req: InferenceRequest) -> Result<Completion, InferenceError> {
        let mut open = self.open("melt.inference.call", "call");
        open.set(span::MODEL, req.model.clone());
        open.set(span::MODE, req.mode.name());
        let result = self.call_inner(&req, &mut open).await;
        self.emit(open, result.as_ref().err());
        result
    }

    /// A call from the flat spec. A spec that asks for citations and a structured output together is refused here,
    /// before anything is reserved, loaded or sent.
    pub async fn call_spec(&self, spec: RequestSpec) -> Result<Completion, InferenceError> {
        match spec.build() {
            Ok(req) => self.call(req).await,
            Err(e) => {
                let open = self.open("melt.inference.call", "call");
                self.emit(open, Some(&e));
                Err(e)
            }
        }
    }

    async fn call_inner(
        &self,
        req: &InferenceRequest,
        open: &mut OpenSpan,
    ) -> Result<Completion, InferenceError> {
        self.check(req)?;
        let wire = self.provider.encode_call(req)?;
        let estimate = self.estimate(req);
        let reservation = self.ledger.reserve(None, vec![("call".into(), estimate)])?;
        open.set(span::RESERVED_MICROS, estimate);
        let key = match self.credentials.load() {
            Ok(k) => k,
            Err(e) => {
                self.ledger.release(reservation);
                return Err(e.into());
            }
        };
        let ctx = Self::ctx(open);
        let sent = match self.send(Method::POST, &wire, &key, &ctx).await {
            Ok(s) => s,
            Err(e) => {
                // No response means no usage reported: the reservation is released unspent.
                self.ledger.release(reservation);
                open.set(span::SETTLED_MICROS, 0u64);
                return Err(e);
            }
        };
        drop(key);
        open.set(span::ATTEMPTS, sent.attempts);
        let decoded = match self.provider.decode_call(req, &sent.body) {
            Ok(d) => d,
            Err(e) => {
                self.ledger.release(reservation);
                open.set(span::SETTLED_MICROS, 0u64);
                return Err(e);
            }
        };
        let settled = self.ledger.settle(reservation, "call", &decoded.usage);
        open.set(span::SETTLED_MICROS, settled.cost);
        open.set(span::INPUT_TOKENS, decoded.usage.input_tokens);
        open.set(span::OUTPUT_TOKENS, decoded.usage.output_tokens);
        open.set(span::OVER_CAP, settled.over_cap.is_some());
        // A refusal's text is an explanation, not the requested JSON, so it is not parsed.
        let refused = decoded
            .stop_reason
            .as_ref()
            .is_some_and(StopReason::is_refused);
        let structured = match &req.mode {
            RequestMode::Structured(_) if !refused => {
                Some(serde_json::from_str(&decoded.text).map_err(|e| malformed(&e))?)
            }
            _ => None,
        };
        Ok(Completion {
            id: decoded.id,
            text: decoded.text,
            structured,
            citations: decoded.citations,
            usage: decoded.usage,
            cost_micros: settled.cost,
            reserved_micros: settled.reserved,
            over_cap: settled.over_cap,
            stop_reason: decoded.stop_reason,
        })
    }

    /// A structured call, with every quote at `request.quote_paths` checked against `source_text`. A response with
    /// ungrounded quotes is `Ok`, with the failing entries in the report. Usage is settled either way.
    pub async fn structured_grounded(
        &self,
        request: InferenceRequest,
        source_text: &str,
    ) -> Result<GroundedOutput, InferenceError> {
        if !matches!(request.mode, RequestMode::Structured(_)) {
            return Err(InferenceError::InvalidRequest(
                "structured_grounded needs RequestMode::Structured".into(),
            ));
        }
        let paths = request.quote_paths.clone();
        let completion = self.call(request).await?;
        let output = completion.structured.clone().unwrap_or(Value::Null);
        let report = check_quotes(source_text, &output, &paths);
        Ok(GroundedOutput {
            output,
            report,
            completion,
        })
    }

    /// Submit a batch. Every item is reserved in one step, or the submission is refused and nothing is sent. It is
    /// [`InferenceClient::prepare_batch`] and then [`PreparedBatch::send`].
    pub async fn submit_batch(
        &self,
        items: Vec<(String, InferenceRequest)>,
    ) -> Result<BatchHandle, InferenceError> {
        self.prepare_batch(items).await?.send().await
    }

    /// Every step of a submission that comes before the send: check each item, encode the batch, reserve its estimate
    /// and load the key. It sends nothing. A caller that must record a send before it happens calls this, writes its
    /// record, then calls [`PreparedBatch::send`], so a batch that cannot pass these steps (a bad item, a refused cap,
    /// a refused key) leaves no record. The key is loaded here, once for the submission. Dropping the
    /// [`PreparedBatch`] releases the reservation and emits no span. A failure here releases what it took and emits
    /// the submit span.
    pub async fn prepare_batch(
        &self,
        items: Vec<(String, InferenceRequest)>,
    ) -> Result<PreparedBatch<'_>, InferenceError> {
        let mut open = self.open("melt.inference.batch.submit", "batch.submit");
        open.set(span::ITEMS, items.len() as u64);
        open.set(
            span::MODEL,
            span::batch_model(items.iter().map(|(_, r)| &r.model)),
        );
        match self.ready_batch(items, &mut open) {
            Ok(ready) => Ok(PreparedBatch {
                client: self,
                ready,
                open,
            }),
            Err(e) => {
                self.emit(open, Some(&e));
                Err(e)
            }
        }
    }

    fn ready_batch(
        &self,
        items: Vec<(String, InferenceRequest)>,
        open: &mut OpenSpan,
    ) -> Result<ReadyBatch<'_>, InferenceError> {
        if !self.provider.capabilities().batches {
            return Err(InferenceError::UnsupportedMode {
                provider: self.provider.name(),
                mode: "batch",
            });
        }
        if items.is_empty() {
            return Err(InferenceError::InvalidRequest(
                "a batch needs at least one item".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut estimates = Vec::with_capacity(items.len());
        for (index, (id, req)) in items.iter().enumerate() {
            if !seen.insert(id.as_str()) {
                return Err(InferenceError::InvalidRequest(format!(
                    "item id {id:?} repeats"
                )));
            }
            self.check(req).map_err(|error| InferenceError::BatchItem {
                index,
                custom_id: id.clone(),
                error: Box::new(error),
            })?;
            estimates.push((id.clone(), self.estimate(req)));
        }
        let wire = self.provider.encode_batch(&items)?;
        let reserved: BTreeMap<String, u64> = estimates.iter().cloned().collect();
        let total: u64 = reserved.values().sum();
        let hold = Hold {
            ledger: &self.ledger,
            reservation: self.ledger.reserve(None, estimates)?,
            armed: true,
        };
        open.set(span::RESERVED_MICROS, total);
        // A refused key returns here, and dropping `hold` releases the reservation.
        let key = self.credentials.load()?;
        Ok(ReadyBatch {
            items,
            wire,
            reserved,
            hold,
            key,
        })
    }

    /// Send a prepared batch. A send or decode failure releases the reservation.
    async fn send_ready(
        &self,
        ready: ReadyBatch<'_>,
        open: &mut OpenSpan,
    ) -> Result<BatchHandle, InferenceError> {
        let ReadyBatch {
            items,
            wire,
            reserved,
            hold,
            key,
        } = ready;
        // From here the provider may hold the batch, so the reservation is released only on an answered failure.
        let reservation = hold.keep();
        let ctx = Self::ctx(open);
        let status = match self.send(Method::POST, &wire, &key, &ctx).await {
            Ok(s) => {
                open.set(span::ATTEMPTS, s.attempts);
                self.provider.decode_batch_status(&s.body)
            }
            Err(e) => Err(e),
        };
        let status = match status {
            Ok(s) => s,
            Err(e) => {
                self.ledger.release(reservation);
                return Err(e);
            }
        };
        self.ledger.attach_batch_id(reservation, &status.id);
        Ok(BatchHandle {
            reservation,
            record: BatchRecord {
                batch_id: status.id,
                reserved_micros: reserved,
                submitted_at: now_secs(),
                models: items
                    .iter()
                    .map(|(_, r)| r.model.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            requests: items.into_iter().collect(),
        })
    }

    fn batch_wire(&self, path: String) -> WireRequest {
        WireRequest {
            path,
            headers: self.provider.batch_headers(),
            body: Vec::new(),
        }
    }

    /// The batch's state as the provider reports it.
    pub async fn poll_batch(&self, handle: &BatchHandle) -> Result<BatchStatus, InferenceError> {
        let mut open = self.open("melt.inference.batch.poll", "batch.poll");
        open.set(span::MODEL, handle.model_attr());
        let ctx = Self::ctx(&open);
        let wire = self.batch_wire(format!(
            "{}/{}",
            self.provider.batch_root(),
            handle.batch_id()
        ));
        let result = match self.credentials.load() {
            Ok(key) => self
                .send(Method::GET, &wire, &key, &ctx)
                .await
                .and_then(|sent| self.provider.decode_batch_status(&sent.body)),
            Err(e) => Err(e.into()),
        };
        self.emit(open, result.as_ref().err());
        result
    }

    /// Poll until the provider reports the batch ended, at most `max_polls` times.
    pub async fn wait_batch(&self, handle: &BatchHandle) -> Result<BatchStatus, InferenceError> {
        for i in 0..self.config.max_polls.max(1) {
            let status = self.poll_batch(handle).await?;
            if status.ended() {
                return Ok(status);
            }
            if i + 1 < self.config.max_polls {
                tokio::time::sleep(self.config.poll_interval).await;
            }
        }
        Err(InferenceError::Batch(format!(
            "batch did not end after {} polls",
            self.config.max_polls
        )))
    }

    /// Fetch an ended batch's results, settle every item at its reported usage, and release the rest.
    pub async fn fetch_batch(&self, handle: BatchHandle) -> Result<BatchResults, InferenceError> {
        self.settle_batch(handle, "batch.settle").await
    }

    /// Cancel a batch. Once the provider confirms the batch ended, items that already ran are settled at their
    /// usage and the rest of the reservation is released.
    pub async fn cancel_batch(&self, handle: BatchHandle) -> Result<BatchResults, InferenceError> {
        let mut open = self.open("melt.inference.batch.cancel", "batch.cancel");
        open.set(span::MODEL, handle.model_attr());
        let ctx = Self::ctx(&open);
        let wire = self.batch_wire(format!(
            "{}/{}/cancel",
            self.provider.batch_root(),
            handle.batch_id()
        ));
        let result = match self.credentials.load() {
            Ok(key) => self
                .send(Method::POST, &wire, &key, &ctx)
                .await
                .and_then(|sent| self.provider.decode_batch_status(&sent.body)),
            Err(e) => Err(e.into()),
        };
        self.emit(open, result.as_ref().err());
        result?;
        self.wait_batch(&handle).await?;
        self.settle_batch(handle, "batch.cancel").await
    }

    async fn settle_batch(
        &self,
        handle: BatchHandle,
        operation: &str,
    ) -> Result<BatchResults, InferenceError> {
        let mut open = self.open("melt.inference.batch.settle", operation);
        open.set(span::MODEL, handle.model_attr());
        open.set(span::ITEMS, handle.len() as u64);
        open.set(span::RESERVED_MICROS, handle.reserved_micros());
        let result = self.settle_inner(&handle, &mut open).await;
        self.emit(open, result.as_ref().err());
        result
    }

    async fn settle_inner(
        &self,
        handle: &BatchHandle,
        open: &mut OpenSpan,
    ) -> Result<BatchResults, InferenceError> {
        let key = self.credentials.load()?;
        let ctx = Self::ctx(open);
        let wire = self.batch_wire(format!(
            "{}/{}/results",
            self.provider.batch_root(),
            handle.batch_id()
        ));
        let sent = self.send(Method::GET, &wire, &key, &ctx).await?;
        drop(key);
        let lines = self
            .provider
            .decode_batch_results(&handle.requests, &sent.body)?;
        let mut by_id: BTreeMap<String, ItemOutcome> = lines.into_iter().collect();
        let mut items = Vec::with_capacity(handle.len());
        let mut settled_total = 0u64;
        let mut usage_total = Usage::default();
        for custom_id in handle.record.reserved_micros.keys() {
            let outcome = by_id.remove(custom_id);
            let usage = outcome.as_ref().map(ItemOutcome::usage).unwrap_or_default();
            let s = self.ledger.settle(handle.reservation, custom_id, &usage);
            settled_total += s.cost;
            usage_total.add(&usage);
            let result = match outcome {
                Some(ItemOutcome::Succeeded(d))
                    if d.stop_reason.as_ref().is_some_and(StopReason::is_refused) =>
                {
                    Err(ItemError::Refused(Box::new(Completion {
                        id: d.id,
                        text: d.text,
                        structured: None,
                        citations: d.citations,
                        usage: d.usage,
                        cost_micros: s.cost,
                        reserved_micros: s.reserved,
                        over_cap: s.over_cap,
                        stop_reason: d.stop_reason,
                    })))
                }
                Some(ItemOutcome::Succeeded(d)) => {
                    let structured = match handle.requests.get(custom_id).map(|r| &r.mode) {
                        Some(RequestMode::Structured(_)) => serde_json::from_str(&d.text).ok(),
                        _ => None,
                    };
                    let malformed_structured = matches!(
                        handle.requests.get(custom_id).map(|r| &r.mode),
                        Some(RequestMode::Structured(_))
                    ) && structured.is_none();
                    if malformed_structured {
                        Err(ItemError::Malformed)
                    } else {
                        Ok(Completion {
                            id: d.id,
                            text: d.text,
                            structured,
                            citations: d.citations,
                            usage: d.usage,
                            cost_micros: s.cost,
                            reserved_micros: s.reserved,
                            over_cap: s.over_cap,
                            stop_reason: d.stop_reason,
                        })
                    }
                }
                Some(ItemOutcome::Errored {
                    error_type,
                    message,
                    ..
                }) => Err(ItemError::Errored {
                    error_type,
                    message,
                }),
                Some(ItemOutcome::Canceled { .. }) => Err(ItemError::Canceled),
                Some(ItemOutcome::Expired { .. }) => Err(ItemError::Expired),
                None => Err(ItemError::Missing),
            };
            items.push(BatchItemResult {
                custom_id: custom_id.clone(),
                outcome: result,
                reserved_micros: s.reserved,
                cost_micros: s.cost,
                over_cap: s.over_cap,
            });
        }
        // The unused part of each settled item's reservation, plus anything still held (an item the results
        // never named was settled at zero above, so this is normally zero).
        let released = items
            .iter()
            .map(|i| i.reserved_micros.saturating_sub(i.cost_micros))
            .sum::<u64>()
            + self.ledger.release(handle.reservation);
        open.set(span::SETTLED_MICROS, settled_total);
        open.set(span::RELEASED_MICROS, released);
        open.set(span::INPUT_TOKENS, usage_total.input_tokens);
        open.set(span::OUTPUT_TOKENS, usage_total.output_tokens);
        open.set(span::OVER_CAP, items.iter().any(|i| i.over_cap.is_some()));
        Ok(BatchResults {
            batch_id: handle.batch_id().to_string(),
            items,
            settled_micros: settled_total,
            released_micros: released,
        })
    }

    /// The provider's batches created at or after `since` (seconds since the Unix epoch), newest first. Pages through
    /// the list until a batch older than `since`.
    pub async fn list_batches_since(&self, since: u64) -> Result<Vec<ListedBatch>, InferenceError> {
        let open = self.open("melt.inference.batch.list", "batch.list");
        let result = self.list_inner(since, &open).await;
        self.emit(open, result.as_ref().err());
        result
    }

    async fn list_inner(
        &self,
        since: u64,
        open: &OpenSpan,
    ) -> Result<Vec<ListedBatch>, InferenceError> {
        let ctx = Self::ctx(open);
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let wire = WireRequest {
                path: self.provider.batch_list_path(after.as_deref()),
                headers: self.provider.batch_headers(),
                body: Vec::new(),
            };
            let key = self.credentials.load()?;
            let sent = self.send(Method::GET, &wire, &key, &ctx).await?;
            let page = self.provider.decode_batch_list(&sent.body)?;
            let mut reached_older = false;
            for b in page.batches {
                if b.created_at >= since {
                    found.push(b);
                } else {
                    reached_older = true;
                }
            }
            match (page.has_more && !reached_older, page.last_id) {
                (true, Some(id)) => after = Some(id),
                _ => return Ok(found),
            }
        }
    }

    /// The custom ids in an ended batch's results file. Reads only: nothing is settled and no reservation is made.
    pub async fn batch_item_ids(&self, batch_id: &str) -> Result<Vec<String>, InferenceError> {
        let open = self.open("melt.inference.batch.ids", "batch.ids");
        let ctx = Self::ctx(&open);
        let wire = self.batch_wire(format!("{}/{batch_id}/results", self.provider.batch_root()));
        let result = match self.credentials.load() {
            Ok(key) => match self.send(Method::GET, &wire, &key, &ctx).await {
                Ok(sent) => self
                    .provider
                    .decode_batch_results(&BTreeMap::new(), &sent.body)
                    .map(|lines| lines.into_iter().map(|(id, _)| id).collect()),
                Err(e) => Err(e),
            },
            Err(e) => Err(e.into()),
        };
        self.emit(open, result.as_ref().err());
        result
    }

    /// Adopt a batch found at the provider, not one this process submitted: reserve what `items` would have
    /// reserved at submit and keep the requests so results decode against what was asked.
    pub fn adopt_found_batch(
        &self,
        batch_id: &str,
        items: Vec<(String, InferenceRequest)>,
    ) -> Result<BatchHandle, InferenceError> {
        let reserved: BTreeMap<String, u64> = items
            .iter()
            .map(|(id, req)| (id.clone(), self.estimate(req)))
            .collect();
        let record = BatchRecord {
            batch_id: batch_id.to_string(),
            reserved_micros: reserved,
            submitted_at: now_secs(),
            models: items
                .iter()
                .map(|(_, r)| r.model.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        };
        let mut handle = self.adopt_batch(record)?;
        handle.requests = items.into_iter().collect();
        Ok(handle)
    }

    /// Re-register a batch's reservation from a stored record, as after a restart. Refused with `CapRefused` when
    /// the reservation, with what this process already reserved and spent, would pass the cap.
    pub fn adopt_batch(&self, record: BatchRecord) -> Result<BatchHandle, InferenceError> {
        let mut open = self.open("melt.inference.batch.adopt", "batch.adopt");
        open.set(span::MODEL, span::batch_model(&record.models));
        open.set(span::ITEMS, record.reserved_micros.len() as u64);
        open.set(
            span::RESERVED_MICROS,
            record.reserved_micros.values().sum::<u64>(),
        );
        let items: Vec<(String, u64)> = record
            .reserved_micros
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let result = self
            .ledger
            .reserve(Some(record.batch_id.clone()), items)
            .map_err(InferenceError::from)
            .map(|reservation: ReservationId| BatchHandle {
                reservation,
                record,
                requests: BTreeMap::new(),
            });
        self.emit(open, result.as_ref().err());
        result
    }
}
