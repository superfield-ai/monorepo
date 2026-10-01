//! Run one probe and report it.

use crate::def::{Check, ProbeDef};
use melt_telemetry::bridge::RowSink;
use melt_telemetry::model::{LogRow, Row, SpanRow};
use melt_telemetry::trace::TraceContext;
use serde_json::{json, Value};
use std::time::Duration;

pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// How a probe reaches its target. The HTTP implementation arrives with `melt-http`.
pub trait Transport {
    fn send(&self, request: &Request) -> Result<Response, String>;
}

#[derive(Debug, PartialEq)]
pub struct RunResult {
    pub ok: bool,
    pub failures: Vec<String>,
    pub status: Option<u16>,
    pub latency: Duration,
    pub trace_id: String,
}

/// The URL without credentials, query, or fragment. A probe's telemetry must never carry a secret from its address.
pub fn safe_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let rest = rest.rsplit_once('@').map_or(rest, |(_, tail)| tail);
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = &rest[..end];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    format!("{scheme}://{authority}{path}")
}

fn same_json_value(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Number(a), Value::Number(b)) if a.is_f64() || b.is_f64() => {
            const EXACT_INTEGER: u64 = 1 << 53;
            let exactly_representable = |n: &serde_json::Number| {
                n.is_f64()
                    || n.as_i64()
                        .is_some_and(|i| i.unsigned_abs() <= EXACT_INTEGER)
                    || n.as_u64().is_some_and(|u| u <= EXACT_INTEGER)
            };
            exactly_representable(a) && exactly_representable(b) && a.as_f64() == b.as_f64()
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_json_value(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| same_json_value(value, other))
                })
        }
        _ => got == want,
    }
}

fn judge(check: &Check, resp: &Response, latency: Duration) -> Option<String> {
    match check {
        Check::Status(codes) => (!codes.contains(&resp.status))
            .then(|| format!("status {} is not one of the expected codes", resp.status)),
        Check::BodyContains(text) => {
            let body = String::from_utf8_lossy(&resp.body);
            (!body.contains(text.as_str())).then(|| "body is missing the expected text".to_string())
        }
        Check::JsonEquals(pointer, want) => match serde_json::from_slice::<Value>(&resp.body) {
            Err(_) => Some("body is not JSON".into()),
            Ok(v) => match v.pointer(pointer) {
                None => Some(format!("no value at {pointer:?}")),
                Some(got) if !same_json_value(got, want) => {
                    Some(format!("value at {pointer:?} is not the expected one"))
                }
                Some(_) => None,
            },
        },
        Check::HeaderPresent(name) => (!resp
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name)))
        .then(|| format!("response header {name:?} is missing")),
        Check::MaxLatency(max) => (latency > *max).then(|| {
            format!(
                "took {} ms, more than the {} ms budget",
                latency.as_millis(),
                max.as_millis()
            )
        }),
    }
}

/// Run `def` once. `now` returns unix nanoseconds, and is called before and after the request.
/// Returns an error only when the definition is invalid or no trace id could be made. A failed check is a result, not an error.
pub fn run(
    def: &ProbeDef,
    transport: &dyn Transport,
    sink: &dyn RowSink,
    now: &dyn Fn() -> i64,
) -> Result<RunResult, String> {
    let problems = def.problems();
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let ctx = TraceContext::fresh().ok_or("the system has no randomness for trace ids")?;
    let mut headers = def.headers.clone();
    headers.push(("traceparent".into(), ctx.to_header()));
    let request = Request {
        method: def.method.clone(),
        url: def.url.clone(),
        headers,
        body: def.body.clone(),
        timeout: def.timeout,
    };
    let start = now();
    let sent = transport.send(&request);
    let end = now().max(start);
    let latency = Duration::from_nanos((end - start) as u64);

    let mut failures = Vec::new();
    let status = match &sent {
        Ok(resp) => {
            for c in &def.checks {
                failures.extend(judge(c, resp, latency));
            }
            Some(resp.status)
        }
        Err(_) => {
            failures.push("transport failed".into());
            None
        }
    };
    // A request that ran past its own timeout fails even if the transport did not notice.
    if latency > def.timeout {
        failures.push("the request outlasted its timeout".into());
    }
    let ok = failures.is_empty();
    let resource = json!({"melt.tier": "probe", "service.name": "melt-probe"});
    sink.submit(Row::Span(SpanRow {
        trace_id: ctx.trace_id.clone(),
        span_id: ctx.span_id.clone(),
        parent_span_id: None,
        name: format!("probe {}", def.name),
        kind: 3,
        start_unix_nano: start,
        end_unix_nano: end,
        status_code: if ok { 1 } else { 2 },
        status_message: failures.first().cloned(),
        attributes: json!({
            "probe.name": def.name, "probe.ok": ok, "probe.failures": failures.len(),
            "http.request.method": def.method, "url.full": safe_url(&def.url),
            "http.response.status_code": status, "probe.latency_ms": latency.as_millis() as u64,
        }),
        resource: resource.clone(),
        events: json!([]),
    }));
    if !ok {
        sink.submit(Row::Log(LogRow {
            time_unix_nano: end,
            severity_number: 17,
            severity_text: "ERROR".into(),
            body: format!("probe {} failed: {}", def.name, failures.join("; ")),
            trace_id: Some(ctx.trace_id.clone()),
            span_id: Some(ctx.span_id.clone()),
            attributes: json!({"probe.name": def.name}),
            resource,
        }));
    }
    Ok(RunResult {
        ok,
        failures,
        status,
        latency,
        trace_id: ctx.trace_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::def::sample;
    use std::cell::{Cell, RefCell};
    use std::sync::Mutex;

    struct Fake {
        reply: Result<Response, String>,
        seen: RefCell<Vec<Request>>,
    }

    impl Fake {
        fn ok(status: u16, body: &str) -> Fake {
            Fake {
                reply: Ok(Response {
                    status,
                    headers: vec![("X-Version".into(), "1".into())],
                    body: body.as_bytes().to_vec(),
                }),
                seen: RefCell::new(vec![]),
            }
        }
    }

    impl Transport for Fake {
        fn send(&self, r: &Request) -> Result<Response, String> {
            self.seen.borrow_mut().push(Request {
                method: r.method.clone(),
                url: r.url.clone(),
                headers: r.headers.clone(),
                body: r.body.clone(),
                timeout: r.timeout,
            });
            match &self.reply {
                Ok(r) => Ok(Response {
                    status: r.status,
                    headers: r.headers.clone(),
                    body: r.body.clone(),
                }),
                Err(e) => Err(e.clone()),
            }
        }
    }

    #[derive(Default)]
    struct Collect(Mutex<Vec<Row>>);
    impl RowSink for Collect {
        fn submit(&self, row: Row) -> bool {
            self.0.lock().unwrap().push(row);
            true
        }
    }

    fn clock(step_ms: i64) -> impl Fn() -> i64 {
        let t = Cell::new(1_000_000_000_i64);
        move || {
            let v = t.get();
            t.set(v + step_ms * 1_000_000);
            v
        }
    }

    fn go(def: &ProbeDef, fake: &Fake, step_ms: i64) -> (RunResult, Vec<Row>) {
        let sink = Collect::default();
        let clk = clock(step_ms);
        // The sink is Sync only through the Mutex. The clock is called on this thread only.
        let r = run(def, fake, &sink, &clk).unwrap();
        (r, sink.0.into_inner().unwrap())
    }

    #[test]
    fn a_passing_probe_reports_one_ok_client_span_in_the_probe_tier() {
        let (r, rows) = go(&sample(), &Fake::ok(200, "{}"), 40);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.latency, Duration::from_millis(40));
        assert_eq!(rows.len(), 1);
        let Row::Span(s) = &rows[0] else {
            panic!("not a span")
        };
        assert_eq!((s.kind, s.status_code), (3, 1));
        assert_eq!(s.resource["melt.tier"], "probe");
        assert_eq!(s.attributes["http.response.status_code"], 200);
        assert_eq!(s.attributes["probe.latency_ms"], 40);
        assert_eq!(s.trace_id, r.trace_id);
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn the_request_carries_this_runs_trace_and_the_definitions_headers() {
        let fake = Fake::ok(200, "");
        let (r, rows) = go(&sample(), &fake, 1);
        let seen = fake.seen.borrow();
        let tp = seen[0]
            .headers
            .iter()
            .find(|(k, _)| k == "traceparent")
            .unwrap();
        let ctx = TraceContext::parse(&tp.1).unwrap();
        assert_eq!(ctx.trace_id, r.trace_id);
        let Row::Span(s) = &rows[0] else { panic!() };
        assert_eq!(
            ctx.span_id, s.span_id,
            "the app's spans hang under the probe span"
        );
        assert!(seen[0].headers.iter().any(|(k, _)| k == "Authorization"));
        assert_eq!(seen[0].method, "GET");
    }

    #[test]
    fn two_runs_start_two_traces() {
        let f = Fake::ok(200, "");
        assert_ne!(
            go(&sample(), &f, 1).0.trace_id,
            go(&sample(), &f, 1).0.trace_id
        );
    }

    #[test]
    fn every_check_kind_fails_on_its_own_case_and_passes_on_the_matching_one() {
        let json = r#"{"db":{"ok":true},"n":3}"#;
        let cases = [
            (Check::Status(vec![200, 204]), 500u16, json, true, false),
            (Check::BodyContains("ok".into()), 200, "down", false, true),
            (
                Check::JsonEquals("/db/ok".into(), true.into()),
                200,
                r#"{"db":{"ok":false}}"#,
                false,
                true,
            ),
            (
                Check::JsonEquals("/db/ok".into(), true.into()),
                200,
                "not json",
                false,
                true,
            ),
            (
                Check::JsonEquals("/nope".into(), true.into()),
                200,
                json,
                false,
                true,
            ),
            (
                Check::HeaderPresent("x-missing".into()),
                200,
                json,
                false,
                true,
            ),
        ];
        for (check, status, body, _, _) in cases {
            let mut d = sample();
            d.checks = vec![check.clone()];
            let (bad, _) = go(&d, &Fake::ok(status, body), 1);
            assert!(!bad.ok, "{check:?} should fail");
        }
        for check in [
            Check::Status(vec![200, 204]),
            Check::BodyContains("ok".into()),
            Check::JsonEquals("/db/ok".into(), true.into()),
            Check::JsonEquals("".into(), serde_json::from_str(json).unwrap()),
            Check::HeaderPresent("x-VERSION".into()),
            Check::MaxLatency(Duration::from_millis(5)),
        ] {
            let mut d = sample();
            d.checks = vec![Check::Status(vec![200]), check.clone()];
            let (good, _) = go(&d, &Fake::ok(200, json), 1);
            assert!(good.ok, "{check:?} should pass: {good:?}");
        }
    }

    #[test]
    fn a_slow_answer_fails_the_latency_budget_and_a_run_past_the_timeout_fails() {
        let mut d = sample();
        d.checks = vec![
            Check::Status(vec![200]),
            Check::MaxLatency(Duration::from_millis(100)),
        ];
        assert!(
            go(&d, &Fake::ok(200, ""), 100).0.ok,
            "exactly on budget passes"
        );
        assert!(!go(&d, &Fake::ok(200, ""), 101).0.ok);
        d.checks = vec![Check::Status(vec![200])];
        d.timeout = Duration::from_secs(1);
        let (r, _) = go(&d, &Fake::ok(200, ""), 1500);
        assert!(!r.ok);
        assert!(r.failures.iter().any(|f| f.contains("timeout")), "{r:?}");
    }

    #[test]
    fn a_clock_that_steps_backward_gives_zero_latency_not_a_huge_one() {
        let ticks = Cell::new(2_000_000_000_i64);
        let backward = || {
            let v = ticks.get();
            ticks.set(v - 500_000_000);
            v
        };
        let sink = Collect::default();
        let r = run(&sample(), &Fake::ok(200, ""), &sink, &backward).unwrap();
        assert_eq!(r.latency, Duration::ZERO);
        assert!(r.ok, "{r:?}");
        let rows = sink.0.into_inner().unwrap();
        let Row::Span(s) = &rows[0] else { panic!() };
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn a_failure_reports_an_error_span_and_a_log_on_the_same_trace() {
        let mut d = sample();
        d.checks = vec![
            Check::Status(vec![200]),
            Check::BodyContains("ready".into()),
        ];
        let (r, rows) = go(&d, &Fake::ok(503, "down"), 1);
        assert_eq!(r.failures.len(), 2);
        assert_eq!(rows.len(), 2);
        let (Row::Span(s), Row::Log(l)) = (&rows[0], &rows[1]) else {
            panic!()
        };
        assert_eq!(s.status_code, 2);
        assert_eq!(s.attributes["probe.failures"], 2);
        assert_eq!(l.severity_number, 17);
        assert_eq!(l.trace_id.as_deref(), Some(s.trace_id.as_str()));
        assert_eq!(l.span_id.as_deref(), Some(s.span_id.as_str()));
        assert_eq!(l.validate(), Ok(()));
    }

    #[test]
    fn a_transport_error_is_a_failed_run_with_no_status() {
        let f = Fake {
            reply: Err("connection refused".into()),
            seen: RefCell::new(vec![]),
        };
        let (r, rows) = go(&sample(), &f, 1);
        assert!(!r.ok);
        assert_eq!(r.status, None);
        assert_eq!(r.failures[0], "transport failed");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn an_invalid_definition_never_reaches_the_transport() {
        let mut d = sample();
        d.checks.clear();
        let f = Fake::ok(200, "");
        let sink = Collect::default();
        assert!(run(&d, &f, &sink, &clock(1)).is_err());
        assert!(f.seen.borrow().is_empty());
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn no_secret_from_the_headers_the_url_or_the_bodies_reaches_the_telemetry() {
        let mut d = sample();
        d.url = "https://user:pw123@app.example.com/health?token=secret#frag".into();
        d.body = Some(b"request-secret-body".to_vec());
        d.checks = vec![Check::BodyContains("never".into())];
        let (_, rows) = go(&d, &Fake::ok(200, "response-secret-body"), 1);
        let dump = format!("{rows:?}");
        for leak in [
            "s3cret",
            "pw123",
            "token=secret",
            "frag",
            "request-secret-body",
            "response-secret-body",
            "user:",
        ] {
            assert!(!dump.contains(leak), "{leak} leaked: {dump}");
        }
        assert!(
            dump.contains("https://app.example.com/health"),
            "the address without secrets is kept"
        );
    }

    #[test]
    fn safe_url_strips_credentials_query_and_fragment() {
        assert_eq!(safe_url("http://a:b@h:81/p/q?x=1#f"), "http://h:81/p/q");
        assert_eq!(safe_url("https://h?x=1"), "https://h");
        assert_eq!(safe_url("https://h/p"), "https://h/p");
        assert_eq!(safe_url("https://user:p#ss@host/x"), "https://host/x");
        assert_eq!(safe_url("https://user:pa/ss@host/x"), "https://host/x");
    }

    #[test]
    fn json_numbers_compare_by_value_without_losing_large_integer_precision() {
        assert!(same_json_value(&json!(1), &json!(1.0)));
        assert!(same_json_value(&json!({"n": [1]}), &json!({"n": [1.0]})));
        assert!(!same_json_value(
            &json!(9007199254740993_u64),
            &json!(9007199254740992.0)
        ));
    }

    #[test]
    fn transport_error_text_cannot_reach_probe_telemetry() {
        let fake = Fake {
            reply: Err("https://user:hunter2@host/path?token=secret failed".into()),
            seen: RefCell::new(Vec::new()),
        };
        let (result, rows) = go(&sample(), &fake, 1);
        assert!(!result.ok);
        let dump = format!("{result:?} {rows:?}");
        assert!(!dump.contains("hunter2") && !dump.contains("token=secret"));
    }
}
