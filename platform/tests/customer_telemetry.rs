//! Integration tests for feature `platform-customer-telemetry`.
//!
//! Test plan (`forgectl show-feature platform-customer-telemetry`): two tenants with an app project each emit traces
//! through the public ingest path and query them through the public API. A caller tries identity spoofing and
//! cross-tenant access. Telemetry is expired under a bounded, versioned retention policy. The telemetry store is
//! interrupted.
//!
//! What the emitters are, and what this suite does not observe. The emitter of the deploy trace is the very exporter
//! `melt deploy` wires (`melt_telemetry::exporter::to_otlp`) posting to the real Platform process. The workload
//! emitter is a plain OTLP/HTTP JSON client. Neither is a container: this sandbox has no Docker daemon, no grant
//! host and no cgroup delegation, so a deployed workload process is not exercised and "two real project workloads"
//! stays unobserved. The evidence is advisory for that part (see `platform/docs/architecture.md`, "Customer
//! telemetry").
//!
//! Defeat run: `a_telemetry_scope_taken_from_the_caller_leaks_across_tenants` arms `trust-caller-telemetry-scope` and
//! `telemetry-query-any-tenant` in the defeat build and shows the same privacy assertions fail there.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!(
            "proj-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Api {
    child: Child,
    origin: String,
    db: Connection,
    data_dir: PathBuf,
    db_name: String,
    _dir: Dir,
}

impl Api {
    /// Stop the server and start `exe`, the shipped or the defeat build, on the same database and data directory
    /// with `hooks` in `PLATFORM_DEFEAT`. The shipped build ignores the setting.
    fn rearm(&mut self, pg: &TestPg, exe: &Path, hooks: &str) {
        let cmd = platform_cmd(exe, pg, &self.db_name, &self.data_dir);
        let port = common::defeat::respawn(&mut self.child, cmd, hooks);
        self.origin = format!("http://127.0.0.1:{port}");
    }
}

/// The Platform build `exe` on `db`, with its data in `data_dir`.
fn platform_cmd(exe: &Path, pg: &TestPg, db: &str, data_dir: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data_dir)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .stderr(Stdio::null());
    cmd
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let data_dir = dir.0.join("data");
    let platform = || platform_cmd(common::defeat::shipped(), pg, db, &data_dir);
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        data_dir,
        db_name: db.to_string(),
        _dir: dir,
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn call(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    idempotency_key: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(k) = idempotency_key {
        req = req.set("Idempotency-Key", k);
    }
    for (name, val) in extra_headers {
        req = req.set(name, val);
    }
    let res = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    Reply {
        status: res.status(),
        body: res.into_string().unwrap(),
    }
}

struct Agent {
    token: String,
    tenant: String,
}

fn claim(origin: &str) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(origin);
    let token = common::recovery::claim(origin, &address).token;
    let me = call(
        &format!("{origin}/v1/me"),
        "GET",
        Some(&token),
        None,
        &[],
        None,
    )
    .json();
    Agent {
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
    }
}

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use melt_telemetry::exporter::{endpoint_is_safe, to_otlp, ExporterConfig};
use melt_telemetry::model::{Row, SpanRow};

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

fn hex_id(len: usize) -> String {
    let mut s = String::new();
    while s.len() < len {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s.truncate(len);
    s
}

fn attrs(v: &Value) -> Value {
    let list: Vec<Value> = v
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, val)| json!({ "key": k, "value": { "stringValue": val.as_str().unwrap() } }))
        .collect();
    Value::Array(list)
}

/// One OTLP/HTTP JSON trace export holding one span.
fn otlp_trace(trace: &str, span: &str, start_ns: i64, resource: Value, span_attrs: Value) -> Value {
    json!({ "resourceSpans": [{
        "resource": { "attributes": attrs(&resource) },
        "scopeSpans": [{ "scope": { "name": "test" }, "spans": [{
            "traceId": trace, "spanId": span, "name": "shop.request", "kind": 2,
            "startTimeUnixNano": start_ns.to_string(), "endTimeUnixNano": (start_ns + 1000).to_string(),
            "attributes": attrs(&span_attrs),
        }]}]
    }]})
}

fn otlp_log(trace: &str, at_ns: i64, resource: Value, body: &str) -> Value {
    json!({ "resourceLogs": [{
        "resource": { "attributes": attrs(&resource) },
        "scopeLogs": [{ "scope": { "name": "test" }, "logRecords": [{
            "timeUnixNano": at_ns.to_string(), "severityNumber": 17, "severityText": "ERROR",
            "body": { "stringValue": body }, "traceId": trace, "attributes": [],
        }]}]
    }]})
}

fn otlp_gauge(name: &str, at_ns: i64, resource: Value, point_attrs: Value, value: f64) -> Value {
    json!({ "resourceMetrics": [{
        "resource": { "attributes": attrs(&resource) },
        "scopeMetrics": [{ "scope": { "name": "test" }, "metrics": [{
            "name": name, "unit": "1",
            "gauge": { "dataPoints": [{
                "timeUnixNano": at_ns.to_string(), "asDouble": value, "attributes": attrs(&point_attrs),
            }]},
        }]}]
    }]})
}

fn post_otlp(
    origin: &str,
    signal: &str,
    token: &str,
    body: &Value,
    extra: &[(&str, &str)],
) -> Reply {
    call(
        &format!("{origin}/v1/telemetry/v1/{signal}"),
        "POST",
        Some(token),
        None,
        extra,
        Some(body),
    )
}

struct Tenant {
    agent: Agent,
    project: String,
    deployment: String,
    incarnation: String,
    ingest_token: String,
}

fn tenant_with_project(api: &Api, name: &str) -> Tenant {
    let agent = claim(&api.origin);
    let p = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": name })),
    );
    assert_eq!(p.status, 201, "{}", p.body);
    let project = p.json()["project_id"].as_str().unwrap().to_string();
    // The app service is off until it is enabled: enrollment refuses before that.
    let early = call(
        &format!("{}/v1/projects/{project}/deployments", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": "web", "egress": ["collector"] })),
    );
    assert_eq!(early.status, 409, "{}", early.body);
    assert_eq!(early.json()["error"], "service_not_enabled");
    let en = call(
        &format!("{}/v1/projects/{project}/services/app/enable", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(en.status, 200, "{}", en.body);
    // No explicit collector grant: nothing is minted. Another egress is not understood.
    let none = call(
        &format!("{}/v1/projects/{project}/deployments", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": "web" })),
    );
    assert_eq!(
        (none.status, none.json()["error"].clone()),
        (409, json!("collector_egress_not_granted"))
    );
    let other = call(
        &format!("{}/v1/projects/{project}/deployments", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": "web", "egress": ["collector", "queue-api"] })),
    );
    assert_eq!(
        (other.status, other.json()["error"].clone()),
        (400, json!("unsupported_egress"))
    );
    let ok = call(
        &format!("{}/v1/projects/{project}/deployments", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": "web", "egress": ["collector"] })),
    );
    assert_eq!(ok.status, 201, "{}", ok.body);
    let doc = ok.json();
    assert_eq!(doc["tenant_id"], agent.tenant);
    assert_eq!(doc["ingest"]["base_path"], "/v1/telemetry");
    Tenant {
        deployment: doc["deployment_id"].as_str().unwrap().to_string(),
        incarnation: doc["incarnation"].as_str().unwrap().to_string(),
        ingest_token: doc["ingest"]["token"].as_str().unwrap().to_string(),
        project,
        agent,
    }
}

fn get(api: &Api, t: &Agent, path: &str) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "GET",
        Some(&t.token),
        None,
        &[],
        None,
    )
}

fn audit_rows(api: &mut Api, action: &str) -> Vec<(String, String, Value)> {
    api.db
        .query(
            "select result, resource_id, coalesce(detail, '{}'::jsonb)::text from audit_log where action = $1 order by id",
            &[Some(action)],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| {
            (
                r[0].clone().unwrap(),
                r[1].clone().unwrap(),
                serde_json::from_str(&r[2].clone().unwrap()).unwrap(),
            )
        })
        .collect()
}

fn count(api: &mut Api, sql: &str) -> i64 {
    api.db.query(sql, &[]).unwrap().rows[0][0]
        .clone()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn the_exporter_a_deploy_uses_refuses_a_token_over_plain_http() {
    assert!(endpoint_is_safe("https://platform.example/v1/telemetry"));
    assert!(endpoint_is_safe("http://127.0.0.1:1/v1/telemetry"));
    assert!(!endpoint_is_safe("http://platform.example/v1/telemetry"));
    let err = to_otlp(
        "http://platform.example/v1/telemetry",
        "t",
        ExporterConfig::default(),
    )
    .err()
    .expect("refused");
    assert!(err.contains("loopback"), "{err}");
}

#[test]
fn two_tenants_emit_query_spoof_cross_tenant_expire_and_interrupt() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "cust_telemetry");
    let a = tenant_with_project(&api, "shop-a");
    let b = tenant_with_project(&api, "shop-b");
    assert_ne!(a.agent.tenant, b.agent.tenant);
    let recent = now_ns() - 5_000_000_000;

    // ---- Collection. B's deploy emitter is the exporter `melt deploy` wires, posting to Platform. ----
    let exporter = to_otlp(
        &format!("{}/v1/telemetry", api.origin),
        &b.ingest_token,
        ExporterConfig {
            capacity: 100,
            batch: 10,
            interval: Duration::from_millis(100),
        },
    )
    .unwrap();
    let b_deploy_trace = hex_id(32);
    exporter.submit(Row::Span(SpanRow {
        trace_id: b_deploy_trace.clone(),
        span_id: hex_id(16),
        parent_span_id: None,
        name: "melt.runtime.deploy".into(),
        kind: 1,
        start_unix_nano: recent,
        end_unix_nano: recent + 1_000,
        status_code: 1,
        status_message: None,
        // The emitter claims A's tenant, A's project and a foreign incarnation. The server decides.
        attributes: json!({ "melt.tenant": a.agent.tenant, "melt.step": "deploy" }),
        resource: json!({
            "service.name": "melt-runtime",
            "tenant.id": a.agent.tenant,
            "project": a.project,
            "deployment.id": a.deployment,
            "fastenv.incarnation": a.incarnation,
        }),
        events: json!([]),
    }));
    assert!(
        exporter.flush(Duration::from_secs(10)),
        "the deploy span was not delivered"
    );
    assert_eq!(exporter.stats().flush_errors, 0);

    // A workload speaking OTLP, with the same hostile claims on spans, logs and metrics.
    let b_trace = hex_id(32);
    let hostile = json!({
        "service.name": "shop", "tenant.id": a.agent.tenant, "project": a.project,
        "deployment.id": a.deployment, "fastenv.incarnation": a.incarnation,
    });
    let r = post_otlp(
        &api.origin,
        "traces",
        &b.ingest_token,
        &otlp_trace(
            &b_trace,
            &hex_id(16),
            recent,
            hostile.clone(),
            json!({ "fastenv.principal": "root", "melt.project": a.project, "http.route": "/orders" }),
        ),
        // Defeat-only headers: the shipped build ignores them.
        &[
            ("x-telemetry-tenant", &a.agent.tenant),
            ("x-telemetry-project", &a.project),
        ],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = post_otlp(
        &api.origin,
        "logs",
        &b.ingest_token,
        &otlp_log(&b_trace, recent, hostile.clone(), "order failed"),
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = post_otlp(
        &api.origin,
        "metrics",
        &b.ingest_token,
        &otlp_gauge(
            "shop.queue.depth",
            recent,
            hostile,
            json!({ "project": a.project }),
            7.0,
        ),
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    // A's own workload.
    let a_trace = hex_id(32);
    let a_res = json!({ "service.name": "shop" });
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &a.ingest_token,
            &otlp_trace(&a_trace, &hex_id(16), recent, a_res.clone(), json!({})),
            &[]
        )
        .status,
        200
    );
    assert_eq!(
        post_otlp(
            &api.origin,
            "logs",
            &a.ingest_token,
            &otlp_log(&a_trace, recent, a_res, "a log"),
            &[]
        )
        .status,
        200
    );

    // Auth on the write path.
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            "pft_nottoken",
            &otlp_trace(&hex_id(32), &hex_id(16), recent, json!({}), json!({})),
            &[]
        )
        .status,
        401
    );
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &a.agent.token,
            &otlp_trace(&hex_id(32), &hex_id(16), recent, json!({}), json!({})),
            &[]
        )
        .status,
        401,
        "a session token is not an ingest token"
    );

    // ---- Attribution is the server's, whatever the emitter claimed. ----
    let t = get(
        &api,
        &b.agent,
        &format!("/v1/projects/{}/telemetry/traces/{b_trace}", b.project),
    );
    assert_eq!(t.status, 200, "{}", t.body);
    let doc = t.json();
    let span = &doc["spans"][0];
    assert_eq!(span["resource"]["tenant.id"], b.agent.tenant);
    assert_eq!(span["resource"]["project"], b.project);
    assert_eq!(span["resource"]["deployment.id"], b.deployment);
    assert_eq!(span["resource"]["fastenv.incarnation"], b.incarnation);
    assert!(span["attributes"].get("fastenv.principal").is_none());
    assert!(span["attributes"].get("melt.project").is_none());
    assert_eq!(span["attributes"]["http.route"], "/orders");
    assert_eq!(doc["logs"][0]["resource"]["project"], b.project);
    let d = get(
        &api,
        &b.agent,
        &format!(
            "/v1/projects/{}/telemetry/traces/{b_deploy_trace}",
            b.project
        ),
    )
    .json();
    assert_eq!(d["spans"][0]["name"], "melt.runtime.deploy");
    assert_eq!(d["spans"][0]["resource"]["tenant.id"], b.agent.tenant);
    assert_eq!(d["spans"][0]["resource"]["deployment.id"], b.deployment);

    // Logs and metrics, scoped to the project and the deployment.
    let l = get(
        &api,
        &b.agent,
        &format!(
            "/v1/projects/{}/telemetry/logs?deployment={}",
            b.project, b.deployment
        ),
    )
    .json();
    assert_eq!(l["logs"].as_array().unwrap().len(), 1, "{l}");
    assert_eq!(l["logs"][0]["body"], "order failed");
    let none = get(
        &api,
        &b.agent,
        &format!(
            "/v1/projects/{}/telemetry/logs?deployment={}",
            b.project, a.deployment
        ),
    )
    .json();
    assert!(none["logs"].as_array().unwrap().is_empty(), "{none}");
    let m = get(
        &api,
        &b.agent,
        &format!(
            "/v1/projects/{}/telemetry/metrics?name=shop.queue.depth",
            b.project
        ),
    )
    .json();
    assert_eq!(m["series"].as_array().unwrap().len(), 1, "{m}");
    assert_eq!(m["series"][0]["labels"]["project"], b.project);
    assert_eq!(m["series"][0]["labels"]["tenant.id"], b.agent.tenant);
    assert_eq!(m["series"][0]["points"][0][1], 7.0);
    let bad = get(
        &api,
        &b.agent,
        &format!("/v1/projects/{}/telemetry/metrics", b.project),
    );
    assert_eq!(bad.status, 400);

    // ---- Privacy: A reads nothing of B's, by project, by trace id, by log and by metric. ----
    let own = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/traces/{a_trace}", a.project),
    );
    assert_eq!(own.status, 200, "{}", own.body);
    assert_eq!(
        own.json()["spans"][0]["resource"]["tenant.id"],
        a.agent.tenant
    );
    for trace in [&b_trace, &b_deploy_trace] {
        let r = get(
            &api,
            &a.agent,
            &format!("/v1/projects/{}/telemetry/traces/{trace}", a.project),
        );
        assert_eq!(r.status, 404, "A read B's trace {trace}: {}", r.body);
    }
    let r = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/logs", a.project),
    )
    .json();
    assert!(
        r["logs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["body"] == "a log"),
        "{r}"
    );
    let r = get(
        &api,
        &a.agent,
        &format!(
            "/v1/projects/{}/telemetry/metrics?name=shop.queue.depth",
            a.project
        ),
    )
    .json();
    assert!(
        r["series"].as_array().unwrap().is_empty(),
        "A read B's metric: {r}"
    );
    // Naming B's project is a denial, answered like a project that does not exist, and audited.
    for kind in [
        "traces/".to_string() + &b_trace,
        "logs".into(),
        "metrics?name=shop.queue.depth".into(),
    ] {
        let r = get(
            &api,
            &a.agent,
            &format!("/v1/projects/{}/telemetry/{kind}", b.project),
        );
        assert_eq!(r.status, 404, "{kind}: {}", r.body);
    }
    let denied = audit_rows(&mut api, "telemetry.query_denied");
    assert_eq!(denied.len(), 3);
    assert!(denied.iter().all(|(res, id, d)| res == "denied"
        && *id == b.project
        && d["tenant_id"] == a.agent.tenant));
    // Not B's deployment either: A cannot enroll another incarnation under B's deployment, nor revoke B's.
    let r = call(
        &format!(
            "{}/v1/projects/{}/deployments/{}/incarnations",
            api.origin, b.project, b.deployment
        ),
        "POST",
        Some(&a.agent.token),
        None,
        &[],
        Some(&json!({ "egress": ["collector"] })),
    );
    assert_eq!(r.status, 404, "{}", r.body);
    let r = call(
        &format!(
            "{}/v1/projects/{}/deployments/{}/incarnations/{}/revoke",
            api.origin, b.project, b.deployment, b.incarnation
        ),
        "POST",
        Some(&a.agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    // Unauthenticated, and a development token (not an agent) never read.
    let r = call(
        &format!("{}/v1/projects/{}/telemetry/logs", api.origin, b.project),
        "GET",
        None,
        None,
        &[],
        None,
    );
    assert_eq!(r.status, 401);
    let dev = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some("0123456789abcdef0123456789abcdef"),
        None,
        &[],
        Some(&json!({ "sub": "dev1", "scopes": ["git:read"] })),
    );
    if dev.status == 200 || dev.status == 201 {
        let t = dev.json()["token"].as_str().unwrap().to_string();
        let r = call(
            &format!("{}/v1/projects/{}/telemetry/logs", api.origin, b.project),
            "GET",
            Some(&t),
            None,
            &[],
            None,
        );
        assert_eq!(r.status, 403, "{}", r.body);
    }

    // The spoof was recorded as a denial, per incarnation.
    let spoof = audit_rows(&mut api, "telemetry.ingest.denied");
    let overwritten: Vec<_> = spoof
        .iter()
        .filter(|(_, _, d)| d["reason"] == "reserved_attributes_overwritten")
        .collect();
    assert!(!overwritten.is_empty(), "{spoof:?}");
    assert!(overwritten.iter().all(|(res, dep, d)| res == "denied"
        && *dep == b.deployment
        && d["tenant_id"] == b.agent.tenant
        && d["incarnation"] == b.incarnation));
    let keys: Vec<String> = overwritten
        .iter()
        .flat_map(|(_, _, d)| {
            d["detail"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| k.as_str().unwrap().to_string())
        })
        .collect();
    for k in [
        "project",
        "deployment.id",
        "fastenv.principal",
        "melt.project",
    ] {
        assert!(keys.iter().any(|x| x == k), "{k} missing from {keys:?}");
    }
    assert!(spoof.iter().any(|(_, _, d)| d["reason"] == "unknown_token"));
    // Nothing of B's is stored under A's tenant.
    assert_eq!(count(&mut api, &format!("select count(*) from episodes.spans where tenant = '{}' and trace_id in ('{b_trace}', '{b_deploy_trace}')", a.agent.tenant)), 0);

    // ---- Revocation of the collector grant. ----
    let rv = call(
        &format!(
            "{}/v1/projects/{}/deployments/{}/incarnations/{}/revoke",
            api.origin, b.project, b.deployment, b.incarnation
        ),
        "POST",
        Some(&b.agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(rv.status, 200, "{}", rv.body);
    let r = post_otlp(
        &api.origin,
        "traces",
        &b.ingest_token,
        &otlp_trace(&hex_id(32), &hex_id(16), recent, json!({}), json!({})),
        &[],
    );
    assert_eq!(
        (r.status, r.json()["error"].clone()),
        (403, json!("collector_grant_revoked"))
    );
    let revoked = audit_rows(&mut api, "telemetry.ingest.denied");
    assert!(revoked
        .iter()
        .any(|(_, _, d)| d["reason"] == "collector_grant_revoked"
            && d["incarnation"] == b.incarnation));
    // A new incarnation of the same deployment gets its own token and attribution.
    let inc = call(
        &format!(
            "{}/v1/projects/{}/deployments/{}/incarnations",
            api.origin, b.project, b.deployment
        ),
        "POST",
        Some(&b.agent.token),
        None,
        &[],
        Some(&json!({ "egress": ["collector"] })),
    );
    assert_eq!(inc.status, 201, "{}", inc.body);
    let (b_inc2, b_tok2) = (
        inc.json()["incarnation"].as_str().unwrap().to_string(),
        inc.json()["ingest"]["token"].as_str().unwrap().to_string(),
    );
    assert_ne!(b_inc2, b.incarnation);
    let t2 = hex_id(32);
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &b_tok2,
            &otlp_trace(&t2, &hex_id(16), recent, json!({}), json!({})),
            &[]
        )
        .status,
        200
    );
    let got = get(
        &api,
        &b.agent,
        &format!("/v1/projects/{}/telemetry/traces/{t2}", b.project),
    )
    .json();
    assert_eq!(got["spans"][0]["resource"]["fastenv.incarnation"], b_inc2);
    // Disabling the app service denies the write, too.
    let off = call(
        &format!(
            "{}/v1/projects/{}/services/app/disable",
            api.origin, a.project
        ),
        "POST",
        Some(&a.agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(off.status, 200, "{}", off.body);
    let r = post_otlp(
        &api.origin,
        "traces",
        &a.ingest_token,
        &otlp_trace(&hex_id(32), &hex_id(16), recent, json!({}), json!({})),
        &[],
    );
    assert_eq!(
        (r.status, r.json()["error"].clone()),
        (403, json!("service_not_enabled"))
    );
    call(
        &format!(
            "{}/v1/projects/{}/services/app/enable",
            api.origin, a.project
        ),
        "POST",
        Some(&a.agent.token),
        None,
        &[],
        None,
    );

    // ---- Retention: bounded, versioned, per tenant, audited. ----
    let put = |ag: &Agent, v: Value| {
        call(
            &format!("{}/v1/telemetry/retention", api.origin),
            "POST",
            Some(&ag.token),
            None,
            &[],
            Some(&v),
        )
    };
    for days in [json!(0), json!(91), json!("7"), json!(null), json!(1.5)] {
        let r = put(&b.agent, json!({ "days": days }));
        assert_eq!(r.status, 400, "{days}: {}", r.body);
        assert_eq!(r.json()["error"], "retention_out_of_bounds");
    }
    let r = get(&api, &b.agent, "/v1/telemetry/retention").json();
    assert_eq!(
        (
            r["version"].as_i64(),
            r["days"].as_i64(),
            r["default"].as_bool()
        ),
        (Some(0), Some(30), Some(true))
    );
    // Old rows for both tenants: 10 days old. B keeps 7 days, A keeps the default 30.
    let old = now_ns() - 10 * 86_400 * 1_000_000_000;
    let (b_old, a_old) = (hex_id(32), hex_id(32));
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &b_tok2,
            &otlp_trace(&b_old, &hex_id(16), old, json!({}), json!({})),
            &[]
        )
        .status,
        200
    );
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &a.ingest_token,
            &otlp_trace(&a_old, &hex_id(16), old, json!({}), json!({})),
            &[]
        )
        .status,
        200
    );
    assert_eq!(put(&b.agent, json!({ "days": 30 })).json()["version"], 1);
    let v2 = put(&b.agent, json!({ "days": 7 }));
    assert_eq!(
        (
            v2.status,
            v2.json()["version"].as_i64(),
            v2.json()["days"].as_i64()
        ),
        (200, Some(2), Some(7))
    );
    let h = get(&api, &b.agent, "/v1/telemetry/retention").json();
    assert_eq!(
        (h["version"].as_i64(), h["days"].as_i64()),
        (Some(2), Some(7))
    );
    assert_eq!(h["history"].as_array().unwrap().len(), 2);
    assert_eq!(
        get(&api, &a.agent, "/v1/telemetry/retention").json()["version"],
        0,
        "B's policy is not A's"
    );
    let ex = call(
        &format!("{}/v1/telemetry/retention/expire", api.origin),
        "POST",
        Some(&b.agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(ex.status, 200, "{}", ex.body);
    assert_eq!(ex.json()["version"], 2);
    assert_eq!(ex.json()["removed"]["spans"], 1, "{}", ex.body);
    assert_eq!(
        get(
            &api,
            &b.agent,
            &format!("/v1/projects/{}/telemetry/traces/{b_old}", b.project)
        )
        .status,
        404
    );
    assert_eq!(
        get(
            &api,
            &b.agent,
            &format!("/v1/projects/{}/telemetry/traces/{t2}", b.project)
        )
        .status,
        200,
        "recent rows stay"
    );
    assert_eq!(
        get(
            &api,
            &a.agent,
            &format!("/v1/projects/{}/telemetry/traces/{a_old}", a.project)
        )
        .status,
        200,
        "A's rows are untouched"
    );
    let ex = audit_rows(&mut api, "telemetry.retention.expire");
    assert_eq!(ex.len(), 1);
    assert!(
        ex[0].2["version"] == 2
            && ex[0].2["days"] == 7
            && ex[0].2["removed"]["spans"] == 1
            && ex[0].2["tenant_id"] == b.agent.tenant
    );
    let set = audit_rows(&mut api, "telemetry.retention.set");
    assert_eq!(set.len(), 2);
    assert!(audit_rows(&mut api, "telemetry.collector.enroll").len() >= 3);

    // ---- The store is interrupted: the writer is told to retry, nothing is stored, nothing duplicates. ----
    api.db
        .batch_execute("alter table episodes.spans rename to spans_away")
        .unwrap();
    let down = hex_id(32);
    let body = otlp_trace(&down, &hex_id(16), recent, json!({}), json!({}));
    let r = call(
        &format!("{}/v1/telemetry/v1/traces", api.origin),
        "POST",
        Some(&a.ingest_token),
        None,
        &[],
        Some(&body),
    );
    assert_eq!(r.status, 503, "{}", r.body);
    let down_exporter = to_otlp(
        &format!("{}/v1/telemetry", api.origin),
        &a.ingest_token,
        ExporterConfig {
            capacity: 10,
            batch: 10,
            interval: Duration::from_millis(50),
        },
    )
    .unwrap();
    let held = hex_id(32);
    down_exporter.submit(Row::Span(SpanRow {
        trace_id: held.clone(),
        span_id: hex_id(16),
        parent_span_id: None,
        name: "melt.runtime.deploy".into(),
        kind: 1,
        start_unix_nano: recent,
        end_unix_nano: recent + 5,
        status_code: 1,
        status_message: None,
        attributes: json!({}),
        resource: json!({ "service.name": "melt-runtime" }),
        events: json!([]),
    }));
    let started = Instant::now();
    assert!(
        !down_exporter.flush(Duration::from_millis(600)),
        "a down store cannot drain"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the exporter must not hang the deploy"
    );
    assert!(down_exporter.stats().flush_errors > 0);
    api.db
        .batch_execute("alter table episodes.spans_away rename to spans")
        .unwrap();
    assert!(
        down_exporter.flush(Duration::from_secs(10)),
        "the held span is delivered once the store is back"
    );
    assert_eq!(
        count(
            &mut api,
            &format!("select count(*) from episodes.spans where trace_id = '{held}'")
        ),
        1
    );
    assert_eq!(
        count(
            &mut api,
            &format!("select count(*) from episodes.spans where trace_id = '{down}'")
        ),
        0
    );
    let r = call(
        &format!("{}/v1/telemetry/v1/traces", api.origin),
        "POST",
        Some(&a.ingest_token),
        None,
        &[],
        Some(&body),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        &format!("{}/v1/telemetry/v1/traces", api.origin),
        "POST",
        Some(&a.ingest_token),
        None,
        &[],
        Some(&body),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        count(
            &mut api,
            &format!("select count(*) from episodes.spans where trace_id = '{down}'")
        ),
        1,
        "a retried batch does not duplicate"
    );
}

#[test]
fn a_telemetry_scope_taken_from_the_caller_leaks_across_tenants() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "cust_telemetry_defeat");
    let a = tenant_with_project(&api, "shop-a");
    let b = tenant_with_project(&api, "shop-b");
    let recent = now_ns() - 5_000_000_000;
    // The shipped build: headers naming A's tenant and project move nothing to A.
    let t = hex_id(32);
    let r = post_otlp(
        &api.origin,
        "traces",
        &b.ingest_token,
        &otlp_trace(
            &t,
            &hex_id(16),
            recent,
            json!({ "service.name": "shop" }),
            json!({}),
        ),
        &[
            ("x-telemetry-tenant", &a.agent.tenant),
            ("x-telemetry-project", &a.project),
        ],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/traces/{t}", a.project),
    );
    assert_eq!(
        seen.status, 404,
        "the shipped build trusted the caller: {}",
        seen.body
    );
    assert_eq!(
        get(
            &api,
            &b.agent,
            &format!("/v1/projects/{}/telemetry/traces/{t}", b.project)
        )
        .status,
        200
    );

    // The defeat build, one hook at a time on the same database and data directory.
    let defeat = common::defeat::build();
    api.rearm(&pg, defeat, "trust-caller-telemetry-scope");
    let t = hex_id(32);
    let r = post_otlp(
        &api.origin,
        "traces",
        &b.ingest_token,
        &otlp_trace(
            &t,
            &hex_id(16),
            recent,
            json!({ "service.name": "shop" }),
            json!({}),
        ),
        &[
            ("x-telemetry-tenant", &a.agent.tenant),
            ("x-telemetry-project", &a.project),
        ],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/traces/{t}", a.project),
    );
    assert_eq!(
        seen.status, 200,
        "defeat: trusting the caller's tenant must put B's span in A's view: {}",
        seen.body
    );
    assert_eq!(
        seen.json()["spans"][0]["resource"]["tenant.id"],
        a.agent.tenant
    );

    api.rearm(&pg, defeat, "telemetry-query-any-tenant");
    let t = hex_id(32);
    assert_eq!(
        post_otlp(
            &api.origin,
            "traces",
            &b.ingest_token,
            &otlp_trace(&t, &hex_id(16), recent, json!({}), json!({})),
            &[]
        )
        .status,
        200
    );
    let seen = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/traces/{t}", a.project),
    );
    assert_eq!(
        seen.status, 200,
        "defeat: a query across tenants must show B's span to A: {}",
        seen.body
    );
    assert_eq!(
        seen.json()["spans"][0]["resource"]["tenant.id"],
        b.agent.tenant
    );
}
