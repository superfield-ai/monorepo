//! `worker.telemetry`: a database-free worker exports spans and logs through the queue API (`docs/design/telemetry.md`,
//! "Workers").
//!
//! A worker links no database crate (WORKER-P-001, TQ-X-006), so it cannot write the `episodes` store and it holds no
//! OTLP receiver token. It sends one buffered batch of span and log rows on its existing mutual-TLS QUIC connection.
//! The API server binds the caller exactly as for every other worker op, bounds the batch in bytes and rows and the
//! caller in rows per second, validates every row, stamps the caller's enrolled identity into each row's resource,
//! and hands the rows to the app's [`TelemetrySink`]: normally `melt_telemetry::exporter::Exporter` over the
//! `episodes` store. The wire rows use the field names of `anomaly::model::SpanRow` and `LogRow`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use anomaly::model::{LogRow, Row, SpanRow};
use serde_json::{Map, Value};

use crate::api::WorkerBinding;

/// Where the API server puts the rows a worker exported. `melt_telemetry::exporter::Exporter` implements it.
pub use anomaly::bridge::RowSink as TelemetrySink;

/// Resource key holding the enrolled worker id. The API server sets it; a worker cannot.
pub const WORKER_ID_KEY: &str = "melt.worker.id";
/// Resource key holding the enrolled incarnation. The API server sets it; a worker cannot.
pub const WORKER_INCARNATION_KEY: &str = "melt.worker.incarnation";
/// Resource key holding the enrolled agent type. The API server sets it; a worker cannot.
pub const WORKER_AGENT_TYPE_KEY: &str = "melt.worker.agent_type";
/// Every key a worker may not set: the tenant and the three worker keys.
pub const IDENTITY_KEYS: [&str; 4] = [
    anomaly::model::TENANT_KEY,
    WORKER_ID_KEY,
    WORKER_INCARNATION_KEY,
    WORKER_AGENT_TYPE_KEY,
];

/// The bounds on `worker.telemetry`. Defaults are decided in `docs/decisions.md` (2026-11-05, worker telemetry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryLimits {
    /// Largest request body, in bytes. Checked before the body is parsed.
    pub max_batch_bytes: usize,
    /// Most rows, spans and logs together, in one batch.
    pub max_batch_rows: usize,
    /// Rows per second one worker incarnation may export, on average.
    pub rows_per_sec: u32,
    /// Rows one worker incarnation may export at once after a quiet spell.
    pub burst_rows: u32,
}

impl Default for TelemetryLimits {
    fn default() -> Self {
        TelemetryLimits {
            max_batch_bytes: 1024 * 1024,
            max_batch_rows: anomaly::store::MAX_BATCH,
            rows_per_sec: 500,
            burst_rows: 2000,
        }
    }
}

/// A refusal with its status, its name, and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            code,
            message: message.into(),
        }
    }
}

/// Refused by name when the body or the row count is over the bound.
pub const TOO_LARGE: &str = "telemetry_batch_too_large";
/// Refused by name when the caller is over its rows per second.
pub const RATE_LIMITED: &str = "telemetry_rate_limited";
/// Refused by name when a row is malformed or fails `validate`.
pub const INVALID_ROW: &str = "invalid_telemetry_row";

/// The body bound, checked before the body is parsed.
pub fn check_body_bytes(len: usize, limits: &TelemetryLimits) -> Result<(), Refusal> {
    if len > limits.max_batch_bytes {
        return Err(Refusal::new(
            413,
            TOO_LARGE,
            format!(
                "telemetry batch is {len} bytes, over the bound of {}",
                limits.max_batch_bytes
            ),
        ));
    }
    Ok(())
}

/// Parse the `spans` and `logs` arrays into rows, refusing a batch over the row bound before it parses a row.
pub fn parse_batch(req: &Value, limits: &TelemetryLimits) -> Result<Vec<Row>, Refusal> {
    let spans = array(req, "spans")?;
    let logs = array(req, "logs")?;
    let count = spans.len() + logs.len();
    if count > limits.max_batch_rows {
        return Err(Refusal::new(
            413,
            TOO_LARGE,
            format!(
                "telemetry batch has {count} rows, over the bound of {}",
                limits.max_batch_rows
            ),
        ));
    }
    let mut rows = Vec::with_capacity(count);
    for (i, v) in spans.iter().enumerate() {
        let span = parse_span(v).map_err(|m| invalid(format!("spans[{i}]: {m}")))?;
        span.validate()
            .map_err(|e| invalid(format!("spans[{i}]: {}", e.0)))?;
        rows.push(Row::Span(span));
    }
    for (i, v) in logs.iter().enumerate() {
        let log = parse_log(v).map_err(|m| invalid(format!("logs[{i}]: {m}")))?;
        log.validate()
            .map_err(|e| invalid(format!("logs[{i}]: {}", e.0)))?;
        rows.push(Row::Log(log));
    }
    Ok(rows)
}

/// Write the caller's enrolled identity into every row's resource, over anything the worker sent under those keys.
pub fn stamp(rows: &mut [Row], bound: &WorkerBinding) {
    for row in rows.iter_mut() {
        row.set_tenant(&bound.tenant);
        let resource = match row {
            Row::Span(s) => &mut s.resource,
            Row::Log(l) => &mut l.resource,
            Row::Metric(m) => &mut m.labels,
        };
        if let Value::Object(map) = resource {
            map.insert(WORKER_ID_KEY.into(), Value::String(bound.worker_id.clone()));
            map.insert(
                WORKER_INCARNATION_KEY.into(),
                Value::String(if bound.incarnation.is_empty() {
                    "none".into()
                } else {
                    bound.incarnation.clone()
                }),
            );
            map.insert(
                WORKER_AGENT_TYPE_KEY.into(),
                Value::String(bound.agent_type.clone()),
            );
        }
    }
}

/// A token bucket of rows per worker incarnation.
#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<(String, String), Bucket>>,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl RateLimiter {
    /// Take `rows` tokens for `bound`, or refuse and take none.
    pub fn take(
        &self,
        bound: &WorkerBinding,
        rows: usize,
        limits: &TelemetryLimits,
        now: Instant,
    ) -> Result<(), Refusal> {
        let burst = f64::from(limits.burst_rows);
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = buckets
            .entry((bound.worker_id.clone(), bound.incarnation.clone()))
            .or_insert(Bucket {
                tokens: burst,
                at: now,
            });
        let elapsed = now.saturating_duration_since(bucket.at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * f64::from(limits.rows_per_sec)).min(burst);
        bucket.at = now;
        let want = rows as f64;
        if want > bucket.tokens {
            return Err(Refusal::new(
                429,
                RATE_LIMITED,
                format!(
                    "telemetry over {} rows per second (burst {}); {} rows refused",
                    limits.rows_per_sec, limits.burst_rows, rows
                ),
            ));
        }
        bucket.tokens -= want;
        Ok(())
    }
}

fn invalid(message: String) -> Refusal {
    Refusal::new(422, INVALID_ROW, message)
}

fn array<'a>(req: &'a Value, key: &str) -> Result<&'a [Value], Refusal> {
    match req.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        Some(_) => Err(invalid(format!("{key} must be an array"))),
    }
}

fn s(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{key} must be a string"))
}

fn opt_s(v: &Value, key: &str) -> Result<Option<String>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(x)) => Ok(Some(x.clone())),
        Some(_) => Err(format!("{key} must be a string or null")),
    }
}

fn i64_field(v: &Value, key: &str) -> Result<i64, String> {
    v.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{key} must be an integer"))
}

fn i16_field(v: &Value, key: &str, default: i16) -> Result<i16, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(x) => x
            .as_i64()
            .and_then(|n| i16::try_from(n).ok())
            .ok_or_else(|| format!("{key} must be a small integer")),
    }
}

fn object(v: &Value, key: &str) -> Result<Value, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(Value::Object(Map::new())),
        Some(o @ Value::Object(_)) => Ok(o.clone()),
        Some(_) => Err(format!("{key} must be an object")),
    }
}

fn parse_span(v: &Value) -> Result<SpanRow, String> {
    if !v.is_object() {
        return Err("a span must be an object".into());
    }
    let events = match v.get("events") {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(e @ Value::Array(_)) => e.clone(),
        Some(_) => return Err("events must be an array".into()),
    };
    Ok(SpanRow {
        trace_id: s(v, "trace_id")?,
        span_id: s(v, "span_id")?,
        parent_span_id: opt_s(v, "parent_span_id")?,
        name: s(v, "name")?,
        kind: i16_field(v, "kind", 1)?,
        start_unix_nano: i64_field(v, "start_unix_nano")?,
        end_unix_nano: i64_field(v, "end_unix_nano")?,
        status_code: i16_field(v, "status_code", 0)?,
        status_message: opt_s(v, "status_message")?,
        attributes: object(v, "attributes")?,
        resource: object(v, "resource")?,
        events,
    })
}

fn parse_log(v: &Value) -> Result<LogRow, String> {
    if !v.is_object() {
        return Err("a log must be an object".into());
    }
    Ok(LogRow {
        time_unix_nano: i64_field(v, "time_unix_nano")?,
        severity_number: i16_field(v, "severity_number", 9)?,
        severity_text: s(v, "severity_text")?,
        body: s(v, "body")?,
        trace_id: opt_s(v, "trace_id")?,
        span_id: opt_s(v, "span_id")?,
        attributes: object(v, "attributes")?,
        resource: object(v, "resource")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn binding() -> WorkerBinding {
        WorkerBinding {
            tenant: "tenant_a".into(),
            agent_type: "coder".into(),
            worker_id: "worker-a".into(),
            incarnation: "inc-1".into(),
        }
    }

    fn span(n: u32) -> Value {
        json!({
            "trace_id": format!("{:032x}", n + 1),
            "span_id": format!("{:016x}", n + 1),
            "name": "app.step",
            "start_unix_nano": 1,
            "end_unix_nano": 2,
            "resource": { "tenant.id": "tenant_b", "melt.worker.id": "worker-z", "service.name": "w" },
        })
    }

    #[test]
    fn a_batch_parses_and_is_stamped_with_the_binding_over_what_the_worker_sent() {
        let limits = TelemetryLimits::default();
        let mut rows = parse_batch(
            &json!({ "spans": [span(1)], "logs": [{ "time_unix_nano": 3, "severity_text": "INFO", "body": "hi" }] }),
            &limits,
        )
        .unwrap();
        stamp(&mut rows, &binding());
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let r = row.resource();
            assert_eq!(r["tenant.id"], "tenant_a");
            assert_eq!(r[WORKER_ID_KEY], "worker-a");
            assert_eq!(r[WORKER_INCARNATION_KEY], "inc-1");
            assert_eq!(r[WORKER_AGENT_TYPE_KEY], "coder");
        }
        assert_eq!(rows[0].resource()["service.name"], "w");
    }

    #[test]
    fn an_oversize_batch_is_refused_by_name() {
        let limits = TelemetryLimits {
            max_batch_rows: 2,
            ..TelemetryLimits::default()
        };
        let e = parse_batch(&json!({ "spans": [span(1), span(2), span(3)] }), &limits).unwrap_err();
        assert_eq!((e.status, e.code), (413, TOO_LARGE));
        let e = check_body_bytes(limits.max_batch_bytes + 1, &limits).unwrap_err();
        assert_eq!((e.status, e.code), (413, TOO_LARGE));
        assert!(check_body_bytes(limits.max_batch_bytes, &limits).is_ok());
    }

    #[test]
    fn a_malformed_row_refuses_the_batch_by_name() {
        let mut bad = span(1);
        bad["span_id"] = json!("0000000000000000");
        let e = parse_batch(&json!({ "spans": [bad] }), &TelemetryLimits::default()).unwrap_err();
        assert_eq!((e.status, e.code), (422, INVALID_ROW));
    }

    #[test]
    fn the_rate_limiter_refuses_over_the_burst_and_refills_with_time() {
        let limits = TelemetryLimits {
            rows_per_sec: 10,
            burst_rows: 20,
            ..TelemetryLimits::default()
        };
        let rl = RateLimiter::default();
        let t0 = Instant::now();
        rl.take(&binding(), 20, &limits, t0).unwrap();
        let e = rl.take(&binding(), 1, &limits, t0).unwrap_err();
        assert_eq!((e.status, e.code), (429, RATE_LIMITED));
        rl.take(&binding(), 10, &limits, t0 + Duration::from_secs(1))
            .unwrap();
    }
}
