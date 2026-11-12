//! A fake OpenAI-compatible model provider on loopback, which Dave talks to in place of a real vendor.
//!
//! It serves `POST /v1/chat/completions` from its own thread and records every request: the `Authorization`
//! header and the JSON body. Each request takes the next scripted answer, or a plain reply when none is
//! queued. No test calls a real provider or needs a real key.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_http::{full, Router, Server, StatusCode};
use serde_json::{json, Value};

use super::journey::DAVE_MODEL;

/// What the fake provider saw and what it will answer next.
#[derive(Default)]
struct FakeState {
    /// Each request: its `Authorization` header and its JSON body.
    requests: Vec<(Option<String>, Value)>,
    /// Scripted answers, in order. When empty, a plain reply.
    script: VecDeque<(u16, Value)>,
    /// How long each answer waits after the request is recorded, so a test can hold calls in flight together.
    delay: Duration,
}

pub struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
    /// The base URL Platform's Dave calls, such as `http://127.0.0.1:port/v1`.
    pub base_url: String,
}

/// A chat completion answer in the OpenAI shape, naming Dave's pinned model.
pub fn completion(text: &str, tool_calls: Value, input: u64, output: u64) -> Value {
    let mut message = json!({ "role": "assistant", "content": text });
    if !tool_calls.is_null() {
        message["tool_calls"] = tool_calls;
    }
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "model": DAVE_MODEL,
        "choices": [{ "index": 0, "message": message, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": input, "completion_tokens": output, "total_tokens": input + output },
    })
}

/// One tool call in the OpenAI shape, with its arguments as a JSON string.
pub fn tool_call(name: &str, arguments: Value) -> Value {
    json!({ "id": format!("call-{name}"), "type": "function",
            "function": { "name": name, "arguments": arguments.to_string() } })
}

impl FakeProvider {
    /// Serve `POST /v1/chat/completions` on loopback in its own thread.
    pub fn start() -> FakeProvider {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let shared = state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let router = Router::new().post("/v1/chat/completions", move |req| {
                    let state = shared.clone();
                    async move {
                        let auth = req.header("authorization").map(str::to_string);
                        let bytes = http_body_util::BodyExt::collect(req.body)
                            .await
                            .unwrap()
                            .to_bytes();
                        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        let (status, answer, delay) = {
                            let mut s = state.lock().unwrap();
                            s.requests.push((auth, body));
                            let (status, answer) = s.script.pop_front().unwrap_or_else(|| {
                                (200, completion("Fake model reply.", Value::Null, 50, 10))
                            });
                            (status, answer, s.delay)
                        };
                        tokio::time::sleep(delay).await;
                        let mut res = http::Response::new(full(answer.to_string()));
                        *res.status_mut() = StatusCode::from_u16(status).unwrap();
                        res.headers_mut().insert(
                            "content-type",
                            http::HeaderValue::from_static("application/json"),
                        );
                        res
                    }
                });
                let _ = Server::new(router)
                    .serve(listener, std::future::pending())
                    .await;
            });
        });
        let addr = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        FakeProvider {
            state,
            base_url: format!("http://{addr}/v1"),
        }
    }

    /// Queue the next answer: its HTTP status and its JSON body.
    pub fn push(&self, status: u16, answer: Value) {
        self.state
            .lock()
            .unwrap()
            .script
            .push_back((status, answer));
    }

    /// Hold every later answer for `delay` after its request is recorded.
    pub fn delay(&self, delay: Duration) {
        self.state.lock().unwrap().delay = delay;
    }

    /// Every request so far: its `Authorization` header and its JSON body.
    pub fn requests(&self) -> Vec<(Option<String>, Value)> {
        self.state.lock().unwrap().requests.clone()
    }

    /// How many requests the provider has received.
    pub fn count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }
}
