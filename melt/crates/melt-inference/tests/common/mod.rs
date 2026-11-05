//! Shared test setup: the model-service double from `melt_test::model` (the one copy apps use too), and the client
//! wiring these tests share (rates, resource, captured span and log rows, a client pointed at the double).
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::conventions::Resource;
use anomaly::model::{LogRow, SpanRow};
use melt_inference::{
    ClientConfig, CredentialSource, InferenceClient, Provider, Rates, RetryPolicy, StaticKey,
};
#[allow(unused_imports)]
pub use melt_test::model::{message, ModelDouble as Double, Recorded, Reply};
use serde_json::{json, Value};

/// A sentinel key. Tests assert it never leaves the client except in the auth header.
pub const SENTINEL_KEY: &str = "sk-SENTINEL-7f3a9c-do-not-log";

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
        melt_inference::ReferenceProvider::new(),
        StaticKey(melt_inference::ApiKey::new(SENTINEL_KEY)),
        cap,
    )
}

/// A cap far above anything the tests spend.
pub const BIG_CAP: u64 = 1_000_000_000;
