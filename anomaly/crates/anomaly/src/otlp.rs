//! OTLP/HTTP export (blueprint OBS-P-001, OBS-D-001). A [`Sink`] that posts spans and logs as OTLP JSON to a
//! collector elsewhere, so telemetry can leave the one Postgres that the episodes store writes to.
//!
//! The rows are already OTLP-shaped, so this module only renames fields and encodes values the way the
//! OTLP JSON mapping asks: ids as lowercase hex, 64-bit integers as decimal strings, attributes as key/value
//! lists. Rows are validated and scrubbed before they leave the process, exactly as the store does. Trace and span
//! ids are never rewritten, so a trace that started in a browser header is the same trace at the collector.
//!
//! Failure handling follows the OTLP specification: a transport failure, `429`, `502`, `503`, or `504` keeps every
//! row for the next attempt, and the exporter's bounded queue decides what is dropped. Any other refusal is final
//! and counted as rejected, because the receiver will refuse the same payload again. The HTTP client is `ureq`,
//! a small mature library, and nothing in it is rewritten here.

use crate::exporter::{Delivery, Sink};
use crate::model::{LogRow, Row, SpanRow};
use crate::scrub::scrub_row;
use crate::store::Written;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// The default OTLP/HTTP port and paths, as the collector exposes them.
pub const TRACES_PATH: &str = "/v1/traces";
pub const LOGS_PATH: &str = "/v1/logs";

#[derive(Debug, Clone)]
pub struct OtlpHttpConfig {
    /// Base URL of the receiver, such as `http://collector:4318`. The signal paths are appended.
    pub endpoint: String,
    /// Sent on every request, for example `Authorization: Bearer ...`.
    pub headers: Vec<(String, String)>,
    /// Longest one request may take, connect to last byte.
    pub timeout: Duration,
}

impl OtlpHttpConfig {
    pub fn new(endpoint: impl Into<String>) -> OtlpHttpConfig {
        OtlpHttpConfig {
            endpoint: endpoint.into(),
            headers: Vec::new(),
            timeout: Duration::from_secs(10),
        }
    }

    /// Why this configuration cannot be used, or nothing.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let endpoint = self.endpoint.trim_end_matches('/');
        let scheme_ok = endpoint
            .split_once("://")
            .is_some_and(|(scheme, rest)| matches!(scheme, "http" | "https") && !rest.is_empty());
        if !scheme_ok {
            problems.push("endpoint must be an http:// or https:// URL".into());
        }
        if self
            .endpoint
            .contains(|c: char| c.is_control() || c.is_whitespace())
        {
            problems.push("endpoint must not contain whitespace or control characters".into());
        }
        for (name, value) in &self.headers {
            let name_ok = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !name_ok {
                problems.push(format!("header name {name:?} is not a token"));
            }
            if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                problems.push(format!(
                    "header {name:?} value must not contain line breaks"
                ));
            }
        }
        if self.timeout.is_zero() {
            problems.push("timeout must be longer than zero".into());
        }
        problems
    }
}

/// A sink that posts OTLP JSON to a receiver.
pub struct OtlpHttp {
    agent: ureq::Agent,
    traces_url: String,
    logs_url: String,
    headers: Vec<(String, String)>,
}

impl OtlpHttp {
    pub fn new(cfg: OtlpHttpConfig) -> Result<OtlpHttp, String> {
        let problems = cfg.problems();
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        let base = cfg.endpoint.trim_end_matches('/').to_string();
        let agent = ureq::AgentBuilder::new()
            .timeout(cfg.timeout)
            // A redirect would turn the POST into a GET somewhere else. Treat it as a refusal instead.
            .redirects(0)
            .build();
        Ok(OtlpHttp {
            agent,
            traces_url: format!("{base}{TRACES_PATH}"),
            logs_url: format!("{base}{LOGS_PATH}"),
            headers: cfg.headers,
        })
    }

    /// One request. `Ok(rejected)` is a receiver answer, with how many items it refused. `Err(retry)` says whether
    /// the same payload may be offered again.
    fn post(&self, url: &str, body: &Value, rejected_key: &str) -> Result<usize, (bool, String)> {
        let mut req = self.agent.post(url).set("Content-Type", "application/json");
        for (name, value) in &self.headers {
            req = req.set(name, value);
        }
        match req.send_bytes(body.to_string().as_bytes()) {
            Ok(resp) => {
                let status = resp.status();
                if !(200..300).contains(&status) {
                    return Err((false, format!("{url}: unexpected status {status}")));
                }
                let text = resp.into_string().unwrap_or_default();
                Ok(partial_rejections(&text, rejected_key))
            }
            Err(ureq::Error::Status(code, _)) => {
                let retry = matches!(code, 429 | 502 | 503 | 504);
                Err((retry, format!("{url}: status {code}")))
            }
            Err(ureq::Error::Transport(t)) => Err((true, format!("{url}: {t}"))),
        }
    }
}

/// `partialSuccess.rejectedSpans` or `partialSuccess.rejectedLogRecords`, as a string or a number.
fn partial_rejections(text: &str, key: &str) -> usize {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return 0;
    };
    match v.get("partialSuccess").and_then(|p| p.get(key)) {
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) as usize,
        _ => 0,
    }
}

impl Sink for OtlpHttp {
    fn write(&self, rows: Vec<Row>) -> Delivery {
        let mut spans = Vec::new();
        let mut logs = Vec::new();
        let mut rejected = 0;
        for r in &rows {
            if r.validate().is_err() {
                rejected += 1;
                continue;
            }
            match scrub_row(r) {
                Row::Span(s) => spans.push(s),
                Row::Log(l) => logs.push(l),
            }
        }
        let mut written = Written::default();
        if !spans.is_empty() {
            match self.post(&self.traces_url, &encode_spans(&spans), "rejectedSpans") {
                Ok(refused) => {
                    let refused = refused.min(spans.len());
                    written.spans = spans.len() - refused;
                    rejected += refused;
                }
                Err((true, error)) => return Delivery::failed(rows, error),
                Err((false, error)) => {
                    rejected += spans.len();
                    if logs.is_empty() {
                        return Delivery {
                            rejected,
                            error: Some(error),
                            ..Delivery::default()
                        };
                    }
                }
            }
        }
        if !logs.is_empty() {
            match self.post(&self.logs_url, &encode_logs(&logs), "rejectedLogRecords") {
                Ok(refused) => {
                    let refused = refused.min(logs.len());
                    written.logs = logs.len() - refused;
                    rejected += refused;
                }
                Err((retry, error)) => {
                    // The spans are already at the receiver. Only the logs come back for another attempt.
                    let retry = if retry {
                        rows.into_iter()
                            .filter(|r| matches!(r, Row::Log(_)) && r.validate().is_ok())
                            .collect()
                    } else {
                        rejected += logs.len();
                        Vec::new()
                    };
                    return Delivery {
                        written,
                        rejected,
                        retry,
                        error: Some(error),
                    };
                }
            }
        }
        Delivery {
            written,
            rejected,
            ..Delivery::default()
        }
    }
}

/// The OTLP `AnyValue` for a JSON value. Integers travel as decimal strings, as the JSON mapping requires.
pub fn any_value(v: &Value) -> Value {
    match v {
        Value::Null => json!({}),
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) => match n.as_i64() {
            Some(i) => json!({ "intValue": i.to_string() }),
            None => json!({ "doubleValue": n.as_f64().unwrap_or(0.0) }),
        },
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(items) => {
            json!({ "arrayValue": { "values": items.iter().map(any_value).collect::<Vec<_>>() } })
        }
        Value::Object(map) => json!({ "kvlistValue": { "values": key_values(map) } }),
    }
}

fn key_values(map: &Map<String, Value>) -> Vec<Value> {
    map.iter()
        .map(|(k, v)| json!({ "key": k, "value": any_value(v) }))
        .collect()
}

/// An OTLP attribute list. An object becomes one entry per key. Anything else that is not null is kept whole
/// under the key `value`, so no attribute is lost.
pub fn attributes(v: &Value) -> Vec<Value> {
    match v {
        Value::Object(map) => key_values(map),
        Value::Null => Vec::new(),
        other => vec![json!({ "key": "value", "value": any_value(other) })],
    }
}

fn nanos(n: i64) -> Value {
    Value::String(n.to_string())
}

/// One span event. An object with `name`, `time_unix_nano`, and `attributes` maps directly. Other shapes keep every
/// field as an attribute and are stamped with the span's start.
fn event(ev: &Value, span_start: i64) -> Value {
    let (name, time, attrs) = match ev {
        Value::Object(map) => {
            let name = map.get("name").and_then(Value::as_str).unwrap_or("event");
            let time = map
                .get("time_unix_nano")
                .or_else(|| map.get("timeUnixNano"))
                .and_then(Value::as_i64)
                .unwrap_or(span_start);
            let attrs = match map.get("attributes") {
                Some(a) => attributes(a),
                None => {
                    let rest: Map<String, Value> = map
                        .iter()
                        .filter(|(k, _)| {
                            !matches!(k.as_str(), "name" | "time_unix_nano" | "timeUnixNano")
                        })
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    key_values(&rest)
                }
            };
            (name.to_string(), time, attrs)
        }
        other => ("event".to_string(), span_start, attributes(other)),
    };
    json!({ "name": name, "timeUnixNano": nanos(time), "attributes": attrs })
}

fn span_json(s: &SpanRow) -> Value {
    let mut span = json!({
        "traceId": s.trace_id,
        "spanId": s.span_id,
        "name": s.name,
        "kind": s.kind,
        "startTimeUnixNano": nanos(s.start_unix_nano),
        "endTimeUnixNano": nanos(s.end_unix_nano),
        "attributes": attributes(&s.attributes),
        "status": { "code": s.status_code },
        "events": s.events.as_array().map(|evs| evs.iter().map(|e| event(e, s.start_unix_nano)).collect::<Vec<_>>()).unwrap_or_default(),
    });
    if let Some(parent) = &s.parent_span_id {
        span["parentSpanId"] = json!(parent);
    }
    if let Some(message) = &s.status_message {
        span["status"]["message"] = json!(message);
    }
    span
}

fn log_json(l: &LogRow) -> Value {
    let mut log = json!({
        "timeUnixNano": nanos(l.time_unix_nano),
        "severityNumber": l.severity_number,
        "severityText": l.severity_text,
        "body": { "stringValue": l.body },
        "attributes": attributes(&l.attributes),
    });
    if let Some(trace_id) = &l.trace_id {
        log["traceId"] = json!(trace_id);
    }
    if let Some(span_id) = &l.span_id {
        log["spanId"] = json!(span_id);
    }
    log
}

const SCOPE_NAME: &str = "anomaly";

/// Group rows by their resource, so each distinct resource becomes one `resource*` entry.
fn by_resource<T>(items: &[T], resource: impl Fn(&T) -> &Value) -> Vec<(&Value, Vec<&T>)> {
    let mut groups: BTreeMap<String, (&Value, Vec<&T>)> = BTreeMap::new();
    for item in items {
        let r = resource(item);
        groups
            .entry(r.to_string())
            .or_insert_with(|| (r, Vec::new()))
            .1
            .push(item);
    }
    groups.into_values().collect()
}

/// The `ExportTraceServiceRequest` body for these spans.
pub fn encode_spans(spans: &[SpanRow]) -> Value {
    let resource_spans: Vec<Value> = by_resource(spans, |s| &s.resource)
        .into_iter()
        .map(|(resource, group)| {
            json!({
                "resource": { "attributes": attributes(resource) },
                "scopeSpans": [{
                    "scope": { "name": SCOPE_NAME },
                    "spans": group.iter().map(|s| span_json(s)).collect::<Vec<_>>(),
                }],
            })
        })
        .collect();
    json!({ "resourceSpans": resource_spans })
}

/// The `ExportLogsServiceRequest` body for these logs.
pub fn encode_logs(logs: &[LogRow]) -> Value {
    let resource_logs: Vec<Value> = by_resource(logs, |l| &l.resource)
        .into_iter()
        .map(|(resource, group)| {
            json!({
                "resource": { "attributes": attributes(resource) },
                "scopeLogs": [{
                    "scope": { "name": SCOPE_NAME },
                    "logRecords": group.iter().map(|l| log_json(l)).collect::<Vec<_>>(),
                }],
            })
        })
        .collect();
    json!({ "resourceLogs": resource_logs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::fixtures::{log, span};

    #[test]
    fn values_follow_the_otlp_json_mapping() {
        assert_eq!(any_value(&json!(null)), json!({}));
        assert_eq!(any_value(&json!(true)), json!({ "boolValue": true }));
        assert_eq!(any_value(&json!(7)), json!({ "intValue": "7" }));
        assert_eq!(any_value(&json!(-7)), json!({ "intValue": "-7" }));
        assert_eq!(any_value(&json!(1.5)), json!({ "doubleValue": 1.5 }));
        assert_eq!(
            any_value(&json!(u64::MAX)),
            json!({ "doubleValue": u64::MAX as f64 })
        );
        assert_eq!(any_value(&json!("x")), json!({ "stringValue": "x" }));
        assert_eq!(
            any_value(&json!([1, "a"])),
            json!({ "arrayValue": { "values": [{ "intValue": "1" }, { "stringValue": "a" }] } })
        );
        assert_eq!(
            any_value(&json!({ "k": { "n": 2 } })),
            json!({ "kvlistValue": { "values": [{ "key": "k", "value": { "kvlistValue": { "values": [{ "key": "n", "value": { "intValue": "2" } }] } } }] } })
        );
        assert_eq!(
            attributes(&json!(["loose"])),
            vec![
                json!({ "key": "value", "value": { "arrayValue": { "values": [{ "stringValue": "loose" }] } } })
            ]
        );
        assert!(attributes(&json!(null)).is_empty());
    }

    #[test]
    fn spans_keep_their_ids_and_group_by_resource() {
        let mut a = span(1);
        a.parent_span_id = Some("00f067aa0ba902b7".into());
        a.status_message = Some("boom".into());
        a.events = json!([
            { "name": "retry", "time_unix_nano": 1500, "attributes": { "n": 1 } },
            { "note": "loose" },
            "text"
        ]);
        let mut b = span(2);
        b.resource = json!({ "service.name": "other" });
        let body = encode_spans(&[a.clone(), b.clone(), span(3)]);
        let groups = body["resourceSpans"].as_array().unwrap();
        assert_eq!(groups.len(), 2, "two distinct resources");
        let first = groups
            .iter()
            .find(|g| g["scopeSpans"][0]["spans"].as_array().unwrap().len() == 2)
            .unwrap();
        let s = &first["scopeSpans"][0]["spans"][0];
        assert_eq!(s["traceId"], json!(a.trace_id));
        assert_eq!(s["spanId"], json!(a.span_id));
        assert_eq!(s["parentSpanId"], json!("00f067aa0ba902b7"));
        assert_eq!(s["kind"], json!(2));
        assert_eq!(s["startTimeUnixNano"], json!("1001"));
        assert_eq!(s["endTimeUnixNano"], json!("2001"));
        assert_eq!(s["status"], json!({ "code": 1, "message": "boom" }));
        assert_eq!(
            s["attributes"],
            json!([{ "key": "http.method", "value": { "stringValue": "GET" } }])
        );
        let events = s["events"].as_array().unwrap();
        assert_eq!(
            events[0],
            json!({ "name": "retry", "timeUnixNano": "1500", "attributes": [{ "key": "n", "value": { "intValue": "1" } }] })
        );
        assert_eq!(events[1]["name"], json!("event"));
        assert_eq!(events[1]["timeUnixNano"], json!("1001"));
        assert_eq!(events[1]["attributes"][0]["key"], json!("note"));
        assert_eq!(events[2]["attributes"][0]["key"], json!("value"));
        assert!(first["scopeSpans"][0]["spans"][1]
            .get("parentSpanId")
            .is_none());
        assert!(first["resource"]["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kv| kv["key"] == json!("melt.tier")));
    }

    #[test]
    fn logs_keep_trace_context_and_omit_it_when_absent() {
        let mut l = log(4);
        l.attributes = json!({ "k": true });
        let mut bare = log(5);
        bare.trace_id = None;
        bare.span_id = None;
        let body = encode_logs(&[l.clone(), bare]);
        let records = body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
            .as_array()
            .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["traceId"], json!(l.trace_id.unwrap()));
        assert_eq!(records[0]["spanId"], json!(l.span_id.unwrap()));
        assert_eq!(records[0]["timeUnixNano"], json!("5004"));
        assert_eq!(records[0]["severityNumber"], json!(9));
        assert_eq!(records[0]["body"], json!({ "stringValue": "hello 4" }));
        assert_eq!(
            records[0]["attributes"],
            json!([{ "key": "k", "value": { "boolValue": true } }])
        );
        assert!(records[1].get("traceId").is_none());
        assert!(records[1].get("spanId").is_none());
    }

    /// The export fixtures. They cover every attribute value type, each event shape, a resource that is not an
    /// object, and every optional field both present and absent.
    fn golden_rows() -> (Vec<SpanRow>, Vec<LogRow>) {
        let mut a = span(1);
        a.parent_span_id = Some("00f067aa0ba902b7".into());
        a.status_message = Some("boom".into());
        a.attributes = json!({
            "http.method": "GET",
            "retries": 2,
            "ratio": 0.25,
            "negative": -7,
            "huge": u64::MAX,
            "ok": true,
            "nothing": null,
            "tags": ["a", 1, false],
            "nested": { "k": { "n": 2 }, "empty": {} }
        });
        a.events = json!([
            { "name": "retry", "time_unix_nano": 1500, "attributes": { "n": 1 } },
            { "name": "camel", "timeUnixNano": 1600 },
            { "note": "loose", "count": 3 },
            "text",
            7
        ]);
        let mut b = span(2);
        b.resource = json!({ "service.name": "other" });
        b.events = json!({ "not": "an array" });
        let mut c = span(3);
        c.kind = 0;
        c.status_code = 0;
        c.attributes = json!({});
        c.resource = json!("loose");
        let mut d = span(4);
        d.attributes = json!(["loose", 1]);
        d.resource = json!(null);
        d.status_code = 2;
        d.status_message = Some(String::new());
        let mut l = log(4);
        l.attributes = json!({ "k": true, "list": [1.5, "x"] });
        let mut bare = log(5);
        bare.trace_id = None;
        bare.span_id = None;
        bare.severity_text = String::new();
        bare.body = String::new();
        bare.attributes = json!("loose");
        bare.resource = json!({ "service.name": "other", "melt.tier": "app" });
        let mut no_span = log(6);
        no_span.span_id = None;
        no_span.attributes = json!(null);
        no_span.resource = json!(null);
        (vec![a, b, c, d, span(5)], vec![l, bare, no_span])
    }

    /// The exported OTLP JSON for the fixtures, pinned in `tests/golden/otlp-export.json`. The file was written from
    /// the hand-built encoder before the export moved onto the generated OTLP types, so the two must agree.
    #[test]
    fn export_matches_the_golden_file() {
        let (spans, logs) = golden_rows();
        let actual = json!({ "traces": encode_spans(&spans), "logs": encode_logs(&logs) });
        let golden: Value =
            serde_json::from_str(include_str!("../tests/golden/otlp-export.json")).unwrap();
        assert_eq!(
            actual,
            golden,
            "export drifted from the golden file. Actual:\n{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
    }

    #[test]
    fn partial_success_counts_are_read_in_both_encodings() {
        assert_eq!(
            partial_rejections(
                r#"{"partialSuccess":{"rejectedSpans":"3"}}"#,
                "rejectedSpans"
            ),
            3
        );
        assert_eq!(
            partial_rejections(
                r#"{"partialSuccess":{"rejectedLogRecords":2}}"#,
                "rejectedLogRecords"
            ),
            2
        );
        assert_eq!(partial_rejections("{}", "rejectedSpans"), 0);
        assert_eq!(partial_rejections("", "rejectedSpans"), 0);
        assert_eq!(partial_rejections("not json", "rejectedSpans"), 0);
    }

    #[test]
    fn bad_configuration_is_refused_before_any_request() {
        let mut cfg = OtlpHttpConfig::new("ftp://collector");
        assert!(!cfg.problems().is_empty());
        assert!(OtlpHttp::new(cfg.clone()).is_err());
        cfg.endpoint = "http://collector:4318/".into();
        assert!(cfg.problems().is_empty());
        cfg.headers
            .push(("Authorization".into(), "Bearer x\r\nX-Injected: y".into()));
        assert!(cfg.problems().iter().any(|p| p.contains("line breaks")));
        cfg.headers = vec![("bad name".into(), "v".into())];
        assert!(cfg.problems().iter().any(|p| p.contains("token")));
        cfg.headers.clear();
        cfg.timeout = Duration::ZERO;
        assert!(cfg.problems().iter().any(|p| p.contains("timeout")));
        cfg.timeout = Duration::from_secs(1);
        cfg.endpoint = "http://host name".into();
        assert!(cfg.problems().iter().any(|p| p.contains("whitespace")));
        cfg.endpoint = "http://".into();
        assert!(!cfg.problems().is_empty());
        let ok = OtlpHttp::new(OtlpHttpConfig::new("http://collector:4318/")).unwrap();
        assert_eq!(ok.traces_url, "http://collector:4318/v1/traces");
        assert_eq!(ok.logs_url, "http://collector:4318/v1/logs");
    }
}
