//! The GitHub App provider broker as its own process (ADR 0002, ADR 0008).
//!
//! HONEST SCOPE. The GitHub API is a FIXTURE: an in-process TLS server that
//! imitates the installation-token calls. No real GitHub host, App, key,
//! installation or token is used. Most tests sign the App JWT with a fixture
//! signature (feature `test-fixture-app-signer`). The tests under "core signs
//! the App JWT" use a TEST RSA key held by core (`tests/data/app-test-key.pk8`,
//! never a real App key), and the fixture verifies the RS256 signature with its
//! public half. Core runs in this test process behind the real daemon on
//! a real Unix socket, with the system clock. The broker is the real
//! `ccsd-provider-broker` binary, started as a child process.
//!
//! The UIDs. The broker runs as this test's own UID (no second account and no
//! sudo on the development host). Core decides from the socket's kernel peer
//! UID. The "wrong UID" tests change the UID core trusts or the UID the broker
//! is told to be, so a refusal is a refusal of a real kernel UID.
//!
//! - `an_installation_token_is_minted_honored_listed_and_revoked_at_the_fixture`
//! - `a_broader_scope_reply_is_rejected_by_core_and_the_token_is_revoked`
//! - `a_longer_expiry_reply_is_rejected_by_core_and_the_token_is_revoked`
//! - `a_broker_told_to_be_another_uid_refuses_to_start`
//! - `a_broker_core_does_not_trust_mints_nothing`
//! - `defeat_run_without_the_core_validator_the_broader_token_stays_usable`
//! - `core_signs_the_app_jwt_and_the_fixture_verifies_the_rsa_signature_end_to_end`
//! - `a_jwt_signed_with_another_key_is_rejected_by_the_fixture_and_nothing_is_minted`
//! - `core_refuses_to_sign_what_is_not_an_app_jwt_with_a_bad_expiry_or_for_another_app`
//! - `a_peer_core_does_not_trust_gets_no_signature_and_the_broker_mints_nothing`
//! - `a_broker_without_a_key_entry_in_core_mints_nothing`
//! - `defeat_run_without_the_core_jwt_check_any_bytes_are_signed`

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::daemon::{Config as DaemonConfig, Daemon, LogSink};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::provider::{ProviderCapabilities, RevocationMode};
use ccsd_core::provider_broker::fixture_signer::fixture_sig;
use ccsd_core::provider_client::ProviderClient;
use ccsd_core::proxy::PerRunCa;
use ccsd_core::runtime::{Clock, Config as RuntimeConfig, Evidence, Runtime, SessionIds};
use ccsd_protocol as p;
use serde_json::{json, Value};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const APP_ID: u64 = 123_456;
const INSTALLATION: u64 = 42;
const HOST: &str = "api.github.test";
const PATH: &str = "/app/key";
const INCARNATION: [u8; 16] = [101; 16];
const TOKEN_MARK: &str = "ghs_FIXTURE_TOKEN_";
const APP_KEY_PATH: &str = "/app/github-app-key";
/// A TEST RSA key (PKCS#8 DER), and a second one for the defeat run.
const TEST_KEY: &[u8] = include_bytes!("data/app-test-key.pk8");
const OTHER_TEST_KEY: &[u8] = include_bytes!("data/app-test-key-other.pk8");

/// The RSAPublicKey DER of a test key, what the fixture verifies with.
fn public_of(pkcs8: &[u8]) -> Vec<u8> {
    ring::signature::RsaKeyPair::from_pkcs8(pkcs8)
        .unwrap()
        .public()
        .as_ref()
        .to_vec()
}

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ---- the fixture GitHub App server ----------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fx {
    Honest,
    BroaderPermissions,
    LongerExpiry,
}

struct Fixture {
    mode: Fx,
    /// When set, the JWT signature must verify as RSASSA-PKCS1-v1_5 SHA-256
    /// with this public key. Otherwise the fixture signature is expected.
    public_key: Option<Vec<u8>>,
    tokens: Mutex<Vec<(String, bool)>>,
    seen: Mutex<Vec<(String, String)>>,
}

fn b64url_decode(s: &str) -> Vec<u8> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

impl Fixture {
    fn handle(&self, method: &str, path: &str, auth: &str, body: &[u8]) -> Option<(u16, String)> {
        self.seen.lock().unwrap().push((method.into(), path.into()));
        match (method, path) {
            ("POST", p) if p == format!("/app/installations/{INSTALLATION}/access_tokens") => {
                let parts: Vec<&str> = auth.split('.').collect();
                let valid = parts.len() == 3 && {
                    let head: Value = serde_json::from_slice(&b64url_decode(parts[0])).ok()?;
                    let pay: Value = serde_json::from_slice(&b64url_decode(parts[1])).ok()?;
                    head["alg"] == "RS256"
                        && pay["iss"] == APP_ID
                        && pay["exp"].as_u64()? - pay["iat"].as_u64()? <= 600
                        && {
                            let input = format!("{}.{}", parts[0], parts[1]);
                            let sig = b64url_decode(parts[2]);
                            match &self.public_key {
                                Some(pk) => ring::signature::UnparsedPublicKey::new(
                                    &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                                    pk,
                                )
                                .verify(input.as_bytes(), &sig)
                                .is_ok(),
                                None => sig == fixture_sig(input.as_bytes()),
                            }
                        }
                };
                if !valid {
                    return Some((401, r#"{"message":"Bad credentials"}"#.into()));
                }
                let asked: Value = serde_json::from_slice(body).ok()?;
                let mut perms = asked["permissions"].clone();
                if self.mode == Fx::BroaderPermissions {
                    perms["administration"] = json!("write");
                }
                let mut tokens = self.tokens.lock().unwrap();
                let token = format!("{TOKEN_MARK}{}_a91f", tokens.len());
                tokens.push((token.clone(), false));
                let life = if self.mode == Fx::LongerExpiry {
                    7200
                } else {
                    3600
                };
                Some((
                    201,
                    json!({"token": token, "expires_at": utc(now() + life), "permissions": perms})
                        .to_string(),
                ))
            }
            ("DELETE", "/installation/token") => {
                let mut tokens = self.tokens.lock().unwrap();
                match tokens.iter_mut().find(|(t, r)| t == auth && !*r) {
                    Some(t) => {
                        t.1 = true;
                        Some((204, String::new()))
                    }
                    None => Some((401, r#"{"message":"Bad credentials"}"#.into())),
                }
            }
            _ => Some((404, String::new())),
        }
    }

    fn revoked(&self, i: usize) -> bool {
        self.tokens.lock().unwrap().get(i).is_some_and(|t| t.1)
    }
}

/// Serves the fixture over TLS on loopback. Returns its address and CA.
fn serve(fx: Arc<Fixture>) -> (SocketAddr, PerRunCa) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca = PerRunCa::generate().unwrap();
    let (cert, key) = ca.issue_server_cert(HOST).unwrap();
    let cfg = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for tcp in l.incoming().flatten() {
            let (cfg, fx) = (Arc::clone(&cfg), Arc::clone(&fx));
            std::thread::spawn(move || {
                let conn = rustls::ServerConnection::new(cfg).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let (head_end, clen) = loop {
                    let Ok(n) = tls.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..i]).to_ascii_lowercase();
                        let clen = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (i + 4, clen);
                    }
                };
                while raw.len() < head_end + clen {
                    let Ok(n) = tls.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or("").split(' ');
                let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let auth = lines
                    .find_map(|l| l.strip_prefix("Authorization: Bearer "))
                    .unwrap_or("");
                let body = &raw[head_end..head_end + clen];
                if let Some((status, text)) = fx.handle(method, path, auth, body) {
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = tls.write_all(reply.as_bytes());
                    let _ = tls.flush();
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                }
            });
        }
    });
    (addr, ca)
}

// ---- core in this process --------------------------------------------------------

struct Core {
    dir: tempfile::TempDir,
    sock_dir: tempfile::TempDir,
    socket: std::path::PathBuf,
    session: [u8; 16],
    logs: Arc<Mutex<Vec<String>>>,
    _tokio: tokio::runtime::Runtime,
}

/// Starts core trusting `configured_broker` as the `github` provider's broker.
fn core(configured_broker: u32, defeat: bool) -> Core {
    core_with(configured_broker, defeat, None, false)
}

/// As [`core`], optionally holding an App key (PKCS#8 DER) for the `github`
/// identity at [`APP_KEY_PATH`], and optionally with the App JWT check off.
fn core_with(
    configured_broker: u32,
    defeat: bool,
    app_key: Option<&[u8]>,
    defeat_jwt_check: bool,
) -> Core {
    let owner = me();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RuntimeConfig::new(dir.path(), STORE);
    cfg.admins = BTreeSet::from([owner]);
    cfg.brokers = BTreeMap::from([(configured_broker, "github".to_string())]);
    cfg.providers = BTreeMap::from([(
        "github".to_string(),
        ProviderCapabilities {
            scopes: set(&["contents:read", "issues:read"]),
            min_lifetime_secs: 3600,
            max_lifetime_secs: 3600,
            revocation: RevocationMode::Supported,
        },
    )]);
    let clock: Clock = Arc::new(now);
    cfg.clock = clock;
    cfg.defeat_provider_validator = defeat;
    cfg.defeat_app_jwt_check = defeat_jwt_check;
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([owner]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                max_upstream_lifetime_secs: Some(3600),
                scopes: Some(set(&["contents:read", "issues:read"])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    };
    rt.apply_policy(owner, &policy.encode()).unwrap();
    rt.init_vault(owner).unwrap();
    rt.import_secret(
        owner,
        owner,
        PATH,
        1,
        "github",
        Zeroizing::new(b"SYNTHETIC-APP-ROOT-reference-only".to_vec()),
    )
    .unwrap();
    if let Some(der) = app_key {
        rt.import_secret(
            owner,
            owner,
            APP_KEY_PATH,
            1,
            "ccsd-app-key.github",
            ccsd_core::runtime::encode_app_key(APP_ID, der),
        )
        .unwrap();
    }
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: INCARNATION,
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let req = ccsd_core::policy::Request {
        action: Action::Authorize,
        uid: owner,
        path: PATH.into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(300),
        scopes: set(&["contents:read"]),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(owner, ids, req).unwrap();
    rt.bind_session(
        owner,
        session,
        Evidence {
            incarnation_id: INCARNATION,
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: now(),
        },
    )
    .unwrap();
    let sock_dir = tempfile::tempdir().unwrap();
    let socket = sock_dir.path().join("core.sock");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let sink_logs = Arc::clone(&logs);
    let sink: LogSink = Arc::new(move |line| sink_logs.lock().unwrap().push(line.to_string()));
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio_rt.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([owner]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(rt)
        .with_log_sink(sink);
        tokio_rt.spawn(daemon.run());
    }
    Core {
        dir,
        sock_dir,
        socket,
        session,
        logs,
        _tokio: tokio_rt,
    }
}

impl Core {
    fn client(&self) -> ProviderClient {
        ProviderClient::new(&self.socket)
    }
}

// ---- the broker process ----------------------------------------------------------

struct Broker {
    child: Child,
    stderr: Arc<Mutex<String>>,
    _work: tempfile::TempDir,
    work_path: std::path::PathBuf,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Broker {
    fn start(core: &Core, addr: SocketAddr, ca: &PerRunCa, broker_uid: u32) -> Broker {
        Broker::start_with(core, addr, ca, broker_uid, None)
    }

    /// As [`Broker::start`]. With `app_key_path`, the broker asks core to sign
    /// its App JWT, so it has no signer of its own.
    fn start_with(
        core: &Core,
        addr: SocketAddr,
        ca: &PerRunCa,
        broker_uid: u32,
        app_key_path: Option<&str>,
    ) -> Broker {
        let work = tempfile::tempdir().unwrap();
        let ca_path = work.path().join("api-ca.pem");
        std::fs::write(&ca_path, ca.cert_pem()).unwrap();
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
                .unwrap()
                .leak(),
        );
        cmd.arg("--core-socket")
            .arg(&core.socket)
            .args(["--broker-uid", &broker_uid.to_string()])
            .args(["--session-id", &hex(&core.session)])
            .args(["--incarnation-id", &hex(&INCARNATION)])
            .args(["--path", PATH])
            .args(["--app-id", &APP_ID.to_string()])
            .args(["--installation-id", &INSTALLATION.to_string()])
            .args(["--api-addr", &addr.to_string()])
            .arg("--api-tls-ca")
            .arg(&ca_path)
            .args(["--api-tls-name", HOST])
            .args(["--scope", "contents:read"])
            .args(["--allowed-scope", "contents:read"])
            .args(["--allowed-scope", "issues:read"])
            .args(["--destination", "api.example"])
            .args(["--poll-ms", "100"]);
        if let Some(path) = app_key_path {
            cmd.args(["--app-key-path", path]);
        }
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("start ccsd-provider-broker");
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let work_path = work.path().to_path_buf();
        Broker {
            child,
            stderr,
            _work: work,
            work_path,
        }
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn wait_log(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.log().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in broker log: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for the process to exit by itself. Returns its status code.
    fn wait_exit(&mut self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(100));
                return st.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "the broker did not exit: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGTERM to the pid this test started, then its exit code.
    fn stop(&mut self) -> i32 {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        self.wait_exit()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn dir_bytes(root: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(b) = std::fs::read(&path) {
                out.extend_from_slice(&b);
            }
        }
    }
    out
}

fn fixture(mode: Fx) -> (Arc<Fixture>, SocketAddr, PerRunCa) {
    fixture_with(mode, None)
}

fn fixture_with(mode: Fx, public_key: Option<Vec<u8>>) -> (Arc<Fixture>, SocketAddr, PerRunCa) {
    let fx = Arc::new(Fixture {
        mode,
        public_key,
        tokens: Mutex::new(Vec::new()),
        seen: Mutex::new(Vec::new()),
    });
    let (addr, ca) = serve(Arc::clone(&fx));
    (fx, addr, ca)
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- tests -----------------------------------------------------------------------

#[test]
fn an_installation_token_is_minted_honored_listed_and_revoked_at_the_fixture() {
    let c = core(me(), false);
    let (fx, addr, ca) = fixture(Fx::Honest);
    let t0 = now();
    let mut b = Broker::start(&c, addr, &ca, me());
    b.wait_log("minted op=");

    // The mint reached the fixture once, with an App JWT, and core accepted it.
    assert_eq!(fx.tokens.lock().unwrap().len(), 1);
    let leases = c.client().leases().unwrap();
    assert_eq!(leases.len(), 1);
    let l = &leases[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_ACCEPTED);
    assert_eq!(l.granted_scopes, vec!["contents:read".to_string()]);
    // The provider's own expiry, not core's local one, is what the lease shows.
    assert!(
        (t0 + 3600..=now() + 3600).contains(&l.provider_expires_at),
        "provider expiry {} is the fixture's one hour",
        l.provider_expires_at
    );
    assert!(l.local_expires_at < l.provider_expires_at);
    let shown = ccsd_core::provider_client::display_lease(l);
    assert!(shown.contains(&format!("provider_expires_at={}", l.provider_expires_at)));

    // A revoke ordered through core deletes the token at the fixture.
    c.client().request_revoke(l.operation_id).unwrap();
    wait_until("the fixture token revoked", || fx.revoked(0));
    wait_until("core to record the revocation", || {
        c.client().leases().unwrap()[0].revoke == p::PROVIDER_LEASE_REVOKE_CONFIRMED
    });
    assert!(fx
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|(m, p)| m == "DELETE" && p == "/installation/token"));

    // No secret in an argument, an environment variable, a file or a log line.
    let token = fx.tokens.lock().unwrap()[0].0.clone();
    let pid = b.child.id();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    assert!(!contains(&cmdline, token.as_bytes()));
    assert!(!contains(&environ, token.as_bytes()));
    assert!(!contains(&environ, TOKEN_MARK.as_bytes()));
    assert!(!b.log().contains(TOKEN_MARK));
    assert!(!dir_bytes(&b.work_path)
        .windows(18)
        .any(|w| w == TOKEN_MARK.as_bytes()));
    assert!(!dir_bytes(c.dir.path())
        .windows(18)
        .any(|w| w == TOKEN_MARK.as_bytes()));
    assert!(!dir_bytes(c.sock_dir.path())
        .windows(18)
        .any(|w| w == TOKEN_MARK.as_bytes()));
    assert!(!c
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains(TOKEN_MARK)));
    assert_eq!(b.stop(), 0);
}

fn rejected_and_revoked(mode: Fx) {
    let c = core(me(), false);
    let (fx, addr, ca) = fixture(mode);
    let mut b = Broker::start(&c, addr, &ca, me());
    assert_eq!(b.wait_exit(), 3, "rejected by core: {}", b.log());
    assert!(b.log().contains("rejected by core"), "{}", b.log());
    assert!(b.log().contains("provider_revoke=confirmed"), "{}", b.log());
    assert_eq!(fx.tokens.lock().unwrap().len(), 1, "the fixture did mint");
    assert!(fx.revoked(0), "the broker revoked the token at the fixture");
    let l = &c.client().leases().unwrap()[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_REJECTED);
    assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_CONFIRMED);
    assert!(!b.log().contains(TOKEN_MARK));
}

#[test]
fn a_broader_scope_reply_is_rejected_by_core_and_the_token_is_revoked() {
    rejected_and_revoked(Fx::BroaderPermissions);
}

#[test]
fn a_longer_expiry_reply_is_rejected_by_core_and_the_token_is_revoked() {
    rejected_and_revoked(Fx::LongerExpiry);
}

#[test]
fn a_broker_told_to_be_another_uid_refuses_to_start() {
    let c = core(me(), false);
    let (fx, addr, ca) = fixture(Fx::Honest);
    let mut b = Broker::start(&c, addr, &ca, me() + 1);
    assert_eq!(b.wait_exit(), 2);
    assert!(
        b.log().contains("not the configured broker UID"),
        "{}",
        b.log()
    );
    assert!(
        fx.seen.lock().unwrap().is_empty(),
        "nothing reached the API"
    );
    assert!(c.client().leases().unwrap().is_empty());
}

#[test]
fn a_broker_core_does_not_trust_mints_nothing() {
    // Core trusts another UID as the broker, so this process is refused.
    let c = core(me() + 1, false);
    let (fx, addr, ca) = fixture(Fx::Honest);
    let mut b = Broker::start(&c, addr, &ca, me());
    assert_eq!(b.wait_exit(), 4, "{}", b.log());
    assert!(b.log().contains("core call failed"), "{}", b.log());
    assert!(
        fx.seen.lock().unwrap().is_empty(),
        "nothing reached the API"
    );
}

#[test]
fn defeat_run_without_the_core_validator_the_broader_token_stays_usable() {
    let c = core(me(), true);
    let (fx, addr, ca) = fixture(Fx::BroaderPermissions);
    let mut b = Broker::start(&c, addr, &ca, me());
    b.wait_log("minted op=");
    assert!(
        !fx.revoked(0),
        "the unsafe variant accepts the broader token and never revokes it"
    );
    assert_eq!(
        c.client().leases().unwrap()[0].state,
        p::PROVIDER_LEASE_ACCEPTED
    );
    assert_eq!(b.stop(), 0);
}

// ---- core signs the App JWT -------------------------------------------------------

#[test]
fn core_signs_the_app_jwt_and_the_fixture_verifies_the_rsa_signature_end_to_end() {
    let c = core_with(me(), false, Some(TEST_KEY), false);
    let (fx, addr, ca) = fixture_with(Fx::Honest, Some(public_of(TEST_KEY)));
    let mut b = Broker::start_with(&c, addr, &ca, me(), Some(APP_KEY_PATH));
    b.wait_log("minted op=");
    // The fixture verified an RS256 signature made by core with the test key.
    assert_eq!(fx.tokens.lock().unwrap().len(), 1);
    assert_eq!(
        c.client().leases().unwrap()[0].state,
        p::PROVIDER_LEASE_ACCEPTED
    );
    // The broker process never saw the key: nothing it can read holds a
    // stretch of the private key, and its only key argument is a vault path.
    let needle = &TEST_KEY[TEST_KEY.len() / 2..TEST_KEY.len() / 2 + 32];
    let pid = b.child.id();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    assert!(contains(&cmdline, APP_KEY_PATH.as_bytes()));
    assert!(!contains(&cmdline, needle));
    assert!(!contains(&environ, needle));
    assert!(!contains(&dir_bytes(&b.work_path), needle));
    assert!(!b.log().contains(TOKEN_MARK));
    // Core's own files hold it only sealed.
    assert!(!contains(&dir_bytes(c.dir.path()), needle));
    assert_eq!(b.stop(), 0);
}

#[test]
fn a_jwt_signed_with_another_key_is_rejected_by_the_fixture_and_nothing_is_minted() {
    // Defeat run: core signs with the other key, and the fixture knows only
    // the first key's public half, so it rejects the JWT.
    let c = core_with(me(), false, Some(OTHER_TEST_KEY), false);
    let (fx, addr, ca) = fixture_with(Fx::Honest, Some(public_of(TEST_KEY)));
    let mut b = Broker::start_with(&c, addr, &ca, me(), Some(APP_KEY_PATH));
    assert_eq!(b.wait_exit(), 4, "{}", b.log());
    assert!(fx.tokens.lock().unwrap().is_empty(), "no token was minted");
    assert!(
        fx.seen
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "POST" && p.ends_with("/access_tokens")),
        "the fixture did see the request and refused its JWT"
    );
}

/// Reserves a mint with core as this process, the configured broker.
fn reserve(c: &Core) {
    let reply = c
        .client()
        .call(p::Message::ProviderMint {
            session_id: c.session,
            path: PATH.into(),
            scopes: vec!["contents:read".into()],
            destination: "api.example".into(),
            upstream_lifetime_secs: 3600,
            incarnation_id: INCARNATION,
            observed_at: now(),
        })
        .unwrap();
    assert!(matches!(reply, p::Message::ProviderMintIntent { .. }));
}

fn jwt_input(header: &str, claims: &str) -> Vec<u8> {
    fn enc(s: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for c in s.as_bytes().chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            if c.len() > 1 {
                out.push(T[(n >> 6) as usize & 63] as char);
            }
            if c.len() > 2 {
                out.push(T[n as usize & 63] as char);
            }
        }
        out
    }
    format!("{}.{}", enc(header), enc(claims)).into_bytes()
}

const JWT_HEADER: &str = r#"{"alg":"RS256","typ":"JWT"}"#;

fn claims(iat: u64, exp: u64, iss: u64) -> String {
    format!(r#"{{"iat":{iat},"exp":{exp},"iss":{iss}}}"#)
}

fn sign_request(
    c: &Core,
    input: Vec<u8>,
) -> Result<p::Message, ccsd_core::provider_client::WireError> {
    c.client().call(p::Message::AppJwtSign {
        path: APP_KEY_PATH.into(),
        signing_input: input,
    })
}

#[test]
fn core_refuses_to_sign_what_is_not_an_app_jwt_with_a_bad_expiry_or_for_another_app() {
    use ccsd_core::provider_client::WireError::Refused;
    let c = core_with(me(), false, Some(TEST_KEY), false);
    reserve(&c);
    let t = now();
    let cases = [
        ("NotAppJwt", b"sign this please".to_vec()),
        (
            "NotAppJwt",
            jwt_input(r#"{"alg":"none"}"#, &claims(t - 60, t + 540, APP_ID)),
        ),
        (
            "BadLifetime",
            jwt_input(JWT_HEADER, &claims(t - 60, t + 541, APP_ID)),
        ),
        (
            "BadLifetime",
            jwt_input(JWT_HEADER, &claims(t, t + 7200, APP_ID)),
        ),
        (
            "WrongApp",
            jwt_input(JWT_HEADER, &claims(t - 60, t + 540, APP_ID + 1)),
        ),
    ];
    for (why, input) in cases {
        match sign_request(&c, input) {
            Err(Refused(reason)) => assert!(reason.contains(why), "{why}: {reason}"),
            other => panic!("{why}: expected a refusal, got {other:?}"),
        }
    }
    // The well-formed JWT is signed, and the signature is one modulus long.
    let ok = jwt_input(JWT_HEADER, &claims(t - 60, t + 540, APP_ID));
    match sign_request(&c, ok.clone()).unwrap() {
        p::Message::AppJwtSignature { signature } => {
            assert_eq!(signature.len(), 256);
            assert!(ring::signature::UnparsedPublicKey::new(
                &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                public_of(TEST_KEY),
            )
            .verify(&ok, &signature)
            .is_ok());
        }
        other => panic!("expected a signature, got {other:?}"),
    }
}

#[test]
fn a_peer_core_does_not_trust_gets_no_signature_and_the_broker_mints_nothing() {
    // Core trusts another UID as the broker, so this process is not one.
    let c = core_with(me() + 1, false, Some(TEST_KEY), false);
    let t = now();
    match sign_request(&c, jwt_input(JWT_HEADER, &claims(t - 60, t + 540, APP_ID))) {
        Err(ccsd_core::provider_client::WireError::Refused(r)) => {
            assert!(r.contains("Unauthorized"), "{r}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let (fx, addr, ca) = fixture_with(Fx::Honest, Some(public_of(TEST_KEY)));
    let mut b = Broker::start_with(&c, addr, &ca, me(), Some(APP_KEY_PATH));
    assert_eq!(b.wait_exit(), 4, "{}", b.log());
    assert!(
        fx.seen.lock().unwrap().is_empty(),
        "nothing reached the API"
    );
}

#[test]
fn a_broker_without_a_key_entry_in_core_mints_nothing() {
    let c = core_with(me(), false, None, false);
    let (fx, addr, ca) = fixture_with(Fx::Honest, Some(public_of(TEST_KEY)));
    let mut b = Broker::start_with(&c, addr, &ca, me(), Some(APP_KEY_PATH));
    assert_eq!(b.wait_exit(), 4, "{}", b.log());
    assert!(
        fx.seen.lock().unwrap().is_empty(),
        "no JWT was made, so nothing reached the API"
    );
}

#[test]
fn defeat_run_without_the_core_jwt_check_any_bytes_are_signed() {
    let c = core_with(me(), false, Some(TEST_KEY), true);
    reserve(&c);
    let junk = b"sign this please".to_vec();
    match sign_request(&c, junk.clone()).unwrap() {
        p::Message::AppJwtSignature { signature } => {
            assert!(ring::signature::UnparsedPublicKey::new(
                &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                public_of(TEST_KEY),
            )
            .verify(&junk, &signature)
            .is_ok())
        }
        other => panic!("expected a signature, got {other:?}"),
    }
}
