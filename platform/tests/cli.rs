//! The `sf` CLI, end to end: real Postgres, the real Platform binary on a loopback origin, a real `ccsd`
//! built with cargo, and the real `sf` binary. A browser pairing is registered the way the bootstrap page
//! does it, then `sf pair` claims it through CCSD and `sf whoami` reads the principal.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_cred::ccsd::CcsdClient;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-cli-{tag}-{}-{}",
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

struct Api {
    child: Child,
    port: u16,
    _dir: Dir,
}

impl Api {
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: Option<(&TestPg, &str)>) -> Api {
    let dir = Dir::new("api");
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let platform = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
            .env("PLATFORM_DATA_DIR", &dir.0)
            .env("PLATFORM_PUBLIC_ORIGIN", format!("http://127.0.0.1:{port}"))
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
    };
    if let Some((pg, db)) = pg {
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
    }
    let child = platform().spawn().unwrap();
    let api = Api {
        child,
        port,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return api;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("API did not start");
}

// ---- ccsd, built with cargo ----

fn ccsd_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "ccsd-core",
                "--bin",
                "ccsd",
                "--message-format=json",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd");
        assert!(out.status.success(), "cargo build -p ccsd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/ccsd"))
                .expect("cargo reported no ccsd executable"),
        )
    })
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
    _dir: Dir,
}

impl Ccsd {
    fn start() -> Ccsd {
        let dir = Dir::new("ccsd");
        let socket = dir.0.join("ccsd.sock");
        let uid = std::fs::metadata(&dir.0).unwrap().uid();
        let mut child = Command::new(ccsd_bin())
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
                panic!("ccsd exited: {status}");
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        Ccsd {
            child,
            socket,
            _dir: dir,
        }
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- HTTP, for the browser's part and the token check ----

fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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

/// The browser's part: register a fresh installation key. Returns the address and the pairing URL.
fn browser_pairing(port: u16) -> (String, String) {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(&raw) }).to_string();
    let (status, body) = http(port, "POST", "/v1/pairings", None, &body);
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    (
        doc["address"].as_str().unwrap().to_string(),
        doc["pairing_url"].as_str().unwrap().to_string(),
    )
}

// ---- The sf binary ----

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

/// A refusal exits non-zero with exactly one line that contains `want`.
fn assert_refused(o: &Output, want: &str) {
    assert!(!o.status.success(), "sf succeeded: {}", stdout(o));
    let err = stderr(o);
    assert_eq!(err.trim_end().lines().count(), 1, "not one line: {err}");
    assert!(err.contains(want), "missing {want:?} in: {err}");
}

/// Nothing shaped like private key material: no PEM, no JWK private part, no `private` field.
fn assert_no_private_key(text: &str) {
    let lower = text.to_ascii_lowercase();
    for bad in ["-----begin", "private", "\"d\":", "secret"] {
        assert!(
            !lower.contains(bad),
            "private-key-shaped {bad:?} in: {text}"
        );
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn sf_pairs_through_ccsd_and_reports_the_agent() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(Some((&pg, "cli_flow")));
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let state = home.0.join("sf").join("session.json");
    let (address, url) = browser_pairing(api.port);
    assert_eq!(url, format!("{}/{address}", api.origin()));

    let out = sf(&["pair", &url], &ccsd.socket, &state);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(mode(&state), 0o600);
    assert_eq!(mode(state.parent().unwrap()), 0o700);

    // The state file holds the session credential and the key ID, and nothing else.
    let text = std::fs::read_to_string(&state).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut keys: Vec<&str> = saved
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        ["agent_id", "expires_at", "key_id", "origin", "token"]
    );
    assert_eq!(saved["origin"], api.origin().as_str());
    let token = saved["token"].as_str().unwrap();
    let agent = saved["agent_id"].as_str().unwrap();
    assert!(stdout(&out).contains(agent));
    assert!(!stdout(&out).contains(token) && !stderr(&out).contains(token));
    assert_no_private_key(&text.replace(token, ""));
    assert_no_private_key(&stdout(&out));
    assert_no_private_key(&stderr(&out));

    // The key ID names a key CCSD holds, and the agent's public key is that key's.
    let key_id: [u8; 16] = URL_SAFE_NO_PAD
        .decode(saved["key_id"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let held = CcsdClient::connect(&ccsd.socket, Duration::from_secs(10))
        .unwrap()
        .inspect_key(&key_id)
        .unwrap();

    // The token authenticates GET /v1/me.
    let (status, body) = http(api.port, "GET", "/v1/me", Some(token), "");
    assert_eq!(status, 200, "{body}");
    let me: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(me["agent_id"], agent);
    assert_eq!(me["pairing_address"], address.as_str());
    assert_eq!(
        me["public_key"],
        URL_SAFE_NO_PAD.encode(held.public_key).as_str()
    );

    // sf whoami reports the same principal.
    let who = sf(&["whoami"], &ccsd.socket, &state);
    assert!(who.status.success(), "{}", stderr(&who));
    let who_doc: serde_json::Value = serde_json::from_str(stdout(&who).trim()).unwrap();
    assert_eq!(who_doc["agent_id"], agent);
    assert_eq!(who_doc["pairing_address"], address.as_str());
    assert_no_private_key(&stdout(&who));

    // A second pair of the claimed address is refused, and leaves the session as it was.
    let again = sf(&["pair", &url], &ccsd.socket, &state);
    assert_refused(&again, "already claimed");
    assert_eq!(std::fs::read_to_string(&state).unwrap(), text);

    // A state file others can read is not trusted.
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_refused(&sf(&["whoami"], &ccsd.socket, &state), "readable by other");

    // Without the CCSD daemon, sf says so and names the socket.
    let (_, fresh) = browser_pairing(api.port);
    let gone = home.0.join("no-ccsd.sock");
    let other = home.0.join("other").join("session.json");
    let out = sf(&["pair", &fresh], &gone, &other);
    assert_refused(&out, &gone.display().to_string());
    assert!(stderr(&out).contains("Start ccsd"), "{}", stderr(&out));
    assert!(!other.exists());
}

#[test]
fn sf_refuses_an_expired_address_and_a_server_without_claims() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(Some((&pg, "cli_expired")));
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let state = home.0.join("sf").join("session.json");
    let (address, url) = browser_pairing(api.port);
    Connection::connect(&opts(&pg, "cli_expired"))
        .unwrap()
        .batch_execute(&format!(
            "update pairings set expires_at = 1 where address = '{address}'"
        ))
        .unwrap();
    let out = sf(&["pair", &url], &ccsd.socket, &state);
    assert_refused(&out, "expired");
    assert!(stderr(&out).contains("new pairing URL"), "{}", stderr(&out));
    assert!(!state.exists());
    assert_no_private_key(&stderr(&out));

    // whoami without a session says how to get one.
    assert_refused(&sf(&["whoami"], &ccsd.socket, &state), "sf pair");

    // A server with no database says claims are unavailable, and sf stops before touching CCSD.
    let bare = start_api(None);
    let (_, url) = browser_pairing(bare.port);
    let out = sf(&["pair", &url], &ccsd.socket, &state);
    assert_refused(&out, "does not take claims");
    assert!(!state.exists());
}
