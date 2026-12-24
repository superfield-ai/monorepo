//! Organization recovery keys and owner authority, end to end (`platform/docs/onboarding.md`, "Recovery-key protocol
//! and provisioning"). Real Platform binary, PostgreSQL, CCSD, and `sf`.
//! - The recovery key is bound at the first claim, in the statement that creates the tenant (owner decision,
//!   28 October 2026): `sf pair` proves a fresh recovery key, and the tenant is recovery-ready at once.
//! - A claim whose recovery-key proof is missing, replayed, bound to another address or agent key, or badly signed
//!   is refused and creates no tenant.
//! - No caller can provision a recovery key afterwards: not an outsider who knows a tenant ID, not the tenant's own
//!   agent. Revocation is gone; rotation is the only way to change the key, and a superseded key is refused.
//! - Every route that makes or changes a tenant or a key leaves each tenant exactly one active recovery key.
//! - Rotation is one transaction: a fault after any of its statements keeps the old key active
//!   (`platform-recovery-key-rotation-one-transaction`). A rotation target that is an agent's key is refused, and
//!   an enrollment rechecks the owner key in the transaction that inserts the agent.
//! - Wrong-tenant and replay rejection, and no plaintext secret in any emitted record.
//!
//! Defeat run, a temporary code change and never a hook: re-open `action=provision` for a tenant with no active key in
//! `claims.rs` and `an_outsider_never_provisions_a_recovery_key_for_any_tenant` fails.

mod common;

use common::ccsd::Ccsd;
use common::recovery::RecoveryKey;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-rk-{tag}-{}-{}",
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
    port: u16,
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
            .env("PLATFORM_DATA_DIR", &dir.0)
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
            .stdout(Stdio::null())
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
        port,
        _dir: dir,
    }
}

fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body.split("\r\n")
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
            .join("\r\n")
    } else {
        body.to_string()
    };
    (status, body)
}

fn browser_key() -> Vec<u8> {
    let key = melt_auth::token::generate_signing_key().unwrap();
    key.verifying_key().to_sec1_point(false).as_bytes().to_vec()
}

fn register_browser(port: u16, raw: &[u8]) -> (u16, String) {
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) }).to_string();
    http(port, "POST", "/v1/pairings", None, &body)
}

fn browser_pairing(port: u16) -> (String, String) {
    let (status, body) = register_browser(port, &browser_key());
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    (
        doc["address"].as_str().unwrap().to_string(),
        doc["pairing_url"].as_str().unwrap().to_string(),
    )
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

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn assert_no_private_key(text: &str) {
    let lower = text.to_ascii_lowercase();
    for bad in ["-----begin", "private", "\"d\":"] {
        assert!(
            !lower.contains(bad),
            "private-key-shaped {bad:?} in: {text}"
        );
    }
}

fn db(pg: &TestPg, name: &str) -> Connection {
    Connection::connect(&opts(pg, name)).unwrap()
}

/// One number from a `count(*)` query.
fn count(conn: &mut Connection, sql: &str) -> i64 {
    conn.query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// Tenants, recovery keys, and agents: what a refused claim or provision must leave alone.
fn identity_rows(conn: &mut Connection) -> (i64, i64, i64) {
    (
        count(conn, "select count(*)::text from tenants"),
        count(conn, "select count(*)::text from tenant_recovery_keys"),
        count(conn, "select count(*)::text from agents"),
    )
}

fn json_of(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
}

/// `POST /v1/claims/challenges` for an agent key and a recovery key.
fn claim_challenge(
    port: u16,
    address: &str,
    agent: &RecoveryKey,
    recovery_public: &str,
) -> (u16, serde_json::Value) {
    let body = serde_json::json!({
        "pairing_address": address,
        "public_key": agent.public(),
        "recovery_public_key": recovery_public,
    })
    .to_string();
    let (status, body) = http(port, "POST", "/v1/claims/challenges", None, &body);
    (status, json_of(&body))
}

/// `POST /v1/claims` with the agent's signature over `c` and the given recovery proof (or none).
fn claim_submit(
    port: u16,
    c: &serde_json::Value,
    agent: &RecoveryKey,
    recovery_proof: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut body = serde_json::json!({
        "claim_id": c["claim_id"],
        "public_key": agent.public(),
        "signature": agent.sign(c["message"].as_str().unwrap()),
    });
    if let Some(p) = recovery_proof {
        body["recovery_proof"] = p;
    }
    let (status, body) = http(port, "POST", "/v1/claims", None, &body.to_string());
    (status, json_of(&body))
}

/// `POST /v1/recovery-keys/challenges`.
fn rk_challenge(
    port: u16,
    bearer: Option<&str>,
    tenant: &str,
    action: &str,
    key: &str,
) -> (u16, serde_json::Value) {
    let body =
        serde_json::json!({ "tenant_id": tenant, "action": action, "public_key": key }).to_string();
    let (status, body) = http(port, "POST", "/v1/recovery-keys/challenges", bearer, &body);
    (status, json_of(&body))
}

fn whoami(socket: &Path, state: &Path) -> serde_json::Value {
    let out = sf(&["whoami"], socket, state);
    assert!(out.status.success(), "whoami: {}", stderr(&out));
    serde_json::from_str(&stdout(&out)).unwrap()
}

fn token_of(state: &Path) -> String {
    json_of(&std::fs::read_to_string(state).unwrap())["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn the_first_claim_binds_the_recovery_key_and_the_tenant_is_recovery_ready_at_once() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_first_claim";
    let api = start_api(&pg, db_name);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let key_dir = Dir::new("keys");

    // The owner makes the key offline, and the agent's claim binds it.
    let owner_file = key_dir.0.join("owner.key");
    let out = sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            owner_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &home.0.join("unused.json"),
    );
    assert!(out.status.success(), "generate: {}", stderr(&out));
    let generated_fp = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("fingerprint: "))
        .unwrap()
        .trim()
        .to_string();

    let mut conn = db(&pg, db_name);
    assert_eq!(identity_rows(&mut conn), (0, 0, 0));
    let state = home.0.join("a").join("session.json");
    let (_, url) = browser_pairing(api.port);
    let out = sf(
        &["pair", &url, "--recovery-key", owner_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "pair: {}", stderr(&out));
    assert!(stdout(&out).contains(&generated_fp), "{}", stdout(&out));
    assert!(stdout(&out).contains("offline storage"), "{}", stdout(&out));
    assert_no_private_key(&stdout(&out));

    // Recovery-ready from the first moment, with the owner's key, before any other step.
    let me = whoami(&ccsd.socket, &state);
    assert_eq!(me["recovery_ready"], true);
    assert_eq!(me["recovery_key_fingerprint"], generated_fp.as_str());
    let tenant = me["tenant_id"].as_str().unwrap().to_string();
    // `sf recovery-key status` reads `GET /v1/me` with the agent's session: there is no open status route.
    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["status"], "active");
    assert_eq!(st["active_key_fingerprint"], generated_fp.as_str());

    // One claim made exactly one tenant, one agent, and one active recovery key, all together.
    assert_eq!(identity_rows(&mut conn), (1, 1, 1));
    let rows = conn
        .query(
            "select k.status, a.agent_id::text from tenant_recovery_keys k
             join agents a on a.tenant_id = k.tenant_id where k.tenant_id = $1::uuid",
            &[Some(&tenant)],
        )
        .unwrap();
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][0].as_deref(), Some("active"));
    assert_eq!(rows.rows[0][1].as_deref(), me["agent_id"].as_str());

    // The owner proves the bound key at once.
    let out = sf(
        &[
            "recovery-key",
            "prove",
            "--key",
            owner_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "prove: {}", stderr(&out));

    // The binding is audited by the key's fingerprint, with no private key.
    let audit = conn
        .query(
            "select actor_id, result, coalesce(detail::text, '') from audit_log
             where action = 'recovery_key.claim' and resource_id = $1",
            &[Some(&tenant)],
        )
        .unwrap();
    assert_eq!(audit.rows.len(), 1, "{:?}", audit.rows);
    assert_eq!(audit.rows[0][0].as_deref(), Some(generated_fp.as_str()));
    assert_eq!(audit.rows[0][1].as_deref(), Some("allowed"));
    assert_no_private_key(audit.rows[0][2].as_deref().unwrap());

    // Without the flag, `sf pair` makes a new key beside the state file, mode 0600, and binds that one.
    let state_b = home.0.join("b").join("session.json");
    let (_, url_b) = browser_pairing(api.port);
    let out = sf(&["pair", &url_b], &ccsd.socket, &state_b);
    assert!(out.status.success(), "pair: {}", stderr(&out));
    let default_file = state_b.with_extension("recovery-key.pem");
    let mode = std::fs::metadata(&default_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(
        stdout(&out).contains(default_file.to_str().unwrap()),
        "{}",
        stdout(&out)
    );
    let me_b = whoami(&ccsd.socket, &state_b);
    assert_eq!(me_b["recovery_ready"], true);
    assert_ne!(me_b["tenant_id"], tenant.as_str());
    let out = sf(
        &[
            "recovery-key",
            "prove",
            "--key",
            default_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state_b,
    );
    assert!(out.status.success(), "prove: {}", stderr(&out));

    // `sf` refuses a recovery key file others can read, and nothing is claimed.
    let loose = key_dir.0.join("loose.key");
    std::fs::copy(&owner_file, &loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (address_c, url_c) = browser_pairing(api.port);
    let out = sf(
        &["pair", &url_c, "--recovery-key", loose.to_str().unwrap()],
        &ccsd.socket,
        &home.0.join("c").join("session.json"),
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("chmod 600"), "{}", stderr(&out));
    assert_eq!(identity_rows(&mut conn), (2, 2, 2));
    let (status, _) = http(api.port, "GET", &format!("/{address_c}"), None, "");
    assert_eq!(status, 200, "the address is still unclaimed");

    // The old provisioning command is gone, and says where the key is bound now.
    let out = sf(
        &[
            "recovery-key",
            "provision",
            "--key",
            owner_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("bound at the first claim"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_claim_without_a_good_recovery_proof_is_refused_and_creates_nothing() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_claim_proofs";
    let api = start_api(&pg, db_name);
    let mut conn = db(&pg, db_name);
    let port = api.port;
    let (agent, rk) = (RecoveryKey::new(), RecoveryKey::new());
    let (address, _) = browser_pairing(port);

    // A challenge request without a recovery key is refused before anything is issued.
    let body =
        serde_json::json!({ "pairing_address": address, "public_key": agent.public() }).to_string();
    let (status, body) = http(port, "POST", "/v1/claims/challenges", None, &body);
    assert_eq!(status, 400, "{body}");
    // The recovery key is its own key: never the agent key.
    let (status, body) = claim_challenge(port, &address, &agent, &agent.public());
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_recovery_public_key"))
    );

    // The recovery challenge binds the origin, the protocol, the address, the agent key, and the claim.
    let (status, c) = claim_challenge(port, &address, &agent, &rk.public());
    assert_eq!(status, 201, "{c}");
    let message = URL_SAFE_NO_PAD
        .decode(c["recovery_challenge"]["message"].as_str().unwrap())
        .unwrap();
    let text = String::from_utf8_lossy(&message);
    for part in [
        "superfield-recovery-key-claim\norigin=http".to_string(),
        "\nprotocol=1\n".to_string(),
        format!("\naddress={address}\n"),
        format!("\nagent_key={}\n", agent.public()),
        format!("\nclaim={}", c["claim_id"].as_str().unwrap()),
    ] {
        assert!(text.contains(&part), "{part:?} in {text:?}");
    }
    // The agent's own challenge names the recovery key the claim binds.
    let agent_message = URL_SAFE_NO_PAD
        .decode(c["message"].as_str().unwrap())
        .unwrap();
    assert!(
        String::from_utf8_lossy(&agent_message).contains(&format!("recovery_key={}", rk.public()))
    );

    // Missing: refused before the worker, and the challenge is not spent.
    let (status, body) = claim_submit(port, &c, &agent, None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(identity_rows(&mut conn), (0, 0, 0));

    // Bound to another address: the same agent and recovery key, but the proof for a claim on another address.
    let (other_address, _) = browser_pairing(port);
    let (_, c_other_address) = claim_challenge(port, &other_address, &agent, &rk.public());
    let (status, body) = claim_submit(port, &c, &agent, Some(rk.proof(&c_other_address)));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("recovery_proof_mismatch")),
        "{body}"
    );
    // Bound to another agent key: a claim of the same address by another agent key.
    let intruder = RecoveryKey::new();
    let (_, c_other_key) = claim_challenge(port, &address, &intruder, &rk.public());
    let (status, body) = claim_submit(port, &c, &agent, Some(rk.proof(&c_other_key)));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("recovery_proof_mismatch")),
        "{body}"
    );
    // Another recovery key than the one the claim named.
    let stranger = RecoveryKey::new();
    let (status, body) = claim_submit(port, &c, &agent, Some(stranger.proof(&c)));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("recovery_proof_mismatch")),
        "{body}"
    );
    assert_eq!(identity_rows(&mut conn), (0, 0, 0));

    // Badly signed: the right challenge and key, a signature over other bytes. It spends the claim.
    let mut bad = rk.proof(&c);
    bad["signature"] = rk
        .sign(&URL_SAFE_NO_PAD.encode(b"not the challenge"))
        .into();
    let (status, body) = claim_submit(port, &c, &agent, Some(bad));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("proof_of_possession_failed")),
        "{body}"
    );
    // Signed by another key under the named public key.
    let (_, c2) = claim_challenge(port, &address, &agent, &rk.public());
    let mut forged = rk.proof(&c2);
    forged["signature"] = stranger
        .sign(c2["recovery_challenge"]["message"].as_str().unwrap())
        .into();
    let (status, body) = claim_submit(port, &c2, &agent, Some(forged));
    assert_eq!(status, 401, "{body}");
    assert_eq!(identity_rows(&mut conn), (0, 0, 0));
    let (status, _) = http(port, "GET", &format!("/{address}"), None, "");
    assert_eq!(status, 200, "the address is still unclaimed");
    // Each bad recovery signature is audited as denied, against the pairing address: no tenant exists.
    let denied = count(
        &mut conn,
        &format!(
            "select count(*)::text from audit_log where action = 'recovery_key.claim'
             and result = 'denied' and resource_type = 'pairing' and resource_id = '{address}'"
        ),
    );
    assert_eq!(denied, 2);

    // The real claim, on the same address, succeeds and makes one tenant with its key.
    let (_, c3) = claim_challenge(port, &address, &agent, &rk.public());
    let proof = rk.proof(&c3);
    let (status, done) = claim_submit(port, &c3, &agent, Some(proof.clone()));
    assert_eq!(status, 201, "{done}");
    assert_eq!(identity_rows(&mut conn), (1, 1, 1));

    // Replayed: the completed claim again issues nothing, and its recovery proof is good for no other claim.
    let (status, body) = claim_submit(port, &c3, &agent, Some(proof.clone()));
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("claim_already_completed"))
    );
    let (address_d, _) = browser_pairing(port);
    let late = RecoveryKey::new();
    let (_, c4) = claim_challenge(port, &address_d, &late, &rk.public());
    let (status, body) = claim_submit(port, &c4, &late, Some(proof));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("recovery_proof_mismatch")),
        "{body}"
    );
    // An agent's key is never another claim's recovery key. The open challenge route answers it as it answers an
    // unknown key; the claim, after both proofs, refuses it and creates nothing.
    let (status, c5) = claim_challenge(port, &address_d, &late, &agent.public());
    assert_eq!(status, 201, "{c5}");
    let (status, body) = claim_submit(port, &c5, &late, Some(agent.proof(&c5)));
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_recovery_public_key")),
        "{body}"
    );
    assert_eq!(identity_rows(&mut conn), (1, 1, 1));

    // A claim challenge issued before the recovery key was bound names none, and never completes.
    let (address_e, _) = browser_pairing(port);
    let (_, c5) = claim_challenge(port, &address_e, &late, &RecoveryKey::new().public());
    conn.batch_execute(&format!(
        "update claims set recovery_public_key = null, recovery_challenge_id = null where claim_id = '{}'",
        c5["claim_id"].as_str().unwrap()
    ))
    .unwrap();
    let (status, body) = claim_submit(port, &c5, &late, Some(RecoveryKey::new().proof(&c5)));
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("recovery_proof_mismatch")),
        "{body}"
    );
    assert_eq!(identity_rows(&mut conn), (1, 1, 1));
}

/// Every tenant, with how many active recovery keys it holds, where that is not exactly one. Empty when the
/// invariant holds: a tenant is never without an active recovery key, and never has two.
fn tenants_without_exactly_one_active_key(conn: &mut Connection) -> Vec<Vec<Option<String>>> {
    conn.query(
        "select t.tenant_id::text, (select count(*) from tenant_recovery_keys k
             where k.tenant_id = t.tenant_id and k.status = 'active')::text as n
         from tenants t
         where (select count(*) from tenant_recovery_keys k
             where k.tenant_id = t.tenant_id and k.status = 'active') <> 1",
        &[],
    )
    .unwrap()
    .rows
}

#[test]
fn an_outsider_never_provisions_a_recovery_key_for_any_tenant() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_no_provision";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let mut conn = db(&pg, db_name);

    let state = home.0.join("a").join("session.json");
    let (_, url) = browser_pairing(port);
    assert!(sf(&["pair", &url], &ccsd.socket, &state).status.success());
    let tenant = whoami(&ccsd.socket, &state)["tenant_id"]
        .as_str()
        .unwrap()
        .to_string();

    let before = identity_rows(&mut conn);
    let keys = |conn: &mut Connection| {
        conn.query(
            "select tenant_id::text, public_key, status from tenant_recovery_keys order by 1, 2",
            &[],
        )
        .unwrap()
        .rows
    };
    let keys_before = keys(&mut conn);
    let outsider = RecoveryKey::new();
    let random_tenant = uuid::Uuid::new_v4().to_string();
    for t in [&tenant, &random_tenant] {
        // Anyone who knows the tenant ID, with no session, and the tenant's own agent session.
        for bearer in [None, Some(token_of(&state))] {
            let (status, body) =
                rk_challenge(port, bearer.as_deref(), t, "provision", &outsider.public());
            // `provision` is no action: it is an unknown action like any other.
            assert_eq!(status, 400, "{t}: {body}");
            assert_eq!(body["error"], "unknown_action");
        }
    }
    // Nothing changed: no tenant, key, or agent, and every key keeps its status.
    assert_eq!(identity_rows(&mut conn), before);
    assert_eq!(keys(&mut conn), keys_before);
    assert!(tenants_without_exactly_one_active_key(&mut conn).is_empty());
}

#[test]
fn every_route_that_makes_or_changes_a_tenant_or_key_keeps_exactly_one_active_key() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_invariant";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let (ccsd, ccsd_b) = (Ccsd::start(), Ccsd::start());
    let home = Dir::new("home");
    let mut conn = db(&pg, db_name);
    let check = |conn: &mut Connection, step: &str| {
        let bad = tenants_without_exactly_one_active_key(conn);
        assert!(bad.is_empty(), "after {step}: {bad:?}");
        let tenantless = count(
            conn,
            "select count(*)::text from agents where tenant_id is null",
        );
        (
            count(conn, "select count(*)::text from tenants"),
            tenantless,
        )
    };

    // A first claim through `sf`, and one over raw HTTP.
    let state = home.0.join("a").join("session.json");
    let owner_file = home.0.join("owner.key");
    let (_, url) = browser_pairing(port);
    let out = sf(
        &["pair", &url, "--recovery-key", owner_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(check(&mut conn, "an sf claim"), (1, 0));
    let tenant = whoami(&ccsd.socket, &state)["tenant_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (agent, rk) = (RecoveryKey::new(), RecoveryKey::new());
    let (address, _) = browser_pairing(port);
    let (_, c) = claim_challenge(port, &address, &agent, &rk.public());
    let (status, body) = claim_submit(port, &c, &agent, Some(rk.proof(&c)));
    assert_eq!(status, 201, "{body}");
    assert_eq!(check(&mut conn, "a raw claim"), (2, 0));

    // Refused claims make nothing.
    let (address, _) = browser_pairing(port);
    let late = RecoveryKey::new();
    let (_, c) = claim_challenge(port, &address, &late, &RecoveryKey::new().public());
    assert_eq!(claim_submit(port, &c, &late, None).0, 400);
    let (status, _) = claim_submit(port, &c, &late, Some(RecoveryKey::new().proof(&c)));
    assert_eq!(status, 401);
    assert_eq!(check(&mut conn, "refused claims"), (2, 0));

    // Provision and revoke are refused for every caller.
    let token = token_of(&state);
    let owner = {
        use p256::pkcs8::DecodePrivateKey;
        RecoveryKey(
            p256::ecdsa::SigningKey::from_pkcs8_pem(&std::fs::read_to_string(&owner_file).unwrap())
                .unwrap(),
        )
    };
    for (action, key) in [
        ("provision", RecoveryKey::new().public()),
        ("revoke", owner.public()),
    ] {
        for bearer in [None, Some(token.as_str())] {
            let (status, _) = rk_challenge(port, bearer, &tenant, action, &key);
            assert!(status == 403 || status == 400, "{action}: {status}");
        }
    }
    assert_eq!(check(&mut conn, "provision and revoke"), (2, 0));

    // Proof and rotation: the old key is superseded and the new one active, in one step.
    let out = sf(
        &[
            "recovery-key",
            "prove",
            "--key",
            owner_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let next_file = home.0.join("next.key");
    assert!(sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            next_file.to_str().unwrap()
        ],
        &ccsd.socket,
        &state
    )
    .status
    .success());
    let out = sf(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            owner_file.to_str().unwrap(),
            "--new-key",
            next_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(check(&mut conn, "a rotation"), (2, 0));
    // A rotation by a superseded key is refused and changes nothing.
    let out = sf(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            owner_file.to_str().unwrap(),
            "--new-key",
            owner_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(!out.status.success());
    assert_eq!(check(&mut conn, "a refused rotation"), (2, 0));

    // Enrollment joins the existing tenant and makes none.
    let state_b = home.0.join("b").join("session.json");
    let (_, url_b) = browser_pairing(port);
    let out = sf(
        &[
            "agent",
            "enroll",
            &url_b,
            "--key",
            next_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_b.socket,
        &state_b,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        whoami(&ccsd_b.socket, &state_b)["tenant_id"],
        tenant.as_str()
    );
    assert_eq!(check(&mut conn, "an enrollment"), (2, 0));

    // Browser recovery and session renewal keep the tenant.
    let (_, url_c) = browser_pairing(port);
    let out = sf(&["recover", &url_c], &ccsd.socket, &state);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sf(&["login"], &ccsd.socket, &state).status.success());
    assert_eq!(check(&mut conn, "a recovery and a renewal"), (2, 0));

    // An agent with no tenant (only a direct write makes one) is refused renewal, and no tenant is made.
    conn.batch_execute(&format!(
        "update agents set tenant_id = null where agent_id = '{}'",
        whoami(&ccsd_b.socket, &state_b)["agent_id"]
            .as_str()
            .unwrap()
    ))
    .unwrap();
    let out = sf(&["login"], &ccsd_b.socket, &state_b);
    // The invariant first: a renewal that made a keyless tenant shows here.
    assert_eq!(check(&mut conn, "a refused renewal"), (2, 1));
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("agent_has_no_tenant"),
        "{}",
        stderr(&out)
    );

    // Restoration after every agent key is lost replaces the tenant's agents and keeps its one active key, the
    // rotated-in key that approved it. It makes no tenant.
    let ccsd_r = Ccsd::start();
    let state_r = home.0.join("r").join("session.json");
    let (_, url_r) = browser_pairing(port);
    let out = sf(
        &[
            "agent",
            "restore",
            &url_r,
            "--key",
            next_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_r.socket,
        &state_r,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        whoami(&ccsd_r.socket, &state_r)["tenant_id"],
        tenant.as_str()
    );
    assert_eq!(check(&mut conn, "a restoration"), (2, 1));
    // A refused restoration, by the superseded key, changes nothing.
    let (_, url_s) = browser_pairing(port);
    let out = sf(
        &[
            "agent",
            "restore",
            &url_s,
            "--key",
            owner_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_r.socket,
        &home.0.join("s").join("session.json"),
    );
    assert!(!out.status.success());
    assert_eq!(check(&mut conn, "a refused restoration"), (2, 1));
}

/// The tenant of a claimed agent, read from the database.
fn tenant_of(conn: &mut Connection, agent_id: &str) -> String {
    conn.query(
        "select tenant_id::text from agents where agent_id = $1::uuid",
        &[Some(agent_id)],
    )
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap()
}

/// The tenant's active recovery keys.
fn active_keys(conn: &mut Connection, tenant: &str) -> Vec<String> {
    conn.query(
        "select public_key from tenant_recovery_keys where tenant_id = $1::uuid and status = 'active'",
        &[Some(tenant)],
    )
    .unwrap()
    .rows
    .into_iter()
    .map(|r| r[0].clone().unwrap())
    .collect()
}

/// `POST /v1/recovery-keys/challenges` with a target key, for `rotate` and `enroll`.
fn rk_target_challenge(
    port: u16,
    tenant: &str,
    action: &str,
    owner: &RecoveryKey,
    target: &str,
) -> (u16, serde_json::Value) {
    let body = serde_json::json!({
        "tenant_id": tenant,
        "action": action,
        "public_key": owner.public(),
        "target_public_key": target,
    })
    .to_string();
    let (status, body) = http(port, "POST", "/v1/recovery-keys/challenges", None, &body);
    (status, json_of(&body))
}

/// `POST /v1/recovery-keys` with the owner's signature over `doc`.
fn rk_submit(port: u16, owner: &RecoveryKey, doc: &serde_json::Value) -> (u16, serde_json::Value) {
    let body = serde_json::json!({
        "challenge_id": doc["challenge_id"],
        "public_key": owner.public(),
        "signature": owner.sign(doc["message"].as_str().unwrap()),
    })
    .to_string();
    let (status, body) = http(port, "POST", "/v1/recovery-keys", None, &body);
    (status, json_of(&body))
}

/// PLAT-N-2: rotation is one transaction. A fault after each of its statements (the tenant lock, the supersede of
/// the old key, and the insert of the new one, at commit) leaves the tenant exactly one active key: the old one.
/// Each fault is a trigger that raises, as a dropped connection or a statement timeout would fail the statement.
///
/// Defeat run, a temporary code change and never a hook: run the statements of `complete_recovery_key_rotate` on
/// the bare connection instead of `c.transaction`, and the fault after the supersede leaves the tenant no active key.
#[test]
fn a_fault_after_any_rotation_statement_leaves_one_active_key() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_rotation_fault";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let mut conn = db(&pg, db_name);
    let (address, _) = browser_pairing(port);
    let claimed = common::recovery::claim(&format!("http://127.0.0.1:{port}"), &address);
    let tenant = tenant_of(&mut conn, &claimed.agent_id);
    let owner = claimed.recovery;
    conn.batch_execute(
        "create function rotation_fault() returns trigger language plpgsql as $$
         begin raise exception 'injected rotation fault'; end $$",
    )
    .unwrap();
    let faults = [
        (
            "after the tenant lock",
            "create trigger rotation_fault before update on tenant_recovery_keys
             for each row execute function rotation_fault()",
        ),
        (
            "after the supersede",
            "create trigger rotation_fault before insert on tenant_recovery_keys
             for each row execute function rotation_fault()",
        ),
        (
            "after the insert, at commit",
            "create constraint trigger rotation_fault after insert on tenant_recovery_keys
             deferrable initially deferred for each row execute function rotation_fault()",
        ),
    ];
    for (step, trigger) in faults {
        conn.batch_execute(trigger).unwrap();
        let next = RecoveryKey::new();
        let (status, doc) = rk_target_challenge(port, &tenant, "rotate", &owner, &next.public());
        assert_eq!(status, 201, "{step}: {doc}");
        let (status, body) = rk_submit(port, &owner, &doc);
        assert_ne!(
            status, 200,
            "{step}: the fault did not fail the rotation: {body}"
        );
        conn.batch_execute("drop trigger rotation_fault on tenant_recovery_keys")
            .unwrap();
        let bad = tenants_without_exactly_one_active_key(&mut conn);
        assert!(bad.is_empty(), "a fault {step}: {bad:?}");
        assert_eq!(
            active_keys(&mut conn, &tenant),
            vec![owner.public()],
            "a fault {step} changed the active key"
        );
    }
    // With no fault, the same key rotates.
    let next = RecoveryKey::new();
    let (status, doc) = rk_target_challenge(port, &tenant, "rotate", &owner, &next.public());
    assert_eq!(status, 201, "{doc}");
    let (status, body) = rk_submit(port, &owner, &doc);
    assert_eq!(status, 200, "{body}");
    assert_eq!(active_keys(&mut conn, &tenant), vec![next.public()]);
    assert!(tenants_without_exactly_one_active_key(&mut conn).is_empty());
}

/// A rotation's audit row is written in the rotation transaction. With the audit store down the rotation is
/// refused and the old key stays the only active key. Defeat run: writing the audit after the commit (the old
/// `let _ = log.record_with_detail`) answers 200 and leaves the new key active, so this test failed.
#[test]
fn an_audit_write_failure_refuses_the_rotation() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_rotation_audit_down";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let mut conn = db(&pg, db_name);
    let (address, _) = browser_pairing(port);
    let claimed = common::recovery::claim(&format!("http://127.0.0.1:{port}"), &address);
    let tenant = tenant_of(&mut conn, &claimed.agent_id);
    let owner = claimed.recovery;
    let next = RecoveryKey::new();
    let (status, doc) = rk_target_challenge(port, &tenant, "rotate", &owner, &next.public());
    assert_eq!(status, 201, "{doc}");
    conn.batch_execute(
        "create function refuse_audit() returns trigger language plpgsql as $$
         begin raise exception 'audit store down'; end $$;
         create trigger refuse_audit before insert on audit_log
         for each row execute function refuse_audit()",
    )
    .unwrap();
    let (status, body) = rk_submit(port, &owner, &doc);
    assert_ne!(status, 200, "{body}");
    assert_eq!(active_keys(&mut conn, &tenant), vec![owner.public()]);
    assert!(tenants_without_exactly_one_active_key(&mut conn).is_empty());
    // With the audit store back, the same rotation lands and its row is there.
    conn.batch_execute("drop trigger refuse_audit on audit_log")
        .unwrap();
    let (status, doc) = rk_target_challenge(port, &tenant, "rotate", &owner, &next.public());
    assert_eq!(status, 201, "{doc}");
    let (status, body) = rk_submit(port, &owner, &doc);
    assert_eq!(status, 200, "{body}");
    assert_eq!(active_keys(&mut conn, &tenant), vec![next.public()]);
    assert_eq!(
        count(
            &mut conn,
            "select count(*)::text from audit_log where action = 'recovery_key.rotate' and result = 'allowed'"
        ),
        1
    );
}

/// PLAT-N-9: a rotation target that is an agent's key is refused inside the rotation transaction, after the owner's
/// proof, whether it was an agent's key at the challenge or became one after it. The open challenge route answers an
/// agent's key as it answers any other (`platform-onboarding-rate-limit-and-purge`). The old key stays active.
#[test]
fn rotating_to_an_enrolled_agent_key_is_refused() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_rotation_agent_key";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let mut conn = db(&pg, db_name);
    let (address, _) = browser_pairing(port);
    let claimed = common::recovery::claim(&format!("http://127.0.0.1:{port}"), &address);
    let tenant = tenant_of(&mut conn, &claimed.agent_id);
    let owner = claimed.recovery;

    // The tenant's own agent key is refused as the target, at the submission.
    let (status, doc) =
        rk_target_challenge(port, &tenant, "rotate", &owner, &claimed.agent.public());
    assert_eq!(status, 201, "{doc}");
    let (status, body) = rk_submit(port, &owner, &doc);
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_target_public_key")),
        "{body}"
    );
    assert_eq!(active_keys(&mut conn, &tenant), vec![owner.public()]);

    // A key that becomes an agent's after the challenge was issued is refused at submission.
    let x = RecoveryKey::new();
    let (status, doc) = rk_target_challenge(port, &tenant, "rotate", &owner, &x.public());
    assert_eq!(status, 201, "{doc}");
    let (other, _) = browser_pairing(port);
    let other_rk = RecoveryKey::new();
    let (status, c) = claim_challenge(port, &other, &x, &other_rk.public());
    assert_eq!(status, 201, "{c}");
    let (status, body) = claim_submit(port, &c, &x, Some(other_rk.proof(&c)));
    assert_eq!(status, 201, "x is an agent now: {body}");
    let (status, body) = rk_submit(port, &owner, &doc);
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_target_public_key")),
        "{body}"
    );
    assert_eq!(active_keys(&mut conn, &tenant), vec![owner.public()]);
    assert!(tenants_without_exactly_one_active_key(&mut conn).is_empty());
}

/// PLAT-N-9: enrollment checks the owner key in the transaction that inserts the agent. A rotation that commits
/// after the route's first check, while the proofs are verified, wins: the enrollment answers `401 key_superseded`
/// and adds no agent. The rotation is injected by a trigger on the consumption of the new agent's challenge, the
/// last write before the insert.
///
/// Defeat run, a temporary code change: drop the owner-key recheck from `complete_enrollment`, and the enrollment
/// answers 201.
#[test]
fn an_enrollment_approved_by_a_key_rotated_away_meanwhile_is_refused() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_enroll_recheck";
    let api = start_api(&pg, db_name);
    let port = api.port;
    let mut conn = db(&pg, db_name);
    let (address, _) = browser_pairing(port);
    let claimed = common::recovery::claim(&format!("http://127.0.0.1:{port}"), &address);
    let tenant = tenant_of(&mut conn, &claimed.agent_id);
    let owner = claimed.recovery;

    let y = RecoveryKey::new();
    let (status, approval) = rk_target_challenge(port, &tenant, "enroll", &owner, &y.public());
    assert_eq!(status, 201, "{approval}");
    let (address_y, _) = browser_pairing(port);
    let body = serde_json::json!({
        "tenant_id": tenant, "pairing_address": address_y, "public_key": y.public(),
    })
    .to_string();
    let (status, c) = http(
        port,
        "POST",
        "/v1/agent-enrollments/challenges",
        None,
        &body,
    );
    assert_eq!(status, 201, "{c}");
    let c = json_of(&c);

    let rotated = RecoveryKey::new();
    conn.batch_execute(&format!(
        "create function rotate_meanwhile() returns trigger language plpgsql as $$
         begin
           update tenant_recovery_keys set status = 'superseded', revoked_at = now()
             where tenant_id = '{tenant}'::uuid and status = 'active';
           insert into tenant_recovery_keys (tenant_id, public_key, status, activated_at)
             values ('{tenant}'::uuid, '{}', 'active', now());
           return new;
         end $$;
         create trigger rotate_meanwhile after update on auth_challenges for each row
           when (new.id = '{}'::uuid and old.consumed_at is null)
           execute function rotate_meanwhile();",
        rotated.public(),
        c["challenge_id"].as_str().unwrap(),
    ))
    .unwrap();
    let submission = serde_json::json!({
        "tenant_id": tenant,
        "owner_proof": {
            "challenge_id": approval["challenge_id"],
            "public_key": owner.public(),
            "signature": owner.sign(approval["message"].as_str().unwrap()),
        },
        "agent_proof": {
            "id": c["challenge_id"],
            "public_key": y.public(),
            "signature": y.sign(c["message"].as_str().unwrap()),
        },
    })
    .to_string();
    let (status, body) = http(port, "POST", "/v1/agent-enrollments", None, &submission);
    assert_eq!(
        (status, json_of(&body)["error"].as_str()),
        (401, Some("key_superseded")),
        "an approval by a rotated-away key enrolled an agent: {body}"
    );
    assert_eq!(active_keys(&mut conn, &tenant), vec![rotated.public()]);
    assert_eq!(
        count(
            &mut conn,
            &format!("select count(*)::text from agents where tenant_id = '{tenant}'::uuid")
        ),
        1
    );
    assert!(tenants_without_exactly_one_active_key(&mut conn).is_empty());
}

#[test]
fn owner_recovery_key_rotation_refused_revocation_and_records() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_lifecycle";
    let api = start_api(&pg, db_name);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let state = home.0.join("sf").join("session.json");
    let key_dir = Dir::new("keys");
    let rk1_file = key_dir.0.join("recovery1.key");
    let rk2_file = key_dir.0.join("recovery2.key");

    // The first claim binds key 1, generated by `sf pair` itself.
    let (_, url) = browser_pairing(api.port);
    let out = sf(
        &["pair", &url, "--recovery-key", rk1_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "pair: {}", stderr(&out));
    assert!(
        stdout(&out).contains("(new, fingerprint"),
        "{}",
        stdout(&out)
    );
    let mode = std::fs::metadata(&rk1_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let me = whoami(&ccsd.socket, &state);
    assert_eq!(me["recovery_ready"], true);
    let fp1 = me["recovery_key_fingerprint"].as_str().unwrap().to_string();
    let tenant_id = me["tenant_id"].as_str().unwrap().to_string();

    let out = sf(
        &["recovery-key", "prove", "--key", rk1_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "prove: {}", stderr(&out));
    assert!(stdout(&out).contains("ownership proved"));

    // Safe rotation to key 2.
    let out = sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            rk2_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success());
    assert_no_private_key(&stdout(&out));
    let out = sf(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            rk1_file.to_str().unwrap(),
            "--new-key",
            rk2_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "rotate: {}", stderr(&out));
    assert!(stdout(&out).contains("recovery key rotated"));
    // `sf recovery-key status` reads `GET /v1/me` with the agent's session: there is no open status route.
    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["recovery_ready"], true);
    assert_eq!(st["status"], "active");
    let fp2 = st["active_key_fingerprint"].as_str().unwrap().to_string();
    assert_ne!(fp1, fp2);
    let out = sf(
        &["recovery-key", "prove", "--key", rk2_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "prove with key 2: {}", stderr(&out));

    // A superseded key is refused.
    let out = sf(
        &["recovery-key", "prove", "--key", rk1_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(!out.status.success(), "superseded key was accepted!");
    assert!(stderr(&out).contains("key_mismatch"), "{}", stderr(&out));

    // An ordinary agent session cannot substitute a key: rotation needs the active key's proof.
    let fake_file = key_dir.0.join("fake.key");
    assert!(sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            fake_file.to_str().unwrap()
        ],
        &ccsd.socket,
        &state
    )
    .status
    .success());
    let out = sf(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            fake_file.to_str().unwrap(),
            "--new-key",
            rk1_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(!out.status.success(), "a foreign key rotated ownership!");
    assert!(stderr(&out).contains("key_mismatch"), "{}", stderr(&out));

    // Revocation is gone: the CLI refuses it, the route does not know it, and a revoke challenge issued before
    // it was removed is refused at submission. The tenant keeps exactly one active key.
    let out = sf(
        &[
            "recovery-key",
            "revoke",
            "--key",
            rk2_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("rotate"), "{}", stderr(&out));
    use p256::pkcs8::DecodePrivateKey;
    let owner2 = RecoveryKey(
        p256::ecdsa::SigningKey::from_pkcs8_pem(&std::fs::read_to_string(&rk2_file).unwrap())
            .unwrap(),
    );
    let (status, body) = rk_challenge(
        api.port,
        Some(&token_of(&state)),
        &tenant_id,
        "revoke",
        &owner2.public(),
    );
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("unknown_action")),
        "{body}"
    );
    let (status, doc) = rk_challenge(api.port, None, &tenant_id, "prove", &owner2.public());
    assert_eq!(status, 201, "{doc}");
    // A challenge row left with an action the code no longer knows is never honoured.
    let mut conn = db(&pg, db_name);
    conn.batch_execute(&format!(
        "update recovery_key_challenges set action = 'revoke' where challenge_id = '{}'",
        doc["challenge_id"].as_str().unwrap()
    ))
    .unwrap();
    let stale = serde_json::json!({
        "challenge_id": doc["challenge_id"],
        "public_key": owner2.public(),
        "signature": owner2.sign(doc["message"].as_str().unwrap()),
    })
    .to_string();
    let (status, body) = http(api.port, "POST", "/v1/recovery-keys", None, &stale);
    assert_eq!(status, 400, "{body}");
    // `sf recovery-key status` reads `GET /v1/me` with the agent's session: there is no open status route.
    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["recovery_ready"], true);
    assert_eq!(st["status"], "active");
    assert_eq!(st["active_key_fingerprint"], fp2.as_str());
    let (status, _) = rk_challenge(
        api.port,
        Some(&token_of(&state)),
        &tenant_id,
        "provision",
        &RecoveryKey::new().public(),
    );
    assert_eq!(status, 400);

    // The emitted records hold no plaintext secret.
    let audit_rows = conn
        .query(
            "select action, actor_id, resource_id, result, coalesce(detail::text, '') from audit_log where action like 'recovery_key.%' order by id",
            &[],
        )
        .unwrap();
    let actions: Vec<_> = audit_rows
        .rows
        .iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect();
    assert_eq!(
        actions.first().map(String::as_str),
        Some("recovery_key.claim"),
        "{actions:?}"
    );
    for row in audit_rows.rows {
        assert_eq!(row[2].as_deref().unwrap_or(""), tenant_id);
        for cell in row.iter().flatten() {
            assert_no_private_key(cell);
        }
    }
    let rk_rows = conn
        .query(
            "select public_key, status from tenant_recovery_keys where tenant_id = $1::uuid order by created_at",
            &[Some(&tenant_id)],
        )
        .unwrap();
    let statuses: Vec<_> = rk_rows
        .rows
        .iter()
        .map(|r| r[1].clone().unwrap_or_default())
        .collect();
    assert_eq!(statuses, ["superseded", "active"]);
    for row in rk_rows.rows {
        assert_no_private_key(row[0].as_deref().unwrap_or(""));
    }
}

#[test]
fn wrong_tenant_and_replayed_recovery_challenges() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_edge_cases";
    let api = start_api(&pg, db_name);
    let ccsd = Ccsd::start();
    let home1 = Dir::new("home1");
    let state1 = home1.0.join("sf").join("session.json");
    let home2 = Dir::new("home2");
    let state2 = home2.0.join("sf").join("session.json");

    let (_, url1) = browser_pairing(api.port);
    let (_, url2) = browser_pairing(api.port);
    assert!(sf(&["pair", &url1], &ccsd.socket, &state1).status.success());
    assert!(sf(&["pair", &url2], &ccsd.socket, &state2).status.success());
    let tenant2 = whoami(&ccsd.socket, &state2)["tenant_id"]
        .as_str()
        .unwrap()
        .to_string();
    let key1 = state1.with_extension("recovery-key.pem");
    let key2 = state2.with_extension("recovery-key.pem");

    // Tenant 1's key proves nothing about tenant 2.
    let out = sf(
        &[
            "recovery-key",
            "prove",
            "--key",
            key1.to_str().unwrap(),
            "--tenant",
            &tenant2,
        ],
        &ccsd.socket,
        &state2,
    );
    assert!(!out.status.success(), "wrong tenant succeeded!");
    assert!(stderr(&out).contains("key_mismatch"), "{}", stderr(&out));

    // A replayed proof is refused with 409.
    use p256::pkcs8::DecodePrivateKey;
    let owner2 = RecoveryKey(
        p256::ecdsa::SigningKey::from_pkcs8_pem(&std::fs::read_to_string(&key2).unwrap()).unwrap(),
    );
    let (status, doc) = rk_challenge(api.port, None, &tenant2, "prove", &owner2.public());
    assert_eq!(status, 201, "{doc}");
    let submit_body = serde_json::json!({
        "challenge_id": doc["challenge_id"],
        "public_key": owner2.public(),
        "signature": owner2.sign(doc["message"].as_str().unwrap()),
    })
    .to_string();
    let (status, first) = http(api.port, "POST", "/v1/recovery-keys", None, &submit_body);
    assert_eq!(status, 200, "{first}");
    let (status, replay) = http(api.port, "POST", "/v1/recovery-keys", None, &submit_body);
    assert_eq!(
        status, 409,
        "replayed submission did not fail with 409: {replay}"
    );
    assert!(replay.contains("challenge_already_used"), "{replay}");

    // A `provision` challenge issued before provisioning was removed is refused at submission too. The stale row
    // is made by rewriting a fresh challenge's recorded action, as an old deployment would have left it.
    let (status, doc) = rk_challenge(api.port, None, &tenant2, "prove", &owner2.public());
    assert_eq!(status, 201, "{doc}");
    let mut conn = db(&pg, db_name);
    conn.batch_execute(&format!(
        "update recovery_key_challenges set action = 'provision' where challenge_id = '{}'",
        doc["challenge_id"].as_str().unwrap()
    ))
    .unwrap();
    let before = identity_rows(&mut conn);
    let stale = serde_json::json!({
        "challenge_id": doc["challenge_id"],
        "public_key": owner2.public(),
        "signature": owner2.sign(doc["message"].as_str().unwrap()),
    })
    .to_string();
    let (status, body) = http(api.port, "POST", "/v1/recovery-keys", None, &stale);
    assert_eq!(status, 400, "{body}");
    assert_eq!(json_of(&body)["error"], "invalid_proof");
    assert_eq!(identity_rows(&mut conn), before);
}
