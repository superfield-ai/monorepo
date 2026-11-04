//! The local model-service double: a `melt_http::Server` on a loopback port that speaks the Messages-shaped wire
//! (single calls, Message Batches) and records every request it receives, byte for byte. No network, no real
//! account, no real key.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::conventions::Resource;
use anomaly::model::{LogRow, SpanRow};
use melt_http::{full, Request, Response, Router, Server, StatusCode};
use melt_inference::{
    ClientConfig, CredentialSource, InferenceClient, Provider, Rates, RetryPolicy, StaticKey,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// A sentinel key. Tests assert it never leaves the client except in the auth header.
pub const SENTINEL_KEY: &str = "sk-SENTINEL-7f3a9c-do-not-log";

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the recorded body is JSON")
    }
}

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
            body: serde_json::to_vec(&body).unwrap(),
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

#[derive(Debug, Clone)]
pub struct BatchState {
    pub custom_ids: Vec<String>,
    pub polls_left: u32,
    pub canceled: bool,
}

pub struct State {
    pub requests: Vec<Recorded>,
    /// Replies for `POST /v1/messages`, in order. When empty, `default_call` answers.
    pub calls: VecDeque<Reply>,
    pub default_call: Reply,
    pub batches: BTreeMap<String, BatchState>,
    pub next_batch: u32,
    /// Polls that answer `in_progress` before a batch ends.
    pub polls_before_end: u32,
    /// A result object for an item, by custom id. Items with none succeed with `item_usage`.
    pub item_results: BTreeMap<String, Value>,
    pub item_usage: (u64, u64),
    /// Items a cancel leaves as already run (succeeded); the rest are canceled.
    pub ran_before_cancel: Vec<String>,
}

#[derive(Clone)]
pub struct Double {
    pub state: Arc<Mutex<State>>,
    pub addr: std::net::SocketAddr,
    stop: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

fn reply_to_response(r: Reply) -> Response {
    let mut res = http_response(r.status, r.body);
    for (k, v) in r.headers {
        res.headers_mut().insert(
            melt_http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            melt_http::header::HeaderValue::from_str(&v).unwrap(),
        );
    }
    res
}

fn http_response(status: u16, body: Vec<u8>) -> Response {
    let mut res = Response::new(full(body));
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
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
    let reply = {
        let mut st = state.lock().unwrap();
        st.requests.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            headers,
            body: body.clone(),
        });
        route(&mut st, &method, &path, &body)
    };
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    reply_to_response(reply)
}

fn route(st: &mut State, method: &str, path: &str, body: &[u8]) -> Reply {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segs.as_slice()) {
        ("POST", ["v1", "messages"]) => st
            .calls
            .pop_front()
            .unwrap_or_else(|| st.default_call.clone()),
        ("POST", ["v1", "messages", "batches"]) => {
            let v: Value = serde_json::from_slice(body).unwrap();
            let ids = v["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["custom_id"].as_str().unwrap().to_string())
                .collect();
            st.next_batch += 1;
            let id = format!("batch_{:04}", st.next_batch);
            st.batches.insert(
                id.clone(),
                BatchState {
                    custom_ids: ids,
                    polls_left: st.polls_before_end,
                    canceled: false,
                },
            );
            Reply::json(200, batch_object(&id, "in_progress"))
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
            let mut lines = String::new();
            for cid in &b.custom_ids {
                let result = if let Some(r) = st.item_results.get(cid) {
                    r.clone()
                } else if b.canceled && !st.ran_before_cancel.contains(cid) {
                    json!({"type": "canceled"})
                } else {
                    json!({
                        "type": "succeeded",
                        "message": message(&format!("answer {cid}"), st.item_usage.0, st.item_usage.1)
                    })
                };
                lines.push_str(
                    &serde_json::to_string(&json!({"custom_id": cid, "result": result})).unwrap(),
                );
                lines.push('\n');
            }
            Reply::raw(200, &lines).header("content-type", "application/x-jsonl")
        }
        _ => Reply::json(404, json!({"type": "error"})),
    }
}

impl Double {
    pub async fn start() -> Double {
        let state = Arc::new(Mutex::new(State {
            requests: Vec::new(),
            calls: VecDeque::new(),
            default_call: Reply::json(200, message("ok", 10, 5)),
            batches: BTreeMap::new(),
            next_batch: 0,
            polls_before_end: 0,
            item_results: BTreeMap::new(),
            item_usage: (10, 5),
            ran_before_cancel: Vec::new(),
        }));
        let (s1, s2) = (state.clone(), state.clone());
        let router = Router::new()
            .post("/*rest", move |req| handle(s1.clone(), req))
            .get("/*rest", move |req| handle(s2.clone(), req));
        let server = Server::new(router).drain_timeout(Duration::from_millis(100));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            server
                .serve(listener, async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        Double {
            state,
            addr,
            stop: Arc::new(Mutex::new(Some(tx))),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    pub fn push(&self, r: Reply) {
        self.state.lock().unwrap().calls.push_back(r);
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    pub fn stop(&self) {
        if let Some(tx) = self.stop.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

/// Rates used across the tests: 3 units per million input tokens, 15 per million output, 0.3 per million cache
/// reads, 3.75 per million cache writes. In micro-units per million tokens.
pub const RATES: Rates = Rates {
    input_per_mtok: 3_000_000,
    output_per_mtok: 15_000_000,
    cache_read_per_mtok: 300_000,
    cache_write_per_mtok: 3_750_000,
};

pub fn resource() -> Resource {
    Resource::new("melt-inference-test", "0.1.0", "acme", "docs").with_deployment("dep-1")
}

#[derive(Clone, Default)]
pub struct Captured {
    pub spans: Arc<Mutex<Vec<SpanRow>>>,
    pub logs: Arc<Mutex<Vec<LogRow>>>,
}

impl Captured {
    pub fn spans(&self) -> Vec<SpanRow> {
        self.spans.lock().unwrap().clone()
    }
    pub fn logs(&self) -> Vec<LogRow> {
        self.logs.lock().unwrap().clone()
    }
    /// Every span and log row as one JSON text, for searching.
    pub fn text(&self) -> String {
        let spans: Vec<Value> = self
            .spans()
            .iter()
            .map(|s| {
                json!({"name": s.name, "status": s.status_message, "attributes": s.attributes, "resource": s.resource})
            })
            .collect();
        let logs: Vec<Value> = self
            .logs()
            .iter()
            .map(|l| json!({"body": l.body, "attributes": l.attributes}))
            .collect();
        serde_json::to_string(&json!({"spans": spans, "logs": logs})).unwrap()
    }
}

pub fn config(double: &Double, cap: u64) -> (ClientConfig, Captured) {
    let captured = Captured::default();
    let mut cfg = ClientConfig::new(double.url(), cap, RATES, resource());
    cfg.retry = RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(20),
    };
    cfg.poll_interval = Duration::from_millis(1);
    cfg.max_polls = 50;
    let (s, l) = (captured.spans.clone(), captured.logs.clone());
    cfg.on_span = Some(Arc::new(move |row| s.lock().unwrap().push(row)));
    cfg.on_log = Some(Arc::new(move |row| l.lock().unwrap().push(row)));
    (cfg, captured)
}

pub fn http() -> melt_http::Client {
    melt_http::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
}

pub fn client_with(
    double: &Double,
    provider: impl Provider,
    creds: impl CredentialSource + 'static,
    cap: u64,
) -> (InferenceClient, Captured) {
    let (cfg, captured) = config(double, cap);
    (InferenceClient::new(http(), provider, creds, cfg), captured)
}

pub fn client(double: &Double, cap: u64) -> (InferenceClient, Captured) {
    client_with(
        double,
        melt_inference::ReferenceProvider,
        StaticKey(melt_inference::ApiKey::new(SENTINEL_KEY)),
        cap,
    )
}

/// A cap far above anything the tests spend.
pub const BIG_CAP: u64 = 1_000_000_000;
