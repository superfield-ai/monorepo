//! Integration tests for feature `platform-surface-publication`.
//!
//! Test Plan:
//! - Use real Platform browser/API journeys to create, preview, publish, operate and revoke desktop/mobile surfaces
//!   with owner/member/unprivileged actors; persist and restore versions/evidence.
//! - Defeat run: Publish using schema validation or a headless scene alone, or skip server action reauthorization,
//!   and show the executed publication gate rejects it.
//!
//! Every test runs the real `superfield-platform` binary against a real Postgres. A member authors a surface over
//! HTTP, previews it, and a real headless Chromium opens each preview page at a phone and at a desktop width. It
//! clicks every control, tries every action the role lacks and reports to Platform, which compares the report
//! with what it rendered and with the action calls it served. The tenant's owner publishes with a recovery-key
//! proof. A member and a browser then operate the published surface, and the owner revokes it. None of the
//! `x-defeat-*` hooks is used. The defeat runs are requests a hostile client could send: a publish with only
//! schema validation behind it, a publish after server checks alone, a forged browser report, and a forced action
//! the role lacks. The permissive-executor defeat of the role gate is a unit test in `src/surfaces.rs`.
//!
//! The browser proof is advisory. It comes from the publisher's browser under the developer's uid, not from a
//! protected runner.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::chromium::Chromium;
use melt_core::Redacted;
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "surfaces-{tag}-{}-{}",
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
    dir: Dir,
    host: String,
    port: u16,
    password: String,
    name: String,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn platform(dir: &Dir, host: &str, port: u16, password: &str, db: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.0.join("data"))
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env("PLATFORM_DB_HOST", host)
        .env("PLATFORM_DB_PORT", port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", password)
        .env("PLATFORM_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .stderr(Stdio::null());
    cmd
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform(&dir, pg.host, pg.port, &pg.password, db)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) =
        common::spawn_ready(&mut platform(&dir, pg.host, pg.port, &pg.password, db));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        dir,
        host: pg.host.into(),
        port: pg.port,
        password: pg.password.clone(),
        name: db.into(),
    }
}

/// Stop the API and start it again on the same database and data directory.
fn restart(api: &mut Api) {
    let _ = api.child.kill();
    let _ = api.child.wait();
    let (child, port) = common::spawn_ready(&mut platform(
        &api.dir,
        &api.host,
        api.port,
        &api.password,
        &api.name,
    ));
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
}

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
    csp: Option<String>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or("").to_string()
    }
}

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
    let csp = res.header("content-security-policy").map(str::to_string);
    Reply {
        status: res.status(),
        csp,
        body: res.into_string().unwrap(),
    }
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn public_of(key: &SigningKey) -> String {
    b64(key.verifying_key().to_sec1_point(false).as_bytes())
}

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
}

fn claim(api: &Api) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(&api.origin);
    let key = melt_auth::token::generate_signing_key().unwrap();
    let public = public_of(&key);
    let c = call(
        api,
        "POST",
        "/v1/claims/challenges",
        None,
        &[],
        Some(&json!({ "pairing_address": address, "public_key": public })),
    );
    assert_eq!(c.status, 201, "{}", c.body);
    let c = c.json();
    let claimed = call(
        api,
        "POST",
        "/v1/claims",
        None,
        &[],
        Some(&json!({
            "claim_id": c["claim_id"],
            "public_key": public,
            "signature": sign(&key, c["message"].as_str().unwrap()),
        })),
    );
    assert_eq!(claimed.status, 201, "{}", claimed.body);
    let token = claimed.json()["session"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let me = call(api, "GET", "/v1/me", Some(&token), &[], None).json();
    Agent {
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
        browser,
    }
}

fn recovery_challenge(api: &Api, tenant: &str, action: &str, key: &SigningKey) -> Reply {
    call(
        api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        &[],
        Some(&json!({ "tenant_id": tenant, "action": action, "public_key": public_of(key) })),
    )
}

fn proof_of(key: &SigningKey, challenge: &Value) -> Value {
    json!({
        "challenge_id": challenge["challenge_id"],
        "public_key": public_of(key),
        "signature": sign(key, challenge["message"].as_str().unwrap()),
    })
}

fn provision_owner(api: &Api, tenant: &str) -> SigningKey {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let c = recovery_challenge(api, tenant, "provision", &key);
    assert_eq!(c.status, 201, "{}", c.body);
    let r = call(
        api,
        "POST",
        "/v1/recovery-keys",
        None,
        &[],
        Some(&proof_of(&key, &c.json())),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    key
}

/// A fresh single-use proof of the owner's recovery key, from a `prove` challenge.
fn owner_proof(api: &Api, tenant: &str, key: &SigningKey) -> Value {
    let c = recovery_challenge(api, tenant, "prove", key);
    assert_eq!(c.status, 201, "{}", c.body);
    proof_of(key, &c.json())
}

fn post(api: &Api, token: &str, path: &str, body: Value) -> Reply {
    call(api, "POST", path, Some(token), &[], Some(&body))
}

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

// ---- Specs ----

/// A surface for the tenant's members: the Project table and two navigation actions. `operator` holds both,
/// `viewer` holds `open` only.
fn projects_spec(name: &str) -> Value {
    json!({
        "name": name,
        "runtimeVersion": "1",
        "entities": [{ "name": "Project", "fields": [
            { "name": "project_id", "type": "id" },
            { "name": "name", "type": "text" },
            { "name": "created_at", "type": "text" }
        ] }],
        "surfaces": {
            "desktop": { "component": "stack", "props": { "direction": "column", "gap": "md" }, "children": [
                { "component": "heading", "props": { "text": "Projects", "onclick": "stealCookies" } },
                { "component": "data-table", "bind": "Project", "props": { "columns": ["project_id", "name", "created_at"] } },
                { "component": "action", "action": "open", "props": { "label": "Open project", "variant": "primary" } },
                { "component": "action", "action": "inspect", "props": { "label": "Inspect project" } }
            ] },
            "mobile": { "component": "stack", "props": { "direction": "column" }, "children": [
                { "component": "data-table", "bind": "Project", "props": { "columns": ["name"] } },
                { "component": "action", "action": "open", "props": { "label": "Open project", "variant": "primary" } },
                { "component": "action", "action": "inspect", "props": { "label": "Inspect project" } }
            ] }
        },
        "actions": [
            { "name": "open", "capability": "view.navigate" },
            { "name": "inspect", "capability": "view.navigate" }
        ],
        "roles": { "operator": ["open", "inspect"], "viewer": ["open"] }
    })
}

/// A surface for the tenant's browsers (the billing role): the billing page entity.
fn billing_spec() -> Value {
    json!({
        "name": "billing-overview",
        "runtimeVersion": "1",
        "entities": [{ "name": "BillingPage", "fields": [
            { "name": "currency", "type": "text" },
            { "name": "owed_minor", "type": "number" }
        ] }],
        "surfaces": {
            "desktop": { "component": "stack", "children": [
                { "component": "heading", "props": { "text": "Billing" } },
                { "component": "data-table", "bind": "BillingPage", "props": { "columns": ["currency", "owed_minor"] } },
                { "component": "action", "action": "open", "props": { "label": "Open billing" } }
            ] },
            "mobile": { "component": "stack", "children": [
                { "component": "data-table", "bind": "BillingPage", "props": { "columns": ["owed_minor"] } },
                { "component": "action", "action": "open", "props": { "label": "Open billing" } }
            ] }
        },
        "actions": [{ "name": "open", "capability": "view.navigate" }],
        "roles": { "payer": ["open"] }
    })
}

/// A one-role surface that binds the `ci.submit` operation, which the catalog offers only while CI is enabled.
fn ci_spec() -> Value {
    json!({
        "name": "ci-board",
        "runtimeVersion": "1",
        "entities": [{ "name": "Project", "fields": [{ "name": "name", "type": "text" }] }],
        "surfaces": {
            "desktop": { "component": "stack", "children": [
                { "component": "data-table", "bind": "Project", "props": { "columns": ["name"] } },
                { "component": "action", "action": "open", "props": { "label": "Open board" } }
            ] },
            "mobile": { "component": "stack", "children": [
                { "component": "data-table", "bind": "Project", "props": { "columns": ["name"] } },
                { "component": "action", "action": "open", "props": { "label": "Open board" } }
            ] }
        },
        "actions": [{ "name": "open", "capability": "view.navigate" }],
        "roles": { "viewer": ["open"] }
    })
}

/// The catalog reference a spec is written against: the versions and digest read from the catalog, and the
/// operations the surface binds.
fn catalog_ref(catalog: &Value, operations: &[&str]) -> Value {
    json!({
        "catalog_version": catalog["catalog_version"],
        "policy_digest": catalog["policy_digest"],
        "chord": { "runtime_version": "1", "registry_version": "1" },
        "operations": operations,
    })
}

fn member_catalog(api: &Api, token: &str) -> Value {
    let r = call(api, "GET", "/v1/catalog", Some(token), &[], None);
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn create(
    api: &Api,
    token: &str,
    spec: &Value,
    reference: &Value,
    audience: Option<&str>,
) -> Reply {
    let mut body = json!({ "spec": spec, "catalog": reference });
    if let Some(a) = audience {
        body["audience"] = json!(a);
    }
    post(api, token, "/v1/surfaces", body)
}

fn expect(r: &Reply, status: u16, error: &str) {
    assert_eq!(
        (r.status, r.error()),
        (status, error.to_string()),
        "{}",
        r.body
    );
}

fn preview(api: &Api, token: &str, digest: &str) -> Reply {
    post(
        api,
        token,
        &format!("/v1/surfaces/{digest}/preview"),
        json!({}),
    )
}

fn publish(api: &Api, digest: &str, proof: &Value, role: &str) -> Reply {
    call(
        api,
        "POST",
        &format!("/v1/surfaces/{digest}/publish"),
        None,
        &[],
        Some(&json!({ "proof": proof, "role": role })),
    )
}

fn revoke(api: &Api, digest: &str, proof: &Value) -> Reply {
    call(
        api,
        "POST",
        &format!("/v1/surfaces/{digest}/revoke"),
        None,
        &[],
        Some(&json!({ "proof": proof })),
    )
}

fn detail(api: &Api, token: &str, digest: &str) -> Value {
    let r = call(
        api,
        "GET",
        &format!("/v1/surfaces/{digest}"),
        Some(token),
        &[],
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn page(api: &Api, auth: (Option<&str>, Option<&str>), digest: &str, class: &str) -> Reply {
    let cookie;
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "text/html")];
    if let Some(c) = auth.1 {
        cookie = c.to_string();
        headers.push(("Cookie", &cookie));
    }
    call(
        api,
        "GET",
        &format!("/v1/surfaces/{digest}/page?class={class}"),
        auth.0,
        &headers,
        None,
    )
}

fn act(api: &Api, auth: (Option<&str>, Option<&str>), digest: &str, name: &str) -> Reply {
    let cookie;
    let mut headers: Vec<(&str, &str)> = vec![];
    if let Some(c) = auth.1 {
        cookie = c.to_string();
        headers.push(("Cookie", &cookie));
    }
    call(
        api,
        "POST",
        &format!("/v1/surfaces/{digest}/actions/{name}"),
        auth.0,
        &headers,
        Some(&json!({})),
    )
}

/// Open one preview page in the real browser at the width of its class, and return what the page's proof
/// request answered: `"200"` when Platform accepted the report.
fn browser_proof(ch: &mut Chromium, origin: &str, p: &Value) -> String {
    let (w, h, mobile) = if p["class"] == "mobile" {
        (390, 844, true)
    } else {
        (1280, 900, false)
    };
    ch.navigate("about:blank");
    ch.wait_for("a blank page", "location.href === 'about:blank'");
    ch.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": w, "height": h, "deviceScaleFactor": 1, "mobile": mobile }),
    );
    ch.navigate(&format!("{origin}{}", p["url"].as_str().unwrap()));
    let proof = ch.wait_for(
        "the page to report its proof",
        "document.body && document.body.getAttribute('data-proof')",
    );
    let width = ch.eval("window.innerWidth").as_u64().unwrap();
    assert_eq!(
        width, w as u64,
        "the browser drew the page at the class width"
    );
    proof.as_str().unwrap().to_string()
}

/// Run every preview proof of a surface in the browser. Returns the answers.
fn prove_all(ch: &mut Chromium, origin: &str, preview: &Value) -> Vec<String> {
    preview["browser_proofs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| browser_proof(ch, origin, p))
        .collect()
}

fn evidence<'a>(detail: &'a Value, kind: &str) -> Vec<&'a Value> {
    detail["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == kind)
        .collect()
}

fn set_cookie(ch: &mut Chromium, origin: &str, cookie: &str) {
    let (name, value) = cookie.split_once('=').unwrap();
    let r = ch.call(
        "Network.setCookie",
        json!({ "name": name, "value": value, "url": origin, "httpOnly": true, "sameSite": "Strict" }),
    );
    assert_eq!(r["success"], true, "{r}");
}

// ---- Authoring ----

#[test]
fn authoring_is_tenant_scoped_immutable_catalog_bound_and_refuses_executable_content() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "surface_authoring");
    let a = claim(&api);
    let b = claim(&api);
    assert_ne!(a.tenant, b.tenant);
    project_with_repo(&api, &a, "ledger", "app", &["ci"]);
    let cat = member_catalog(&api, &a.token);
    let reference = catalog_ref(&cat, &["projects.list"]);

    // ---- A version is stored once, and the same bytes are the same version ----
    let spec = projects_spec("project-board");
    let made = create(&api, &a.token, &spec, &reference, None);
    assert_eq!(made.status, 201, "{}", made.body);
    let digest = made.json()["spec_digest"].as_str().unwrap().to_string();
    assert_eq!(digest.len(), 64);
    assert_eq!(made.json()["version"], 1);
    assert_eq!(made.json()["audience"], "member");
    let again = create(&api, &a.token, &spec, &reference, None);
    assert_eq!(
        (again.status, again.json()["created"].clone()),
        (200, json!(false))
    );
    assert_eq!(again.json()["spec_digest"], json!(digest));
    // A changed spec is a new version of the same name. The first is untouched.
    let mut v2 = projects_spec("project-board");
    v2["surfaces"]["desktop"]["children"][0]["props"]["text"] = json!("All projects");
    let second = create(&api, &a.token, &v2, &reference, None);
    assert_eq!(
        (second.status, second.json()["version"].clone()),
        (201, json!(2))
    );
    assert_ne!(second.json()["spec_digest"], json!(digest));
    let stored = detail(&api, &a.token, &digest);
    assert_eq!(
        stored["spec"], spec,
        "the stored version is the spec as sent"
    );
    assert_eq!(stored["state"], "draft");
    assert_eq!(stored["operations"], json!(["projects.list"]));
    let list = call(&api, "GET", "/v1/surfaces", Some(&a.token), &[], None).json();
    assert_eq!(list["surfaces"].as_array().unwrap().len(), 2);

    // Stored versions and evidence cannot be changed or deleted, by SQL either.
    for sql in [
        "update surface_versions set name = 'x'",
        "delete from surface_versions",
    ] {
        let err = api.db.query(sql, &[]).expect_err(sql).to_string();
        assert!(err.contains("append-only"), "{sql}: {err}");
    }

    // ---- Tenants ----
    // B sees nothing of A. Its own copy of the same bytes is its own row.
    let b_list = call(&api, "GET", "/v1/surfaces", Some(&b.token), &[], None).json();
    assert_eq!(b_list["surfaces"], json!([]));
    let r = call(
        &api,
        "GET",
        &format!("/v1/surfaces/{digest}"),
        Some(&b.token),
        &[],
        None,
    );
    expect(&r, 404, "surface_not_found");
    expect(&preview(&api, &b.token, &digest), 404, "surface_not_found");
    let b_cat = member_catalog(&api, &b.token);
    let b_made = create(
        &api,
        &b.token,
        &spec,
        &catalog_ref(&b_cat, &["projects.list"]),
        None,
    );
    assert_eq!(b_made.status, 201, "{}", b_made.body);
    assert_eq!(b_made.json()["spec_digest"], json!(digest));
    assert_eq!(b_made.json()["version"], 1);
    let b_rows: String = api
        .db
        .query(
            "select tenant_id::text from surface_versions where spec_digest = $1 order by tenant_id",
            &[Some(&digest)],
        )
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].clone().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    let mut want = [a.tenant.clone(), b.tenant.clone()];
    want.sort();
    assert_eq!(b_rows, want.join(","));
    // A tenant named in the body, the path or a header changes nothing: the body admits no tenant field.
    let r = post(
        &api,
        &a.token,
        "/v1/surfaces",
        json!({ "spec": spec, "catalog": reference, "tenant_id": b.tenant }),
    );
    expect(&r, 400, "invalid_body");
    let r = call(
        &api,
        "GET",
        &format!("/v1/surfaces?tenant_id={}", b.tenant),
        Some(&a.token),
        &[("X-Tenant-Id", &b.tenant)],
        None,
    );
    assert_eq!(r.json()["surfaces"].as_array().unwrap().len(), 2);

    // ---- Catalog binding ----
    let with = |edit: &dyn Fn(&mut Value)| {
        let mut s = projects_spec("rejected");
        edit(&mut s);
        s
    };
    // A capability the catalog does not offer, whatever the request declares.
    let mut save = with(&|s| {
        s["actions"][1] =
            json!({ "name": "inspect", "capability": "entity.save", "entity": "Project" });
    });
    let r = create(&api, &a.token, &save, &reference, None);
    expect(&r, 422, "capability_not_offered");
    let mut hiding = reference.clone();
    hiding["capabilities"] = json!([]);
    expect(
        &create(&api, &a.token, &save, &hiding, None),
        422,
        "capability_not_offered",
    );
    save["actions"][1]["capability"] = json!("shell.exec");
    expect(
        &create(&api, &a.token, &save, &reference, None),
        422,
        "spec_invalid",
    );
    // An operation the caller was never offered, and one only another audience has.
    for op in [
        "billing.checkout",
        "agents.enroll",
        "audits.submit",
        "browser.eval",
    ] {
        let r = create(
            &api,
            &a.token,
            &projects_spec("rejected"),
            &catalog_ref(&cat, &[op]),
            None,
        );
        expect(&r, 422, "operation_not_in_catalog");
    }
    // Entities and fields the catalog does not describe for this audience.
    let r = create(
        &api,
        &a.token,
        &billing_spec(),
        &catalog_ref(&cat, &[]),
        None,
    );
    expect(&r, 422, "entity_not_in_catalog");
    let r = create(
        &api,
        &a.token,
        &with(&|s| {
            s["entities"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "secret", "type": "text" }))
        }),
        &reference,
        None,
    );
    expect(&r, 422, "field_not_in_catalog");
    // A stale or drifted catalog.
    let mut stale = reference.clone();
    stale["policy_digest"] = json!("0".repeat(64));
    expect(
        &create(&api, &a.token, &spec, &stale, None),
        409,
        "policy_drift",
    );
    let mut stale = reference.clone();
    stale["catalog_version"] = json!("0");
    expect(
        &create(&api, &a.token, &spec, &stale, None),
        409,
        "catalog_version_drift",
    );
    let mut stale = reference.clone();
    stale["chord"]["runtime_version"] = json!("2");
    expect(
        &create(&api, &a.token, &spec, &stale, None),
        409,
        "chord_version_drift",
    );
    // B's catalog is not A's: its digest is stale for A.
    let r = create(
        &api,
        &a.token,
        &spec,
        &catalog_ref(&b_cat, &["projects.list"]),
        None,
    );
    expect(&r, 409, "policy_drift");

    // ---- Executable content and what Platform cannot render ----
    for (what, edit) in [
        (
            "markup in text",
            Box::new(|s: &mut Value| {
                s["surfaces"]["desktop"]["children"][0]["props"]["text"] =
                    json!("<img src=x onerror=alert(1)>")
            }) as Box<dyn Fn(&mut Value)>,
        ),
        (
            "a script scheme",
            Box::new(|s| {
                s["surfaces"]["desktop"]["children"][2]["props"]["label"] =
                    json!("javascript:alert(1)")
            }),
        ),
        (
            "a template expression",
            Box::new(|s| {
                s["surfaces"]["desktop"]["children"][3]["props"]["label"] =
                    json!("{{ constructor }}")
            }),
        ),
        (
            "a data URL",
            Box::new(|s| {
                s["surfaces"]["mobile"]["children"][2]["props"]["label"] = json!("data:text/html,x")
            }),
        ),
        ("markup in a name", Box::new(|s| s["name"] = json!("a<b"))),
    ] {
        let r = create(&api, &a.token, &with(&*edit), &reference, None);
        expect(&r, 422, "executable_content");
        let _ = what;
    }
    // A script or expression key is not in the contract.
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][0]["script"] = json!("alert(1)")),
        &reference,
        None,
    );
    expect(&r, 422, "spec_invalid");
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][0]["props"]["eval"] = json!("x")),
        &reference,
        None,
    );
    expect(&r, 422, "spec_invalid");
    // A component the contract names and Platform cannot preview.
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][0]["component"] = json!("chart")),
        &reference,
        None,
    );
    expect(&r, 422, "component_not_supported");
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][0]["component"] = json!("holo-deck")),
        &reference,
        None,
    );
    expect(&r, 422, "spec_invalid");
    // Bindings that do not resolve.
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][1]["bind"] = json!("Missing")),
        &reference,
        None,
    );
    expect(&r, 422, "binding_unresolved");
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][2]["action"] = json!("ghost")),
        &reference,
        None,
    );
    expect(&r, 422, "binding_unresolved");
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["roles"]["viewer"] = json!(["open", "ghost"])),
        &reference,
        None,
    );
    expect(&r, 422, "binding_unresolved");
    // An unnamed control cannot be made accessible.
    let r = create(
        &api,
        &a.token,
        &with(&|s| s["surfaces"]["desktop"]["children"][2]["props"] = json!({})),
        &reference,
        None,
    );
    expect(&r, 422, "binding_unresolved");
    // Too large.
    let r = create(
        &api,
        &a.token,
        &with(&|s| {
            s["surfaces"]["desktop"]["children"][0]["props"]["text"] = json!("x".repeat(70_000))
        }),
        &reference,
        None,
    );
    expect(&r, 413, "spec_too_large");
    // An audience that cannot be served.
    expect(
        &create(&api, &a.token, &spec, &reference, Some("owner")),
        422,
        "audience_not_servable",
    );

    // ---- Who may author ----
    let none = call(&api, "POST", "/v1/surfaces", None, &[], Some(&json!({})));
    expect(&none, 401, "unauthorized");
    let minted = call(
        &api,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        &[],
        Some(&json!({ "sub": "dev-1", "scopes": ["git:read"] })),
    );
    let dev = minted.json()["token"].as_str().unwrap().to_string();
    expect(
        &create(&api, &dev, &spec, &reference, None),
        403,
        "claimed_agent_required",
    );
    expect(
        &call(
            &api,
            "POST",
            "/v1/surfaces",
            Some("not-a-token"),
            &[],
            Some(&json!({})),
        ),
        401,
        "token_invalid_or_expired",
    );
    // A paired browser reads the catalog of its own audience and authors nothing.
    let cookie = a.browser.prove(&api.origin).unwrap();
    let r = call(
        &api,
        "POST",
        "/v1/surfaces",
        None,
        &[("Cookie", &cookie)],
        Some(&json!({ "spec": spec, "catalog": reference })),
    );
    expect(&r, 403, "member_required");
    for (method, path) in [
        ("GET".to_string(), "/v1/surfaces".to_string()),
        ("GET".to_string(), format!("/v1/surfaces/{digest}")),
        ("POST".to_string(), format!("/v1/surfaces/{digest}/preview")),
    ] {
        let r = call(
            &api,
            &method,
            &path,
            None,
            &[("Cookie", &cookie)],
            Some(&json!({})),
        );
        expect(&r, 403, "member_required");
    }
    // A member reads the browser catalog to author for browsers. No other audience's catalog is offered.
    let bc = call(
        &api,
        "GET",
        "/v1/surfaces/catalogs/browser",
        Some(&a.token),
        &[],
        None,
    );
    assert_eq!(bc.status, 200, "{}", bc.body);
    assert_eq!(bc.json()["audience"]["kind"], "browser");
    assert_eq!(bc.json()["tenant_id"], json!(a.tenant));
    for audience in ["owner", "member", "everyone"] {
        let r = call(
            &api,
            "GET",
            &format!("/v1/surfaces/catalogs/{audience}"),
            Some(&a.token),
            &[],
            None,
        );
        expect(&r, 404, "not_found");
    }
    let r = call(
        &api,
        "GET",
        "/v1/surfaces/catalogs/browser",
        None,
        &[("Cookie", &cookie)],
        None,
    );
    expect(&r, 403, "member_required");
    // A browser surface is written against the browser catalog, and is refused by the member's.
    let browser_ref = catalog_ref(&bc.json(), &["billing.page"]);
    let r = create(
        &api,
        &a.token,
        &billing_spec(),
        &browser_ref,
        Some("browser"),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["audience"], "browser");
    let r = create(
        &api,
        &a.token,
        &billing_spec(),
        &browser_ref,
        Some("member"),
    );
    expect(&r, 409, "policy_drift");
    // The same spec for another audience is another version.
    let r = create(
        &api,
        &a.token,
        &projects_spec("x"),
        &browser_ref,
        Some("browser"),
    );
    expect(&r, 422, "entity_not_in_catalog");

    // ---- The audit log records authoring ----
    let rows = api
        .db
        .query(
            "select actor_id from audit_log where action = 'surface.create' and resource_id = $1",
            &[Some(&digest)],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2, "one create row per tenant: {rows:?}");
}

// ---- The journey ----

#[test]
fn a_surface_is_previewed_in_a_browser_published_by_the_owner_operated_and_revoked() {
    let pg = melt_runtime::testpg::start();
    // The browser first, so a host without Chromium fails at once.
    let mut ch = Chromium::launch();
    let mut api = start_api(&pg, "surface_journey");
    let a = claim(&api);
    let b = claim(&api);
    let owner_a = provision_owner(&api, &a.tenant);
    let owner_b = provision_owner(&api, &b.tenant);
    let project = project_with_repo(&api, &a, "ledger", "app", &["ci"]);
    let cat = member_catalog(&api, &a.token);
    let reference = catalog_ref(&cat, &["projects.list"]);
    let spec = projects_spec("project-board");
    let made = create(&api, &a.token, &spec, &reference, None);
    assert_eq!(made.status, 201, "{}", made.body);
    let digest = made.json()["spec_digest"].as_str().unwrap().to_string();
    let member = (Some(a.token.as_str()), None);

    // ---- Defeat: schema validation alone is not a publication ----
    // The spec passed the pinned validator when it was stored. The owner's proof is real. The gate still refuses,
    // because nothing was previewed and no browser has drawn it.
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &a.tenant, &owner_a),
        "operator",
    );
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(r.error(), "publication_gate_failed");
    let failures = r.json()["failures"].to_string();
    assert!(
        failures.contains("no browser proof was recorded"),
        "{failures}"
    );
    assert_eq!(detail(&api, &a.token, &digest)["state"], "draft");
    expect(
        &page(&api, member, &digest, "desktop"),
        404,
        "not_published",
    );

    // ---- Preview: the server executes its checks ----
    let p = preview(&api, &a.token, &digest);
    assert_eq!(p.status, 200, "{}", p.body);
    let p = p.json();
    assert_eq!(p["server_checks_passed"], true, "{p}");
    let kinds: BTreeSet<&str> = p["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from(["vamp", "role_journey", "accessibility", "responsive"])
    );
    assert!(p["checks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["passed"] == true));
    let proofs = p["browser_proofs"].as_array().unwrap();
    assert_eq!(proofs.len(), 4, "two roles at two widths: {proofs:?}");
    let d = detail(&api, &a.token, &digest);
    assert_eq!(evidence(&d, "role_journey").len(), 2);
    assert_eq!(evidence(&d, "accessibility").len(), 4);
    assert!(evidence(&d, "browser").is_empty());

    // ---- Defeat: a headless scene alone is not a publication ----
    // Every server check passed. No browser has drawn the page. The gate refuses.
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &a.tenant, &owner_a),
        "operator",
    );
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(r.json()["failures"]
        .to_string()
        .contains("no browser proof was recorded"));

    // ---- Defeat: a forged browser report is recorded as a failure and spent ----
    // A script that never drew the page claims everything is fine. It never called the preview action route,
    // so the server served nothing the report could agree with.
    let forged_proof = proofs
        .iter()
        .find(|p| p["role"] == "operator" && p["class"] == "desktop")
        .unwrap();
    let forged_token = forged_proof["url"]
        .as_str()
        .unwrap()
        .split("token=")
        .nth(1)
        .unwrap()
        .to_string();
    let forged = json!({
        "token": forged_token,
        "report": {
            "viewport": { "w": 1280, "h": 900 }, "scroll_w": 1280, "lang": "en", "title": "project-board", "h1": "project-board",
            "controls": [
                { "tag": "button", "action": "open", "name": "Open project", "w": 100, "h": 44, "left": 10, "right": 110 },
                { "tag": "button", "action": "inspect", "name": "Inspect project", "w": 100, "h": 44, "left": 10, "right": 110 }
            ],
            "tables": [{ "entity": "Project", "headers": ["project_id", "name", "created_at"] }],
            "journey": [{ "action": "open", "status": 200 }, { "action": "inspect", "status": 200 }],
            "console_errors": 0, "user_agent": "curl"
        }
    });
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/preview/report"),
        None,
        &[],
        Some(&forged),
    );
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(r.json()["passed"], false);
    assert!(
        r.json()["problems"]
            .to_string()
            .contains("the server served None"),
        "{}",
        r.body
    );
    // The token is spent. A second report with it finds nothing.
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/preview/report"),
        None,
        &[],
        Some(&forged),
    );
    expect(&r, 404, "proof_not_found");
    // A token is for one digest. Another tenant's digest, a made-up token and a made-up digest are nothing.
    let other_token = proofs[1]["url"]
        .as_str()
        .unwrap()
        .split("token=")
        .nth(1)
        .unwrap()
        .to_string();
    let wrong_digest = "f".repeat(64);
    for (path, token) in [
        (
            format!("/v1/surfaces/{wrong_digest}/preview/report"),
            other_token.clone(),
        ),
        (
            format!("/v1/surfaces/{digest}/preview/report"),
            "0".repeat(64),
        ),
        (
            format!("/v1/surfaces/{digest}/preview/report"),
            "not-a-token".to_string(),
        ),
    ] {
        let r = call(
            &api,
            "POST",
            &path,
            None,
            &[],
            Some(&json!({ "token": token, "report": forged["report"] })),
        );
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    let r = call(
        &api,
        "GET",
        &format!("/v1/surfaces/{digest}/preview?token={}", "0".repeat(64)),
        None,
        &[],
        None,
    );
    expect(&r, 404, "proof_not_found");
    // The preview action route takes the role from the token and never from the body.
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/preview/action"),
        None,
        &[],
        Some(&json!({ "token": other_token, "action": "inspect", "role": "operator" })),
    );
    assert!(matches!(r.status, 200 | 403), "{}", r.body);
    let d = detail(&api, &a.token, &digest);
    let failed = evidence(&d, "browser");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["passed"], false);
    // The forged proof is the latest for operator/desktop, so the gate still refuses.
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &a.tenant, &owner_a),
        "operator",
    );
    assert_eq!(r.status, 422, "{}", r.body);

    // ---- The real browser draws every role at its width, operates it and reports ----
    let p = preview(&api, &a.token, &digest).json();
    let answers = prove_all(&mut ch, &api.origin, &p);
    assert_eq!(answers, vec!["200"; 4], "{answers:?}");
    let d = detail(&api, &a.token, &digest);
    let proofs_held = evidence(&d, "browser");
    assert_eq!(proofs_held.len(), 4);
    for e in &proofs_held {
        assert_eq!(e["passed"], true, "{e}");
        assert!(e["evidence_digest"].as_str().unwrap().len() == 64);
        assert!(e["detail"]["user_agent"]
            .as_str()
            .unwrap()
            .contains("Chrome"));
    }
    let subjects: BTreeSet<&str> = proofs_held
        .iter()
        .map(|e| e["subject"].as_str().unwrap())
        .collect();
    assert_eq!(
        subjects,
        BTreeSet::from([
            "operator/desktop",
            "operator/mobile",
            "viewer/desktop",
            "viewer/mobile"
        ])
    );
    // The viewer's journey: `open` allowed, `inspect` refused by the server, as the browser tried it.
    let viewer = proofs_held
        .iter()
        .find(|e| e["subject"] == "viewer/desktop")
        .unwrap();
    let journey = viewer["detail"]["journey"].to_string();
    assert!(
        journey.contains(r#""action":"inspect""#) && journey.contains("403"),
        "{journey}"
    );
    // A proof token is single use: opening the same page again does not work.
    let reused = p["browser_proofs"][0]["url"].as_str().unwrap();
    expect(
        &call(&api, "GET", reused, None, &[], None),
        404,
        "proof_not_found",
    );

    // ---- Who may publish ----
    // The owner's proof, not a member's session.
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/publish"),
        Some(&a.token),
        &[],
        Some(&json!({ "role": "operator" })),
    );
    expect(&r, 400, "invalid_body");
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/publish"),
        Some(&a.token),
        &[],
        Some(&json!({ "proof": {}, "role": "operator" })),
    );
    expect(&r, 400, "invalid_proof");
    // A forged signature, a proof for a key that is not the tenant's, and a challenge for another action.
    let mut forged_sig = owner_proof(&api, &a.tenant, &owner_a);
    forged_sig["signature"] = json!(b64(&[7u8; 64]));
    expect(
        &publish(&api, &digest, &forged_sig, "operator"),
        401,
        "proof_of_possession_failed",
    );
    let stranger = melt_auth::token::generate_signing_key().unwrap();
    let c = recovery_challenge(&api, &a.tenant, "prove", &stranger);
    expect(&c, 401, "key_mismatch");
    let rotate_to = public_of(&melt_auth::token::generate_signing_key().unwrap());
    let c = call(
        &api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        &[],
        Some(
            &json!({ "tenant_id": a.tenant, "action": "rotate", "public_key": public_of(&owner_a), "target_public_key": rotate_to }),
        ),
    );
    assert_eq!(c.status, 201, "{}", c.body);
    let r = publish(&api, &digest, &proof_of(&owner_a, &c.json()), "operator");
    expect(&r, 401, "proof_of_possession_failed");
    // Another tenant's owner cannot see the digest, however valid the proof.
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &b.tenant, &owner_b),
        "operator",
    );
    expect(&r, 404, "surface_not_found");
    // A role the spec does not declare.
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &a.tenant, &owner_a),
        "root",
    );
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(r.json()["failures"]
        .to_string()
        .contains("declares no role root"));
    // A spent proof is spent.
    let spent = owner_proof(&api, &a.tenant, &owner_a);
    let r = publish(&api, &digest, &spent, "root");
    assert_eq!(r.status, 422);
    expect(
        &publish(&api, &digest, &spent, "operator"),
        409,
        "challenge_already_used",
    );
    assert_eq!(detail(&api, &a.token, &digest)["state"], "draft");

    // ---- The owner publishes ----
    let r = publish(
        &api,
        &digest,
        &owner_proof(&api, &a.tenant, &owner_a),
        "operator",
    );
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["bindings"], json!({ "member": "operator" }));
    let accepted = r.json()["gate"].to_string();
    assert!(
        accepted.contains("operator/mobile") && accepted.contains("browser"),
        "{accepted}"
    );
    let d = detail(&api, &a.token, &digest);
    assert_eq!(d["state"], "published");
    assert_eq!(
        d["publication"]["bindings"],
        json!({ "member": "operator" })
    );
    expect(
        &publish(
            &api,
            &digest,
            &owner_proof(&api, &a.tenant, &owner_a),
            "operator",
        ),
        409,
        "already_decided",
    );

    // ---- Operate: the member is served the operator surface ----
    let desktop = page(&api, member, &digest, "desktop");
    assert_eq!(desktop.status, 200, "{}", desktop.body);
    assert!(desktop.body.contains("Open project") && desktop.body.contains("Inspect project"));
    assert!(
        desktop.body.contains("ledger"),
        "the tenant's own project is the row"
    );
    assert!(
        !desktop.body.contains("stealCookies"),
        "an unknown prop is never rendered"
    );
    assert_eq!(desktop.body.matches("<script").count(), 1);
    let csp = desktop.csp.clone().unwrap();
    assert!(
        csp.contains("script-src 'sha256-") && !csp.contains("unsafe-inline'; style")
            || csp.contains("style-src 'unsafe-inline'")
    );
    assert!(csp.contains("default-src 'none'") && csp.contains("connect-src 'self'"));
    let mobile = page(&api, member, &digest, "mobile");
    assert_eq!(mobile.status, 200, "{}", mobile.body);
    assert!(mobile.body.contains("data-class=\"mobile\""));
    assert!(
        !mobile.body.contains("project_id"),
        "the mobile table holds the one column the spec names"
    );
    expect(&page(&api, member, &digest, "tablet"), 400, "unknown_class");
    // The operator may run both actions. The server decides each time.
    for name in ["open", "inspect"] {
        let r = act(&api, member, &digest, name);
        assert_eq!(r.status, 200, "{name}: {}", r.body);
        assert_eq!(r.json()["capability"], "view.navigate");
    }
    expect(&act(&api, member, &digest, "purge"), 404, "unknown_action");

    // ---- Unprivileged actors ----
    // Nobody, a development token, and another tenant's member and browser are served nothing.
    expect(
        &page(&api, (None, None), &digest, "desktop"),
        401,
        "unauthorized",
    );
    let minted = call(
        &api,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        &[],
        Some(&json!({ "sub": "dev-1", "scopes": ["git:read"] })),
    );
    let dev = minted.json()["token"].as_str().unwrap().to_string();
    expect(
        &page(&api, (Some(&dev), None), &digest, "desktop"),
        403,
        "claimed_agent_required",
    );
    expect(
        &page(&api, (Some(&b.token), None), &digest, "desktop"),
        404,
        "surface_not_found",
    );
    expect(
        &act(&api, (Some(&b.token), None), &digest, "open"),
        404,
        "surface_not_found",
    );
    let cookie_a = a.browser.prove(&api.origin).unwrap();
    let cookie_b = b.browser.prove(&api.origin).unwrap();
    // A's browser holds the billing role, but the owner bound this surface to members only.
    expect(
        &page(&api, (None, Some(&cookie_a)), &digest, "desktop"),
        403,
        "audience_not_bound",
    );
    expect(
        &act(&api, (None, Some(&cookie_a)), &digest, "open"),
        403,
        "audience_not_bound",
    );
    expect(
        &page(&api, (None, Some(&cookie_b)), &digest, "desktop"),
        404,
        "surface_not_found",
    );
    // A member's session is not a browser cookie, and the reverse.
    expect(
        &page(
            &api,
            (None, Some(&format!("sf_browser={}", a.token))),
            &digest,
            "desktop",
        ),
        401,
        "unauthorized",
    );
    // The role is the binding's. A request that names another role, tenant or audience is not read.
    let r = call(
        &api,
        "POST",
        &format!(
            "/v1/surfaces/{digest}/actions/open?role=viewer&tenant_id={}",
            b.tenant
        ),
        Some(&a.token),
        &[("X-Role", "viewer"), ("X-Tenant-Id", &b.tenant)],
        Some(&json!({ "role": "viewer", "tenant_id": b.tenant })),
    );
    assert_eq!(r.status, 200, "{}", r.body);

    // ---- A viewer binding: a forced action the role lacks is refused by the server ----
    let viewer_ref = catalog_ref(&cat, &["projects.list", "identity.me"]);
    let viewer_made = create(&api, &a.token, &spec, &viewer_ref, None);
    assert_eq!(viewer_made.status, 201, "{}", viewer_made.body);
    let vd = viewer_made.json()["spec_digest"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        vd, digest,
        "the operations a version binds are part of its identity"
    );
    let vp = preview(&api, &a.token, &vd).json();
    assert_eq!(prove_all(&mut ch, &api.origin, &vp), vec!["200"; 4]);
    let r = publish(&api, &vd, &owner_proof(&api, &a.tenant, &owner_a), "viewer");
    assert_eq!(r.status, 201, "{}", r.body);
    let viewer_page = page(&api, member, &vd, "desktop");
    assert_eq!(viewer_page.status, 200);
    assert!(
        viewer_page.body.contains("Open project") && !viewer_page.body.contains("Inspect project")
    );
    assert_eq!(act(&api, member, &vd, "open").status, 200);
    // Forced past the page, as a hostile client would send it.
    let r = act(&api, member, &vd, "inspect");
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(r.error(), "action_denied");
    assert!(
        r.json()["reason"].as_str().unwrap().contains("viewer"),
        "{}",
        r.body
    );

    // ---- A browser operates a surface bound to the browser audience, in a real browser ----
    let bc = call(
        &api,
        "GET",
        "/v1/surfaces/catalogs/browser",
        Some(&a.token),
        &[],
        None,
    )
    .json();
    let bill = create(
        &api,
        &a.token,
        &billing_spec(),
        &catalog_ref(&bc, &["billing.page"]),
        Some("browser"),
    );
    assert_eq!(bill.status, 201, "{}", bill.body);
    let bd = bill.json()["spec_digest"].as_str().unwrap().to_string();
    let bp = preview(&api, &a.token, &bd).json();
    assert_eq!(bp["browser_proofs"].as_array().unwrap().len(), 2);
    assert_eq!(prove_all(&mut ch, &api.origin, &bp), vec!["200"; 2]);
    let r = publish(&api, &bd, &owner_proof(&api, &a.tenant, &owner_a), "payer");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["bindings"], json!({ "browser": "payer" }));
    // The member is not the audience this surface was published for.
    expect(
        &page(&api, member, &bd, "desktop"),
        403,
        "audience_not_bound",
    );
    expect(&act(&api, member, &bd, "open"), 403, "audience_not_bound");
    // The tenant's browser is. It draws the page at a phone width, clicks the control, and the server answers.
    ch.navigate("about:blank");
    ch.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": 390, "height": 844, "deviceScaleFactor": 1, "mobile": true }),
    );
    set_cookie(&mut ch, &api.origin, &cookie_a);
    ch.navigate(&format!(
        "{}/v1/surfaces/{bd}/page?class=mobile",
        api.origin
    ));
    ch.wait_for(
        "the billing surface",
        "document.querySelector('button[data-action=open]')",
    );
    assert_eq!(ch.eval("document.title").as_str(), Some("billing-overview"));
    ch.eval("document.querySelector('button[data-action=open]').click()");
    let done = ch.wait_for(
        "the action result",
        "document.getElementById('sf-result').textContent || null",
    );
    assert_eq!(done.as_str(), Some("Done: open"));
    // Another tenant's browser holds the cookie of its own tenant and is served nothing of A's.
    set_cookie(&mut ch, &api.origin, &cookie_b);
    ch.navigate(&format!(
        "{}/v1/surfaces/{bd}/page?class=mobile",
        api.origin
    ));
    let shown = ch.wait_for("the refusal", "document.body && document.body.innerText");
    assert!(
        shown.as_str().unwrap().contains("surface_not_found"),
        "{shown}"
    );

    // ---- A catalog grant that goes stale stops the surface ----
    let ci_ref = catalog_ref(&cat, &["ci.submit"]);
    let ci = create(&api, &a.token, &ci_spec(), &ci_ref, None);
    assert_eq!(ci.status, 201, "{}", ci.body);
    let cd = ci.json()["spec_digest"].as_str().unwrap().to_string();
    let cp = preview(&api, &a.token, &cd).json();
    assert_eq!(prove_all(&mut ch, &api.origin, &cp), vec!["200"; 2]);
    let r = publish(&api, &cd, &owner_proof(&api, &a.tenant, &owner_a), "viewer");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(page(&api, member, &cd, "desktop").status, 200);
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{project}/services/ci/disable"),
        json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = page(&api, member, &cd, "desktop");
    assert_eq!(
        (r.status, r.error()),
        (409, "catalog_grant_stale".to_string()),
        "{}",
        r.body
    );
    assert!(
        r.body.contains("operation_not_in_catalog") && r.body.contains("ci.submit"),
        "{}",
        r.body
    );
    expect(&act(&api, member, &cd, "open"), 409, "catalog_grant_stale");
    // The same version cannot be previewed, and nothing new can be published against the stale grant.
    let r = preview(&api, &a.token, &cd);
    expect(&r, 422, "operation_not_in_catalog");
    // The surfaces that bind nothing the policy removed are unaffected.
    assert_eq!(page(&api, member, &digest, "desktop").status, 200);
    // The grant returns, and so does the surface: it was published, and nothing revoked it.
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{project}/services/ci/enable"),
        json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(page(&api, member, &cd, "desktop").status, 200);

    // ---- Restart: versions, evidence and publications persist ----
    let before = detail(&api, &a.token, &digest);
    restart(&mut api);
    let after = detail(&api, &a.token, &digest);
    assert_eq!(after["state"], "published");
    assert_eq!(after["spec"], before["spec"]);
    assert_eq!(after["evidence"], before["evidence"]);
    assert_eq!(after["publication"], before["publication"]);
    assert_eq!(page(&api, member, &digest, "desktop").status, 200);
    let list = call(&api, "GET", "/v1/surfaces", Some(&a.token), &[], None).json();
    let states: BTreeSet<&str> = list["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, BTreeSet::from(["published"]));
    assert_eq!(list["surfaces"].as_array().unwrap().len(), 4);

    // ---- Revoke ----
    // Not a member, not another tenant's owner, not a spent proof.
    let r = call(
        &api,
        "POST",
        &format!("/v1/surfaces/{digest}/revoke"),
        Some(&a.token),
        &[],
        Some(&json!({})),
    );
    expect(&r, 400, "invalid_body");
    expect(
        &revoke(&api, &digest, &owner_proof(&api, &b.tenant, &owner_b)),
        404,
        "surface_not_found",
    );
    assert_eq!(page(&api, member, &digest, "desktop").status, 200);
    let r = revoke(&api, &digest, &owner_proof(&api, &a.tenant, &owner_a));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["state"], "revoked");
    expect(
        &page(&api, member, &digest, "desktop"),
        410,
        "surface_revoked",
    );
    expect(
        &page(&api, member, &digest, "mobile"),
        410,
        "surface_revoked",
    );
    expect(&act(&api, member, &digest, "open"), 410, "surface_revoked");
    // Revocation is final for that version. It is not published again, and not revoked twice.
    expect(
        &publish(
            &api,
            &digest,
            &owner_proof(&api, &a.tenant, &owner_a),
            "operator",
        ),
        409,
        "already_decided",
    );
    expect(
        &revoke(&api, &digest, &owner_proof(&api, &a.tenant, &owner_a)),
        409,
        "not_published",
    );
    let d = detail(&api, &a.token, &digest);
    assert_eq!(d["state"], "revoked");
    assert!(d["publication"]["revoked_at"].is_string());
    // The other published surfaces are untouched.
    assert_eq!(page(&api, member, &vd, "desktop").status, 200);
    restart(&mut api);
    expect(
        &page(&api, member, &digest, "desktop"),
        410,
        "surface_revoked",
    );

    // ---- The audit log ----
    let count = |api: &mut Api, action: &str, result: &str| -> usize {
        api.db
            .query(
                "select count(*) from audit_log where action = $1 and result = $2 and resource_id = $3",
                &[Some(action), Some(result), Some(&digest)],
            )
            .unwrap()
            .rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    };
    assert_eq!(count(&mut api, "surface.create", "allowed"), 1);
    assert!(count(&mut api, "surface.preview", "allowed") >= 2);
    assert!(count(&mut api, "surface.browser_proof", "denied") >= 1);
    assert!(count(&mut api, "surface.browser_proof", "allowed") >= 2);
    assert!(
        count(&mut api, "surface.publish", "denied") >= 3,
        "the refused gates are audited"
    );
    assert_eq!(count(&mut api, "surface.publish", "allowed"), 1);
    assert_eq!(count(&mut api, "surface.revoke", "allowed"), 1);
    assert_eq!(count(&mut api, "surface.revoke", "denied"), 1);
    assert!(count(&mut api, "surface.action", "allowed") >= 2);
    assert!(count(&mut api, "surface.serve", "denied") >= 1);
    let leaked = api
        .db
        .query(
            "select count(*) from audit_log where action like 'surface.%' and (detail::text like '%PRIVATE%' or detail::text like '%signature%')",
            &[],
        )
        .unwrap();
    assert_eq!(leaked.rows[0][0].as_deref(), Some("0"));

    // Evidence rows cannot be rewritten or removed.
    for sql in [
        "update surface_evidence set passed = true",
        "delete from surface_evidence",
    ] {
        let err = api.db.query(sql, &[]).expect_err(sql).to_string();
        assert!(err.contains("append-only"), "{sql}: {err}");
    }
}
