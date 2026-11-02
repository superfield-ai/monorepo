//! The client tier end to end. A real headless Chromium loads a Melt page that includes the browser module,
//! clicks one action that calls the API, throws one error, and tries to forge a tenant. The test reads the
//! `episodes` store on real Postgres and finds the page-load, API-call and error spans with the session's
//! tenant, and one trace that holds both the browser span and the server span of the same API call.
//!
//! The second half needs no browser. It posts bodies to the same endpoint against a capturing receiver: a body
//! over the cap, a body with an email address in a span name, a request with no session, and a burst.
//! Defeat runs: take the `scrub_str` call out of `rebuild_span` (src/client.rs) and `email_in_a_name_is_scrubbed`
//! fails. Let every attribute through (skip the `ALLOWED_ATTRIBUTES` check) and the
//! Chromium test fails on the forged `tenant-b` attribute. The row's tenant column stays the session's either way,
//! because the receiver takes it from the credential.

use melt_core::{Config, Redacted};
use melt_data::init::{default_roles, run, InitPlan};
use melt_http::{full, header, Method, Router, Server, SetCookie, StatusCode};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use melt_telemetry::client::{
    ClientTelemetry, ClientTelemetryConfig, Session, DEFAULT_MAX_BODY, SCRIPT_ROUTE, TRACES_ROUTE,
};
use melt_telemetry::collector::{
    seed, Collector, CollectorConfig, CREDENTIALS_KEY, LISTEN_KEY, PRUNE_INTERVAL_KEY,
    RETENTION_KEY,
};
use melt_telemetry::exporter::{to_otlp, ExporterConfig};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const A: &str = "tenant-a";
const B: &str = "tenant-b";
const A_TOKEN: &str = "tenant-a-token-1";
const B_TOKEN: &str = "tenant-b-token-1";
const SESSION_COOKIE: &str = "sid";
const SESSION: &str = "ada-session-1";
const EMAIL: &str = "ada.lovelace@example.com";

const PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Orders</title>
<script type="module" src="/telemetry/melt-telemetry.js"></script></head>
<body>
<h1>Orders</h1>
<p role="status" id="state">idle</p>
<button id="load">Load orders</button>
<button id="break">Break page</button>
<button id="forge">Forge tenant</button>
<script>
const state = document.getElementById("state");
document.getElementById("load").onclick = async () => {
  const res = await fetch("/api/orders?customer=ada", { headers: { "x-test": "1" } });
  state.textContent = "loaded " + (await res.text());
};
document.getElementById("break").onclick = () => {
  setTimeout(() => { throw new Error("cannot open order for ada.lovelace@example.com"); }, 0);
  state.textContent = "broken";
};
document.getElementById("forge").onclick = async () => {
  const span = (name) => ({
    traceId: "ffffffffffffffffffffffffffffffff", spanId: "eeeeeeeeeeeeeeee", name,
    kind: 1, startTimeUnixNano: String(Date.now() * 1000000), endTimeUnixNano: String(Date.now() * 1000000 + 1000),
    attributes: [
      { key: "tenant.id", value: { stringValue: "tenant-b" } },
      { key: "enduser.pseudo.id", value: { stringValue: "forged-user" } },
      { key: "url.path", value: { stringValue: "/forged" } },
    ],
  });
  const body = { tenant: "tenant-b", resourceSpans: [{
    resource: { attributes: [
      { key: "tenant.id", value: { stringValue: "tenant-b" } },
      { key: "service.name", value: { stringValue: "forged-service" } },
    ] },
    scopeSpans: [{ spans: [span("forged.span")] }],
  }] };
  const res = await fetch("/telemetry/v1/traces", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  state.textContent = "forged " + res.status;
};
</script>
</body></html>
"#;

fn session_of(req: &melt_http::Request) -> Option<Session> {
    (req.cookie(SESSION_COOKIE).as_deref() == Some(SESSION)).then(|| Session {
        tenant: A.into(),
        principal: EMAIL.into(),
    })
}

fn page_response() -> melt_http::Response {
    let mut res = http::Response::new(full(PAGE));
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    SetCookie::new(SESSION_COOKIE, SESSION)
        .unwrap()
        .apply(&mut res);
    res
}

fn app(telemetry: Arc<ClientTelemetry>) -> Router {
    let router = Router::new()
        .get("/", |_| async { page_response() })
        .get("/api/orders", |_| async {
            melt_http::text(StatusCode::OK, "3 orders")
        });
    telemetry.mount(router, session_of)
}

async fn serve(server: Server) -> (String, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{addr}"), stop)
}

fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn start_collector(pg: &TestPg) -> Collector {
    let roles = default_roles()
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    seed(&opts(pg, USER, &pg.password, "superfield_app"), "app_rw").unwrap();
    let pairs = vec![
        ("MELT_DB_HOST", pg.host.to_string()),
        ("MELT_DB_PORT", pg.port.to_string()),
        ("MELT_DB_USER", "app_rw".into()),
        ("MELT_DB_PASSWORD", "pw".into()),
        ("MELT_DB_NAME", "superfield_app".into()),
        (LISTEN_KEY, "127.0.0.1:0".into()),
        (CREDENTIALS_KEY, format!("{A}:{A_TOKEN},{B}:{B_TOKEN}")),
        (RETENTION_KEY, "1h".into()),
        (PRUNE_INTERVAL_KEY, "1h".into()),
    ];
    let cfg = CollectorConfig::from_config(&Config::from_pairs(pairs), &|_| Err("no file".into()))
        .unwrap();
    Collector::start(cfg, |_| {}).unwrap()
}

type Rows = Vec<Vec<Option<String>>>;

fn spans(pg: &TestPg) -> Rows {
    let mut conn = Connection::connect(&opts(pg, USER, &pg.password, "superfield_app")).unwrap();
    conn.query(
        "select name, tenant, trace_id, span_id, coalesce(parent_span_id,''), attributes::text, resource::text, status_code::text \
         from episodes.spans order by start_unix_nano",
        &[],
    )
    .unwrap()
    .rows
}

fn wait_for_spans(pg: &TestPg, ready: impl Fn(&Rows) -> bool) -> Rows {
    let limit = Instant::now() + Duration::from_secs(30);
    loop {
        let rows = spans(pg);
        if ready(&rows) || Instant::now() > limit {
            return rows;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn named<'a>(rows: &'a Rows, name: &str) -> Vec<&'a Vec<Option<String>>> {
    rows.iter()
        .filter(|r| r[0].as_deref() == Some(name))
        .collect()
}

fn cell(r: &[Option<String>], i: usize) -> &str {
    r[i].as_deref().unwrap_or("")
}

#[tokio::test(flavor = "multi_thread")]
async fn chromium_page_reports_load_api_call_and_error_with_the_session_tenant() {
    let pg = tokio::task::spawn_blocking(|| start()).await.unwrap();
    let pg = Arc::new(pg);
    let p2 = pg.clone();
    let collector = tokio::task::spawn_blocking(move || start_collector(&p2))
        .await
        .unwrap();
    let endpoint = collector.endpoint();

    let telemetry = Arc::new(
        ClientTelemetry::new(ClientTelemetryConfig::new(
            &endpoint,
            vec![(A.into(), A_TOKEN.into()), (B.into(), B_TOKEN.into())],
        ))
        .unwrap(),
    );
    // The app's own server spans go to the same receiver as tenant A, as a deployed Melt app's exporter would.
    let exporter = Arc::new(to_otlp(&endpoint, A_TOKEN, ExporterConfig::default()).unwrap());
    let resource = melt_telemetry::conventions::Resource::new("melt-app", "0.1.0", A, "melt");
    let sink = exporter.clone();
    let server = Server::new(app(telemetry)).on_span(Arc::new(move |s| {
        sink.submit(melt_telemetry::model::Row::Span(s.to_row(&resource)));
    }));
    let (base, stop) = serve(server).await;

    let url = format!("{base}/");
    let (pg2, exporter2) = (pg.clone(), exporter.clone());
    let rows = tokio::task::spawn_blocking(move || {
        use cdp_runner::{BrowserSession, LaunchOptions};
        let wait = Duration::from_secs(20);
        let mut s = BrowserSession::open(&url, &LaunchOptions::default()).expect("open Chromium");
        s.set_call_timeout(Duration::from_secs(60));
        s.navigate(&url).expect("the page loads");
        s.click_element("button", "Load orders")
            .expect("click load");
        s.wait_for("status", "loaded 3 orders", wait)
            .expect("the API call finishes");
        s.click_element("button", "Break page")
            .expect("click break");
        s.wait_for("status", "broken", wait).unwrap();
        s.click_element("button", "Forge tenant")
            .expect("click forge");
        s.wait_for("status", "forged 204", wait)
            .expect("the forged body is accepted but rebuilt");
        let _ = s.eval("window.meltTelemetry.flush().then(() => 'ok')");
        let rows = wait_for_spans(&pg2, |rows| {
            [
                "browser.page_load",
                "browser.api_call",
                "browser.error",
                "forged.span",
                "melt.http.request",
            ]
            .iter()
            .all(|n| !named(rows, n).is_empty())
                && named(rows, "melt.http.request").len() >= 2
        });
        drop(s);
        exporter2.flush(Duration::from_secs(10));
        rows
    })
    .await
    .unwrap();
    let _ = stop.send(());

    // Page load, API call and error spans exist and carry the session's tenant.
    for name in ["browser.page_load", "browser.api_call", "browser.error"] {
        let found = named(&rows, name);
        assert!(!found.is_empty(), "no {name} span stored: {rows:#?}");
        for r in found {
            assert_eq!(cell(r, 1), A, "{name} carries the session tenant");
            assert!(
                cell(r, 6).contains("\"melt.tier\": \"client\""),
                "{name}: {}",
                cell(r, 6)
            );
        }
    }
    let error = named(&rows, "browser.error")[0];
    assert_eq!(cell(error, 7), "2", "the error span is an error span");
    assert!(
        !cell(error, 5).contains("ada.lovelace"),
        "the email is scrubbed: {}",
        cell(error, 5)
    );
    assert!(
        cell(error, 5).contains("exception.type"),
        "{}",
        cell(error, 5)
    );
    assert!(
        !cell(named(&rows, "browser.api_call")[0], 5).contains("customer=ada"),
        "the query string is not sent"
    );

    // One trace holds the browser API span and the server span of the same call, joined by trace context.
    let api: Vec<_> = named(&rows, "browser.api_call")
        .into_iter()
        .filter(|r| cell(r, 5).contains("/api/orders"))
        .collect();
    assert_eq!(api.len(), 1, "one /api/orders call: {rows:#?}");
    let (trace, browser_span) = (cell(api[0], 2), cell(api[0], 3));
    let server_span = rows
        .iter()
        .find(|r| {
            cell(r, 0) == "melt.http.request" && cell(r, 2) == trace && cell(r, 4) == browser_span
        })
        .unwrap_or_else(|| {
            panic!("no server span is a child of the browser span in trace {trace}: {rows:#?}")
        });
    assert!(
        cell(server_span, 5).contains("/api/orders"),
        "{}",
        cell(server_span, 5)
    );
    assert!(
        rows.iter()
            .any(|r| cell(r, 0) == "browser.page_load" && cell(r, 2) == trace),
        "the page-load span is in the same trace"
    );

    // Defeat run: the page forged tenant B, a service name and a user. The stored span is the session's.
    let forged = named(&rows, "forged.span");
    assert_eq!(forged.len(), 1);
    assert_eq!(
        cell(forged[0], 1),
        A,
        "the forged tenant field did not decide the tenant"
    );
    let all = format!("{} {}", cell(forged[0], 5), cell(forged[0], 6));
    for bad in ["tenant-b", "forged-service", "forged-user"] {
        assert!(!all.contains(bad), "{bad} reached the store: {all}");
    }
    assert!(
        rows.iter().all(|r| cell(r, 1) != B),
        "tenant B stored nothing"
    );
    drop(collector);
}

/// A receiver that keeps every body it is sent.
async fn capturing_receiver() -> (String, Arc<Mutex<Vec<String>>>, oneshot::Sender<()>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = seen.clone();
    let router = Router::new().route(Method::POST, "/v1/traces", move |req| {
        let sink = sink.clone();
        async move {
            let body = req.read_body(1 << 20).await.unwrap();
            sink.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into_owned());
            melt_http::text(StatusCode::OK, "{}")
        }
    });
    let (url, stop) = serve(Server::new(router)).await;
    (url, seen, stop)
}

async fn post(base: &str, cookie: Option<&str>, ctype: &str, body: Vec<u8>) -> u16 {
    let mut req =
        melt_http::request(Method::POST, &format!("{base}{TRACES_ROUTE}"), full(body)).unwrap();
    req.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(ctype).unwrap(),
    );
    if let Some(c) = cookie {
        req.headers_mut()
            .insert(header::COOKIE, header::HeaderValue::from_str(c).unwrap());
    }
    melt_http::Client::builder()
        .build()
        .send(req, None)
        .await
        .unwrap()
        .status()
        .as_u16()
}

fn span_body(name: &str) -> Vec<u8> {
    json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": "0123456789abcdef0123456789abcdef", "spanId": "0123456789abcdef",
        "name": name, "kind": 1, "startTimeUnixNano": "1000", "endTimeUnixNano": "2000",
        "attributes": [{"key": "exception.message", "value": {"stringValue": format!("failed for {EMAIL}")}}],
    }]}]}]})
    .to_string()
    .into_bytes()
}

async fn endpoint_with_receiver(
    rate: Option<melt_auth::ratelimit::BucketConfig>,
) -> (String, Arc<Mutex<Vec<String>>>, Vec<oneshot::Sender<()>>) {
    let (receiver, seen, stop_receiver) = capturing_receiver().await;
    let mut cfg = ClientTelemetryConfig::new(&receiver, vec![(A.into(), A_TOKEN.into())]);
    if let Some(rate) = rate {
        cfg.rate = rate;
    }
    let telemetry = Arc::new(ClientTelemetry::new(cfg).unwrap());
    let (base, stop_app) = serve(Server::new(app(telemetry))).await;
    (base, seen, vec![stop_receiver, stop_app])
}

const COOKIE: &str = "sid=ada-session-1";

#[tokio::test(flavor = "multi_thread")]
async fn email_in_a_name_is_scrubbed() {
    let (base, seen, _stop) = endpoint_with_receiver(None).await;
    let name = format!("open {EMAIL}");
    let body = span_body(&name);
    // Control: the body the browser sends does hold the address, so this test can see a leak.
    assert!(String::from_utf8_lossy(&body).contains(EMAIL));
    assert_eq!(
        post(&base, Some(COOKIE), "application/json", body).await,
        204
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the sanitized body reached the receiver");
    assert!(
        !seen[0].contains("ada.lovelace"),
        "an email reached the receiver: {}",
        seen[0]
    );
    assert!(
        seen[0].contains("open "),
        "the span is still forwarded: {}",
        seen[0]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_body_is_refused_and_not_forwarded() {
    let (base, seen, _stop) = endpoint_with_receiver(None).await;
    let big = span_body(&"x".repeat(DEFAULT_MAX_BODY + 1));
    assert!(big.len() > DEFAULT_MAX_BODY);
    assert_eq!(
        post(&base, Some(COOKIE), "application/json", big).await,
        413
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn no_session_and_wrong_content_type_are_refused() {
    let (base, seen, _stop) = endpoint_with_receiver(None).await;
    assert_eq!(
        post(&base, None, "application/json", span_body("p")).await,
        401
    );
    assert_eq!(
        post(
            &base,
            Some("sid=forged"),
            "application/json",
            span_body("p")
        )
        .await,
        401
    );
    assert_eq!(
        post(&base, Some(COOKIE), "text/plain", span_body("p")).await,
        415
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_from_one_principal_is_rate_limited() {
    let rate = melt_auth::ratelimit::BucketConfig {
        capacity: 3,
        refill_per_sec: 0.001,
        max_keys: 100,
    };
    let (base, seen, _stop) = endpoint_with_receiver(Some(rate)).await;
    let mut codes = Vec::new();
    for _ in 0..6 {
        codes.push(post(&base, Some(COOKIE), "application/json", span_body("p")).await);
    }
    assert_eq!(&codes[..3], &[204, 204, 204], "{codes:?}");
    assert!(codes[3..].iter().all(|c| *c == 429), "{codes:?}");
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_browser_module_is_served_as_javascript() {
    let (base, _seen, _stop) = endpoint_with_receiver(None).await;
    let res = melt_http::Client::builder()
        .build()
        .get(&format!("{base}{SCRIPT_ROUTE}"), None)
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(res
        .header("content-type")
        .unwrap()
        .starts_with("text/javascript"));
    let body = res.bytes(1 << 20).await.unwrap();
    let js = String::from_utf8(body.to_vec()).unwrap();
    assert!(js.contains("traceparent") && js.contains("/telemetry/v1/traces"));
    assert!(!js.contains("import "), "no vendor SDK and no imports");
}
