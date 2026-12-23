//! Integration tests for feature `platform-authorized-api-catalog`.
//!
//! Test Plan:
//! - Read the actual catalog as owner, member and unrelated browser; compare schemas/actions to executable API
//!   authorization and attempt forged capability/action requests.
//! - Defeat run: Publish a global unscoped catalog or trust an edited UI capability as authority and show forbidden
//!   data/action access.
//!
//! Every test runs the real `superfield-platform` binary against a real Postgres. The catalog is read over HTTP
//! with each audience's real credential: a member's session bearer, a browser's session cookie, and the owner's
//! recovery-key proof. Each catalog is then compared with what the action routes do. An operation the catalog
//! lists reaches the route's own work, and an operation it omits meets the route's own refusal. The attacks
//! are sent at the routes: an edited catalog, a global catalog, a foreign tenant, a forged capability, and a
//! stale policy digest. None of the nine `x-defeat-*` hooks is used here.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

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
            "catalog-{tag}-{}-{}",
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
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let platform = || {
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", dir.0.join("data"))
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            // No model provider is configured, so Dave's operations must be absent from the catalog and refused by
            // the route.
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
    };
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
    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or("").to_string()
    }
}

/// One request. `headers` are sent as given, so a test can present a cookie, a second credential or a forged
/// tenant header.
fn call(
    api: &Api,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent
        .request(method, &format!("{}{path}", api.origin))
        .set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    for (name, val) in headers {
        req = req.set(name, val);
    }
    let res = match body.filter(|_| method != "GET") {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {path}: {e}"),
    };
    Reply {
        status: res.status(),
        body: res.into_string().unwrap(),
    }
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn public_of(key: &SigningKey) -> String {
    b64(key.verifying_key().to_sec1_point(false).as_bytes())
}

/// Sign as CCSD and `sf` sign: the domain prefix, then the challenge bytes, low S.
fn sign(key: &SigningKey, message_b64: &str) -> String {
    let mut bytes = SIGN_DOMAIN.to_vec();
    bytes.extend(URL_SAFE_NO_PAD.decode(message_b64).unwrap());
    let sig: Signature = key.sign(&bytes);
    b64(&sig.normalize_s().to_bytes())
}

struct Agent {
    token: String,
    tenant: String,
    browser: common::browser::Browser,
    address: String,
    /// The owner's recovery key, bound by the claim that created the tenant.
    owner: SigningKey,
}

/// Pair a fresh browser and claim its address through the shared helper, which binds a fresh recovery key.
fn claim(api: &Api) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(&api.origin);
    let claimed = common::recovery::claim(&api.origin, &address);
    let me = call(api, "GET", "/v1/me", Some(&claimed.token), &[], None).json();
    assert_eq!(me["recovery_ready"], true);
    Agent {
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token: claimed.token,
        browser,
        address,
        owner: claimed.recovery.0,
    }
}

fn recovery_challenge(
    api: &Api,
    tenant: &str,
    action: &str,
    key: &SigningKey,
    target: Option<&str>,
) -> Reply {
    let mut body = json!({ "tenant_id": tenant, "action": action, "public_key": public_of(key) });
    if let Some(t) = target {
        body["target_public_key"] = json!(t);
    }
    call(
        api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        &[],
        Some(&body),
    )
}

fn proof(key: &SigningKey, challenge: &Value) -> Value {
    json!({
        "challenge_id": challenge["challenge_id"],
        "public_key": public_of(key),
        "signature": sign(key, challenge["message"].as_str().unwrap()),
    })
}

fn recovery_submit(api: &Api, key: &SigningKey, challenge: &Value) -> Reply {
    call(
        api,
        "POST",
        "/v1/recovery-keys",
        None,
        &[],
        Some(&proof(key, challenge)),
    )
}

/// The owner reads the catalog: a fresh `prove` challenge, signed, then `POST /v1/catalog`.
fn owner_catalog(api: &Api, tenant: &str, key: &SigningKey) -> Reply {
    let c = recovery_challenge(api, tenant, "prove", key, None);
    assert_eq!(c.status, 201, "{}", c.body);
    call(
        api,
        "POST",
        "/v1/catalog",
        None,
        &[],
        Some(&proof(key, &c.json())),
    )
}

fn member_catalog(api: &Api, token: &str) -> Value {
    let r = call(api, "GET", "/v1/catalog", Some(token), &[], None);
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn ids(catalog: &Value) -> BTreeSet<String> {
    catalog["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_string())
        .collect()
}

fn set(of: &[&str]) -> BTreeSet<String> {
    of.iter().map(|s| s.to_string()).collect()
}

fn post(api: &Api, token: &str, path: &str, body: Value) -> Reply {
    call(api, "POST", path, Some(token), &[], Some(&body))
}

/// A project of the agent's tenant with one repository attached, and `services` enabled.
fn project_with_repo(api: &Api, a: &Agent, project: &str, repo: &str, services: &[&str]) -> String {
    let r = post(api, &a.token, "/v1/repos", json!({ "name": repo }));
    assert_eq!(r.status, 201, "{}", r.body);
    let p = post(api, &a.token, "/v1/projects", json!({ "name": project }));
    assert_eq!(p.status, 201, "{}", p.body);
    let id = p.json()["project_id"].as_str().unwrap().to_string();
    let r = post(
        api,
        &a.token,
        &format!("/v1/projects/{id}/repos"),
        json!({ "repository": repo }),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    for s in services {
        let r = post(
            api,
            &a.token,
            &format!("/v1/projects/{id}/services/{s}/enable"),
            json!({}),
        );
        assert_eq!(r.status, 200, "{}", r.body);
    }
    id
}

/// Send a service request for `repo` with a commit that is not on the remote. A request the service gate
/// admits goes on to the commit check and answers 422. A request the gate refuses answers 403.
fn submit(api: &Api, token: &str, path: &str, param: (&str, &str), repo: &str) -> Reply {
    let mut body = json!({ "repository": repo, "commit_sha": SHA });
    body[param.0] = json!(param.1);
    // A CI request also pins its workflow (`ci_runs.rs`).
    if path == "/v1/ci/runs" {
        body["workflow_digest"] = json!(format!("sha256:{}", "c".repeat(64)));
    }
    call(
        api,
        "POST",
        path,
        Some(token),
        &[("Idempotency-Key", &uuid::Uuid::new_v4().to_string())],
        Some(&body),
    )
}

const SERVICES: [(&str, &str, &str, (&str, &str)); 4] = [
    ("audit", "audits.submit", "/v1/audits", ("profile", "full")),
    ("ci", "ci.submit", "/v1/ci/runs", ("operation", "test")),
    ("task", "tasks.submit", "/v1/tasks", ("operation", "build")),
    (
        "app",
        "deployments.submit",
        "/v1/deployments",
        (
            "artifact_digest",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ),
    ),
];

#[test]
fn catalogs_are_scoped_to_the_audience_and_match_what_the_routes_authorize() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "catalog_scope");
    let a = claim(&api);
    let b = claim(&api);
    assert_ne!(a.tenant, b.tenant);
    let owner_a = a.owner.clone();

    // Tenant A enables CI only. Tenant B enables everything, so a global catalog would show it.
    let a_project = project_with_repo(&api, &a, "ledger", "app", &["ci"]);
    let b_project = project_with_repo(
        &api,
        &b,
        "payroll",
        "payroll-app",
        &["audit", "ci", "task", "app"],
    );

    // ---- Member ----
    let cat = member_catalog(&api, &a.token);
    assert_eq!(cat["catalog_version"], "1");
    assert_eq!(
        cat["audience"],
        json!({ "kind": "member", "role": "member" })
    );
    assert_eq!(cat["tenant_id"], json!(a.tenant));
    assert_eq!(cat["chord"]["runtime_version"], "1");
    assert_eq!(cat["chord"]["registry_version"], "1");
    assert!(cat["chord"]["schema_sha256"].as_str().unwrap().len() == 64);
    assert!(cat["policy_digest"].as_str().unwrap().len() == 64);
    let offered: Vec<&str> = cat["chord"]["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["offered"] == true)
        .map(|c| c["token"].as_str().unwrap())
        .collect();
    assert_eq!(
        offered,
        ["view.navigate"],
        "only view.navigate has a Platform authority"
    );
    let got = ids(&cat);
    for want in [
        "identity.me",
        "projects.list",
        "projects.create",
        "repos.create",
        "refs.protect",
        "ci.submit",
        "requests.get",
        "catalog.check",
    ] {
        assert!(got.contains(want), "{want} missing from {got:?}");
    }
    // Tenant A has only CI enabled. Dave has no model provider. Nothing of the other audiences is offered.
    for absent in [
        "audits.submit",
        "tasks.submit",
        "deployments.submit",
        "conversations.open",
        "conversations.get",
        "conversations.message",
        "billing.checkout",
        "agents.enroll",
        "recovery_key.rotate",
    ] {
        assert!(
            !got.contains(absent),
            "{absent} must not be offered: {got:?}"
        );
    }
    // Only A's data, never B's.
    let projects = cat["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["project_id"], json!(a_project));
    assert_eq!(projects[0]["services"]["ci"], true);
    assert_eq!(projects[0]["services"]["audit"], false);
    for leak in [b.tenant.as_str(), b_project.as_str(), "payroll"] {
        assert!(!cat.to_string().contains(leak), "{leak} leaked");
    }
    // Every request body the catalog describes is a closed object.
    for o in cat["operations"].as_array().unwrap() {
        if let Some(req) = o.get("request") {
            assert_eq!(req["additionalProperties"], false, "{o}");
        }
    }

    // ---- The catalog against the routes ----
    // A listed service reaches the route's own work: the commit check. An omitted service meets the gate.
    for (service, id, path, param) in SERVICES {
        let r = submit(&api, &a.token, path, param, "app");
        if got.contains(id) {
            assert_eq!(service, "ci");
            assert_eq!(r.status, 422, "{id}: {}", r.body);
            assert_eq!(r.error(), "commit_not_on_superfield_remote");
        } else {
            assert_eq!(r.status, 403, "{id}: {}", r.body);
            assert_eq!(r.error(), "service_disabled");
        }
    }
    // Dave is omitted, and the route says why.
    for (method, path) in [
        ("POST", "/v1/conversations"),
        (
            "GET",
            "/v1/conversations/00000000-0000-4000-8000-000000000000",
        ),
    ] {
        let r = call(&api, method, path, Some(&a.token), &[], Some(&json!({})));
        assert_eq!(r.status, 503, "{path}: {}", r.body);
    }
    // A read the catalog lists returns data, and only A's.
    let listed = call(&api, "GET", "/v1/projects", Some(&a.token), &[], None);
    assert_eq!(listed.status, 200);
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    // The catalog is not a way into another tenant. The route refuses B's project and B's repository.
    let r = call(
        &api,
        "GET",
        &format!("/v1/projects/{b_project}"),
        Some(&a.token),
        &[],
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    let r = submit(
        &api,
        &a.token,
        "/v1/ci/runs",
        ("operation", "test"),
        "payroll-app",
    );
    assert_eq!(r.status, 404, "{}", r.body);

    // ---- Defeat: an edited catalog and a global catalog are authority for nothing ----
    // The agent edits its catalog to add every service, and acts on it. The routes decide, and they refuse.
    let mut edited = cat.clone();
    for (service, id, path, _) in SERVICES {
        if service != "ci" {
            edited["operations"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "id": id, "method": "POST", "path": path }));
        }
    }
    assert!(ids(&edited).is_superset(&set(&[
        "audits.submit",
        "tasks.submit",
        "deployments.submit"
    ])));
    for (service, id, path, param) in SERVICES {
        if ids(&edited).contains(id) && service != "ci" {
            let r = submit(&api, &a.token, path, param, "app");
            assert_eq!(r.status, 403, "edited catalog entry {id}: {}", r.body);
            assert_eq!(r.error(), "service_disabled");
        }
    }
    // The same edit presented to the check route is refused, and so is its digest.
    let r = post(
        &api,
        &a.token,
        "/v1/catalog/check",
        json!({
            "catalog_version": "1",
            "policy_digest": cat["policy_digest"],
            "chord": { "runtime_version": "1", "registry_version": "1" },
            "operations": ["audits.submit"],
        }),
    );
    assert_eq!(
        (r.status, r.error().as_str()),
        (422, "operation_not_in_catalog")
    );
    // A request for the other tenant's catalog, by every channel a naive global catalog might read, gets A's.
    for (path, headers) in [
        (format!("/v1/catalog?tenant_id={}", b.tenant), vec![]),
        (
            "/v1/catalog".to_string(),
            vec![("X-Tenant-Id", b.tenant.as_str())],
        ),
        ("/v1/catalog".to_string(), vec![("X-Audience", "owner")]),
    ] {
        let r = call(&api, "GET", &path, Some(&a.token), &headers, None);
        assert_eq!(r.status, 200, "{}", r.body);
        let other = r.json();
        assert_eq!(other["tenant_id"], json!(a.tenant));
        assert_eq!(other["policy_digest"], cat["policy_digest"]);
    }
    // B's own catalog differs: its policy is its own.
    let b_cat = member_catalog(&api, &b.token);
    assert_eq!(b_cat["tenant_id"], json!(b.tenant));
    assert_ne!(b_cat["policy_digest"], cat["policy_digest"]);
    assert!(ids(&b_cat).is_superset(&set(&[
        "audits.submit",
        "tasks.submit",
        "deployments.submit"
    ])));
    assert!(!b_cat.to_string().contains(&a.tenant));

    // ---- Credentials ----
    let none = call(&api, "GET", "/v1/catalog", None, &[], None);
    assert_eq!((none.status, none.error().as_str()), (401, "unauthorized"));
    let garbage = call(&api, "GET", "/v1/catalog", Some("not-a-token"), &[], None);
    assert_eq!(garbage.status, 401, "{}", garbage.body);
    // A bootstrap-minted development token never speaks for an agent, whatever `sub` it names.
    let minted = call(
        &api,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        &[],
        Some(&json!({ "sub": "dev-1", "scopes": ["git:read"] })),
    );
    assert_eq!(minted.status, 201, "{}", minted.body);
    let dev = minted.json()["token"].as_str().unwrap().to_string();
    let r = call(&api, "GET", "/v1/catalog", Some(&dev), &[], None);
    assert_eq!(
        (r.status, r.error().as_str()),
        (403, "claimed_agent_required")
    );
    // A bearer that is present decides: a valid browser cookie beside a bad bearer does not rescue it.
    let cookie = a.browser.prove(&api.origin).expect("A's browser proves");
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        Some("not-a-token"),
        &[("Cookie", &cookie)],
        None,
    );
    assert_eq!(r.status, 401, "{}", r.body);

    // ---- Browser ----
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        None,
        &[("Cookie", &cookie)],
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let bc = r.json();
    assert_eq!(
        bc["audience"],
        json!({ "kind": "browser", "role": "billing" })
    );
    assert_eq!(bc["tenant_id"], json!(a.tenant));
    assert_eq!(
        ids(&bc),
        set(&[
            "billing.page",
            "billing.checkout",
            "catalog.get",
            "catalog.check"
        ])
    );
    assert!(
        bc.get("projects").is_none(),
        "a billing browser reads no project data"
    );
    assert!(!bc.to_string().contains(&a_project));
    // A page on another origin cannot post with the cookie: `origin_check` refuses it 403 before any handler.
    // A member's bearer call sends neither header and is unaffected (every `post` above and below).
    let sibling = format!("https://evil.{}", api.origin.trim_start_matches("http://"));
    for path in ["/v1/catalog", "/v1/catalog/check"] {
        for forged in [
            ("Origin", "https://evil.example.test"),
            ("Origin", sibling.as_str()),
            ("Sec-Fetch-Site", "same-site"),
            ("Sec-Fetch-Site", "cross-site"),
        ] {
            let r = call(
                &api,
                "POST",
                path,
                None,
                &[("Cookie", &cookie), forged],
                Some(&json!({})),
            );
            assert_eq!(
                (r.status, r.error().as_str()),
                (403, "forbidden"),
                "{path} {forged:?}: {}",
                r.body
            );
        }
        // The same origin is not refused by the layer (the handler may still answer as it does today).
        let r = call(
            &api,
            "POST",
            path,
            None,
            &[
                ("Cookie", &cookie),
                ("Origin", api.origin.as_str()),
                ("Sec-Fetch-Site", "same-origin"),
            ],
            Some(&json!({})),
        );
        assert_ne!(r.status, 403, "{path}: {}", r.body);
    }
    // The cookie opens nothing a member route guards.
    for (method, path) in [
        ("GET", "/v1/projects"),
        ("GET", "/v1/me"),
        ("POST", "/v1/ci/runs"),
    ] {
        let r = call(
            &api,
            method,
            path,
            None,
            &[("Cookie", &cookie)],
            Some(&json!({})),
        );
        assert_eq!(r.status, 401, "{path}: {}", r.body);
    }
    // The cookie token is not a member session, as a bearer either.
    let token = cookie.split_once('=').unwrap().1;
    let r = call(&api, "GET", "/v1/catalog", Some(token), &[], None);
    assert_eq!(
        (r.status, r.error().as_str()),
        (403, "claimed_agent_required")
    );
    // The member session is not a browser cookie.
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        None,
        &[("Cookie", &format!("sf_browser={}", a.token))],
        None,
    );
    assert_eq!(r.status, 401, "{}", r.body);
    // A tampered cookie is no cookie.
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        None,
        &[("Cookie", &format!("{cookie}x"))],
        None,
    );
    assert_eq!(r.status, 401, "{}", r.body);
    // B's browser reads B's catalog, not A's.
    let b_cookie = b.browser.prove(&api.origin).expect("B's browser proves");
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        None,
        &[("Cookie", &b_cookie)],
        None,
    );
    assert_eq!(r.json()["tenant_id"], json!(b.tenant));

    // An unrelated browser: one with a pairing and no agent gets no session, so no catalog.
    let stranger = common::browser::Browser::new();
    stranger.pair(&api.origin);
    let denied = stranger.prove(&api.origin).unwrap_err();
    assert_eq!(denied.status, 403, "{}", denied.body);
    let r = call(&api, "GET", "/v1/catalog", None, &[], None);
    assert_eq!(r.status, 401);
    // One that never registered gets no challenge at all.
    let unknown = common::browser::Browser::new();
    assert_eq!(unknown.prove(&api.origin).unwrap_err().status, 404);

    // The browser role is read again on every request: once A's address is revoked, the same cookie reads nothing.
    api.db
        .batch_execute(&format!(
            "update pairings set revoked_at = now() where address = '{}'",
            a.address
        ))
        .unwrap();
    let r = call(
        &api,
        "GET",
        "/v1/catalog",
        None,
        &[("Cookie", &cookie)],
        None,
    );
    assert_eq!((r.status, r.error().as_str()), (403, "no_role"));

    // ---- Owner ----
    let r = owner_catalog(&api, &a.tenant, &owner_a);
    assert_eq!(r.status, 200, "{}", r.body);
    let oc = r.json();
    assert_eq!(oc["audience"], json!({ "kind": "owner", "role": "owner" }));
    assert_eq!(oc["tenant_id"], json!(a.tenant));
    assert_eq!(ids(&oc), set(&["recovery_key.rotate", "agents.enroll"]));
    assert!(oc.get("projects").is_none());
    // The owner's catalog is not a member's: the owner has no session, and a member has no recovery key.
    assert!(!ids(&oc).contains("ci.submit") && !ids(&cat).contains("agents.enroll"));
    // Ownership is proof of possession of the tenant's own recovery key. No bearer stands in for it.
    let r = call(
        &api,
        "POST",
        "/v1/catalog",
        Some(&a.token),
        &[],
        Some(&json!({})),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    // A member's own key is no owner key, and neither is another tenant's owner.
    let owner_b = b.owner.clone();
    let c = recovery_challenge(&api, &a.tenant, "prove", &owner_b, None);
    assert_eq!((c.status, c.error().as_str()), (401, "key_mismatch"));
    // B's owner proves for B, and gets B.
    let r = owner_catalog(&api, &b.tenant, &owner_b);
    assert_eq!(r.json()["tenant_id"], json!(b.tenant));
    // A proof signed by another key over A's challenge is refused.
    let c = recovery_challenge(&api, &a.tenant, "prove", &owner_a, None).json();
    let forged = json!({
        "challenge_id": c["challenge_id"],
        "public_key": public_of(&owner_a),
        "signature": sign(&owner_b, c["message"].as_str().unwrap()),
    });
    let r = call(&api, "POST", "/v1/catalog", None, &[], Some(&forged));
    assert_eq!(r.status, 401, "{}", r.body);
    // The honest proof of the same challenge still works once, and a replay is refused.
    let honest = proof(&owner_a, &c);
    assert_eq!(
        call(&api, "POST", "/v1/catalog", None, &[], Some(&honest)).status,
        200
    );
    let r = call(&api, "POST", "/v1/catalog", None, &[], Some(&honest));
    assert_eq!(
        (r.status, r.error().as_str()),
        (409, "challenge_already_used")
    );
    // A challenge for another action is spent by its own route, never here.
    let target = melt_auth::token::generate_signing_key().unwrap();
    let c = recovery_challenge(
        &api,
        &a.tenant,
        "rotate",
        &owner_a,
        Some(&public_of(&target)),
    );
    assert_eq!(c.status, 201, "{}", c.body);
    let rotate = c.json();
    let r = call(
        &api,
        "POST",
        "/v1/catalog",
        None,
        &[],
        Some(&proof(&owner_a, &rotate)),
    );
    assert_eq!(
        (r.status, r.error().as_str()),
        (401, "proof_of_possession_failed")
    );
    // A key the owner has rotated away reads nothing, even with a challenge issued before the rotation.
    let pending = recovery_challenge(&api, &a.tenant, "prove", &owner_a, None).json();
    let r = recovery_submit(&api, &owner_a, &rotate);
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        &api,
        "POST",
        "/v1/catalog",
        None,
        &[],
        Some(&proof(&owner_a, &pending)),
    );
    assert_eq!(
        (r.status, r.error().as_str()),
        (401, "recovery_key_superseded")
    );
    let r = owner_catalog(&api, &a.tenant, &target);
    assert_eq!(
        r.status, 200,
        "the new key reads the owner catalog: {}",
        r.body
    );

    // Refused owner reads are audited, and no key material is written.
    let rows = api
        .db
        .query(
            "select result, coalesce(detail::text, '') from audit_log
             where action = 'catalog.read' and resource_id = $1 order by id",
            &[Some(&a.tenant)],
        )
        .unwrap()
        .rows;
    assert!(
        rows.iter().any(|r| r[0].as_deref() == Some("allowed")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|r| r[0].as_deref() == Some("denied")),
        "{rows:?}"
    );
    for r in &rows {
        assert!(!r[1].as_deref().unwrap_or("").contains("PRIVATE"));
    }
}

#[test]
fn forged_references_and_version_drift_fail_closed_and_policy_is_read_live() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(&pg, "catalog_drift");
    let a = claim(&api);
    let project = project_with_repo(&api, &a, "ledger", "app", &["ci"]);

    let cat = member_catalog(&api, &a.token);
    let digest = cat["policy_digest"].as_str().unwrap().to_string();
    let check = |body: Value| post(&api, &a.token, "/v1/catalog/check", body);
    let base = |extra: Value| {
        let mut b = json!({
            "catalog_version": "1",
            "policy_digest": digest,
            "chord": { "runtime_version": "1", "registry_version": "1" },
        });
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        b
    };

    // A spec that references only what the catalog holds passes.
    let ok = check(base(json!({
        "capabilities": ["view.navigate"],
        "operations": ["ci.submit", "projects.list"],
    })));
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.json()["policy_digest"], json!(digest));

    // Forged and unsupported capabilities fail closed: unknown to the registry, or named and not offered.
    for (cap, code) in [
        ("shell.exec", "unknown_capability"),
        ("entity.save", "capability_not_offered"),
        ("studio.publish", "capability_not_offered"),
        ("studio.steer", "capability_not_offered"),
    ] {
        let r = check(base(json!({ "capabilities": ["view.navigate", cap] })));
        assert_eq!(
            (r.status, r.error().as_str()),
            (422, code),
            "{cap}: {}",
            r.body
        );
        assert_eq!(r.json()["detail"], cap);
    }
    // Forged actions: absent here, another audience's, or invented.
    for id in [
        "audits.submit",
        "billing.checkout",
        "agents.enroll",
        "browser.eval",
    ] {
        let r = check(base(json!({ "operations": [id] })));
        assert_eq!(
            (r.status, r.error().as_str()),
            (422, "operation_not_in_catalog"),
            "{id}"
        );
    }
    // Version drift is 409 on each axis.
    for (patch, code) in [
        (json!({ "catalog_version": "2" }), "catalog_version_drift"),
        (
            json!({ "chord": { "runtime_version": "2", "registry_version": "1" } }),
            "chord_version_drift",
        ),
        (
            json!({ "chord": { "runtime_version": "1", "registry_version": "9" } }),
            "chord_version_drift",
        ),
        (json!({ "policy_digest": "0".repeat(64) }), "policy_drift"),
    ] {
        let r = check(base(patch));
        assert_eq!((r.status, r.error().as_str()), (409, code), "{}", r.body);
    }
    // A body that adds a field of its own, or leaves out a version, is refused outright.
    let r = check(base(json!({ "grant": ["entity.save"] })));
    assert_eq!((r.status, r.error().as_str()), (400, "invalid_body"));
    let r = post(
        &api,
        &a.token,
        "/v1/catalog/check",
        json!({ "policy_digest": digest }),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    let r = call(
        &api,
        "POST",
        "/v1/catalog/check",
        None,
        &[],
        Some(&base(json!({}))),
    );
    assert_eq!(r.status, 401, "an unauthenticated check is refused");

    // Policy is read live. Before the audit service is enabled, the route refuses and the catalog omits it.
    let (_, id, path, param) = SERVICES[0];
    assert!(!ids(&cat).contains(id));
    let r = submit(&api, &a.token, path, param, "app");
    assert_eq!((r.status, r.error().as_str()), (403, "service_disabled"));
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{project}/services/audit/enable"),
        json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);

    // The digest the spec was built against is now stale. The check refuses it rather than guess.
    let r = check(base(json!({ "operations": ["ci.submit"] })));
    assert_eq!(
        (r.status, r.error().as_str()),
        (409, "policy_drift"),
        "{}",
        r.body
    );
    // The new catalog lists the operation, and the route now reaches its own work.
    let fresh = member_catalog(&api, &a.token);
    assert!(ids(&fresh).contains(id));
    assert_ne!(fresh["policy_digest"], cat["policy_digest"]);
    let r = post(
        &api,
        &a.token,
        "/v1/catalog/check",
        json!({
            "catalog_version": "1",
            "policy_digest": fresh["policy_digest"],
            "chord": { "runtime_version": "1", "registry_version": "1" },
            "operations": [id],
        }),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = submit(&api, &a.token, path, param, "app");
    assert_eq!(
        (r.status, r.error().as_str()),
        (422, "commit_not_on_superfield_remote")
    );

    // Disabling it removes it again, from the catalog and from the route, and the old catalog is not cached.
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{project}/services/audit/disable"),
        json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let again = member_catalog(&api, &a.token);
    assert!(!ids(&again).contains(id));
    assert_eq!(again["policy_digest"], cat["policy_digest"]);
    let r = submit(&api, &a.token, path, param, "app");
    assert_eq!((r.status, r.error().as_str()), (403, "service_disabled"));

    // A service enabled on a project with no repository is not usable, so it is not offered.
    let empty = post(&api, &a.token, "/v1/projects", json!({ "name": "empty" }));
    let empty_id = empty.json()["project_id"].as_str().unwrap().to_string();
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{empty_id}/services/task/enable"),
        json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!ids(&member_catalog(&api, &a.token)).contains("tasks.submit"));
    let r = submit(&api, &a.token, "/v1/tasks", ("operation", "build"), "app");
    assert_eq!((r.status, r.error().as_str()), (403, "service_disabled"));
}
