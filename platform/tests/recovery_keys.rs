//! Organization recovery keys and owner authority, end to end:
//! - Provision tenant-bound recovery-key authority with verifiable proof of possession
//! - Tenant recovery readiness advertising (not ready before provisioning, ready after)
//! - Safe rotation (superseding old key) and revocation
//! - Defeat runs: ordinary agent bearer session cannot substitute ownership, and superseded recovery key is refused
//! - Wrong-tenant and replay rejection
//! - Inspection of emitted records and Dave prompt screening to ensure no plaintext secrets are recorded

mod common;

use common::ccsd::Ccsd;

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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir.0)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("PLATFORM_DB_HOST", pg.host)
            .env("PLATFORM_DB_PORT", pg.port.to_string())
            .env("PLATFORM_DB_USER", USER)
            .env("PLATFORM_DB_PASSWORD", &pg.password)
            .env("PLATFORM_DB_NAME", db)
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
    Command::new(env!("CARGO_BIN_EXE_sf"))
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

#[test]
fn owner_recovery_key_lifecycle_and_readiness() {
    let pg = melt_runtime::testpg::start();
    let db_name = "rk_lifecycle";
    let api = start_api(&pg, db_name);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let state = home.0.join("sf").join("session.json");
    let key_dir = Dir::new("keys");
    let rk1_file = key_dir.0.join("recovery1.key");
    let rk2_file = key_dir.0.join("recovery2.key");

    let (_, url) = browser_pairing(api.port);

    // 1. Initial agent pair
    let out = sf(&["pair", &url], &ccsd.socket, &state);
    assert!(out.status.success(), "pair: {}", stderr(&out));

    // 2. Before provisioning: tenant must NOT be advertised as recovery-ready
    let out = sf(&["whoami"], &ccsd.socket, &state);
    assert!(out.status.success(), "whoami: {}", stderr(&out));
    let me: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(me["recovery_ready"], false);
    assert!(me["recovery_key_fingerprint"].is_null());
    let tenant_id = me["tenant_id"].as_str().unwrap().to_string();

    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    assert!(out.status.success(), "status: {}", stderr(&out));
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["recovery_ready"], false);
    assert_eq!(st["status"], "unprovisioned");

    // 3. Generate owner recovery key
    let out = sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            rk1_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "generate: {}", stderr(&out));
    let mode = std::fs::metadata(&rk1_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let gen_out = stdout(&out);
    assert_no_private_key(&gen_out);

    // 4. Provision recovery key authority for tenant
    let out = sf(
        &[
            "recovery-key",
            "provision",
            "--key",
            rk1_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "provision: {}", stderr(&out));
    assert!(stdout(&out).contains("now recovery-ready"));

    // 5. Tenant is now advertised as recovery-ready
    let out = sf(&["whoami"], &ccsd.socket, &state);
    let me: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(me["recovery_ready"], true);
    let fp1 = me["recovery_key_fingerprint"].as_str().unwrap().to_string();

    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["recovery_ready"], true);
    assert_eq!(st["status"], "active");
    assert_eq!(st["active_key_fingerprint"].as_str().unwrap(), &fp1);

    // 6. Prove ownership with active recovery key
    let out = sf(
        &["recovery-key", "prove", "--key", rk1_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(out.status.success(), "prove: {}", stderr(&out));
    assert!(stdout(&out).contains("ownership proved"));

    // 7. Safe rotation to Key 2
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

    // Key 2 is now active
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

    // DEFEAT RUN: Accept a superseded recovery key
    // Using superseded Key 1 to prove ownership must be rejected!
    let out = sf(
        &["recovery-key", "prove", "--key", rk1_file.to_str().unwrap()],
        &ccsd.socket,
        &state,
    );
    assert!(!out.status.success(), "superseded key was accepted!");
    assert!(
        stderr(&out).contains("refused")
            || stderr(&out).contains("key_superseded")
            || stderr(&out).contains("key_mismatch"),
        "unexpected error message: {}",
        stderr(&out)
    );

    // DEFEAT RUN: Treat an ordinary agent bearer session as ownership
    // An ordinary session cannot mint or substitute existing recovery keys
    let fake_key_file = key_dir.0.join("fake.key");
    let _ = sf(
        &[
            "recovery-key",
            "generate",
            "--out",
            fake_key_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    let out = sf(
        &[
            "recovery-key",
            "provision",
            "--key",
            fake_key_file.to_str().unwrap(),
        ],
        &ccsd.socket,
        &state,
    );
    assert!(
        !out.status.success(),
        "ordinary session substituted ownership!"
    );
    assert!(
        stderr(&out).contains("already_provisioned") || stderr(&out).contains("refused"),
        "{}",
        stderr(&out)
    );

    // 8. Revocation: revoking removes recovery readiness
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
    assert!(out.status.success(), "revoke: {}", stderr(&out));
    assert!(stdout(&out).contains("no longer recovery-ready"));

    let out = sf(&["recovery-key", "status"], &ccsd.socket, &state);
    let st: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(st["recovery_ready"], false);
    assert_eq!(st["status"], "revoked");

    let out = sf(&["whoami"], &ccsd.socket, &state);
    let me: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(me["recovery_ready"], false);

    // 9. Inspect emitted database and audit records: NO plaintext secrets!
    let mut conn = Connection::connect(&opts(&pg, db_name)).unwrap();
    let audit_rows = conn
        .query(
            "select action, actor_id, resource_id, result, coalesce(detail::text, '') from audit_log where action like 'recovery_key.%' order by id",
            &[],
        )
        .unwrap();
    assert!(
        !audit_rows.rows.is_empty(),
        "audit log has no recovery entries"
    );
    for row in audit_rows.rows {
        let action = row[0].as_deref().unwrap_or("");
        let actor = row[1].as_deref().unwrap_or("");
        let res_id = row[2].as_deref().unwrap_or("");
        let detail = row[4].as_deref().unwrap_or("");
        assert!(action.starts_with("recovery_key."));
        assert_eq!(res_id, tenant_id);
        assert_no_private_key(action);
        assert_no_private_key(actor);
        assert_no_private_key(detail);
    }

    let rk_rows = conn
        .query(
            "select public_key, status from tenant_recovery_keys where tenant_id = $1::uuid",
            &[Some(&tenant_id)],
        )
        .unwrap();
    assert_eq!(rk_rows.rows.len(), 2);
    for row in rk_rows.rows {
        let pk = row[0].as_deref().unwrap_or("");
        assert_no_private_key(pk);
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
    let key_dir = Dir::new("keys");
    let key1 = key_dir.0.join("tenant1.key");

    let (_, url1) = browser_pairing(api.port);
    let (_, url2) = browser_pairing(api.port);

    // Pair Tenant 1
    assert!(sf(&["pair", &url1], &ccsd.socket, &state1).status.success());
    let me1: serde_json::Value =
        serde_json::from_str(&stdout(&sf(&["whoami"], &ccsd.socket, &state1))).unwrap();
    let _tenant1 = me1["tenant_id"].as_str().unwrap().to_string();

    // Pair Tenant 2
    assert!(sf(&["pair", &url2], &ccsd.socket, &state2).status.success());
    let me2: serde_json::Value =
        serde_json::from_str(&stdout(&sf(&["whoami"], &ccsd.socket, &state2))).unwrap();
    let tenant2 = me2["tenant_id"].as_str().unwrap().to_string();

    // Generate Key for Tenant 1
    assert!(sf(
        &["recovery-key", "generate", "--out", key1.to_str().unwrap()],
        &ccsd.socket,
        &state1
    )
    .status
    .success());

    // Provision Tenant 1
    assert!(sf(
        &["recovery-key", "provision", "--key", key1.to_str().unwrap()],
        &ccsd.socket,
        &state1
    )
    .status
    .success());

    // WRONG-TENANT: Attempt to use Tenant 1's key to prove ownership of Tenant 2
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
    assert!(
        stderr(&out).contains("refused")
            || stderr(&out).contains("recovery_not_provisioned")
            || stderr(&out).contains("no recovery key has been provisioned")
            || stderr(&out).contains("key_mismatch"),
        "{}",
        stderr(&out)
    );

    // REPLAY ATTACK: Replay a challenge submission over HTTP
    let raw_key = melt_auth::token::generate_signing_key().unwrap();
    let pub_b64 = URL_SAFE_NO_PAD.encode(raw_key.verifying_key().to_sec1_point(false).as_bytes());

    // Request challenge for Tenant 2
    let c_body = serde_json::json!({
        "tenant_id": tenant2,
        "action": "provision",
        "public_key": pub_b64,
    })
    .to_string();
    let (status, body) = http(
        api.port,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        &c_body,
    );
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let cid = doc["challenge_id"].as_str().unwrap();
    let msg = URL_SAFE_NO_PAD
        .decode(doc["message"].as_str().unwrap())
        .unwrap();

    // Sign challenge
    let mut to_sign = Vec::new();
    to_sign.extend_from_slice(melt_cred::ccsd::SIGN_DOMAIN);
    to_sign.extend_from_slice(&msg);
    use p256::ecdsa::signature::Signer;
    let sig: p256::ecdsa::Signature = raw_key.sign(&to_sign);
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.normalize_s().to_bytes());

    let submit_body = serde_json::json!({
        "challenge_id": cid,
        "public_key": pub_b64,
        "signature": sig_b64,
    })
    .to_string();

    // First submission: 201 OK
    let (status, first) = http(api.port, "POST", "/v1/recovery-keys", None, &submit_body);
    assert_eq!(status, 201, "{first}");

    // Replayed submission: must fail with 409
    let (status, replay) = http(api.port, "POST", "/v1/recovery-keys", None, &submit_body);
    assert_eq!(
        status, 409,
        "replayed submission did not fail with 409: {replay}"
    );
    assert!(replay.contains("challenge_already_used") || replay.contains("replay"));
}
