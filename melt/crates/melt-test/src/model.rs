//! The model-service double: a `melt_http::Server` that speaks the Messages-shaped wire (single calls and Message
//! Batches) and records every request it receives, byte for byte. It reaches no network and needs no real account
//! or key. [`ModelDouble::start`] binds an ephemeral loopback port. [`ModelDouble::start_on`] binds the address the
//! caller gives, such as the fixed one of a dev run. The double checks no key, so give it a loopback address unless
//! the network around it is private.
//!
//! This is the supported model-service test helper for apps (`docs/design/inference.md`, Testing against the
//! model-service double). An app adds `melt-test` as a dev-dependency at its pinned Melt tag, points its
//! `melt_inference::ClientConfig` base URL at [`ModelDouble::url`], and runs its real client over real HTTP. The
//! client's bytes are never intercepted: the double reads them off the socket, so a test asserts the exact request
//! bytes with [`ModelDouble::requests`].
//!
//! A batch's results can be loaded from a recorded Message Batches results file (JSON Lines, one
//! `{"custom_id", "result"}` object per line) with [`ModelDouble::load_results`]. The double then serves those
//! results in the file's own order, which need not be the submitted order, as the live service does.
//! melt-inference's own tests use this one copy.
//!
//! A batch item with no scripted result succeeds with the text `answer <custom_id>`. A consumer whose client decodes
//! a structured answer loads one default answer instead, a JSON file valid against its output schema
//! ([`ModelDouble::load_default_result_file`]). Every such item then succeeds with the file's text, unchanged. A
//! scripted item ([`State::item_results`], or a loaded results file) keeps its script. Both kinds of unscripted
//! success report [`State::item_usage`]: 10 input tokens and 5 output tokens, and no cache tokens, unless a test
//! changes it, so a consumer can price them.
//!
//! The double also serves the Files API's upload (`POST /v1/files`, one multipart part named `file`) and delete
//! (`DELETE /v1/files/{id}`), and holds each uploaded file until it is deleted ([`ModelDouble::files`]). A single
//! call or batch item with a `container_upload` naming a file it does not hold, or with no `code_execution` tool in
//! `tools`, is answered 400, so a consumer cannot ship a request the live API would refuse.

use std::collections::{BTreeMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_http::{full, Request, Response, Router, Server, StatusCode};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// One request the double received, as it arrived.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    /// The first header with this lower-case name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The body parsed as JSON. Panics when it is not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the recorded body is JSON")
    }
}

/// A reply the double sends for one `POST /v1/messages`.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
}

impl Reply {
    pub fn json(status: u16, body: Value) -> Reply {
        Reply {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).expect("a JSON value serializes"),
            delay: Duration::ZERO,
        }
    }

    pub fn raw(status: u16, body: &str) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
            delay: Duration::ZERO,
        }
    }

    pub fn header(mut self, k: &str, v: &str) -> Reply {
        self.headers.push((k.into(), v.into()));
        self
    }

    pub fn delayed(mut self, d: Duration) -> Reply {
        self.delay = d;
        self
    }
}

/// A Messages-shaped success with this text and usage.
pub fn message(text: &str, input: u64, output: u64) -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "model-a",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": input, "output_tokens": output}
    })
}

/// A Messages-shaped code execution reply: a `server_tool_use` block running `input`, a
/// `bash_code_execution_tool_result` block with `output` as its stdout, and a final `text` block. A decoder keeps the
/// text alone.
pub fn code_execution_message(text: &str, input: &str, output: &str) -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "model-a",
        "content": [
            {
                "type": "server_tool_use",
                "id": "srvtoolu_01",
                "name": "bash_code_execution",
                "input": {"command": input}
            },
            {
                "type": "bash_code_execution_tool_result",
                "tool_use_id": "srvtoolu_01",
                "content": {
                    "type": "bash_code_execution_result",
                    "stdout": output,
                    "stderr": "",
                    "return_code": 0,
                    "content": []
                }
            },
            {"type": "text", "text": text}
        ],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

/// A file the double holds, from `POST /v1/files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldFile {
    pub filename: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// One submitted batch.
#[derive(Debug, Clone)]
pub struct BatchState {
    pub custom_ids: Vec<String>,
    pub polls_left: u32,
    pub canceled: bool,
    /// Seconds since the Unix epoch at submit, served as `created_at` in the batch list.
    pub created_at: u64,
}

/// An RFC 3339 UTC time for `secs` seconds since the Unix epoch.
fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Everything the double knows. Tests change it through [`ModelDouble::with`].
pub struct State {
    pub requests: Vec<Recorded>,
    /// Replies for `POST /v1/messages`, in order. When empty, `default_call` answers.
    pub calls: VecDeque<Reply>,
    pub default_call: Reply,
    /// Replies for `POST /v1/messages/batches`, in order. A queued reply is served as it is and creates no batch.
    /// When empty, the double creates the batch and answers 200.
    pub batch_creates: VecDeque<Reply>,
    pub batches: BTreeMap<String, BatchState>,
    pub next_batch: u32,
    /// Polls that answer `in_progress` before a batch ends.
    pub polls_before_end: u32,
    /// A result object for an item, by custom id. Items with none succeed with `default_answer` or, without one, the
    /// text `answer <custom_id>`.
    pub item_results: BTreeMap<String, Value>,
    /// The answer text of every batch item with no entry in `item_results`. Set it with
    /// [`ModelDouble::load_default_result`], which checks that it is JSON.
    pub default_answer: Option<String>,
    /// Input and output tokens an item with no entry in `item_results` reports when it succeeds. It starts as 10 and
    /// 5.
    pub item_usage: (u64, u64),
    /// Items a cancel leaves as already run (succeeded); the rest are canceled.
    pub ran_before_cancel: Vec<String>,
    /// The order results are served in, by custom id, set by a loaded results file. A batch's items named here come
    /// first, in this order, and its other items follow in submitted order. Empty means submitted order.
    pub results_order: Vec<String>,
    /// Files uploaded through `POST /v1/files` and not yet deleted, by id.
    pub files: BTreeMap<String, HeldFile>,
    pub next_file: u32,
}

/// A loaded results file's problem: the line (1-based) and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultsError {
    pub line: usize,
    pub reason: String,
}

impl std::fmt::Display for ResultsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "results line {}: {}", self.line, self.reason)
    }
}

impl std::error::Error for ResultsError {}

/// Parse a Message Batches results file: one `{"custom_id": "...", "result": {...}}` object per line, blank lines
/// skipped. The pairs come back in the file's order.
pub fn parse_results(jsonl: &str) -> Result<Vec<(String, Value)>, ResultsError> {
    let mut out = Vec::new();
    for (i, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let err = |reason: &str| ResultsError {
            line: i + 1,
            reason: reason.to_string(),
        };
        let v: Value = serde_json::from_str(line).map_err(|e| err(&e.to_string()))?;
        let id = v["custom_id"]
            .as_str()
            .ok_or_else(|| err("no string custom_id"))?;
        let result = v.get("result").ok_or_else(|| err("no result"))?;
        if !result.is_object() {
            return Err(err("result is not an object"));
        }
        out.push((id.to_string(), result.clone()));
    }
    Ok(out)
}

/// The model-service double. Clones share one server and one state.
#[derive(Clone)]
pub struct ModelDouble {
    pub state: Arc<Mutex<State>>,
    pub addr: SocketAddr,
    stop: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

fn reply_to_response(r: Reply) -> Response {
    let mut res = http_response(r.status, r.body);
    for (k, v) in r.headers {
        res.headers_mut().insert(
            melt_http::header::HeaderName::from_bytes(k.as_bytes()).expect("a valid header name"),
            melt_http::header::HeaderValue::from_str(&v).expect("a valid header value"),
        );
    }
    res
}

fn http_response(status: u16, body: Vec<u8>) -> Response {
    let mut res = Response::new(full(body));
    *res.status_mut() = StatusCode::from_u16(status).expect("a valid status");
    res
}

fn batch_object(id: &str, status: &str) -> Value {
    json!({"id": id, "type": "message_batch", "processing_status": status})
}

async fn handle(state: Arc<Mutex<State>>, req: Request) -> Response {
    let method = req.method().to_string();
    let path = req.path().to_string();
    let headers: Vec<(String, String)> = req
        .head
        .headers
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let body = req.read_body(64 << 20).await.unwrap_or_default().to_vec();
    let content_type = headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let reply = {
        let mut st = state.lock().unwrap();
        st.requests.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            headers,
            body: body.clone(),
        });
        route(&mut st, &method, &path, &content_type, &body)
    };
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    reply_to_response(reply)
}

fn invalid_request(message: &str) -> Reply {
    Reply::json(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}),
    )
}

/// Why the double refuses a Messages body it cannot serve, or `None`: a `container_upload` naming a file it does not
/// hold, or a request with a `container_upload` and no `code_execution` tool in `tools`. Other blocks pass.
fn container_refusal(files: &BTreeMap<String, HeldFile>, params: &Value) -> Option<String> {
    let mut uploads = 0;
    for message in params["messages"].as_array().into_iter().flatten() {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] != "container_upload" {
                continue;
            }
            uploads += 1;
            let id = block["file_id"].as_str().unwrap_or("");
            if !files.contains_key(id) {
                return Some(format!(
                    "container_upload names file {id:?}, which is not held"
                ));
            }
        }
    }
    let has_tool = params["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| t["name"] == "code_execution");
    (uploads > 0 && !has_tool)
        .then(|| "a container_upload needs the code_execution tool in tools".to_string())
}

/// The one `file` part of a `multipart/form-data` upload body: its file name, media type and bytes.
fn multipart_file(content_type: &str, body: &[u8]) -> Option<HeldFile> {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("boundary="))?
        .trim_matches('"');
    let open = format!("--{boundary}\r\n");
    let close = format!("\r\n--{boundary}--");
    let rest = body.strip_prefix(open.as_bytes())?;
    let head_end = rest.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&rest[..head_end]).ok()?;
    let data = &rest[head_end + 4..];
    let end = data
        .windows(close.len())
        .rposition(|w| w == close.as_bytes())?;
    let data = &data[..end];
    let mut name = None;
    let mut filename = None;
    let mut media_type = None;
    for line in head.split("\r\n") {
        let (k, v) = line.split_once(':')?;
        match k.trim().to_ascii_lowercase().as_str() {
            "content-disposition" => {
                for p in v.split(';').map(str::trim) {
                    if let Some(n) = p.strip_prefix("name=") {
                        name = Some(n.trim_matches('"').to_string());
                    } else if let Some(f) = p.strip_prefix("filename=") {
                        filename = Some(f.trim_matches('"').to_string());
                    }
                }
            }
            "content-type" => media_type = Some(v.trim().to_string()),
            _ => {}
        }
    }
    (name.as_deref() == Some("file")).then_some(())?;
    Some(HeldFile {
        filename: filename?,
        media_type: media_type?,
        bytes: data.to_vec(),
    })
}

fn route(st: &mut State, method: &str, path: &str, content_type: &str, body: &[u8]) -> Reply {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segs.as_slice()) {
        ("POST", ["v1", "messages"]) => {
            if let Ok(params) = serde_json::from_slice::<Value>(body) {
                if let Some(why) = container_refusal(&st.files, &params) {
                    return invalid_request(&why);
                }
            }
            st.calls
                .pop_front()
                .unwrap_or_else(|| st.default_call.clone())
        }
        ("POST", ["v1", "files"]) => {
            let Some(file) = multipart_file(content_type, body) else {
                return invalid_request(
                    "the upload is not one multipart/form-data part named file",
                );
            };
            st.next_file += 1;
            let id = format!("file_{}", st.next_file);
            let reply = json!({
                "id": id,
                "type": "file",
                "filename": file.filename,
                "mime_type": file.media_type,
                "size_bytes": file.bytes.len(),
                "created_at": rfc3339(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs())
                ),
            });
            st.files.insert(id, file);
            Reply::json(200, reply)
        }
        ("DELETE", ["v1", "files", id]) => match st.files.remove(*id) {
            Some(_) => Reply::json(200, json!({"id": id, "type": "file_deleted"})),
            None => Reply::json(
                404,
                json!({"type": "error", "error": {"type": "not_found_error"}}),
            ),
        },
        ("POST", ["v1", "messages", "batches"]) => {
            if let Some(r) = st.batch_creates.pop_front() {
                return r;
            }
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return Reply::json(400, json!({"type": "error"}));
            };
            let Some(reqs) = v["requests"].as_array() else {
                return Reply::json(400, json!({"type": "error"}));
            };
            for r in reqs {
                if let Some(why) = container_refusal(&st.files, &r["params"]) {
                    let id = r["custom_id"].as_str().unwrap_or("");
                    return invalid_request(&format!("requests[{id:?}]: {why}"));
                }
            }
            let ids = reqs
                .iter()
                .map(|r| r["custom_id"].as_str().unwrap_or("").to_string())
                .collect();
            st.next_batch += 1;
            let id = format!("batch_{:04}", st.next_batch);
            st.batches.insert(
                id.clone(),
                BatchState {
                    custom_ids: ids,
                    polls_left: st.polls_before_end,
                    canceled: false,
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs()),
                },
            );
            Reply::json(200, batch_object(&id, "in_progress"))
        }
        // The list, newest first, one page. `ended` follows the same poll countdown as a single batch, but a list
        // never advances it, so a batch that is still running stays running until it is polled.
        ("GET", ["v1", "messages", "batches"]) => {
            let mut rows: Vec<(&String, &BatchState)> = st.batches.iter().collect();
            rows.sort_by(|a, b| b.0.cmp(a.0));
            let data: Vec<Value> = rows
                .into_iter()
                .map(|(id, b)| {
                    let status = if b.canceled || b.polls_left == 0 {
                        "ended"
                    } else {
                        "in_progress"
                    };
                    let mut o = batch_object(id, status);
                    o["created_at"] = json!(rfc3339(b.created_at));
                    o
                })
                .collect();
            let last = data.last().map(|v| v["id"].clone());
            Reply::json(
                200,
                json!({"data": data, "has_more": false, "first_id": null, "last_id": last}),
            )
        }
        ("GET", ["v1", "messages", "batches", id]) => match st.batches.get_mut(*id) {
            None => Reply::json(404, json!({"type": "error"})),
            Some(b) if b.canceled || b.polls_left == 0 => {
                Reply::json(200, batch_object(id, "ended"))
            }
            Some(b) => {
                b.polls_left -= 1;
                Reply::json(200, batch_object(id, "in_progress"))
            }
        },
        ("POST", ["v1", "messages", "batches", id, "cancel"]) => match st.batches.get_mut(*id) {
            None => Reply::json(404, json!({"type": "error"})),
            Some(b) => {
                b.canceled = true;
                Reply::json(200, batch_object(id, "canceling"))
            }
        },
        ("GET", ["v1", "messages", "batches", id, "results"]) => {
            let Some(b) = st.batches.get(*id).cloned() else {
                return Reply::json(404, json!({"type": "error"}));
            };
            let mut order: Vec<&String> = st
                .results_order
                .iter()
                .filter(|c| b.custom_ids.contains(c))
                .collect();
            for cid in &b.custom_ids {
                if !order.contains(&cid) {
                    order.push(cid);
                }
            }
            let mut lines = String::new();
            for cid in order {
                let result = if let Some(r) = st.item_results.get(cid) {
                    r.clone()
                } else if b.canceled && !st.ran_before_cancel.contains(cid) {
                    json!({"type": "canceled"})
                } else {
                    let text = st
                        .default_answer
                        .clone()
                        .unwrap_or_else(|| format!("answer {cid}"));
                    json!({
                        "type": "succeeded",
                        "message": message(&text, st.item_usage.0, st.item_usage.1)
                    })
                };
                lines.push_str(
                    &serde_json::to_string(&json!({"custom_id": cid, "result": result}))
                        .expect("a JSON value serializes"),
                );
                lines.push('\n');
            }
            Reply::raw(200, &lines).header("content-type", "application/x-jsonl")
        }
        _ => Reply::json(404, json!({"type": "error"})),
    }
}

impl ModelDouble {
    /// Bind an ephemeral loopback port and serve. Must run inside a tokio runtime.
    pub async fn start() -> ModelDouble {
        ModelDouble::start_on(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind a loopback port")
    }

    /// Bind `addr` and serve. Port 0 takes a free port, which [`ModelDouble::addr`] then names. An address that
    /// cannot be bound, such as one already in use, is the bind's error: the double never serves anywhere else.
    /// Must run inside a tokio runtime.
    pub async fn start_on(addr: SocketAddr) -> std::io::Result<ModelDouble> {
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            requests: Vec::new(),
            calls: VecDeque::new(),
            default_call: Reply::json(200, message("ok", 10, 5)),
            batch_creates: VecDeque::new(),
            batches: BTreeMap::new(),
            next_batch: 0,
            polls_before_end: 0,
            item_results: BTreeMap::new(),
            default_answer: None,
            item_usage: (10, 5),
            ran_before_cancel: Vec::new(),
            results_order: Vec::new(),
            files: BTreeMap::new(),
            next_file: 0,
        }));
        let (s1, s2, s3) = (state.clone(), state.clone(), state.clone());
        let router = Router::new()
            .post("/*rest", move |req| handle(s1.clone(), req))
            .get("/*rest", move |req| handle(s2.clone(), req))
            .route(melt_http::Method::DELETE, "/*rest", move |req| {
                handle(s3.clone(), req)
            });
        let server = Server::new(router).drain_timeout(Duration::from_millis(100));
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = server
                .serve(listener, async {
                    let _ = rx.await;
                })
                .await;
        });
        Ok(ModelDouble {
            state,
            addr,
            stop: Arc::new(Mutex::new(Some(tx))),
        })
    }

    /// The base URL to give the client, `http://<addr>`, such as `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Every request received so far, in arrival order.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Every file held now, by id: uploaded through `POST /v1/files` and not deleted.
    pub fn files(&self) -> BTreeMap<String, HeldFile> {
        self.state.lock().unwrap().files.clone()
    }

    pub fn count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    /// Queue a reply for the next `POST /v1/messages`.
    pub fn push(&self, r: Reply) {
        self.state.lock().unwrap().calls.push_back(r);
    }

    /// Queue a reply for the next `POST /v1/messages/batches`, such as a 400 or a 529 that rejects the whole batch.
    /// The queued reply is served as it is and creates no batch. Once the queue is empty, batch creates succeed again.
    pub fn push_batch_create(&self, r: Reply) {
        self.state.lock().unwrap().batch_creates.push_back(r);
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    /// Load a recorded Message Batches results file. Each line's result is served for its custom id, and results
    /// are served in the file's order. Returns the custom ids in file order.
    pub fn load_results(&self, jsonl: &str) -> Result<Vec<String>, ResultsError> {
        let pairs = parse_results(jsonl)?;
        let ids: Vec<String> = pairs.iter().map(|(id, _)| id.clone()).collect();
        self.with(|s| {
            for (id, result) in pairs {
                s.item_results.insert(id, result);
            }
            s.results_order = ids.clone();
        });
        Ok(ids)
    }

    /// [`ModelDouble::load_results`] from a file.
    pub fn load_results_file(&self, path: impl AsRef<Path>) -> Result<Vec<String>, ResultsError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| ResultsError {
            line: 0,
            reason: format!("{}: {e}", path.display()),
        })?;
        self.load_results(&text)
    }

    /// Set the answer of every batch item that has no scripted result. `json` is the model's answer, valid against
    /// the consumer's output schema, and is served unchanged as the text of a succeeded message. The double checks
    /// only that it is JSON, never the schema. Text that is not JSON is refused with its line number and changes
    /// nothing.
    pub fn load_default_result(&self, json: &str) -> Result<(), ResultsError> {
        serde_json::from_str::<Value>(json).map_err(|e| ResultsError {
            line: e.line(),
            reason: format!("default result: {e}"),
        })?;
        self.with(|s| s.default_answer = Some(json.to_string()));
        Ok(())
    }

    /// [`ModelDouble::load_default_result`] from a file.
    pub fn load_default_result_file(&self, path: impl AsRef<Path>) -> Result<(), ResultsError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| ResultsError {
            line: 0,
            reason: format!("{}: {e}", path.display()),
        })?;
        self.load_default_result(&text)
    }

    /// Stop serving. Further clones see the same stopped server.
    pub fn stop(&self) {
        if let Some(tx) = self.stop.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}
