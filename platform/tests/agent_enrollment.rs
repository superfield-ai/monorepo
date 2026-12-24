//! Additional-agent enrollment (`platform-owner-agent-enrollment`; `platform/docs/onboarding.md`, "Organization
//! recovery and ownership"). Real API, worker, PostgreSQL, CCSD daemons, `sf`, and Git.
//!
//! Acceptance criteria:
//! 1. Enroll an additional agent only with fresh action/tenant/new-key-bound recovery-owner proof and proof of
//!    possession of the new agent key; replay, ordinary sessions and foreign owner keys cannot approve
//!    membership.
//! 2. Give the agent explicitly recorded grants without owner recovery authority, preserve tenant-wide
//!    billing/rate accounting and document browser-role consequences under the existing role policy.
//!
//! Test plan: bind owner authority at the first claim and enroll two real CCSD-backed agents; exercise unauthorized sessions,
//! substituted keys, conflicting approvals and two agents sharing one tenant bill/quota. Defeat run: authorize
//! enrollment by an existing agent session alone or let a new member inherit recovery ownership, and show the
//! security journey fails.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::browser::Browser;
use common::ccsd::Ccsd;
use melt_core::Redacted;
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The grants every agent holds: its session scopes, and nothing that names recovery or ownership.
const MEMBER_GRANTS: [&str; 4] = ["agent:self", "git:read", "git:write", "repo:create"];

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
            "enroll-{tag}-{}-{}",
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

fn platform(pg: &TestPg, db: &str, dir: &Path, extra: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.join("data"))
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
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd
}

/// A fake executor: it holds every operation submitted to it and reports each one `succeeded` at once, echoing the
/// pinned versions, so a dispatcher step completes the request and the dispatcher records its usage.
struct FakeExecutor {
    url: String,
}

impl FakeExecutor {
    fn start() -> FakeExecutor {
        use std::collections::HashMap;
        use std::io::{BufRead, Read, Write};
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held: Arc<Mutex<HashMap<String, Value>>> = Arc::default();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let held = held.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                    let (status, reply) = match (method.as_str(), segments.as_slice()) {
                        ("POST", ["operations"]) => {
                            let op: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let id = op["operation_id"].as_str().unwrap_or("").to_string();
                            held.lock().unwrap().entry(id.clone()).or_insert(op);
                            (202, json!({ "operation_id": id }))
                        }
                        ("GET", ["operations", id]) => match held.lock().unwrap().get(*id) {
                            Some(op) => (
                                200,
                                json!({
                                    "operation_id": id,
                                    "status": "succeeded",
                                    "tool_version": op["tool_version"],
                                    "policy_version": op["policy_version"],
                                    "commit_sha": op["commit_sha"],
                                    "manifest_digest": op["manifest_digest"],
                                    "summary": "finished",
                                    "logs": "ok\n",
                                    "artifacts": [],
                                    "inventory": { "children": [], "credential_grants": [] },
                                }),
                            ),
                            None => (404, json!({ "error": "not_found" })),
                        },
                        ("POST", ["operations", _, "cancel"]) => (200, json!({ "canceled": true })),
                        _ => (404, json!({ "error": "not_found" })),
                    };
                    let text = reply.to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            }
        });
        FakeExecutor { url }
    }
}

fn start_api(pg: &TestPg, db: &str, extra: &[(&str, &str)]) -> Api {
    let dir = Dir::new("api");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform(pg, db, &dir.0, extra)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "seed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform(pg, db, &dir.0, extra));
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

fn call(api: &Api, method: &str, path: &str, bearer: Option<&str>, body: Option<&Value>) -> Reply {
    call_keyed(api, method, path, bearer, None, body)
}

fn call_keyed(
    api: &Api,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<&Value>,
) -> Reply {
    let mut req =
        ureq::request(method, &format!("{}{path}", api.origin)).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(k) = idempotency_key {
        req = req.set("Idempotency-Key", k);
    }
    let res = match body {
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

fn sf(args: &[&str], socket: &Path, state: &Path) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn sf_ok(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = sf(args, socket, state);
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn sf_err(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = sf(args, socket, state);
    assert!(
        !out.status.success(),
        "sf {args:?} must fail: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn whoami(socket: &Path, state: &Path) -> Value {
    serde_json::from_str(&sf_ok(&["whoami"], socket, state)).unwrap()
}

fn token_of(state: &Path) -> String {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    doc["token"].as_str().unwrap().to_string()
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

/// An offline recovery key made by `sf recovery-key generate`, and the key itself read back from its file.
fn generate_recovery_key(path: &Path, socket: &Path, state: &Path) -> (String, SigningKey) {
    use p256::pkcs8::DecodePrivateKey;
    let out = sf_ok(
        &["recovery-key", "generate", "--out", path.to_str().unwrap()],
        socket,
        state,
    );
    let public = out
        .lines()
        .find_map(|l| l.strip_prefix("public key: "))
        .unwrap()
        .trim()
        .to_string();
    let key = SigningKey::from_pkcs8_pem(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(public_of(&key), public);
    (public, key)
}

/// A fresh browser pairing: the browser, its address, and its pairing URL.
fn pairing(api: &Api) -> (Browser, String, String) {
    let browser = Browser::new();
    let (address, url) = browser.pair(&api.origin);
    (browser, address, url)
}

/// `POST /v1/recovery-keys/challenges` with `action: enroll`: the owner's approval challenge for `new_key`.
fn approval(api: &Api, tenant: &str, owner_public: &str, new_key: &str) -> Reply {
    call(
        api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&json!({
            "tenant_id": tenant,
            "action": "enroll",
            "public_key": owner_public,
            "target_public_key": new_key,
        })),
    )
}

/// `POST /v1/agent-enrollments/challenges`: the new agent's challenge for `address`.
fn enrollment_challenge(api: &Api, tenant: &str, address: &str, key: &str) -> Reply {
    call(
        api,
        "POST",
        "/v1/agent-enrollments/challenges",
        None,
        Some(&json!({ "tenant_id": tenant, "pairing_address": address, "public_key": key })),
    )
}

/// One complete, correctly signed enrollment submission body.
fn submission(
    tenant: &str,
    approval: &Value,
    owner: &SigningKey,
    challenge: &Value,
    agent: &SigningKey,
) -> Value {
    json!({
        "tenant_id": tenant,
        "owner_proof": {
            "challenge_id": approval["challenge_id"],
            "public_key": public_of(owner),
            "signature": sign(owner, approval["message"].as_str().unwrap()),
        },
        "agent_proof": {
            "id": challenge["challenge_id"],
            "public_key": public_of(agent),
            "signature": sign(agent, challenge["message"].as_str().unwrap()),
        },
    })
}

fn agents_in(api: &mut Api, tenant: &str) -> usize {
    api.db
        .query(
            "select count(*)::text from agents where tenant_id = $1::uuid",
            &[Some(tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn sorted_grants(me: &Value) -> Vec<String> {
    let mut g: Vec<String> = me["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    g.sort();
    g
}

/// The roles a browser's proven session holds.
fn browser_roles(api: &Api, browser: &Browser) -> Reply {
    let (r, parsed) = browser.challenge(&api.origin);
    let Some((id, message)) = parsed else {
        return Reply {
            status: r.status,
            body: r.body,
        };
    };
    let r = browser.submit(&api.origin, &id, &browser.sign_low_s(&message));
    Reply {
        status: r.status,
        body: r.body,
    }
}

/// A tenant with a first agent (paired with `sf pair` on its own CCSD daemon) and the owner recovery key that
/// pairing bound to the new tenant (`sf recovery-key generate`, then `sf pair --recovery-key`).
struct Org {
    tenant: String,
    first_id: String,
    first_key: String,
    first_state: PathBuf,
    owner_file: PathBuf,
    owner_public: String,
    owner: SigningKey,
    owner_fingerprint: String,
}

fn found_org(api: &mut Api, home: &Dir, ccsd: &Ccsd) -> Org {
    let first_state = home.0.join("first").join("session.json");
    let owner_file = home.0.join("owner.key");
    let (owner_public, owner) = generate_recovery_key(&owner_file, &ccsd.socket, &first_state);
    let (_, _, url) = pairing(api);
    sf_ok(
        &["pair", &url, "--recovery-key", owner_file.to_str().unwrap()],
        &ccsd.socket,
        &first_state,
    );
    let me = whoami(&ccsd.socket, &first_state);
    assert_eq!(me["role"], "member");
    assert_eq!(
        sorted_grants(&me),
        MEMBER_GRANTS,
        "a claim records the member grants"
    );
    // The claim bound the owner's key: the tenant is recovery-ready from its first moment.
    assert_eq!(me["recovery_ready"], true);
    Org {
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        first_id: me["agent_id"].as_str().unwrap().to_string(),
        first_key: me["public_key"].as_str().unwrap().to_string(),
        first_state,
        owner_file,
        owner_public,
        owner,
        owner_fingerprint: me["recovery_key_fingerprint"].as_str().unwrap().to_string(),
    }
}

fn new_key() -> SigningKey {
    melt_auth::token::generate_signing_key().unwrap()
}

/// Enroll the agent of `ccsd` with `sf agent enroll`, from a fresh browser pairing. Returns its browser and
/// `GET /v1/me`.
fn sf_enroll(api: &Api, org: &Org, ccsd: &Ccsd, state: &Path) -> (Browser, Value) {
    let (browser, _, url) = pairing(api);
    let out = sf_ok(
        &[
            "agent",
            "enroll",
            &url,
            "--key",
            org.owner_file.to_str().unwrap(),
            "--tenant",
            &org.tenant,
        ],
        &ccsd.socket,
        state,
    );
    assert!(out.starts_with("enrolled: agent "), "{out}");
    (browser, whoami(&ccsd.socket, state))
}

#[test]
fn only_the_recovery_key_holder_enrolls_agents_and_members_never_own() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "agent_enrollment_security", &[]);
    let home = Dir::new("security");
    let (ccsd_first, ccsd_b, ccsd_c) = (Ccsd::start(), Ccsd::start(), Ccsd::start());
    let org = found_org(&mut api, &home, &ccsd_first);

    // An ordinary agent session alone approves nothing: a bearer with only the new agent's own proof.
    let session = token_of(&org.first_state);
    let (_, address, _) = pairing(&api);
    let lone = new_key();
    let c = enrollment_challenge(&api, &org.tenant, &address, &public_of(&lone));
    assert_eq!(c.status, 201, "{}", c.body);
    let c = c.json();
    let r = call(
        &api,
        "POST",
        "/v1/agent-enrollments",
        Some(&session),
        Some(&json!({
            "tenant_id": org.tenant,
            "agent_proof": {
                "id": c["challenge_id"],
                "public_key": public_of(&lone),
                "signature": sign(&lone, c["message"].as_str().unwrap()),
            },
        })),
    );
    assert_eq!(
        r.status, 400,
        "a session without the owner's proof: {}",
        r.body
    );
    // Nor can the existing agent's key stand in for the owner's.
    let r = approval(&api, &org.tenant, &org.first_key, &public_of(&lone));
    assert_eq!(r.status, 401, "an agent key as owner key: {}", r.body);
    assert_eq!(agents_in(&mut api, &org.tenant), 1);

    // The owner enrolls two real CCSD-backed agents with `sf agent enroll`.
    let state_b = home.0.join("b").join("session.json");
    let state_c = home.0.join("c").join("session.json");
    let (browser_b, me_b) = sf_enroll(&api, &org, &ccsd_b, &state_b);
    let (_, me_c) = sf_enroll(&api, &org, &ccsd_c, &state_c);
    let ids = [
        org.first_id.as_str(),
        me_b["agent_id"].as_str().unwrap(),
        me_c["agent_id"].as_str().unwrap(),
    ];
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    for me in [&me_b, &me_c] {
        assert_eq!(me["tenant_id"].as_str().unwrap(), org.tenant);
        assert_eq!(me["role"], "member");
        assert_eq!(sorted_grants(me), MEMBER_GRANTS);
        assert_eq!(
            me["recovery_key_fingerprint"].as_str().unwrap(),
            org.owner_fingerprint
        );
        assert_ne!(me["public_key"].as_str().unwrap(), org.owner_public);
    }
    assert_eq!(agents_in(&mut api, &org.tenant), 3);
    // `sf` refuses to enroll a state file that already holds an agent.
    let (_, _, spare_url) = pairing(&api);
    let err = sf_err(
        &[
            "agent",
            "enroll",
            &spare_url,
            "--key",
            org.owner_file.to_str().unwrap(),
            "--tenant",
            &org.tenant,
        ],
        &ccsd_b.socket,
        &state_b,
    );
    assert!(err.contains("already holds agent"), "{err}");

    // The enrolled agent's paired browser gets the tenant's billing role, under the existing role policy.
    let roles = browser_roles(&api, &browser_b);
    assert_eq!(roles.status, 201, "{}", roles.body);
    assert_eq!(
        roles.json()["roles"],
        json!([format!("billing:{}", org.tenant)])
    );

    // A foreign owner key approves nothing, through `sf` or the raw protocol.
    let foreign_file = home.0.join("foreign.key");
    let (foreign_public, foreign) =
        generate_recovery_key(&foreign_file, &ccsd_first.socket, &org.first_state);
    let ccsd_d = Ccsd::start();
    let state_d = home.0.join("d").join("session.json");
    let (_, _, url_d) = pairing(&api);
    let err = sf_err(
        &[
            "agent",
            "enroll",
            &url_d,
            "--key",
            foreign_file.to_str().unwrap(),
            "--tenant",
            &org.tenant,
        ],
        &ccsd_d.socket,
        &state_d,
    );
    assert!(err.contains("key_mismatch"), "{err}");
    let x = new_key();
    let r = approval(&api, &org.tenant, &foreign_public, &public_of(&x));
    assert_eq!(r.status, 401, "{}", r.body);
    // A signature by a foreign key over the owner's real approval is a bad proof, and is audited as denied.
    let (_, addr_x, _) = pairing(&api);
    let a = approval(&api, &org.tenant, &org.owner_public, &public_of(&x)).json();
    let c = enrollment_challenge(&api, &org.tenant, &addr_x, &public_of(&x)).json();
    let mut forged = submission(&org.tenant, &a, &org.owner, &c, &x);
    forged["owner_proof"]["signature"] = json!(sign(&foreign, a["message"].as_str().unwrap()));
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&forged));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(agents_in(&mut api, &org.tenant), 3);

    // A substituted key: the owner approved `x`, and a proof for `y` arrives with that approval.
    let y = new_key();
    let (_, addr_y, _) = pairing(&api);
    let a = approval(&api, &org.tenant, &org.owner_public, &public_of(&x)).json();
    let c = enrollment_challenge(&api, &org.tenant, &addr_y, &public_of(&y)).json();
    let swapped = submission(&org.tenant, &a, &org.owner, &c, &y);
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&swapped));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "substituted_key");
    // An approval for another tenant does not carry over.
    let other_state = home.0.join("other").join("session.json");
    let (_, _, other_url) = pairing(&api);
    sf_ok(
        &[
            "pair",
            &other_url,
            "--recovery-key",
            foreign_file.to_str().unwrap(),
        ],
        &ccsd_d.socket,
        &other_state,
    );
    let other_tenant = whoami(&ccsd_d.socket, &other_state)["tenant_id"]
        .as_str()
        .unwrap()
        .to_string();
    let a = approval(&api, &other_tenant, &foreign_public, &public_of(&y)).json();
    let c = enrollment_challenge(&api, &org.tenant, &addr_y, &public_of(&y)).json();
    let mut cross = submission(&org.tenant, &a, &foreign, &c, &y);
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&cross));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "tenant_mismatch");
    cross["tenant_id"] = json!(other_tenant);
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&cross));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(agents_in(&mut api, &org.tenant), 3);

    // Conflicting approvals: the owner approves `x` and `y`, and both agents race for one pairing address.
    // The first wins. The second is refused and enrolls nothing.
    let (_, shared, _) = pairing(&api);
    let ax = approval(&api, &org.tenant, &org.owner_public, &public_of(&x)).json();
    let ay = approval(&api, &org.tenant, &org.owner_public, &public_of(&y)).json();
    let cx = enrollment_challenge(&api, &org.tenant, &shared, &public_of(&x)).json();
    let cy = enrollment_challenge(&api, &org.tenant, &shared, &public_of(&y)).json();
    let win = submission(&org.tenant, &ax, &org.owner, &cx, &x);
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&win));
    assert_eq!(r.status, 201, "{}", r.body);
    let x_token = r.json()["session"]["token"].as_str().unwrap().to_string();
    let r = call(
        &api,
        "POST",
        "/v1/agent-enrollments",
        None,
        Some(&submission(&org.tenant, &ay, &org.owner, &cy, &y)),
    );
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.error(), "conflict");
    assert_eq!(agents_in(&mut api, &org.tenant), 4);
    // A second approval of an enrolled key gets no second agent. The open challenge route answers an enrolled key
    // as it answers an unknown one; the submission, with both proofs, refuses it.
    let (_, addr_again, _) = pairing(&api);
    let fresh = enrollment_challenge(&api, &org.tenant, &addr_again, &public_of(&new_key()));
    let r = enrollment_challenge(&api, &org.tenant, &addr_again, &public_of(&x));
    assert_eq!((r.status, fresh.status), (201, 201), "{}", r.body);
    let again = approval(&api, &org.tenant, &org.owner_public, &public_of(&x)).json();
    let r = call(
        &api,
        "POST",
        "/v1/agent-enrollments",
        None,
        Some(&submission(&org.tenant, &again, &org.owner, &r.json(), &x)),
    );
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.error(), "already_enrolled");
    assert_eq!(agents_in(&mut api, &org.tenant), 4);
    // An unknown tenant gets the same challenge as a real one, and nothing is recorded for it.
    let r = enrollment_challenge(
        &api,
        &uuid::Uuid::new_v4().to_string(),
        &addr_again,
        &public_of(&new_key()),
    );
    assert_eq!(r.status, 201, "{}", r.body);

    // Replay: the winning submission again is refused, and changes nothing.
    let r = call(&api, "POST", "/v1/agent-enrollments", None, Some(&win));
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.error(), "challenge_already_used");
    // An enroll approval is spent only with an agent's proof, never as a recovery-key action.
    let a = approval(&api, &org.tenant, &org.owner_public, &public_of(&new_key())).json();
    let r = call(
        &api,
        "POST",
        "/v1/recovery-keys",
        None,
        Some(&json!({
            "challenge_id": a["challenge_id"],
            "public_key": org.owner_public,
            "signature": sign(&org.owner, a["message"].as_str().unwrap()),
        })),
    );
    assert_eq!(r.status / 100, 4, "{}", r.body);
    assert_eq!(agents_in(&mut api, &org.tenant), 4);

    // Defeat run: a new member never inherits recovery ownership. Its key is no owner key, its session cannot
    // approve an enrollment or re-provision the tenant, and it cannot rotate the owner's key.
    let b_key = me_b["public_key"].as_str().unwrap();
    let r = approval(&api, &org.tenant, b_key, &public_of(&new_key()));
    assert_eq!(r.status, 401, "{}", r.body);
    let x_me = call(&api, "GET", "/v1/me", Some(&x_token), None).json();
    assert_eq!(x_me["role"], "member");
    assert_eq!(sorted_grants(&x_me), MEMBER_GRANTS);
    let r = call(
        &api,
        "POST",
        "/v1/recovery-keys/challenges",
        Some(&x_token),
        Some(&json!({
            "tenant_id": org.tenant,
            "action": "provision",
            "public_key": public_of(&x),
        })),
    );
    // `provision` is no action: it is an unknown action like any other.
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.error(), "unknown_action");
    let b_own = home.0.join("b-own.key");
    generate_recovery_key(&b_own, &ccsd_b.socket, &state_b);
    let err = sf_err(
        &["recovery-key", "prove", "--key", b_own.to_str().unwrap()],
        &ccsd_b.socket,
        &state_b,
    );
    assert!(err.contains("key_mismatch"), "{err}");
    let b_next = home.0.join("b-next.key");
    generate_recovery_key(&b_next, &ccsd_b.socket, &state_b);
    let err = sf_err(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            b_own.to_str().unwrap(),
            "--new-key",
            b_next.to_str().unwrap(),
        ],
        &ccsd_b.socket,
        &state_b,
    );
    assert!(err.contains("key_mismatch"), "{err}");
    // The owner's key is still the tenant's only, active authority, and still approves. Only a member's session
    // reads it: there is no open status route.
    let status = call(&api, "GET", "/v1/me", Some(&x_token), None).json();
    assert_eq!(status["recovery_ready"], true);
    assert_eq!(
        status["recovery_key_fingerprint"],
        json!(org.owner_fingerprint)
    );
    let r = call(
        &api,
        "GET",
        &format!("/v1/recovery-keys/status?tenant_id={}", org.tenant),
        None,
        None,
    );
    assert_eq!(r.status, 401, "the open status route is gone: {}", r.body);
    sf_ok(
        &[
            "recovery-key",
            "prove",
            "--key",
            org.owner_file.to_str().unwrap(),
        ],
        &ccsd_b.socket,
        &state_b,
    );

    // The audit log names every allowed enrollment by the owner's fingerprint, and holds no private key.
    let rows = api
        .db
        .query(
            "select actor_id, result, coalesce(detail::text, '') from audit_log
             where action = 'agent.enroll' and resource_id = $1 order by id",
            &[Some(&org.tenant)],
        )
        .unwrap()
        .rows;
    let allowed: Vec<_> = rows
        .iter()
        .filter(|r| r[1].as_deref() == Some("allowed"))
        .collect();
    assert_eq!(allowed.len(), 3, "{rows:?}");
    for row in &allowed {
        assert_eq!(row[0].as_deref(), Some(org.owner_fingerprint.as_str()));
        let detail = row[2].as_deref().unwrap();
        assert!(detail.contains("\"role\": \"member\"") || detail.contains("\"role\":\"member\""));
        assert!(!detail.contains("PRIVATE KEY"));
    }
    assert!(
        rows.iter().any(|r| r[1].as_deref() == Some("denied")),
        "the forged approval is audited: {rows:?}"
    );
    let pem = std::fs::read_to_string(&org.owner_file).unwrap();
    for row in &rows {
        for cell in row.iter().flatten() {
            assert!(!cell.contains(pem.lines().nth(1).unwrap()));
        }
    }
}

const PRICES: &str = r#"{
    "version": 1,
    "currency": "USD",
    "prices": [
        {"service": "audit", "unit": "run", "unit_price_minor": 5},
        {"service": "ci", "unit": "run", "unit_price_minor": 10},
        {"service": "task", "unit": "run", "unit_price_minor": 15},
        {"service": "deployment", "unit": "deploy", "unit_price_minor": 20}
    ]
}"#;

fn load_prices(pg: &TestPg, db: &str, dir: &Path) {
    let file = dir.join("prices.json");
    std::fs::write(&file, PRICES).unwrap();
    let out = platform(pg, db, dir, &[])
        .args(["prices", "load", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "prices load: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn add_prepaid_credit(db: &mut Connection, tenant: &str, amount_minor: u64) {
    let payment_id = uuid::Uuid::new_v4().to_string();
    db.query(
        "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider, provider_session)
         values ($1::uuid, $2, 'USD', 0, $3, $3, 'mock', gen_random_uuid()::text)",
        &[Some(&payment_id), Some(tenant), Some(&amount_minor.to_string())],
    )
    .unwrap();
    db.query(
        "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
         values ($1, 'USD', $2, 'payment', $3::uuid, gen_random_uuid()::text)",
        &[Some(tenant), Some(&amount_minor.to_string()), Some(&payment_id)],
    )
    .unwrap();
}

fn git(token: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A local repository with one commit of `bytes` incompressible bytes in `name`.
fn commit(dir: &Path, name: &str, bytes: usize) -> String {
    let d = dir.to_str().unwrap();
    if !dir.join(".git").exists() {
        git_ok(None, &["init", "-q", "-b", "main", d]);
    }
    let mut data = Vec::with_capacity(bytes + 32);
    let mut block = Sha256::digest(format!("{d}/{name}").as_bytes());
    while data.len() < bytes {
        data.extend_from_slice(&block);
        block = Sha256::digest(block);
    }
    data.truncate(bytes);
    std::fs::write(dir.join(name), data).unwrap();
    git_ok(None, &["-C", d, "add", name]);
    git_ok(None, &["-C", d, "commit", "-qm", name]);
    git_ok(None, &["-C", d, "rev-parse", "HEAD"])
}

fn push(api: &Api, token: &str, tenant: &str, dir: &Path, repo: &str) -> Output {
    let url = format!("{}/git/{tenant}/{repo}.git", api.origin);
    git(
        Some(token),
        &[
            "-C",
            dir.to_str().unwrap(),
            "push",
            "-q",
            &url,
            "HEAD:refs/heads/main",
        ],
    )
}

/// Usage comes only from the dispatcher's completion (review finding PLAT-N-1): a fake executor finishes each run,
/// the operator steps the dispatcher, and the run's one usage event lands under the agent that filed it.
#[test]
fn enrolled_agents_share_one_tenant_bill_and_quotas() {
    let pg = melt_runtime::testpg::start();
    let db = "agent_enrollment_billing";
    let executor = FakeExecutor::start();
    let mut api = start_api(
        &pg,
        db,
        &[
            ("PLATFORM_EXECUTOR_URL", &executor.url),
            ("PLATFORM_DISPATCH_INTERVAL_SECS", "3600"),
            ("PLATFORM_GIT_TENANT_MAX_BYTES", "200000"),
            ("PLATFORM_GIT_REPO_MAX_BYTES", "150000"),
            ("PLATFORM_TENANT_MAX_CONCURRENT_REQUESTS", "2"),
            ("PLATFORM_GIT_PUSH_BURST", "4"),
            ("PLATFORM_GIT_PUSHES_PER_MINUTE", "1"),
        ],
    );
    let home = Dir::new("billing");
    load_prices(&pg, db, &home.0);
    let (ccsd_first, ccsd_b) = (Ccsd::start(), Ccsd::start());
    let org = found_org(&mut api, &home, &ccsd_first);
    let state_b = home.0.join("b").join("session.json");
    let (_, me_b) = sf_enroll(&api, &org, &ccsd_b, &state_b);
    let agent_b = me_b["agent_id"].as_str().unwrap().to_string();
    let first = token_of(&org.first_state);
    let second = token_of(&state_b);

    // One Git size cap for the tenant: each agent's repository fits alone, and together they fill it.
    for (token, repo) in [(&first, "repo-a"), (&second, "repo-b")] {
        let r = call(
            &api,
            "POST",
            "/v1/repos",
            Some(token),
            Some(&json!({ "name": repo })),
        );
        assert_eq!(r.status, 201, "{}", r.body);
    }
    let dir_a = home.0.join("repo-a");
    let dir_b = home.0.join("repo-b");
    commit(&dir_a, "a", 80_000);
    let out = push(&api, &first, &org.tenant, &dir_a, "repo-a");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    commit(&dir_b, "b", 80_000);
    let out = push(&api, &second, &org.tenant, &dir_b, "repo-b");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 160,000 bytes stored. Another 60,000 from the second agent fits its repository cap but not the tenant's.
    commit(&dir_b, "b2", 60_000);
    let out = push(&api, &second, &org.tenant, &dir_b, "repo-b");
    assert!(
        !out.status.success(),
        "the tenant's shared cap must refuse the second agent's push"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("maximum allowed size"), "{stderr}");

    // One push rate for the tenant: a burst of four. The first agent's two pushes and the second agent's two
    // spend it, so the second agent's next push is refused at the edge though it pushed only twice itself.
    commit(&dir_a, "a2", 100);
    let out = push(&api, &first, &org.tenant, &dir_a, "repo-a");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = push(&api, &second, &org.tenant, &dir_b, "repo-b");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && stderr.contains("429"), "{stderr}");

    // One bill: a project with services, set up by the first agent, used by both.
    let p = call(
        &api,
        "POST",
        "/v1/projects",
        Some(&first),
        Some(&json!({ "name": "shared" })),
    );
    assert_eq!(p.status, 201, "{}", p.body);
    let pid = p.json()["project_id"].as_str().unwrap().to_string();
    let r = call(
        &api,
        "POST",
        &format!("/v1/projects/{pid}/repos"),
        Some(&first),
        Some(&json!({ "repository": "repo-a" })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    for s in ["audit", "ci", "task"] {
        let r = call(
            &api,
            "POST",
            &format!("/v1/projects/{pid}/services/{s}/enable"),
            Some(&first),
            Some(&json!({ "service": s })),
        );
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let sha = git_ok(None, &["-C", dir_a.to_str().unwrap(), "rev-parse", "HEAD"]);
    add_prepaid_credit(&mut api.db, &org.tenant, 100);

    let audit = call_keyed(
        &api,
        "POST",
        "/v1/audits",
        Some(&first),
        Some("first-audit"),
        Some(&json!({ "repository": "repo-a", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(audit.status, 201, "{}", audit.body);
    let task = call_keyed(
        &api,
        "POST",
        "/v1/tasks",
        Some(&second),
        Some("second-task"),
        Some(&json!({ "repository": "repo-a", "commit_sha": sha, "operation": "build" })),
    );
    assert_eq!(task.status, 201, "{}", task.body);
    // One concurrency quota: two active requests, one from each agent, fill the tenant's limit of two.
    let third = call_keyed(
        &api,
        "POST",
        "/v1/ci/runs",
        Some(&second),
        Some("second-ci"),
        Some(
            &json!({ "repository": "repo-a", "commit_sha": sha, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
    );
    assert_eq!(third.status, 429, "{}", third.body);
    assert_eq!(third.json()["limit"], "concurrent_requests");

    // The operator steps the dispatcher; each finished run records its usage once.
    let operator = call(
        &api,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(operator.status, 201, "{}", operator.body);
    let operator = operator.json()["token"].as_str().unwrap().to_string();
    for reply in [&audit, &task] {
        let id = reply.json()["request_id"].as_str().unwrap().to_string();
        let mut status = Value::Null;
        for _ in 0..20 {
            let r = call(
                &api,
                "POST",
                &format!("/v1/requests/{id}/dispatch"),
                Some(&operator),
                None,
            );
            assert_eq!(r.status, 200, "{}", r.body);
            status = r.json()["status"].clone();
            if status == "succeeded" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert_eq!(status, "succeeded");
    }
    // Both agents read the same ledger: 100 - 5 - 15.
    for token in [&first, &second] {
        let l = call(&api, "GET", "/v1/billing/ledger", Some(token), None);
        assert_eq!(l.status, 200, "{}", l.body);
        assert_eq!(l.json()["prepaid_balance_minor"], 80, "{}", l.body);
    }
    // Usage keeps the agent that caused it, under the one tenant.
    let rows = api
        .db
        .query(
            "select agent_id, amount_minor::text from usage_ledger where tenant_id = $1 order by amount_minor::bigint",
            &[Some(&org.tenant)],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0][0].as_deref(), Some(org.first_id.as_str()));
    assert_eq!(rows[1][0].as_deref(), Some(agent_b.as_str()));
}
