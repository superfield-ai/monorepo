//! The Stage 5 generated-surface checks (`docs/engineering-strategy.md`, Stage 5 item 3; the
//! `platform-app-hosting-acceptance` feature, M8, and `platform-demo-on-web-reference`). Platform declares a Chord
//! spec for its repository list. Melt validates it against `runtimeVersion` 1 and scopes a surface to each actor's
//! role. The scoped surface is then drawn by the Alpine client of the Melt reference web app
//! (`melt/examples/web-reference`, which serves `studio/chord-client-js`) in a real headless Chromium, at a mobile
//! and at a desktop width. The test signs in to the reference app as one actor, opens its Chord screen, reads what
//! the browser drew, and acts through the drawn controls. The demo renderer is plain HTML with Alpine.js. The Wham
//! path stays in `melt/examples/wham-demo` as research.
//!
//! 1. Schema: the spec passes the pinned validator. A spec with an unknown component, one with no version, and one
//!    whose action names a capability outside the registry are rejected by the validator and by the service.
//! 2. Action: a click on a drawn button dispatches the action id in the browser. The service applies it for a role
//!    that holds the grant.
//! 3. Cross-actor: the operator, the editor and the viewer are served different surfaces. The viewer's page holds no
//!    control the editor alone may use.
//! 4. Accessibility: every control the browser drew has an accessible name and is at least the minimum touch target.
//! 5. Mobile and desktop: each class is served, drawn at its own width, and nothing overflows the viewport.
//! 6. Unprivileged: an action the role does not hold has no control on its surface. An event for it, forced past the
//!    renderer, is denied by the service with the normative Chord reason. A denied action changes nothing.
//! 7. Defeat run: a granted action dropped from the role is absent from the drawn page, and the browser check
//!    reports it missing.
//!
//! The Chord server the page connects to serves the role-scoped spec: its `surfaces` are the surfaces the service
//! scoped for that role, and its documents are Platform's repository rows. Nothing is canned: the page the browser
//! draws is built from the scoped surface the service returned.
//!
//! Needs `bun` (it builds the reference app's bundle) and a Chromium (`CDP_CHROME_BIN` or a Playwright build). A
//! test fails and never skips when one is missing.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use chord_server_rs::server::{serve as serve_chord, BuildOpts};
use chord_server_rs::ticket::JoinTicketKey;
use chord_server_rs::vamp::Contract;
use common::chromium::Chromium;
use melt_auth::authenticator::{apply, RevocationStore};
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_example_web_reference::chord_ticket::ChordTicketKey;
use melt_example_web_reference::dist::Dist;
use melt_example_web_reference::{App, AppConfig, OutsideService, User, SESSION_COOKIE};
use melt_http::Server;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use melt_telemetry::client::{ClientTelemetry, ClientTelemetryConfig};
use melt_ui::{
    ActionError, Observation, RoleScopedSurface, SurfaceClass, UiService, UiServiceError, Validator,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// A touch target no smaller than this passes (WCAG 2.2, target size minimum, in CSS pixels).
const MIN_TARGET: f64 = 24.0;
/// The viewport widths. The Chord client treats 720px and under as mobile.
const MOBILE: (u32, u32) = (390, 844);
const DESKTOP: (u32, u32) = (1280, 900);
const PASSWORD: &str = "correct horse";
const TENANT: &str = "tenant-a";

/// Platform's repository list as a Chord spec.
fn spec() -> Value {
    json!({
        "name": "platform-repositories",
        "runtimeVersion": "1",
        "entities": [{
            "name": "Repository",
            "fields": [
                { "name": "id", "type": "id" },
                { "name": "name", "type": "text" },
                { "name": "visibility", "type": "text" }
            ]
        }],
        "surfaces": {
            "desktop": {
                "component": "stack",
                "props": { "direction": "column", "gap": "md" },
                "children": [
                    { "component": "heading", "props": { "text": "Repositories" } },
                    {
                        "component": "data-table",
                        "bind": "session.documents",
                        "props": { "columns": ["id", "name", "visibility"] }
                    },
                    { "component": "action", "action": "navigate", "props": { "label": "Open repository" } },
                    { "component": "action", "action": "save", "props": { "label": "Save repository", "variant": "primary" } },
                    { "component": "action", "action": "publish", "props": { "label": "Publish catalog", "variant": "danger" } }
                ]
            },
            "mobile": {
                "component": "stack",
                "props": { "direction": "column" },
                "children": [
                    { "component": "data-table", "bind": "session.documents", "props": { "columns": ["name"] } },
                    { "component": "action", "action": "navigate", "props": { "label": "Open repository" } },
                    { "component": "action", "action": "save", "props": { "label": "Save repository", "variant": "primary" } }
                ]
            }
        },
        "actions": [
            { "name": "navigate", "capability": "view.navigate" },
            { "name": "save", "capability": "entity.save", "entity": "Repository" },
            { "name": "publish", "capability": "studio.publish" }
        ],
        "roles": {
            "operator": ["navigate", "save", "publish"],
            "editor": ["navigate", "save"],
            "viewer": ["navigate"]
        }
    })
}

/// Platform's rows for the table: the repositories one tenant owns. They are the Chord server's documents, which
/// the table binds as `session.documents`.
fn repositories() -> Value {
    json!({ "documents": [
        { "id": "r1", "name": "blank", "visibility": "private" },
        { "id": "r2", "name": "second", "visibility": "internal" }
    ] })
}

fn service() -> UiService {
    UiService::new(spec()).expect("the spec is valid")
}

fn web_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../melt/examples/web-reference/web")
}

/// The reference app's bundle, built once per test binary with the command its documentation names.
fn dist_dir() -> &'static Path {
    static DIST: OnceLock<PathBuf> = OnceLock::new();
    DIST.get_or_init(|| {
        let out = Path::new(&*std::env::current_exe().unwrap().ancestors().nth(3).unwrap().join("tmp").to_str().unwrap().to_owned().leak()).join("platform-demo-dist");
        let output = Command::new("bun")
            .args(["--no-install", "tools/build.ts"])
            .current_dir(web_dir())
            .env("WEB_REFERENCE_OUT", &out)
            .output()
            .expect("bun must be on PATH to build the reference app's bundle");
        assert!(
            output.status.success(),
            "the web build failed. A hand run outside the CI image needs the bundle's package installed first: \
             `(cd melt/examples/web-reference/web && bun install --frozen-lockfile)`. The CI image provides it \
             through NODE_PATH.\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        out
    })
}

fn pg_options(pg: &TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DATABASE.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

/// The spec the Chord server serves for `role`: Platform's spec, with each surface replaced by the surface the
/// service scoped for that role. A control the role does not hold is not in the spec the browser receives.
fn browser_spec(svc: &UiService, source: &Value, role: &str) -> Value {
    let mut out = source.clone();
    for (class, key) in [
        (SurfaceClass::Desktop, "desktop"),
        (SurfaceClass::Mobile, "mobile"),
    ] {
        let scoped: RoleScopedSurface = svc.serve_surface(role, class).unwrap();
        out["surfaces"][key] = scoped.surface;
    }
    out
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

/// The key the app signs Chord join tickets with and the Chord server verifies them with.
const CHORD_TICKET_SECRET: &[u8; 32] = b"platform-stage5-chord-ticket-key";

/// The reference app, signed in for by one actor who holds `role`, with a Chord server on `chord_spec`.
struct Rig {
    base: String,
    _pg: TestPg,
    _stops: Vec<oneshot::Sender<()>>,
}

async fn rig(chord_spec: Value, role: &str) -> Rig {
    let pg = melt_runtime::testpg::start();
    apply(&mut Connection::connect(&pg_options(&pg)).unwrap()).unwrap();
    let pool = Pool::new(pg_options(&pg), 4);

    // The app page and the Chord server are on different ports, so the Chord server lists the app's origin.
    // The app listener is bound first to learn that origin, then served once the app is built.
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_origin = format!("http://{}", app_listener.local_addr().unwrap());

    let chord_dir =
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../studio/chord");
    let contract = Contract::load(&chord_dir).unwrap();
    let (addr, forever) = serve_chord(
        "127.0.0.1",
        0,
        // The browser joins with the ticket the app signs with the same key (chord/frames.md §4.1.1).
        BuildOpts {
            join_ticket_key: Some(JoinTicketKey::new(CHORD_TICKET_SECRET).unwrap()),
            base_spec: chord_spec,
            doc_seed: repositories(),
            fixtures_dir: None,
            chord_dir,
            schema_json: contract.schema_json.clone(),
            capabilities_json: contract.capabilities_json.clone(),
            allowed_origins: vec![app_origin],
        },
    )
    .await
    .unwrap();
    tokio::spawn(forever);

    // The app's outside service is not used by the Chord screen. It is configured because the app requires one.
    let kms = Kms::new(vec![(1, [7u8; 32])]).unwrap();
    let outside_url = "http://127.0.0.1:9".to_string();
    let envelope = kms
        .encrypt("platform-demo/outside", &outside_url, b"unused")
        .unwrap();
    let telemetry = Arc::new(
        ClientTelemetry::new(ClientTelemetryConfig::new(
            "http://127.0.0.1:9",
            vec![(TENANT.into(), "unused-token".into())],
        ))
        .unwrap(),
    );
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let keys = vec![("k1".to_string(), issuer.verifying_key())];
    let cfg = AppConfig {
        chord_ticket_key: ChordTicketKey::new(CHORD_TICKET_SECRET).unwrap(),
        dist: Dist::load(dist_dir()).unwrap(),
        chord_ws: format!("ws://{addr}/ws"),
        chord_session: "platform-demo".into(),
        users: vec![User {
            name: "actor".into(),
            password: Redacted::new(PASSWORD.into()),
            chord_role: role.into(),
        }],
        kms: Arc::new(kms),
        outside: OutsideService {
            base_url: outside_url.clone(),
            envelope,
            key_id: "platform-demo/outside".into(),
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
    let (base, stop) = serve_on(app_listener, Server::new(app.router())).await;
    Rig {
        base,
        _pg: pg,
        _stops: vec![stop],
    }
}

/// Open the reference app at `size`, sign in, open the Chord screen, and wait until the surface is drawn.
fn open(rig: &Rig, size: (u32, u32)) -> Chromium {
    let mut ch = Chromium::launch();
    ch.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": size.0, "height": size.1, "deviceScaleFactor": 1, "mobile": false }),
    );
    ch.navigate(&format!("{}/", rig.base));
    ch.wait_for(
        "the sign-in form",
        "!!document.querySelector('form[action=\"/api/login\"]')",
    );
    ch.eval(&format!(
        "(() => {{ const f = document.querySelector('form'); f.username.value = 'actor'; \
         f.password.value = '{PASSWORD}'; f.requestSubmit(); return 'ok'; }})()"
    ));
    ch.wait_for(
        "the Home screen",
        "document.querySelector('h1.screen-heading')?.textContent === 'Home'",
    );
    ch.eval("(location.hash = '#/chord', 'ok')");
    ch.wait_for(
        "the Chord screen",
        "document.querySelector('h1.screen-heading')?.textContent === 'Chord surface'",
    );
    ch.wait_for(
        "the surface to draw from the Chord server",
        "window.__SF_STORE__?.online === true && document.querySelectorAll('[data-sf-component]').length > 2 \
         && document.querySelectorAll('#app-surface td').length > 0",
    );
    ch
}

/// What the browser drew inside the Chord surface.
const INSPECT: &str = "(() => { \
    const host = document.querySelector('#app-surface'); \
    const box = (e) => { const r = e.getBoundingClientRect(); return { w: r.width, h: r.height, x: r.left, right: r.right }; }; \
    const name = (e) => (e.getAttribute('aria-label') || (e.labels && e.labels[0] && e.labels[0].textContent) || e.textContent || '').trim(); \
    return { \
      width: window.innerWidth, \
      overflow: document.documentElement.scrollWidth - window.innerWidth, \
      text: host.innerText, \
      controls: [...host.querySelectorAll('button, input, textarea, select')].map((e) => ({ tag: e.tagName.toLowerCase(), name: name(e), ...box(e) })), \
      tables: [...host.querySelectorAll('table')].map((t) => ({ label: t.getAttribute('aria-label') || '', \
        headers: [...t.querySelectorAll('th')].map((x) => x.textContent), \
        cells: [...t.querySelectorAll('td')].map((x) => x.textContent) })), \
      diagnostics: window.__SF_DIAGNOSTICS__ || [] }; })()";

struct Drawn(Value);

impl Drawn {
    fn read(ch: &mut Chromium) -> Drawn {
        Drawn(ch.eval(INSPECT))
    }
    fn buttons(&self) -> Vec<String> {
        self.0["controls"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["tag"] == "button")
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    }
    fn text(&self) -> &str {
        self.0["text"].as_str().unwrap()
    }
    /// The browser check: every label in `expected` is a drawn control. The error names the first one absent.
    fn expect_controls(&self, expected: &[&str]) -> Result<(), String> {
        let drawn = self.buttons();
        for want in expected {
            if !drawn.iter().any(|d| d == want) {
                return Err(format!(
                    "the browser drew no control named {want:?}; it drew {drawn:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Draw `role`'s scoped surface for `class` in a real browser and read it.
async fn drawn_for(role: &str, class: SurfaceClass) -> (Chromium, Drawn, Rig) {
    let svc = service();
    let rig = rig(browser_spec(&svc, &spec(), role), role).await;
    let size = if class == SurfaceClass::Desktop {
        DESKTOP
    } else {
        MOBILE
    };
    let mut ch = open(&rig, size);
    let drawn = Drawn::read(&mut ch);
    (ch, drawn, rig)
}

#[test]
fn schema_the_spec_passes_and_a_broken_spec_is_rejected_by_the_validator_and_the_service() {
    let validator = Validator::load_embedded().expect("the pinned contract loads");
    assert_eq!(validator.validate(&spec()), Observation::accept());

    let mut unknown = spec();
    unknown["surfaces"]["desktop"]["children"][0]["component"] = json!("holo-deck");
    assert_ne!(
        validator.validate(&unknown),
        Observation::accept(),
        "an unknown component must not pass"
    );
    assert!(matches!(
        UiService::new(unknown),
        Err(UiServiceError::InvalidSpec(_))
    ));

    let mut no_version = spec();
    no_version.as_object_mut().unwrap().remove("runtimeVersion");
    assert_ne!(validator.validate(&no_version), Observation::accept());
    assert!(UiService::new(no_version).is_err());

    let mut unknown_capability = spec();
    unknown_capability["actions"][1]["capability"] = json!("entity.vaporize");
    assert_ne!(
        validator.validate(&unknown_capability),
        Observation::accept(),
        "a capability outside the registry must not pass"
    );
    assert!(UiService::new(unknown_capability).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn action_a_click_on_a_drawn_button_dispatches_its_id_and_the_service_applies_it_for_the_role(
) {
    let (mut ch, drawn, _rig) = drawn_for("editor", SurfaceClass::Desktop).await;
    drawn
        .expect_controls(&["Save repository"])
        .expect("the editor holds save");
    // Record what the Chord client dispatches, then click the drawn button as a person would.
    ch.eval(
        "(() => { const rt = window.__SF_RUNTIME_INSTANCE__; window.__dispatched = []; const orig = rt.dispatch.bind(rt); \
         rt.dispatch = (n, p) => { window.__dispatched.push(n); return orig(n, p); }; return 'ok'; })()",
    );
    ch.eval(
        "(() => { [...document.querySelectorAll('#app-surface button')] \
         .find((b) => b.getAttribute('aria-label') === 'Save repository').click(); return 'ok'; })()",
    );
    let dispatched = ch.eval("window.__dispatched");
    assert_eq!(dispatched, json!(["save"]));

    let svc = service();
    let done = svc
        .execute_action("editor", "save", Some(&json!({ "name": "blank" })))
        .expect("the editor holds entity.save");
    assert!(done.applied);
    assert_eq!(done.capability, "entity.save");
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_actor_each_actor_is_drawn_only_what_their_role_holds() {
    let mut seen = Vec::new();
    for role in ["operator", "editor", "viewer"] {
        let (_ch, drawn, _rig) = drawn_for(role, SurfaceClass::Desktop).await;
        seen.push((role, drawn));
    }
    let buttons = |i: usize| seen[i].1.buttons();
    assert_eq!(
        (buttons(0).len(), buttons(1).len(), buttons(2).len()),
        (3, 2, 1),
        "{:?}",
        seen.iter()
            .map(|(r, d)| (*r, d.buttons()))
            .collect::<Vec<_>>()
    );
    seen[0].1.expect_controls(&["Publish catalog"]).unwrap();
    assert!(seen[1].1.expect_controls(&["Publish catalog"]).is_err());
    assert!(seen[2].1.expect_controls(&["Save repository"]).is_err());
    assert!(!seen[2].1.text().contains("Save repository"));
    seen[2].1.expect_controls(&["Open repository"]).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn accessibility_every_control_has_a_name_and_a_usable_target() {
    for class in [SurfaceClass::Desktop, SurfaceClass::Mobile] {
        let (_ch, drawn, _rig) = drawn_for("editor", class).await;
        let controls = drawn.0["controls"].as_array().unwrap();
        assert!(!controls.is_empty(), "{class:?} drew no control");
        for c in controls {
            let name = c["name"].as_str().unwrap();
            assert!(
                !name.trim().is_empty(),
                "{class:?}: an unnamed {}",
                c["tag"]
            );
            let (w, h) = (c["w"].as_f64().unwrap(), c["h"].as_f64().unwrap());
            assert!(
                w >= MIN_TARGET && h >= MIN_TARGET,
                "{class:?}: {name:?} is {w}x{h}, under the {MIN_TARGET}px target"
            );
        }
        for t in drawn.0["tables"].as_array().unwrap() {
            assert!(
                !t["label"].as_str().unwrap().trim().is_empty(),
                "{class:?}: a table has no accessible name"
            );
        }
        assert_eq!(drawn.0["diagnostics"], json!([]), "{class:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mobile_and_desktop_each_draw_their_own_surface_inside_their_own_viewport() {
    let (_d, desktop, _r1) = drawn_for("editor", SurfaceClass::Desktop).await;
    let (_m, mobile, _r2) = drawn_for("editor", SurfaceClass::Mobile).await;
    assert_eq!(desktop.0["width"], DESKTOP.0);
    assert_eq!(mobile.0["width"], MOBILE.0);
    // Desktop carries the heading and all three data columns. Mobile carries the one column the spec names.
    assert!(desktop.text().contains("Repositories"));
    let columns = |d: &Drawn| d.0["tables"][0]["headers"].clone();
    assert_eq!(columns(&desktop), json!(["id", "name", "visibility"]));
    assert_eq!(columns(&mobile), json!(["name"]));
    for (name, d) in [("desktop", &desktop), ("mobile", &mobile)] {
        assert!(d.0["tables"][0]["cells"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "blank"));
        d.expect_controls(&["Save repository"]).unwrap();
        assert!(
            d.0["overflow"].as_i64().unwrap() <= 0,
            "{name}: the page is wider than the viewport"
        );
        for c in d.0["controls"].as_array().unwrap() {
            assert!(
                c["x"].as_f64().unwrap() >= -0.5
                    && c["right"].as_f64().unwrap() <= d.0["width"].as_f64().unwrap() + 0.5,
                "{name}: {} leaves the viewport",
                c["name"]
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unprivileged_an_action_the_role_lacks_has_no_control_and_is_denied_when_forced() {
    let (_ch, drawn, _rig) = drawn_for("viewer", SurfaceClass::Desktop).await;
    assert!(drawn.expect_controls(&["Save repository"]).is_err());
    assert!(!drawn.text().contains("Save repository"));

    let svc = service();
    // Forced past the renderer, as a hostile client would send it: the service still refuses.
    let err = svc
        .execute_action("viewer", "save", Some(&json!({ "name": "Malicious edit" })))
        .expect_err("the viewer lacks entity.save");
    assert_eq!(
        err,
        ActionError::Denied {
            role: "viewer".into(),
            capability: "entity.save".into(),
            reason: "role 'viewer' lacks capability 'entity.save'".into(),
        }
    );
    // The editor may save but not publish. A grant for one action is not a grant for the next.
    let err = svc.execute_action("editor", "publish", None).unwrap_err();
    assert!(
        matches!(err, ActionError::Denied { ref capability, .. } if capability == "studio.publish")
    );
    // An actor outside the spec is no one.
    assert!(matches!(
        svc.execute_action("intruder", "navigate", None),
        Err(ActionError::UnknownRole { .. })
    ));
}

/// Defeat run: drop a granted action from the role, and the browser check finds the control absent. The check
/// passes on the real spec first, so the failure is the dropped grant and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn defeat_a_dropped_grant_is_absent_from_the_drawn_page_and_the_browser_check_says_so() {
    let expected = ["Open repository", "Save repository"];

    let (_ch, whole, _rig) = drawn_for("editor", SurfaceClass::Desktop).await;
    whole
        .expect_controls(&expected)
        .expect("the real spec draws every granted control");

    let mut dropped = spec();
    dropped["roles"]["editor"] = json!(["navigate"]);
    let svc = UiService::new(dropped.clone()).unwrap();
    let rig = rig(browser_spec(&svc, &dropped, "editor"), "editor").await;
    let mut ch = open(&rig, DESKTOP);
    let defeated = Drawn::read(&mut ch);
    let err = defeated
        .expect_controls(&expected)
        .expect_err("the browser check must find the dropped grant absent");
    assert!(err.contains("Save repository"), "{err}");
    assert!(!defeated.text().contains("Save repository"));
}
