//! The reference web app, proved in a real headless Chromium and by the checks around it.
//!
//! - `browser_journey_*`: the browser signs in, opens each screen, edits and saves in the Chord surface, and
//!   reads one record fetched through `melt-cred`. The test asserts the CSP header, the integrity attributes
//!   (the browser re-hashes every file), no violation reports, no browser errors, that no secret reached the
//!   page, and the spans stored in the anomaly store on real Postgres.
//! - `defeat_runs_*`: an inline script added to the entry page is refused by the browser and fails the journey.
//!   A script changed after the build fails its integrity hash, the app never starts, and the journey fails.
//! - `a_viewer_claiming_editor_*`, `a_join_with_no_ticket_*`: the Chord server binds the role in the app's signed
//!   join ticket, never the role the join frame names, and a join with no ticket binds nothing (SUITE-4).
//! - `vamp_*`: Vamp's publication checks (schema, bindings, vocabulary, console, journeys) on the Chord
//!   surface, and the vocabulary gate failing on a surface with an unknown component.
//! - `bundle_*`, `cargo_tree_*`, `readme_*`: no test code in the artifact, no wham crate, the README names the app.
//!
//! The bundle is built with `bun`, from `web/`, by the test. The Chromium comes from `CDP_CHROME_BIN` or a
//! Playwright build, as in the other browser tests. A test fails and never skips when one is missing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chord_server_rs::server::{serve as serve_chord, BuildOpts};
use chord_server_rs::ticket::JoinTicketKey;
use chord_server_rs::vamp::{read_json, run_checks, Contract, Surface};
use futures_util::{SinkExt, StreamExt};
use melt_auth::authenticator::{apply, RevocationStore};
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::{Config, Redacted};
use melt_cred::kms::Kms;
use melt_data::init::{default_roles, run, InitPlan};
use melt_example_web_reference::chord_ticket::ChordTicketKey;
use melt_example_web_reference::dist::Dist;
use melt_example_web_reference::{App, AppConfig, OutsideService, User, SESSION_COOKIE};
use melt_http::{full, header, Method, Router, Server, StatusCode};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use melt_telemetry::client::{ClientTelemetry, ClientTelemetryConfig};
use melt_telemetry::collector::{
    seed, Collector, CollectorConfig, CREDENTIALS_KEY, LISTEN_KEY, PRUNE_INTERVAL_KEY,
    RETENTION_KEY,
};
use melt_telemetry::exporter::{to_otlp, ExporterConfig};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TENANT: &str = "tenant-a";
const TOKEN: &str = "tenant-a-token-1";
/// The outside service's credential. It must never reach the browser.
const SECRET: &str = "outside-service-secret-0xC0FFEE";
/// A field of the outside service's record that is not public. It must never reach the browser.
const INTERNAL_NOTE: &str = "internal-note-do-not-forward";
const KEY_ID: &str = "web-reference/outside";
const EDIT: &str = "Edited in the browser by ada";

fn web_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("web")
}

fn studio_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../../studio")
}

fn read(path: &Path) -> Value {
    read_json(path).unwrap()
}

/// Build the bundle with bun into `out`. The command is the one the documentation names.
fn build_into(out: &Path) {
    let output = Command::new("bun")
        .args(["--no-install", "tools/build.ts"])
        .current_dir(web_dir())
        .env("WEB_REFERENCE_OUT", out)
        .output()
        .expect("bun must be on PATH to build the web bundle");
    assert!(
        output.status.success(),
        "the web build failed. A hand run outside the CI image needs the bundle's package installed first: \
             `(cd melt/examples/web-reference/web && bun install --frozen-lockfile)`. The CI image provides it \
             through NODE_PATH.\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The built bundle, made once per test binary.
fn dist_dir() -> &'static Path {
    static DIST: OnceLock<PathBuf> = OnceLock::new();
    DIST.get_or_init(|| {
        let out = Path::new(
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
        .join("web-reference-dist");
        build_into(&out);
        out
    })
}

/// A copy of the bundle that a test may damage.
fn copy_dist(name: &str) -> PathBuf {
    let to = Path::new(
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
    .join(name);
    let _ = std::fs::remove_dir_all(&to);
    std::fs::create_dir_all(&to).unwrap();
    for entry in std::fs::read_dir(dist_dir()).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
    to
}

async fn serve(server: Server) -> (String, oneshot::Sender<()>) {
    serve_on(TcpListener::bind("127.0.0.1:0").await.unwrap(), server).await
}

async fn serve_on(listener: TcpListener, server: Server) -> (String, oneshot::Sender<()>) {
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

/// The outside service. It answers only a request that carries the secret, and keeps what it was sent.
async fn outside_service() -> (String, Arc<Mutex<Vec<String>>>, oneshot::Sender<()>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = seen.clone();
    let router = Router::new().get("/record", move |req| {
        let sink = sink.clone();
        async move {
            let auth = req.header("authorization").unwrap_or("").to_string();
            sink.lock().unwrap().push(auth.clone());
            if auth != format!("Bearer {SECRET}") {
                return melt_http::text(StatusCode::UNAUTHORIZED, "no");
            }
            let mut res = http::Response::new(full(
                json!({
                    "id": "rec-1", "title": "Quarterly report", "status": "approved",
                    "internal_note": INTERNAL_NOTE,
                })
                .to_string(),
            ));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            res
        }
    });
    let (url, stop) = serve(Server::new(router)).await;
    (url, seen, stop)
}

/// The key the test app signs Chord join tickets with and the test Chord server verifies them with.
const CHORD_TICKET_SECRET: &[u8; 32] = b"web-reference-test-chord-ticket!";

/// A Chord server on the example's surface, as `chord-server` boots it with `CHORD_JOIN_TICKET_KEY_FILE`.
///
/// `app_origin` is the origin of the app page when it is served from another port. The server lists it, or refuses the upgrade.
async fn chord_server(app_origin: Option<String>) -> String {
    let chord_dir = studio_dir().join("chord");
    let contract = Contract::load(&chord_dir).unwrap();
    let surface = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("surface");
    let opts = BuildOpts {
        join_ticket_key: Some(JoinTicketKey::new(CHORD_TICKET_SECRET).unwrap()),
        base_spec: read(&surface.join("baseline.json")),
        doc_seed: read(&surface.join("seed.json")),
        fixtures_dir: None,
        chord_dir,
        schema_json: contract.schema_json.clone(),
        capabilities_json: contract.capabilities_json.clone(),
        allowed_origins: app_origin.into_iter().collect(),
    };
    let (addr, forever) = serve_chord("127.0.0.1", 0, opts).await.unwrap();
    tokio::spawn(forever);
    format!("ws://{addr}/ws")
}

fn users() -> Vec<User> {
    vec![
        User {
            name: "ada".into(),
            password: Redacted::new("correct horse".into()),
            chord_role: "editor".into(),
        },
        User {
            name: "grace".into(),
            password: Redacted::new("battery staple".into()),
            chord_role: "viewer".into(),
        },
    ]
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
    apply(&mut Connection::connect(&opts(pg, USER, &pg.password, "superfield_app")).unwrap())
        .unwrap();
    let pairs = vec![
        ("MELT_DB_HOST", pg.host.to_string()),
        ("MELT_DB_PORT", pg.port.to_string()),
        ("MELT_DB_USER", "app_rw".into()),
        ("MELT_DB_PASSWORD", "pw".into()),
        ("MELT_DB_NAME", "superfield_app".into()),
        (LISTEN_KEY, "127.0.0.1:0".into()),
        (CREDENTIALS_KEY, format!("{TENANT}:{TOKEN}")),
        (RETENTION_KEY, "1h".into()),
        (PRUNE_INTERVAL_KEY, "1h".into()),
    ];
    let cfg = CollectorConfig::from_config(&Config::from_pairs(pairs), &|_| Err("no file".into()))
        .unwrap();
    Collector::start(cfg, |_| {}).unwrap()
}

/// Everything one app instance needs, and handles to look inside it.
struct Env {
    base: String,
    app: Arc<App>,
    outside_seen: Arc<Mutex<Vec<String>>>,
    exporter: Option<Arc<melt_telemetry::exporter::OtlpExporter>>,
    _stops: Vec<oneshot::Sender<()>>,
}

/// An app on `dist`. With `receiver` set, browser and server spans go to that anomaly receiver, and sessions
/// are checked against the revocation store in `pg`. Without it nothing leaves the process and no session
/// can be checked, which is enough for the sign-in tests.
async fn start_app(dist: &Path, pg: Option<(&TestPg, &str)>) -> Env {
    let (outside_url, outside_seen, stop_outside) = outside_service().await;
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_origin = format!("http://{}", app_listener.local_addr().unwrap());
    let chord_ws = chord_server(Some(app_origin)).await;

    let kms = Kms::new(vec![(1, [7u8; 32])]).unwrap();
    let envelope = kms
        .encrypt(KEY_ID, &outside_url, SECRET.as_bytes())
        .unwrap();

    let (endpoint, pool) = match pg {
        Some((pg, endpoint)) => (
            endpoint.to_string(),
            Pool::new(opts(pg, "app_rw", "pw", "superfield_app"), 4),
        ),
        // Never reached: no request carries a session.
        None => (
            "http://127.0.0.1:9".to_string(),
            Pool::new(opts_unused(), 1),
        ),
    };
    let telemetry = Arc::new(
        ClientTelemetry::new(ClientTelemetryConfig::new(
            &endpoint,
            vec![(TENANT.into(), TOKEN.into())],
        ))
        .unwrap(),
    );
    let exporter =
        pg.map(|_| Arc::new(to_otlp(&endpoint, TOKEN, ExporterConfig::default()).unwrap()));

    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let keys = vec![("k1".to_string(), issuer.verifying_key())];
    let cfg = AppConfig {
        dist: Dist::load(dist).unwrap(),
        chord_ticket_key: ChordTicketKey::new(CHORD_TICKET_SECRET).unwrap(),
        chord_ws,
        chord_session: "web-reference".into(),
        users: users(),
        kms: Arc::new(kms),
        outside: OutsideService {
            base_url: outside_url.clone(),
            envelope,
            key_id: KEY_ID.into(),
            context: outside_url,
        },
        tenant: TENANT.into(),
        telemetry,
        sessions: Sessions::new(issuer, Verifier::new(keys), RevocationStore::new(pool), 600)
            .unwrap()
            .with_cookie_name(SESSION_COOKIE)
            .unwrap(),
    };
    let app = App::new(cfg).unwrap();

    let mut server = Server::new(app.router());
    if let Some(exporter) = exporter.clone() {
        let resource =
            melt_telemetry::conventions::Resource::new("web-reference", "0.1.0", TENANT, "melt");
        server = server.on_span(Arc::new(move |s| {
            exporter.submit(melt_telemetry::model::Row::Span(s.to_row(&resource)));
        }));
    }
    let (base, stop_app) = serve_on(app_listener, server).await;
    Env {
        base,
        app,
        outside_seen,
        exporter,
        _stops: vec![stop_outside, stop_app],
    }
}

fn opts_unused() -> ConnectOptions {
    ConnectOptions {
        host: "127.0.0.1".into(),
        port: 9,
        user: "none".into(),
        password: Redacted::new("none".into()),
        database: "none".into(),
        timeout: Some(Duration::from_millis(200)),
        statement_timeout: None,
    }
}

// ---------------------------------------------------------------------------------------------------------
// Plain HTTP checks.

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

async fn send(
    base: &str,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    form: Option<&str>,
) -> Reply {
    let body = form.map_or_else(melt_http::empty, |f| full(f.to_string()));
    let mut req = melt_http::request(method, &format!("{base}{path}"), body).unwrap();
    if form.is_some() {
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
    }
    if let Some(c) = cookie {
        req.headers_mut().insert(
            header::COOKIE,
            header::HeaderValue::from_str(&format!("{SESSION_COOKIE}={c}")).unwrap(),
        );
    }
    let res = melt_http::Client::builder()
        .build()
        .send(req, None)
        .await
        .unwrap();
    let status = res.status().as_u16();
    let mut headers = HashMap::new();
    for name in [
        "content-security-policy",
        "cache-control",
        "set-cookie",
        "content-type",
        "location",
        "x-content-type-options",
    ] {
        if let Some(v) = res.header(name) {
            headers.insert(name.to_string(), v.to_string());
        }
    }
    let body = String::from_utf8_lossy(&res.bytes(1 << 20).await.unwrap()).into_owned();
    Reply {
        status,
        headers,
        body,
    }
}

async fn login(base: &str, user: &str, password: &str) -> Reply {
    send(
        base,
        Method::POST,
        "/api/login",
        None,
        Some(&format!("username={user}&password={password}")),
    )
    .await
}

/// The session token a login reply set.
fn session_of(reply: &Reply) -> String {
    let cookie = &reply.headers["set-cookie"];
    let prefix = format!("{SESSION_COOKIE}=");
    let value = cookie.strip_prefix(&prefix).expect("a session cookie");
    value.split(';').next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_failures_are_refused_and_the_page_is_policed() {
    let env = start_app(dist_dir(), None).await;

    // An anonymous visit gets the sign-in page, with a strict policy and no script on it.
    let page = send(&env.base, Method::GET, "/", None, None).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<form"), "{}", page.body);
    assert!(
        !page.body.contains("<script"),
        "the sign-in page loads no script"
    );
    assert!(page.body.contains("data-notice=\"hidden\""));
    let csp = &page.headers["content-security-policy"];
    assert!(csp.contains("script-src 'self'"), "{csp}");
    assert!(
        !csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"),
        "{csp}"
    );
    assert_eq!(page.headers["cache-control"], "no-cache");
    assert_eq!(page.headers["x-content-type-options"], "nosniff");

    // The API refuses anyone with no session.
    for path in ["/api/session", "/api/record", "/api/chord"] {
        let r = send(&env.base, Method::GET, path, None, None).await;
        assert_eq!(r.status, 401, "{path}");
    }
    // A made-up session is no session.
    let r = send(
        &env.base,
        Method::GET,
        "/api/session",
        Some("forged.token.x"),
        None,
    )
    .await;
    assert_eq!(r.status, 401);

    // A wrong password shows the notice and sets no cookie.
    let r = login(&env.base, "ada", "wrong").await;
    assert_eq!(r.status, 401);
    assert!(r.body.contains("data-notice=\"shown\""), "{}", r.body);
    assert!(!r.headers.contains_key("set-cookie"));
    let r = login(&env.base, "nobody", "correct%20horse").await;
    assert_eq!(r.status, 401);

    // A burst of wrong guesses for one name is rate limited.
    let mut codes = Vec::new();
    for _ in 0..8 {
        codes.push(login(&env.base, "grace", "guess").await.status);
    }
    assert_eq!(&codes[..5], &[401; 5], "{codes:?}");
    assert!(codes[5..].iter().all(|c| *c == 429), "{codes:?}");

    // Hashed assets are cached for good. Anything unknown is a 404.
    let name = std::fs::read_dir(dist_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("index-") && n.ends_with(".js"))
        .unwrap();
    let asset = send(&env.base, Method::GET, &format!("/{name}"), None, None).await;
    assert_eq!(asset.status, 200);
    assert!(asset.headers["cache-control"].contains("immutable"));
    assert!(asset.headers["content-type"].starts_with("text/javascript"));
    assert_eq!(
        send(&env.base, Method::GET, "/nothing-here.js", None, None)
            .await
            .status,
        404
    );
    // The CSP hash list is the build's, not served.
    assert_eq!(
        send(&env.base, Method::GET, "/csp.json", None, None)
            .await
            .status,
        404
    );
}

// ---------------------------------------------------------------------------------------------------------
// Vamp.

fn vamp_inputs() -> (Contract, Value, Value) {
    let surface = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("surface");
    (
        Contract::load(&studio_dir().join("chord")).unwrap(),
        read(&surface.join("baseline.json")),
        read(&surface.join("seed.json")),
    )
}

#[test]
fn vamp_gates_pass_on_the_chord_surface() {
    let (contract, baseline, seed) = vamp_inputs();
    let report = run_checks(
        &contract,
        &Surface {
            spec: &baseline,
            base_spec: &baseline,
            doc_seed: &seed,
            author_role: "editor",
        },
    );
    let ids: Vec<&str> = report.checks.iter().map(|c| c.id).collect();
    assert_eq!(
        ids,
        [
            "schema-valid",
            "bindings-resolved",
            "vocabulary-known",
            "console-clean",
            "journey-cross-actor",
            "journey-unprivileged-denied"
        ]
    );
    assert!(report.pass, "{report:#?}");
}

/// Defeat run: a surface with a component the vocabulary does not hold fails Vamp's vocabulary gate.
#[test]
fn vamp_vocabulary_gate_fails_on_an_unknown_component() {
    let (contract, baseline, seed) = vamp_inputs();
    let mut bad = baseline.clone();
    bad["surfaces"]["desktop"]["children"][0] = json!({ "component": "spaceship", "props": {} });
    let report = run_checks(
        &contract,
        &Surface {
            spec: &bad,
            base_spec: &baseline,
            doc_seed: &seed,
            author_role: "editor",
        },
    );
    assert!(!report.pass, "{report:#?}");
    assert!(
        report.failed_ids().contains(&"vocabulary-known"),
        "{:?}",
        report.failed_ids()
    );
    let detail = &report.check("vocabulary-known").unwrap().detail;
    assert!(detail.iter().any(|d| d.contains("spaceship")), "{detail:?}");
}

// ---------------------------------------------------------------------------------------------------------
// The artifact.

#[test]
fn bundle_has_hashed_assets_integrity_and_no_test_code() {
    let dist = dist_dir();
    Dist::load(dist)
        .expect("the built bundle loads: entry pages, hashes, integrity on every reference");
    let names: Vec<String> = std::fs::read_dir(dist)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("melt-telemetry-")),
        "the telemetry module is in the bundle: {names:?}"
    );
    for n in &names {
        let plain = ["index.html", "signin.html", "csp.json"].contains(&n.as_str());
        assert!(
            plain || n.rsplit_once('-').is_some_and(|(_, h)| h.len() >= 8),
            "{n} carries no content hash"
        );
    }
    let index = std::fs::read_to_string(dist.join("index.html")).unwrap();
    let telemetry = index.find("melt-telemetry-").unwrap();
    let app = index.find("index-").unwrap();
    assert!(
        telemetry < app || index.find("src=\"./index-").unwrap() > telemetry,
        "the telemetry module loads before the app"
    );
    assert!(!index.contains("unsafe"), "{index}");

    // The bundle check passes on the artifact.
    let check = |dir: &Path| {
        Command::new("bun")
            .args(["--no-install", "tools/bundleCheck.ts"])
            .arg(dir)
            .current_dir(web_dir())
            .output()
            .expect("bun must be on PATH")
    };
    let ok = check(dist);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // Defeat run: a test-only string in a copy of the artifact fails the check.
    let bad = copy_dist("web-reference-dist-tainted");
    let js = names
        .iter()
        .find(|n| n.starts_with("index-") && n.ends_with(".js"))
        .unwrap();
    let mut text = std::fs::read_to_string(bad.join(js)).unwrap();
    text.push_str("\nimport \"bun:test\";\n");
    std::fs::write(bad.join(js), text).unwrap();
    let failed = check(&bad);
    assert!(
        !failed.status.success(),
        "the bundle check must fail on test code"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("test code reached the artifact"),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
}

#[test]
fn cargo_tree_for_the_example_has_no_wham_crate() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "tree",
            "--offline",
            "-p",
            "melt-example-web-reference",
            "-e",
            "normal,build,dev",
            "--prefix",
            "none",
        ])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(tree.contains("melt-http"), "the tree is real: {tree}");
    let wham: Vec<&str> = tree
        .lines()
        .map(|l| l.split_whitespace().next().unwrap_or(""))
        .filter(|name| {
            name.starts_with("wham") || ["ui-core", "ui-wasm", "wham-test"].contains(name)
        })
        .collect();
    assert!(wham.is_empty(), "wham crates in the tree: {wham:?}");
}

#[test]
fn readme_names_the_reference_app_and_does_not_link_wham_for_it() {
    let readme = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../README.md"),
    )
    .unwrap();
    let lines: Vec<&str> = readme
        .lines()
        .filter(|l| l.contains("examples/web-reference"))
        .collect();
    assert!(
        !lines.is_empty(),
        "melt/README.md must name examples/web-reference"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.to_lowercase().contains("reference web ui")),
        "{lines:?}"
    );
    for l in lines {
        assert!(
            !l.to_lowercase().contains("wham"),
            "wham on the app's line: {l}"
        );
    }
}

// ---------------------------------------------------------------------------------------------------------
// The browser.

fn browser() -> cdp_runner::BrowserSession {
    use cdp_runner::{BrowserSession, LaunchOptions};
    let mut s =
        BrowserSession::open("about:blank", &LaunchOptions::default()).expect("open Chromium");
    s.set_call_timeout(Duration::from_secs(60));
    s
}

/// Run `expr` until it returns `"true"`, or fail with `what`.
fn wait_js(s: &mut cdp_runner::BrowserSession, expr: &str, what: &str) -> Result<(), String> {
    let limit = Instant::now() + Duration::from_secs(20);
    let mut last = String::new();
    while Instant::now() < limit {
        match s.eval(expr) {
            Ok(v) if v == "true" => return Ok(()),
            Ok(v) => last = v,
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let context = s
        .eval("location.href + ' | ' + document.body.innerText.replace(/\\s+/g, ' ').slice(0, 300) + ' | ' + performance.getEntriesByType('resource').map(e => e.name.split('/').pop() + ':' + e.responseStatus).join(',')")
        .unwrap_or_default();
    let imported = js_async(
        s,
        "import([...document.querySelectorAll('script[src]')].map(t => t.src).pop()).then(() => 'ok')",
    )
    .unwrap_or_default();
    let session = js_async(s, "fetch('/api/session').then(r => r.status)").unwrap_or_default();
    Err(format!(
        "timed out waiting for {what} (last value: {last}; page: {context}; app module: {imported}; /api/session: {session})"
    ))
}

fn js(s: &mut cdp_runner::BrowserSession, expr: &str) -> Result<String, String> {
    s.eval(expr)
}

/// Run a promise-returning expression and wait for its value. The runner's `eval` does not await promises, so the
/// page keeps the settled value for the test to read.
fn js_async(s: &mut cdp_runner::BrowserSession, promise: &str) -> Result<String, String> {
    s.eval(&format!(
        "(() => {{ window.__async = undefined; ({promise}).then(v => {{ window.__async = String(v); }}, e => {{ window.__async = 'rejected: ' + e; }}); return 'started'; }})()"
    ))?;
    wait_js(s, "String(window.__async !== undefined)", "an async step")?;
    s.eval("window.__async")
}

fn go(s: &mut cdp_runner::BrowserSession, fragment: &str, heading: &str) -> Result<(), String> {
    js(s, &format!("(location.hash = '{fragment}', 'ok')"))?;
    wait_js(
        s,
        &format!(
            "String(document.querySelector('h1.screen-heading')?.textContent === '{heading}')"
        ),
        &format!("the {heading} screen"),
    )
}

/// What the browser saw, for the test to assert on.
struct Seen {
    csp_reports: Vec<String>,
    page_html: String,
}

/// The whole journey in the browser. Returns an error naming the first thing that did not happen.
fn journey(base: &str, app: &App) -> Result<Seen, String> {
    let mut s = browser();
    s.navigate(&format!("{base}/")).map_err(|e| e.to_string())?;

    // 1. Signed out: the sign-in page. Sign in as ada through the real form.
    wait_js(
        &mut s,
        "String(!!document.querySelector('form[action=\"/api/login\"]'))",
        "the sign-in form",
    )?;
    js(
        &mut s,
        "(() => { const f = document.querySelector('form'); \
           f.username.value = 'ada'; f.password.value = 'correct horse'; f.requestSubmit(); return 'ok'; })()",
    )?;

    // 2. Home. The shell and its stores come up, and the session API answers.
    wait_js(
        &mut s,
        "String(document.querySelector('h1.screen-heading')?.textContent === 'Home')",
        "the Home screen",
    )
    .map_err(|e| {
        format!(
            "{e}; Content-Security-Policy reports: {:?}",
            app.csp_reports()
        )
    })?;
    wait_js(
        &mut s,
        "String(document.body.innerText.includes('Signed in as ada'))",
        "the session on Home",
    )?;
    // An inline script on the page would have been refused by now, and the browser would have said so.
    std::thread::sleep(Duration::from_millis(500));
    let early = app.csp_reports();
    if !early.is_empty() {
        return Err(format!(
            "the browser reported Content-Security-Policy violations: {early:?}"
        ));
    }

    // The browser re-hashes every file the page loaded and checks the integrity attribute it holds.
    let integrity = js_async(
        &mut s,
        "(async () => { const tags = [...document.querySelectorAll('script[src], link[rel=stylesheet], link[rel=modulepreload]')]; \
           const out = []; \
           for (const t of tags) { \
             const url = t.src || t.href; const want = t.getAttribute('integrity'); \
             if (!want) { out.push(url + ' has no integrity'); continue; } \
             const buf = await (await fetch(url, { cache: 'force-cache' })).arrayBuffer(); \
             const sum = new Uint8Array(await crypto.subtle.digest('SHA-384', buf)); \
             const got = 'sha384-' + btoa(String.fromCharCode(...sum)); \
             if (got !== want) out.push(url + ' does not match'); \
           } \
           return JSON.stringify({ n: tags.length, bad: out }); })()",
    )?;
    let integrity: Value = serde_json::from_str(&integrity).map_err(|e| e.to_string())?;
    if integrity["n"].as_u64().unwrap_or(0) < 6 || !integrity["bad"].as_array().unwrap().is_empty()
    {
        return Err(format!("integrity: {integrity}"));
    }

    // 3. The record screen: one record fetched through melt-cred. The page shows the public fields only.
    go(&mut s, "#/record", "Record")?;
    wait_js(
        &mut s,
        "String(document.body.innerText.includes('Quarterly report'))",
        "the record",
    )?;
    let hidden = js_async(
        &mut s,
        &format!(
            "(async () => {{ \
               const api = await (await fetch('/api/record')).text(); \
               const everything = document.documentElement.outerHTML + document.body.innerText + api + document.cookie + JSON.stringify(Object.entries(localStorage)); \
               return JSON.stringify({{ secret: everything.includes('{SECRET}'), note: everything.includes('{INTERNAL_NOTE}'), cookie: document.cookie }}); }})()"
        ),
    )?;
    let hidden: Value = serde_json::from_str(&hidden).map_err(|e| e.to_string())?;
    if hidden["secret"] != false || hidden["note"] != false || hidden["cookie"] != "" {
        return Err(format!("a secret reached the browser: {hidden}"));
    }

    // 4. The Chord screen: the surface draws from the Chord server, then one edit is saved through the action.
    go(&mut s, "#/chord", "Chord surface")?;
    wait_js(
        &mut s,
        "String(window.__SF_STORE__?.online === true && document.querySelectorAll('[data-sf-component]').length > 3)",
        "the Chord surface to draw from the Chord server",
    )?;
    wait_js(
        &mut s,
        "String(document.body.innerText.includes('Project Charter'))",
        "the seeded documents",
    )?;
    js(
        &mut s,
        &format!(
            "(() => {{ const t = document.querySelector('[data-sf-component=markdown-editor] textarea'); \
               t.value = '{EDIT}'; t.dispatchEvent(new Event('input', {{ bubbles: true }})); return 'ok'; }})()"
        ),
    )?;
    s.click_element("button", "Save")
        .map_err(|e| e.to_string())?;
    wait_js(
        &mut s,
        &format!("String(window.__SF_STORE__.data.documents.some(d => (d.body || '').includes('{EDIT}')))"),
        "the saved edit to come back from the Chord server",
    )?;
    // Vamp's browser-side gates: no runtime diagnostics (unresolved binding, unknown component), nothing thrown.
    let diagnostics = js(&mut s, "JSON.stringify(window.__SF_DIAGNOSTICS__ || [])")?;
    if diagnostics != "[]" {
        return Err(format!(
            "the Chord runtime reported diagnostics: {diagnostics}"
        ));
    }

    // 5. Back to Home, then an unknown fragment.
    go(&mut s, "#/", "Home")?;
    go(&mut s, "#/nowhere", "Page not found")?;

    // 6. Send what telemetry has queued, give the reports a moment, and read the page.
    js_async(&mut s, "window.meltTelemetry.flush()")?;
    std::thread::sleep(Duration::from_millis(500));
    let page_html = js(&mut s, "document.documentElement.outerHTML")?;

    // 7. Sign out from the page. The sign-in form comes back.
    go(&mut s, "#/", "Home")?;
    // The session line fills in after the screen draws and moves the button, so wait for it before the click.
    wait_js(
        &mut s,
        "String(document.body.innerText.includes('Signed in as ada'))",
        "the session line on Home",
    )?;
    s.click_element("button", "Sign out")
        .map_err(|e| e.to_string())?;
    wait_js(
        &mut s,
        "String(!!document.querySelector('form[action=\"/api/login\"]'))",
        "the sign-in form after sign out",
    )?;

    let csp_reports = app.csp_reports();
    if !csp_reports.is_empty() {
        return Err(format!(
            "the browser reported Content-Security-Policy violations: {csp_reports:?}"
        ));
    }
    Ok(Seen {
        csp_reports,
        page_html,
    })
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

fn cell(r: &[Option<String>], i: usize) -> &str {
    r[i].as_deref().unwrap_or("")
}

fn named<'a>(rows: &'a Rows, name: &str) -> Vec<&'a Vec<Option<String>>> {
    rows.iter().filter(|r| cell(r, 0) == name).collect()
}

/// A span of `name` whose attributes mention `path`.
fn on_path<'a>(rows: &'a Rows, name: &str, path: &str) -> Vec<&'a Vec<Option<String>>> {
    named(rows, name)
        .into_iter()
        .filter(|r| cell(r, 5).contains(path))
        .collect()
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

async fn database() -> (Arc<TestPg>, Collector) {
    let pg = Arc::new(tokio::task::spawn_blocking(start).await.unwrap());
    let p2 = pg.clone();
    let collector = tokio::task::spawn_blocking(move || start_collector(&p2))
        .await
        .unwrap();
    (pg, collector)
}

// ---------------------------------------------------------------------------------------------------------
// The Chord join binds the role the app signed (SUITE-4).

type ChordSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn chord_connect(ws: &str) -> ChordSocket {
    tokio_tungstenite::connect_async(ws).await.unwrap().0
}

async fn chord_send(ws: &mut ChordSocket, frame: Value) {
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        frame.to_string().into(),
    ))
    .await
    .unwrap();
}

async fn chord_recv(ws: &mut ChordSocket) -> Value {
    let next = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
    match next {
        Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) => {
            serde_json::from_str(&t).unwrap()
        }
        other => panic!("expected a Chord frame, got {other:?}"),
    }
}

/// `/api/chord` for a signed-in user.
async fn chord_config(base: &str, user: &str, password: &str) -> Value {
    let session = session_of(&login(base, user, password).await);
    let reply = send(base, Method::GET, "/api/chord", Some(&session), None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

/// A join for `cfg`'s session and actor, carrying its ticket and claiming `role`.
fn join_frame(cfg: &Value, role: &str) -> Value {
    json!({ "t": "join", "session": cfg["session"], "actor": cfg["actor"], "role": role, "ticket": cfg["ticket"] })
}

fn doc_edit(cfg: &Value, title: &str) -> Value {
    json!({ "t": "doc-op", "session": cfg["session"], "docId": "d1", "patch": { "title": title } })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_claiming_editor_in_the_join_frame_is_bound_as_viewer() {
    let (pg, collector) = database().await;
    let env = start_app(dist_dir(), Some((&pg, &collector.endpoint()))).await;

    // grace holds `viewer`. She writes `editor` into the join frame beside her own ticket.
    let grace = chord_config(&env.base, "grace", "battery%20staple").await;
    let mut ws = chord_connect(grace["ws"].as_str().unwrap()).await;
    chord_send(&mut ws, join_frame(&grace, "editor")).await;
    let joined = chord_recv(&mut ws).await;
    assert_eq!(joined["t"], "state", "{joined}");
    chord_send(&mut ws, doc_edit(&grace, "edited by a viewer")).await;
    let reply = chord_recv(&mut ws).await;
    assert_eq!(
        reply,
        json!({ "t": "denied", "op": "doc-op", "reason": "role 'viewer' lacks capability 'entity.save'" }),
        "a viewer's ticket must bind viewer, whatever the join frame claims"
    );

    // ada holds `editor`: the same edit through her own ticket is applied, so the denial above is the role.
    let ada = chord_config(&env.base, "ada", "correct%20horse").await;
    let mut ws = chord_connect(ada["ws"].as_str().unwrap()).await;
    chord_send(&mut ws, join_frame(&ada, "viewer")).await;
    assert_eq!(chord_recv(&mut ws).await["t"], "state");
    chord_send(&mut ws, doc_edit(&ada, "edited by an editor")).await;
    let applied = chord_recv(&mut ws).await;
    assert_eq!(applied["t"], "state", "{applied}");
    assert_eq!(applied["documents"][0]["title"], "edited by an editor");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_with_no_ticket_cannot_send_an_op() {
    let chord_ws = chord_server(None).await;
    // A ticket signed with a key the Chord server does not hold.
    let forged = ChordTicketKey::new(&[1u8; 32]).unwrap().mint(
        "web-reference",
        "mallory",
        "editor",
        u64::MAX,
    );
    for ticket in [None, Some(forged)] {
        let mut ws = chord_connect(&chord_ws).await;
        let mut join = json!({ "t": "join", "session": "web-reference", "actor": "mallory", "role": "editor" });
        if let Some(t) = &ticket {
            join["ticket"] = json!(t);
        }
        chord_send(&mut ws, join).await;
        assert_eq!(
            chord_recv(&mut ws).await,
            json!({ "t": "error", "reason": "bad-join" })
        );
        let cfg = json!({ "session": "web-reference" });
        for op in [
            doc_edit(&cfg, "hijacked"),
            json!({ "t": "spec-op", "session": "web-reference", "spec": { "name": "hijacked" } }),
            json!({ "t": "nav", "session": "web-reference", "docId": "d1", "headingId": "h1" }),
        ] {
            chord_send(&mut ws, op).await;
            assert_eq!(
                chord_recv(&mut ws).await,
                json!({ "t": "error", "reason": "not-joined" })
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_journey_signs_in_opens_every_screen_and_stores_the_spans() {
    let (pg, collector) = database().await;
    let env = start_app(dist_dir(), Some((&pg, &collector.endpoint()))).await;

    // The headers a real client sees on the entry page.
    let first = login(&env.base, "ada", "correct%20horse").await;
    assert_eq!(first.status, 303, "{}", first.body);
    assert_eq!(first.headers["location"], "/");
    let cookie = &first.headers["set-cookie"];
    for flag in ["HttpOnly", "Secure", "SameSite=Strict"] {
        assert!(cookie.contains(flag), "{cookie}");
    }
    let token = session_of(&first);
    let entry = send(&env.base, Method::GET, "/", Some(&token), None).await;
    assert_eq!(entry.status, 200);
    let csp = entry.headers["content-security-policy"].clone();
    assert!(
        !csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"),
        "{csp}"
    );
    assert!(csp.contains("connect-src 'self' ws://127.0.0.1:"), "{csp}");
    assert!(entry.body.contains("integrity=\"sha384-"), "{}", entry.body);
    assert!(
        !entry.body.contains("<script>"),
        "no inline script on the entry page"
    );
    assert_eq!(entry.headers["cache-control"], "no-cache");

    // A viewer holds a session too. The Chord screen gets a signed ticket for that role, never a bare role.
    let grace = session_of(&login(&env.base, "grace", "battery%20staple").await);
    let chord = send(&env.base, Method::GET, "/api/chord", Some(&grace), None).await;
    let chord: Value = serde_json::from_str(&chord.body).unwrap();
    assert!(chord["ticket"].is_string(), "{chord}");
    assert!(chord.get("role").is_none(), "{chord}");

    // Signing out revokes the session: the same token is refused afterwards.
    let out = send(&env.base, Method::POST, "/api/logout", Some(&grace), None).await;
    assert_eq!(out.status, 204);
    assert!(out.headers["set-cookie"].contains("Max-Age=0"));
    let after = send(&env.base, Method::GET, "/api/session", Some(&grace), None).await;
    assert_eq!(after.status, 401, "a signed-out session is revoked");

    let (base, app) = (env.base.clone(), env.app.clone());
    let seen = tokio::task::spawn_blocking(move || journey(&base, &app))
        .await
        .unwrap();
    let seen = seen.unwrap_or_else(|e| panic!("the journey failed: {e}"));
    assert!(seen.csp_reports.is_empty());
    assert!(!seen.page_html.contains(SECRET));

    // The outside service saw the stored credential, and only the server held it.
    let calls = env.outside_seen.lock().unwrap().clone();
    assert!(!calls.is_empty(), "the outside service was called");
    assert!(
        calls.iter().all(|a| a == &format!("Bearer {SECRET}")),
        "{calls:?}"
    );

    // Spans: browser and server, for every screen, in one store.
    let pg2 = pg.clone();
    let exporter = env.exporter.clone().unwrap();
    let rows = tokio::task::spawn_blocking(move || {
        exporter.flush(Duration::from_secs(10));
        wait_for_spans(&pg2, |rows| {
            ["/api/session", "/api/record", "/api/chord"]
                .iter()
                .all(|p| {
                    !on_path(rows, "browser.api_call", p).is_empty()
                        && !on_path(rows, "melt.http.request", p).is_empty()
                })
                && !named(rows, "browser.page_load").is_empty()
                && named(rows, "browser.navigation").len() >= 3
        })
    })
    .await
    .unwrap();

    for name in [
        "browser.page_load",
        "browser.navigation",
        "browser.api_call",
    ] {
        let found = named(&rows, name);
        assert!(!found.is_empty(), "no {name} span stored: {rows:#?}");
        for r in found {
            assert_eq!(cell(r, 1), TENANT, "{name} carries the session tenant");
            assert!(
                cell(r, 6).contains("\"melt.tier\": \"client\""),
                "{name}: {}",
                cell(r, 6)
            );
        }
    }
    assert!(
        named(&rows, "browser.error").is_empty(),
        "the page threw: {:?}",
        named(&rows, "browser.error")
    );
    assert!(
        named(&rows, "browser.navigation").len() >= 3,
        "one per screen change"
    );
    // Every screen made its API call, and each browser call has a server span as its child in the same trace.
    for path in ["/api/session", "/api/record", "/api/chord"] {
        let browser = on_path(&rows, "browser.api_call", path);
        let first = browser
            .first()
            .unwrap_or_else(|| panic!("no browser span for {path}"));
        let (trace, span) = (cell(first, 2), cell(first, 3));
        assert!(
            rows.iter().any(|r| cell(r, 0) == "melt.http.request"
                && cell(r, 2) == trace
                && cell(r, 4) == span
                && cell(r, 5).contains(path)),
            "no server span joins the browser span for {path}: {rows:#?}"
        );
    }
    drop(collector);
}

#[tokio::test(flavor = "multi_thread")]
async fn defeat_runs_an_inline_script_and_a_changed_script_fail_the_journey() {
    let (pg, collector) = database().await;

    // Control: the unchanged bundle passes the same journey.
    let control = start_app(dist_dir(), Some((&pg, &collector.endpoint()))).await;
    let (base, app) = (control.base.clone(), control.app.clone());
    tokio::task::spawn_blocking(move || journey(&base, &app))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("the control journey failed: {e}"));

    // Defeat run 1: an inline script on the entry page. The browser refuses it and reports the violation, and
    // the journey fails on that report.
    let inline = copy_dist("web-reference-dist-inline");
    let index = std::fs::read_to_string(inline.join("index.html")).unwrap();
    std::fs::write(
        inline.join("index.html"),
        index.replace(
            "</body>",
            "<script>window.__inline_ran = true;</script></body>",
        ),
    )
    .unwrap();
    let env = start_app(&inline, Some((&pg, &collector.endpoint()))).await;
    let (base, app) = (env.base.clone(), env.app.clone());
    let result = tokio::task::spawn_blocking({
        let (base, app) = (base.clone(), app.clone());
        move || journey(&base, &app)
    })
    .await
    .unwrap();
    let err = result
        .err()
        .expect("the journey must fail with an inline script on the page");
    assert!(err.contains("Content-Security-Policy"), "{err}");
    let reports = app.csp_reports();
    assert!(
        reports.iter().any(|r| r.contains("script-src")),
        "the browser reported the inline script: {reports:?}"
    );

    // Defeat run 2: a script changed after the build no longer matches its integrity hash. The browser refuses
    // to run it, the app never starts, and the journey fails.
    let tampered = copy_dist("web-reference-dist-tampered");
    append_to(&tampered, &entry_script(&tampered));
    let env = start_app(&tampered, Some((&pg, &collector.endpoint()))).await;
    let (base, app) = (env.base.clone(), env.app.clone());
    let result = tokio::task::spawn_blocking(move || journey(&base, &app))
        .await
        .unwrap();
    let err = result
        .err()
        .expect("the journey must fail with a changed script");
    assert!(err.contains("Home screen"), "the app never started: {err}");

    // Defeat run 3: a chunk the app loads later is covered too, because the entry page names it with its hash.
    // Changed after the build, it no longer matches, and the browser's own hash check in the journey says which.
    let chunk = copy_dist("web-reference-dist-chunk");
    append_to(&chunk, &chunk_named(&chunk, "runtime-"));
    let env = start_app(&chunk, Some((&pg, &collector.endpoint()))).await;
    let (base, app) = (env.base.clone(), env.app.clone());
    let result = tokio::task::spawn_blocking(move || journey(&base, &app))
        .await
        .unwrap();
    let err = result
        .err()
        .expect("the journey must fail with a changed chunk");
    assert!(
        err.contains("runtime-") && err.contains("does not match"),
        "the changed chunk was named: {err}"
    );
    drop(collector);
}

/// The file name of the app's entry script, from the entry page.
fn entry_script(dist: &Path) -> String {
    let index = std::fs::read_to_string(dist.join("index.html")).unwrap();
    let at = index
        .find("crossorigin src=\"./index-")
        .expect("the entry script")
        + "crossorigin src=\"./".len();
    index[at..].split('"').next().unwrap().to_string()
}

fn chunk_named(dist: &Path, prefix: &str) -> String {
    std::fs::read_dir(dist)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with(prefix) && n.ends_with(".js"))
        .unwrap_or_else(|| panic!("no {prefix} chunk"))
}

/// Change a file the way a bad deploy would: one more statement at the end.
fn append_to(dist: &Path, name: &str) {
    let mut bytes = std::fs::read(dist.join(name)).unwrap();
    bytes.extend_from_slice(b"\n;window.__tampered = true;\n");
    std::fs::write(dist.join(name), bytes).unwrap();
}
