//! Claim and session proof of possession, end to end: real Postgres, a real `credd` holding the agent key
//! through `melt-cred`, and the real Platform binary. `credd` is built with cargo and run as a process, so
//! Platform links no CCSD crate.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_cred::ccsd::{CcsdClient, KeyInfo, SIGN_DOMAIN};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const ORIGIN: &str = "https://app.superfield.test";

// ---- Postgres and the Platform binary ----

fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(Duration::from_secs(30)),
    }
}

fn platform(pg: Option<(&TestPg, &str)>, dir: &PathBuf, port: u16) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
        .env("PLATFORM_DATA_DIR", dir)
        .env("PLATFORM_PUBLIC_ORIGIN", ORIGIN)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some((pg, db)) = pg {
        cmd.env("PLATFORM_DB_HOST", pg.host)
            .env("PLATFORM_DB_PORT", pg.port.to_string())
            .env("PLATFORM_DB_USER", USER)
            .env("PLATFORM_DB_PASSWORD", &pg.password)
            .env("PLATFORM_DB_NAME", db);
    }
    cmd
}

struct Api {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_api(pg: Option<(&TestPg, &str)>, tag: &str) -> Api {
    let dir = std::env::temp_dir().join(format!("platform-claims-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if let Some((pg, db)) = pg {
        let mut admin = Connection::connect(&opts(pg, DATABASE)).unwrap();
        admin
            .batch_execute(&format!("create database {db}"))
            .unwrap();
        let mut seed = platform(Some((pg, db)), &dir, 0);
        let out = seed.arg("seed").output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let child = platform(pg, &dir, port).spawn().unwrap();
    let api = Api { child, port, dir };
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return api;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("API did not start");
}

// ---- credd, built with cargo ----

fn credd_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "credd-core",
                "--bin",
                "credd",
                "--message-format=json",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for credd");
        assert!(out.status.success(), "cargo build -p credd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/credd"))
                .expect("cargo reported no credd executable"),
        )
    })
}

struct Credd {
    child: Child,
    socket: PathBuf,
    _dir: tempfile_dir::Dir,
}

mod tempfile_dir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

impl Credd {
    fn start() -> Credd {
        let dir = std::env::temp_dir().join(format!(
            "platform-claims-credd-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("credd.sock");
        let uid = std::fs::metadata(&dir).unwrap().uid();
        let mut child = Command::new(credd_bin())
            .arg("--socket")
            .arg(&socket)
            .arg("--allow-uid")
            .arg(uid.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("credd exited: {status}");
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        Credd {
            child,
            socket,
            _dir: tempfile_dir::Dir(dir),
        }
    }

    fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, Duration::from_secs(10)).unwrap()
    }
}

impl Drop for Credd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- HTTP ----

struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &serde_json::Value,
) -> Reply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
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
    Reply { status, body }
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The browser's part: register a fresh installation key and return the address.
fn pair(port: u16) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let r = http(
        port,
        "POST",
        "/v1/pairings",
        None,
        &serde_json::json!({ "public_key": b64(&raw) }),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["address"].as_str().unwrap().to_string()
}

fn challenge(port: u16, address: &str, key: &KeyInfo) -> Reply {
    http(
        port,
        "POST",
        "/v1/claims/challenges",
        None,
        &serde_json::json!({ "pairing_address": address, "public_key": b64(&key.public_key) }),
    )
}

/// Ask CCSD to sign a challenge message the server sent.
fn sign(ccsd: &mut CcsdClient, key: &KeyInfo, message_b64: &str) -> String {
    let message = URL_SAFE_NO_PAD.decode(message_b64).unwrap();
    b64(&ccsd.sign(&key.key_id, &message).unwrap())
}

fn submit(port: u16, id: &str, key: &KeyInfo, sig: &str) -> Reply {
    http(
        port,
        "POST",
        "/v1/claims",
        None,
        &serde_json::json!({ "claim_id": id, "public_key": b64(&key.public_key), "signature": sig }),
    )
}

#[test]
fn an_agent_claims_with_a_ccsd_key_and_authenticates_again_later() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(Some((&pg, "claims_flow")), "flow");
    let credd = Credd::start();
    let mut ccsd = credd.client();
    let key = ccsd.create_key().unwrap();
    let address = pair(api.port);

    // The per-pairing document says claims are live and names the signature domain.
    let doc = http(
        api.port,
        "GET",
        &format!("/{address}"),
        None,
        &serde_json::Value::Null,
    )
    .json();
    assert_eq!(doc["claim"]["available"], true);
    assert_eq!(doc["signature"]["domain"], b64(SIGN_DOMAIN).as_str());

    let c = challenge(api.port, &address, &key);
    assert_eq!(c.status, 201, "{}", c.body);
    let c = c.json();
    assert_eq!(c["signature"]["domain"], b64(SIGN_DOMAIN).as_str());
    let message = URL_SAFE_NO_PAD
        .decode(c["message"].as_str().unwrap())
        .unwrap();
    // The challenge binds the origin, the protocol version, and the pairing address.
    let text = String::from_utf8_lossy(&message);
    assert!(
        text.contains(ORIGIN) && text.contains(&address) && text.contains("protocol=1"),
        "{text}"
    );

    let id = c["claim_id"].as_str().unwrap();
    let sig = sign(&mut ccsd, &key, c["message"].as_str().unwrap());
    let claimed = submit(api.port, id, &key, &sig);
    assert_eq!(claimed.status, 201, "{}", claimed.body);
    let claimed = claimed.json();
    let agent = claimed["principal"]["agent_id"]
        .as_str()
        .unwrap()
        .to_string();
    let token = claimed["session"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        claimed["session"]["scopes"],
        serde_json::json!(["agent:self"])
    );

    // The principal record.
    let me = http(
        api.port,
        "GET",
        "/v1/me",
        Some(&token),
        &serde_json::Value::Null,
    );
    assert_eq!(me.status, 200, "{}", me.body);
    let me = me.json();
    assert_eq!(me["agent_id"], agent.as_str());
    assert_eq!(me["pairing_address"], address.as_str());
    assert_eq!(me["public_key"], b64(&key.public_key).as_str());

    // A replay names the principal and issues nothing.
    let replay = submit(api.port, id, &key, &sig);
    assert_eq!(replay.status, 409);
    assert_eq!(replay.json()["error"], "claim_already_completed");
    assert_eq!(replay.json()["agent_id"], agent.as_str());
    assert!(!replay.body.contains("token"));

    // The address is spent: another key cannot even get a challenge for it.
    let other = ccsd.create_key().unwrap();
    let late = challenge(api.port, &address, &other);
    assert_eq!(late.status, 409);
    assert_eq!(late.json()["error"], "pairing_address_claimed");

    // Later, the agent proves possession again and gets a new session.
    let s = http(
        api.port,
        "POST",
        "/v1/sessions/challenges",
        None,
        &serde_json::json!({ "public_key": b64(&key.public_key) }),
    );
    assert_eq!(s.status, 201, "{}", s.body);
    let s = s.json();
    let sig = sign(&mut ccsd, &key, s["message"].as_str().unwrap());
    let body = serde_json::json!({
        "challenge_id": s["challenge_id"], "public_key": b64(&key.public_key), "signature": sig,
    });
    let session = http(api.port, "POST", "/v1/sessions", None, &body);
    assert_eq!(session.status, 201, "{}", session.body);
    let later = session.json()["session"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        http(
            api.port,
            "GET",
            "/v1/me",
            Some(&later),
            &serde_json::Value::Null
        )
        .json()["agent_id"],
        agent.as_str()
    );
    // A session challenge is single use too.
    assert_eq!(
        http(api.port, "POST", "/v1/sessions", None, &body).status,
        401
    );
    // A key that never claimed gets no session challenge.
    let stranger = http(
        api.port,
        "POST",
        "/v1/sessions/challenges",
        None,
        &serde_json::json!({ "public_key": b64(&other.public_key) }),
    );
    assert_eq!(stranger.status, 404);

    // An agent session reads only itself: it cannot create repositories.
    let repos = http(
        api.port,
        "POST",
        "/v1/repos",
        Some(&token),
        &serde_json::json!({ "owner": "acme", "name": "x" }),
    );
    assert_eq!(repos.status, 403);
}

#[test]
fn conflicting_keys_bad_proofs_and_expired_addresses_are_refused() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(Some((&pg, "claims_refuse")), "refuse");
    let credd = Credd::start();
    let mut ccsd = credd.client();
    let (a, b) = (ccsd.create_key().unwrap(), ccsd.create_key().unwrap());
    let address = pair(api.port);

    // Two keys race for one address. Both get challenges; the first valid claim wins.
    let ca = challenge(api.port, &address, &a).json();
    let cb = challenge(api.port, &address, &b).json();
    let sig_b = sign(&mut ccsd, &b, cb["message"].as_str().unwrap());

    // Answering B's challenge while naming key A is a mismatch, and does not spend the challenge.
    let mismatch = submit(api.port, cb["claim_id"].as_str().unwrap(), &a, &sig_b);
    assert_eq!(mismatch.status, 401);
    // A signature over the wrong message fails.
    let wrong = sign(&mut ccsd, &a, &b64(b"not the challenge"));
    assert_eq!(
        submit(api.port, ca["claim_id"].as_str().unwrap(), &a, &wrong).status,
        401
    );

    let sig_a = sign(&mut ccsd, &a, ca["message"].as_str().unwrap());
    assert_eq!(
        submit(api.port, ca["claim_id"].as_str().unwrap(), &a, &sig_a).status,
        201
    );
    let lost = submit(api.port, cb["claim_id"].as_str().unwrap(), &b, &sig_b);
    assert_eq!(lost.status, 409);
    assert_eq!(lost.json()["error"], "conflicting_key");

    // Unknown and expired addresses.
    let unknown = "A".repeat(43);
    assert_eq!(challenge(api.port, &unknown, &b).status, 404);
    let stale = pair(api.port);
    Connection::connect(&opts(&pg, "claims_refuse"))
        .unwrap()
        .batch_execute(&format!(
            "update pairings set expires_at = 1 where address = '{stale}'"
        ))
        .unwrap();
    let gone = challenge(api.port, &stale, &b);
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["error"], "pairing_address_expired");

    // A bootstrap-minted token has no agent:self scope.
    let minted = http(
        api.port,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        &serde_json::json!({ "sub": "ops", "scopes": ["git:read"] }),
    )
    .json();
    let ops = minted["token"].as_str().unwrap();
    assert_eq!(
        http(
            api.port,
            "GET",
            "/v1/me",
            Some(ops),
            &serde_json::Value::Null
        )
        .status,
        403
    );
}

#[test]
fn without_a_database_claims_are_unavailable_and_say_so() {
    let api = start_api(None, "nodb");
    let credd = Credd::start();
    let key = credd.client().create_key().unwrap();
    let address = pair(api.port);
    let doc = http(
        api.port,
        "GET",
        &format!("/{address}"),
        None,
        &serde_json::Value::Null,
    )
    .json();
    assert_eq!(doc["claim"]["available"], false);
    let c = challenge(api.port, &address, &key);
    assert_eq!(c.status, 503);
    assert_eq!(c.json()["error"], "claims_unavailable");
}
