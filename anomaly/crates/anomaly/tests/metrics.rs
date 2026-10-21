//! The metric signal end to end: OTLP gauge, sum and histogram points posted to the receiver, stored through the
//! episodes store, and read back by name, labels and time range with their exemplar trace ids. Covers the
//! cardinality rule (a key outside the allowed set is dropped and counted, a request id never becomes a series),
//! the authority paths (no token, a wrong role, another tenant), the size limit, the exporter that forwards
//! metrics to a collector elsewhere, and the `metrics` agent command.
//!
//! `anomaly` links no sibling, so an in-memory driver stands in for Postgres. It evaluates the crate's own
//! statements with the semantics they have on Postgres: the primary key conflict, the name, tenant and time
//! filters, and the JSON containment of the label filter.

use anomaly::agent::{Agent, SCHEMA};
use anomaly::exporter::{Exporter, ExporterConfig};
use anomaly::metrics::{MetricQuery, SeriesRequest, METRIC_POINTS_SQL};
use anomaly::model::{Exemplar, MetricKind, MetricRow, Row};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use anomaly::query::{Caller, QueryError};
use anomaly::receiver::{
    Credential, Receiver, ReceiverConfig, Request, Server, JSON, METRICS_PATH, PROTOBUF,
};
use anomaly::store::{Database, Session, Store, StoreError, METRIC_COLS};
use prost::Message;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "dev-loop-token";
const TENANT: &str = "loop-dev";
const TRACE: &str = "abababababababababababababababab";
const SPAN: &str = "0101010101010101";

#[derive(Debug, Clone)]
struct Stored {
    tenant: String,
    name: String,
    series: String,
    kind: String,
    unit: String,
    time: i64,
    value: f64,
    labels: Value,
    exemplars: Value,
}

#[derive(Clone, Default)]
struct Fake {
    points: Arc<Mutex<Vec<Stored>>>,
}

struct FakeSession<'a>(&'a Fake);

fn contains(labels: &Value, filter: &Value) -> bool {
    filter
        .as_object()
        .unwrap()
        .iter()
        .all(|(k, v)| labels.get(k) == Some(v))
}

impl Session for FakeSession<'_> {
    fn execute(&mut self, _sql: &str) -> Result<(), StoreError> {
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        assert!(sql.starts_with("insert into episodes.metrics"), "{sql}");
        let mut points = self.0.points.lock().unwrap();
        let mut written = 0;
        for p in params.chunks(METRIC_COLS) {
            let text = |i: usize| p[i].unwrap().to_string();
            let row = Stored {
                tenant: text(0),
                name: text(1),
                series: text(2),
                kind: text(3),
                unit: text(4),
                time: text(8).parse().unwrap(),
                value: text(9).parse().unwrap(),
                labels: serde_json::from_str(p[11].unwrap()).unwrap(),
                exemplars: serde_json::from_str(p[12].unwrap()).unwrap(),
            };
            let key = |r: &Stored| (r.tenant.clone(), r.name.clone(), r.series.clone(), r.time);
            if !points.iter().any(|q| key(q) == key(&row)) {
                points.push(row);
                written += 1;
            }
        }
        Ok(written)
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        assert_eq!(sql, METRIC_POINTS_SQL);
        let name = params[0].unwrap();
        let tenant = params[1];
        let (from, to): (i64, i64) = (
            params[2].unwrap().parse().unwrap(),
            params[3].unwrap().parse().unwrap(),
        );
        let filter: Value = serde_json::from_str(params[4].unwrap()).unwrap();
        let limit: usize = params[5].unwrap().parse().unwrap();
        let mut rows: Vec<Stored> = self
            .0
            .points
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.name == name
                    && tenant.is_none_or(|t| r.tenant == t)
                    && (from..=to).contains(&r.time)
                    && contains(&r.labels, &filter)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| (&a.series, a.time).cmp(&(&b.series, b.time)));
        Ok(rows
            .into_iter()
            .take(limit)
            .map(|r| {
                vec![
                    Some(r.kind),
                    Some(r.unit),
                    Some(r.labels.to_string()),
                    Some(r.time.to_string()),
                    Some(r.value.to_string()),
                    Some(r.exemplars.to_string()),
                ]
            })
            .collect())
    }
}

impl Database for Fake {
    fn session(&self, _wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(FakeSession(self)))
    }
}

fn receiver(fake: &Fake) -> Receiver {
    let cfg = ReceiverConfig::new(vec![
        Credential::new(TENANT, TOKEN),
        Credential::new("loop-ci", "ci-token"),
    ]);
    Receiver::new(Store::new(Box::new(fake.clone())), cfg).unwrap()
}

fn request(token: Option<&str>, content_type: &str, body: Vec<u8>) -> Request {
    let mut headers = vec![("Content-Type".to_string(), content_type.to_string())];
    if let Some(t) = token {
        headers.push(("Authorization".into(), format!("Bearer {t}")));
    }
    Request {
        method: "POST".into(),
        path: METRICS_PATH.into(),
        headers,
        body,
    }
}

fn attr(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

fn exemplar(at: u64, value: f64) -> Value {
    json!({"timeUnixNano": at.to_string(), "asDouble": value, "traceId": TRACE, "spanId": SPAN,
           "filteredAttributes": [attr("request.id", "r-1")]})
}

/// A gauge, a sum and a histogram with an exemplar, from one service on one host.
fn payload() -> Value {
    json!({"resourceMetrics": [{
        "resource": {"attributes": [
            attr("service.name", "api"), attr("host.name", "h1"), attr("container.id", "c1"),
            attr("project", "shop"), attr("tenant.id", "someone-else"), attr("service.version", "1.2.3"),
        ]},
        "scopeMetrics": [{"metrics": [
            {"name": "system.cpu.utilization", "unit": "1", "gauge": {"dataPoints": [
                {"timeUnixNano": "1000", "asDouble": 0.25},
                {"timeUnixNano": "2000", "asDouble": 0.75, "exemplars": [exemplar(2000, 0.75)]},
            ]}},
            {"name": "http.server.requests", "unit": "{request}", "sum": {
                "aggregationTemporality": 2, "isMonotonic": true,
                "dataPoints": [{"timeUnixNano": "2000", "asInt": "7"}]}},
            {"name": "http.server.duration", "unit": "s", "histogram": {
                "aggregationTemporality": 1,
                "dataPoints": [{"timeUnixNano": "2000", "count": "4", "sum": 2.0, "min": 0.1, "max": 1.2,
                    "bucketCounts": ["1", "3"], "explicitBounds": [0.5], "exemplars": [exemplar(2000, 1.2)]}]}},
        ]}],
    }]})
}

fn operator() -> Caller {
    Caller::operator(["telemetry.read"])
}

fn range(name: &str, labels: &[(&str, &str)]) -> SeriesRequest {
    SeriesRequest {
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        from_unix_nano: 0,
        to_unix_nano: 10_000,
    }
}

fn query(fake: &Fake) -> MetricQuery {
    MetricQuery::new(Box::new(fake.clone()))
}

#[test]
fn a_gauge_a_sum_and_a_histogram_with_an_exemplar_read_back_by_query() {
    let fake = Fake::default();
    let r = receiver(&fake);
    let reply = r.handle(&request(
        Some(TOKEN),
        JSON,
        payload().to_string().into_bytes(),
    ));
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.body, b"{}", "a full success");

    let q = query(&fake);
    let gauge = q
        .series(
            &operator(),
            &range("system.cpu.utilization", &[("service.name", "api")]),
        )
        .unwrap();
    assert_eq!(gauge.series.len(), 1);
    let s = &gauge.series[0];
    assert_eq!(s.kind, MetricKind::Gauge);
    assert_eq!(s.unit, "1");
    assert_eq!(
        s.points
            .iter()
            .map(|p| (p.time_unix_nano, p.value))
            .collect::<Vec<_>>(),
        [(1000, 0.25), (2000, 0.75)]
    );
    assert_eq!((s.min(), s.max()), (0.25, 0.75));
    assert_eq!(s.exemplars.len(), 1);
    assert_eq!(
        (
            s.exemplars[0].trace_id.as_str(),
            s.exemplars[0].span_id.as_str()
        ),
        (TRACE, SPAN)
    );
    // The credential names the tenant, whatever the payload claimed.
    assert_eq!(s.labels["tenant.id"], TENANT);
    assert_eq!(s.labels["host.name"], "h1");

    let sum = q
        .series(&operator(), &range("http.server.requests", &[]))
        .unwrap();
    assert_eq!(sum.series[0].kind, MetricKind::Sum);
    assert_eq!(sum.series[0].points[0].value, 7.0);

    let hist = q
        .series(
            &operator(),
            &range("http.server.duration", &[("host.name", "h1")]),
        )
        .unwrap();
    assert_eq!(hist.series[0].kind, MetricKind::Histogram);
    assert_eq!(
        hist.series[0].points[0].value, 0.5,
        "the mean: sum over count"
    );
    assert_eq!(hist.series[0].exemplars[0].trace_id, TRACE);
    let stored = fake.points.lock().unwrap();
    assert_eq!(stored.len(), 4);

    // A time range and a label that match nothing return nothing.
    let mut early = range("system.cpu.utilization", &[]);
    early.to_unix_nano = 1500;
    assert_eq!(
        q.series(&operator(), &early).unwrap().series[0]
            .points
            .len(),
        1
    );
    let none = q
        .series(
            &operator(),
            &range("system.cpu.utilization", &[("host.name", "h2")]),
        )
        .unwrap();
    assert!(none.series.is_empty());
}

#[test]
fn protobuf_and_json_store_the_same_points() {
    let fake = Fake::default();
    let r = receiver(&fake);
    let wire: ExportMetricsServiceRequest = serde_json::from_value(payload()).unwrap();
    let reply = r.handle(&request(Some(TOKEN), PROTOBUF, wire.encode_to_vec()));
    assert_eq!(reply.status, 200);
    let gauge = query(&fake)
        .series(&operator(), &range("system.cpu.utilization", &[]))
        .unwrap();
    assert_eq!(gauge.series[0].points.len(), 2);
    assert_eq!(gauge.series[0].exemplars[0].trace_id, TRACE);
}

#[test]
fn a_retried_batch_does_not_duplicate_points() {
    let fake = Fake::default();
    let r = receiver(&fake);
    for _ in 0..2 {
        r.handle(&request(
            Some(TOKEN),
            JSON,
            payload().to_string().into_bytes(),
        ));
    }
    assert_eq!(fake.points.lock().unwrap().len(), 4);
}

/// Points that carry a request id and a user id, plus resource keys outside the allowed set.
fn noisy(requests: usize) -> Value {
    let points: Vec<Value> = (0..requests)
        .map(|n| {
            json!({"timeUnixNano": (1000 + n).to_string(), "asDouble": n as f64,
                   "attributes": [attr("http.request.id", &format!("req-{n}")), attr("user.id", &format!("u-{n}")),
                                  attr("host.name", "h1")]})
        })
        .collect();
    json!({"resourceMetrics": [{
        "resource": {"attributes": [attr("service.name", "api"), attr("service.version", "9")]},
        "scopeMetrics": [{"metrics": [{"name": "queue.depth", "gauge": {"dataPoints": points}}]}],
    }]})
}

#[test]
fn a_forbidden_attribute_key_is_dropped_and_counted() {
    let fake = Fake::default();
    let r = receiver(&fake);
    let reply = r.handle(&request(
        Some(TOKEN),
        JSON,
        noisy(50).to_string().into_bytes(),
    ));
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, b"{}", "a dropped key is not a rejected point");

    let result = query(&fake)
        .series(&operator(), &range("queue.depth", &[]))
        .unwrap();
    // Fifty request ids and fifty user ids make no series of their own.
    assert_eq!(result.series.len(), 1, "{:?}", result.series);
    assert_eq!(result.series[0].points.len(), 50);
    for point in fake.points.lock().unwrap().iter() {
        let keys: Vec<&String> = point.labels.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["host.name", "service.name", "tenant.id"],
            "{point:?}"
        );
    }
    let drops = r.label_drops();
    assert_eq!(drops.by_key["http.request.id"], 50);
    assert_eq!(drops.by_key["user.id"], 50);
    assert_eq!(drops.by_key["service.version"], 50);
    assert_eq!(drops.total, 150);
}

#[test]
fn a_label_value_that_is_not_a_short_string_is_dropped() {
    let fake = Fake::default();
    let r = receiver(&fake);
    let body = json!({"resourceMetrics": [{
        "resource": {"attributes": [attr("service.name", &"x".repeat(300)), attr("host.name", "h1")]},
        "scopeMetrics": [{"metrics": [{"name": "m", "gauge": {"dataPoints": [
            {"timeUnixNano": "5", "asDouble": 1.0,
             "attributes": [{"key": "project", "value": {"intValue": "3"}}]}]}}]}],
    }]});
    r.handle(&request(Some(TOKEN), JSON, body.to_string().into_bytes()));
    let drops = r.label_drops();
    assert_eq!(drops.by_key["service.name"], 1);
    assert_eq!(drops.by_key["project"], 1);
    let stored = fake.points.lock().unwrap();
    assert_eq!(
        stored[0].labels.as_object().unwrap().len(),
        2,
        "host.name and tenant.id remain"
    );
}

#[test]
fn the_store_refuses_a_row_built_with_a_forbidden_label() {
    let mut row = MetricRow {
        name: "m".into(),
        unit: String::new(),
        kind: MetricKind::Gauge,
        monotonic: false,
        temporality: 0,
        start_unix_nano: 0,
        time_unix_nano: 1,
        value: 1.0,
        histogram: Value::Null,
        labels: json!({"service.name": "api"}),
        exemplars: vec![Exemplar {
            trace_id: TRACE.into(),
            span_id: SPAN.into(),
            time_unix_nano: 1,
            value: 1.0,
        }],
    };
    assert!(row.validate().is_ok());
    row.labels = json!({"service.name": "api", "http.request.id": "r-1"});
    assert!(row.validate().is_err());
    let fake = Fake::default();
    let (written, rejected) = Store::new(Box::new(fake.clone()))
        .write(&[Row::Metric(row)])
        .unwrap();
    assert_eq!((written.metrics, rejected), (0, 1));
    assert!(fake.points.lock().unwrap().is_empty());
}

#[test]
fn unsupported_and_invalid_points_are_a_partial_success() {
    let fake = Fake::default();
    let r = receiver(&fake);
    let body = json!({"resourceMetrics": [{
        "resource": {"attributes": [attr("service.name", "api")]},
        "scopeMetrics": [{"metrics": [
            {"name": "ok", "gauge": {"dataPoints": [{"timeUnixNano": "5", "asDouble": 1.0}]}},
            {"name": "novalue", "gauge": {"dataPoints": [{"timeUnixNano": "5"}]}},
            {"name": "nohist", "histogram": {"dataPoints": [{"timeUnixNano": "5", "count": "0", "sum": 0.0}]}},
            {"name": "quantiles", "summary": {"dataPoints": [{"timeUnixNano": "5", "count": "1", "sum": 1.0}]}},
        ]}],
    }]});
    let reply = r.handle(&request(Some(TOKEN), JSON, body.to_string().into_bytes()));
    assert_eq!(reply.status, 200);
    let v: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(v["partialSuccess"]["rejectedDataPoints"], json!(3), "{v}");
    assert_eq!(fake.points.lock().unwrap().len(), 1);
}

#[test]
fn metrics_are_authenticated_and_size_limited_like_traces() {
    let fake = Fake::default();
    let body = payload().to_string().into_bytes();
    let r = receiver(&fake);
    assert_eq!(r.handle(&request(None, JSON, body.clone())).status, 401);
    assert_eq!(
        r.handle(&request(Some("wrong"), JSON, body.clone())).status,
        401
    );
    let mut get = request(Some(TOKEN), JSON, body.clone());
    get.method = "GET".into();
    assert_eq!(r.handle(&get).status, 405);
    assert_eq!(
        r.handle(&request(Some(TOKEN), "text/plain", body.clone()))
            .status,
        415
    );
    assert_eq!(
        r.handle(&request(Some(TOKEN), JSON, b"{not json".to_vec()))
            .status,
        400
    );
    assert!(
        fake.points.lock().unwrap().is_empty(),
        "nothing was written"
    );

    let mut cfg = ReceiverConfig::new(vec![Credential::new(TENANT, TOKEN)]);
    cfg.max_body_bytes = 256;
    let small = Receiver::new(Store::new(Box::new(fake.clone())), cfg).unwrap();
    assert_eq!(small.handle(&request(Some(TOKEN), JSON, body)).status, 413);
    assert!(fake.points.lock().unwrap().is_empty());
}

#[test]
fn a_reader_needs_the_role_and_a_tenant_reader_sees_only_its_tenant() {
    let fake = Fake::default();
    let r = receiver(&fake);
    r.handle(&request(
        Some(TOKEN),
        JSON,
        payload().to_string().into_bytes(),
    ));
    let other = payload().to_string().into_bytes();
    r.handle(&request(Some("ci-token"), JSON, other));
    let q = query(&fake);
    let ask = range("system.cpu.utilization", &[]);

    let nobody = Caller::operator(Vec::<String>::new());
    assert!(matches!(
        q.series(&nobody, &ask),
        Err(QueryError::Forbidden(_))
    ));

    assert_eq!(
        q.series(&operator(), &ask).unwrap().series.len(),
        2,
        "one series per tenant"
    );
    let mine = q
        .series(&Caller::tenant(TENANT, ["telemetry.read"]), &ask)
        .unwrap();
    assert_eq!(mine.series.len(), 1);
    assert_eq!(mine.series[0].labels["tenant.id"], TENANT);
    let nothing = q
        .series(&Caller::tenant("nobody", ["telemetry.read"]), &ask)
        .unwrap();
    assert!(nothing.series.is_empty());
}

#[test]
fn a_filter_on_a_key_outside_the_allowed_set_is_refused() {
    let fake = Fake::default();
    let q = query(&fake);
    for bad in [
        &[("http.request.id", "r")][..],
        &[("service.version", "1")][..],
    ] {
        assert!(matches!(
            q.series(&operator(), &range("m", bad)),
            Err(QueryError::InvalidQuery(_))
        ));
    }
    let mut backwards = range("m", &[]);
    backwards.to_unix_nano = -1;
    assert!(matches!(
        q.series(&operator(), &backwards),
        Err(QueryError::InvalidQuery(_))
    ));
    assert!(matches!(
        q.series(&operator(), &range("", &[])),
        Err(QueryError::InvalidQuery(_))
    ));
}

#[test]
fn a_long_series_is_truncated_and_says_so() {
    let fake = Fake::default();
    receiver(&fake).handle(&request(
        Some(TOKEN),
        JSON,
        noisy(10).to_string().into_bytes(),
    ));
    let result = query(&fake)
        .with_max_points(4)
        .series(&operator(), &range("queue.depth", &[]))
        .unwrap();
    assert!(result.truncated);
    assert_eq!(result.series[0].points.len(), 4);
}

fn collector(fake: &Fake) -> Server {
    receiver(fake)
        .serve(TcpListener::bind("127.0.0.1:0").unwrap())
        .unwrap()
}

fn metric_row(n: i64, labels: Value) -> MetricRow {
    MetricRow {
        name: "container.cpu.utilization".into(),
        unit: "1".into(),
        kind: MetricKind::Gauge,
        monotonic: false,
        temporality: 0,
        start_unix_nano: 0,
        time_unix_nano: 1000 * n,
        value: n as f64 / 10.0,
        histogram: Value::Null,
        labels,
        exemplars: vec![Exemplar {
            trace_id: TRACE.into(),
            span_id: SPAN.into(),
            time_unix_nano: 1000 * n,
            value: n as f64 / 10.0,
        }],
    }
}

#[test]
fn the_exporter_forwards_metrics_to_an_outside_collector() {
    let outside = Fake::default();
    let server = collector(&outside);
    let mut cfg = OtlpHttpConfig::new(server.endpoint());
    cfg.headers
        .push(("Authorization".into(), format!("Bearer {TOKEN}")));
    let exporter = Exporter::start_with(
        OtlpHttp::new(cfg).unwrap(),
        ExporterConfig {
            capacity: 100,
            batch: 100,
            interval: Duration::from_millis(10),
        },
    );
    let labels = json!({"service.name": "api", "host.name": "h1"});
    for n in 1..=3 {
        assert!(exporter.submit(Row::Metric(metric_row(n, labels.clone()))));
    }
    // A row with a forbidden label never leaves the process.
    assert!(exporter.submit(Row::Metric(metric_row(4, json!({"request.id": "r"})))));
    assert!(exporter.flush(Duration::from_secs(5)));
    let stats = exporter.stats();
    assert_eq!((stats.written_metrics, stats.rejected), (3, 1), "{stats:?}");

    let got = query(&outside)
        .series(
            &operator(),
            &range("container.cpu.utilization", &[("host.name", "h1")]),
        )
        .unwrap();
    assert_eq!(got.series.len(), 1);
    assert_eq!(got.series[0].points.len(), 3);
    assert_eq!(got.series[0].exemplars[0].trace_id, TRACE);
    assert_eq!(got.series[0].unit, "1");
}

fn agent(fake: &Fake, now: i64) -> Agent {
    let fake = fake.clone();
    Agent::new(move || Box::new(fake.clone()) as Box<dyn Database>, now)
}

#[test]
fn the_metrics_command_prints_a_summary_with_a_next_command_per_exemplar() {
    let fake = Fake::default();
    receiver(&fake).handle(&request(
        Some(TOKEN),
        JSON,
        payload().to_string().into_bytes(),
    ));
    let a = agent(&fake, 5_000);
    let reply = a
        .metrics(
            &operator(),
            "system.cpu.utilization",
            Some("api"),
            5_000,
            None,
            20,
        )
        .unwrap();
    let j = &reply.json;
    assert_eq!(j["schema"], SCHEMA);
    assert_eq!(j["command"], "metrics");
    assert_eq!(j["omitted"], 0);
    let item = &j["items"][0];
    assert_eq!(item["count"], 2);
    assert_eq!(
        (
            item["min"].as_f64(),
            item["max"].as_f64(),
            item["latest"].as_f64()
        ),
        (Some(0.25), Some(0.75), Some(0.75))
    );
    assert_eq!(
        item["exemplars"][0]["next"],
        format!("melt telemetry explain {TRACE}")
    );
    assert_eq!(item["next"], format!("melt telemetry explain {TRACE}"));
    assert!(
        !j.to_string().contains("req"),
        "no points and no request ids in the summary"
    );

    let empty = a
        .metrics(
            &operator(),
            "system.cpu.utilization",
            Some("db"),
            5_000,
            None,
            20,
        )
        .unwrap();
    assert!(empty.empty);
    let nobody = Caller::operator(Vec::<String>::new());
    assert!(a.metrics(&nobody, "m", None, 5_000, None, 20).is_err());
    assert!(a
        .metrics(&operator(), "m", None, 5_000, Some("c-1"), 20)
        .is_err());
}

#[test]
fn the_metrics_command_stays_inside_the_byte_budget_and_pages() {
    let fake = Fake::default();
    // Sixty hosts make sixty series.
    let resources: Vec<Value> = (0..60)
        .map(|h| {
            json!({"resource": {"attributes": [attr("service.name", "api"), attr("host.name", &format!("host-{h:02}"))]},
                   "scopeMetrics": [{"metrics": [{"name": "load", "gauge": {"dataPoints": [
                       {"timeUnixNano": "1000", "asDouble": h as f64,
                        "exemplars": [exemplar(1000, h as f64)]}]}}]}]})
        })
        .collect();
    let body = json!({"resourceMetrics": resources});
    receiver(&fake).handle(&request(Some(TOKEN), JSON, body.to_string().into_bytes()));
    let a = agent(&fake, 5_000).with_budget(2048);
    let first = a
        .metrics(&operator(), "load", None, 5_000, None, 200)
        .unwrap();
    assert!(first.json.to_string().len() <= 2048);
    let shown = first.json["shown"].as_u64().unwrap();
    let omitted = first.json["omitted"].as_u64().unwrap();
    assert!(
        shown > 0 && omitted > 0 && shown + omitted == 60,
        "{shown} {omitted}"
    );
    let cursor = first.json["next_cursor"].as_str().unwrap().to_string();
    assert!(first.json["next_command"]
        .as_str()
        .unwrap()
        .ends_with(&cursor));
    let second = a
        .metrics(&operator(), "load", None, 5_000, Some(&cursor), 200)
        .unwrap();
    assert_ne!(first.json["items"][0], second.json["items"][0]);
}
