//! The OAuth 2.0 client-credentials provider (`melt_http::oauth`) against a local fake token endpoint on 127.0.0.1
//! and a real melt-cred lease socket. No Microsoft endpoint is ever contacted.
//!
//! The lease server is melt-cred's, a dev-dependency only: melt-http's `oauth` feature links the client crate
//! melt-lease. The socket lives under `$XDG_RUNTIME_DIR` or `$HOME/tmp`, never in a root directory. The test RSA key
//! and certificate are made with `openssl` in that directory for each run.
//!
//! The canary strings below are unique: the secret, the private key, the signed assertion and the access token each
//! must never show in any `Debug` output, error string, or lease server log line.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeasePolicy, LeaseStore, SystemClock};
use melt_cred::socket::{LeaseServer, ServerHandle, ServerOptions};
use melt_http::oauth::{
    ClientCredentials, ClientCredentialsConfig, CredentialKind, LeaseScope, ASSERTION_TYPE,
};
use melt_http::{TokenError, TokenProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

const SECRET_SCOPE: &str = "graph-client-secret";
const CERT_SCOPE: &str = "graph-client-cert";
const CLIENT_ID: &str = "00000000-1111-2222-3333-444444444444";
const OAUTH_SCOPE: &str = "https://graph.microsoft.com/.default";
const SECRET: &str = "sec-CANARY-a7f3e19c+/=&";
const TOKEN: &str = "tok-CANARY-5be08d21";
const MAX_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------------------------------------------------------
// The lease socket.

fn socket_base() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if d.is_dir() {
            return d;
        }
    }
    let d = PathBuf::from(std::env::var_os("HOME").expect("HOME is set")).join("tmp");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A directory removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = socket_base().join(format!(
            "mho{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A self-signed RSA 2048 certificate and its PKCS#8 key, made with openssl in `dir`.
fn rsa_cert(dir: &Path) -> (String, String) {
    let out = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "app.key",
            "-out",
            "app.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-http-oauth-test",
        ])
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
    let pair = (read("app.pem"), read("app.key"));
    // The key now lives only in the lease store and this process.
    std::fs::remove_file(dir.join("app.key")).unwrap();
    pair
}

// Fields drop in order: the server stops before its directory is removed.
struct Rig {
    server: ServerHandle,
    store: Arc<LeaseStore>,
    log: Arc<Mutex<Vec<String>>>,
    cert_pem: String,
    key_pem: String,
    _dir: TempDir,
}

impl Rig {
    fn new() -> Rig {
        let dir = TempDir::new();
        let me = std::fs::metadata(&dir.0).unwrap().uid();
        let (cert_pem, key_pem) = rsa_cert(&dir.0);
        let kms = Kms::new(vec![(1, [9u8; KEY_LEN])]).unwrap();
        let policy = LeasePolicy::new()
            .allow(me, SECRET_SCOPE, Duration::from_secs(60))
            .allow(me, CERT_SCOPE, Duration::from_secs(60));
        let store = Arc::new(LeaseStore::new(kms, policy, Arc::new(SystemClock)));
        store.put(SECRET_SCOPE, SECRET.as_bytes()).unwrap();
        store
            .put(CERT_SCOPE, format!("{cert_pem}{key_pem}").as_bytes())
            .unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let server = LeaseServer::bind(
            &dir.0.join("cred.sock"),
            store.clone(),
            ServerOptions::default(),
        )
        .unwrap()
        .with_log(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_string())
        }))
        .spawn()
        .unwrap();
        Rig {
            server,
            store,
            log,
            cert_pem,
            key_pem,
            _dir: dir,
        }
    }

    fn lease(&self, scope: &str) -> LeaseScope {
        LeaseScope {
            socket: self.server.path().to_path_buf(),
            scope: scope.into(),
        }
    }

    fn ops(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|l| {
                l.split_ascii_whitespace()
                    .find_map(|w| w.strip_prefix("op="))
                    .map(str::to_string)
            })
            .collect()
    }

    fn assert_all_revoked(&self) {
        assert!(
            self.store.live().is_empty(),
            "a lease is still live after the fetch"
        );
    }

    /// Unique runs of the private key's base64 body: any of them showing anywhere means key material leaked.
    fn key_markers(&self) -> Vec<String> {
        self.key_pem
            .lines()
            .filter(|l| !l.starts_with("-----") && l.len() >= 40)
            .map(|l| l[..40].to_string())
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The fake token endpoint.

#[derive(Clone, Debug)]
enum Reply {
    /// 200 with this access token and `expires_in`.
    Token(&'static str, u64),
    /// A status, a JSON body, and a `Retry-After` when given.
    Status(u16, String, Option<&'static str>),
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    content_type: Option<String>,
    form: Vec<(String, String)>,
}

impl Seen {
    fn field(&self, k: &str) -> Option<&str> {
        self.form
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct State {
    script: VecDeque<Reply>,
    always: Option<Reply>,
    seen: Vec<Seen>,
}

struct Endpoint {
    addr: SocketAddr,
    st: Arc<Mutex<State>>,
}

impl Endpoint {
    fn new(script: Vec<Reply>) -> Endpoint {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(Mutex::new(State {
            script: script.into(),
            always: Some(Reply::Token(TOKEN, 3600)),
            ..State::default()
        }));
        let shared = st.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        Endpoint { addr, st }
    }

    fn url(&self) -> String {
        format!("http://{}/tenant-x/oauth2/v2.0/token", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.st.lock().unwrap().seen.clone()
    }

    fn always(&self, r: Reply) {
        self.st.lock().unwrap().always = Some(r);
    }
}

fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(h, 16).unwrap());
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

fn serve(mut stream: TcpStream, st: &Mutex<State>) {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let len: usize = get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while data.len() < head_end + len {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
    let body = String::from_utf8_lossy(&data[head_end..head_end + len]).to_string();
    let form = body
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (form_decode(k), form_decode(v)))
        .collect();
    let reply = {
        let mut s = st.lock().unwrap();
        s.seen.push(Seen {
            method,
            path,
            content_type: get("content-type"),
            form,
        });
        s.script.pop_front().or_else(|| s.always.clone()).unwrap()
    };
    let (status, body, retry_after) = match reply {
        Reply::Token(t, exp) => (
            200,
            format!(
                r#"{{"token_type":"Bearer","expires_in":{exp},"ext_expires_in":{exp},"access_token":"{t}"}}"#
            ),
            None,
        ),
        Reply::Status(code, body, ra) => (code, body, ra),
    };
    let mut out = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    if let Some(ra) = retry_after {
        out.push_str(&format!("retry-after: {ra}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&body);
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

fn config(ep: &Endpoint, kind: CredentialKind, lease: LeaseScope) -> ClientCredentialsConfig {
    ClientCredentialsConfig {
        timeout: Duration::from_secs(10),
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(1),
        backoff_cap: Duration::from_millis(50),
        ..ClientCredentialsConfig::new(&ep.url(), CLIENT_ID, OAUTH_SCOPE, kind, lease)
    }
}

fn invalid_client_body() -> String {
    // A hostile or careless endpoint that echoes the secret back in its description.
    format!(
        r#"{{"error":"invalid_client","error_description":"AADSTS7000215: Invalid client secret provided: {SECRET}","correlation_id":"0b1c2d3e-0000-4000-8000-123456789abc","trace_id":"9f8e7d6c-0000-4000-8000-cba987654321"}}"#
    )
}

fn b64_json(part: &str) -> serde_json::Value {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
}

// ---------------------------------------------------------------------------------------------------------------
// Tests.

#[tokio::test]
async fn the_secret_form_is_posted_with_the_right_fields_and_the_token_is_cached() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![]);
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    assert!(
        rig.ops().is_empty(),
        "the provider leases nothing before the first token() call"
    );
    assert_eq!(p.token().await.unwrap().expose(), TOKEN);
    assert_eq!(p.token().await.unwrap().expose(), TOKEN, "cached");
    let seen = ep.seen();
    assert_eq!(seen.len(), 1, "one fetch for two calls");
    let s = &seen[0];
    assert_eq!(s.method, "POST");
    assert_eq!(s.path, "/tenant-x/oauth2/v2.0/token");
    assert_eq!(
        s.content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(s.field("grant_type"), Some("client_credentials"));
    assert_eq!(s.field("client_id"), Some(CLIENT_ID));
    assert_eq!(s.field("scope"), Some(OAUTH_SCOPE));
    assert_eq!(
        s.field("client_secret"),
        Some(SECRET),
        "reserved bytes survive the form encoding"
    );
    assert_eq!(s.field("client_assertion"), None);
    assert_eq!(rig.ops(), ["issue", "read", "revoke"]);
    rig.assert_all_revoked();
}

#[tokio::test]
async fn invalidate_leases_the_secret_again_and_fetches_a_fresh_token() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![
        Reply::Token("tok-one", 3600),
        Reply::Token("tok-two", 3600),
    ]);
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    assert_eq!(p.token().await.unwrap().expose(), "tok-one");
    p.invalidate();
    assert_eq!(p.token().await.unwrap().expose(), "tok-two");
    assert_eq!(ep.seen().len(), 2);
    assert_eq!(
        rig.ops(),
        ["issue", "read", "revoke", "issue", "read", "revoke"]
    );
    rig.assert_all_revoked();
}

#[tokio::test]
async fn a_certificate_assertion_verifies_with_the_public_key_and_carries_the_right_claims() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![]);
    let p = ClientCredentials::new(config(
        &ep,
        CredentialKind::Certificate,
        rig.lease(CERT_SCOPE),
    ))
    .unwrap();
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(p.token().await.unwrap().expose(), TOKEN);
    p.invalidate();
    p.token().await.unwrap();
    let seen = ep.seen();
    assert_eq!(seen.len(), 2);
    let s = &seen[0];
    assert_eq!(s.field("grant_type"), Some("client_credentials"));
    assert_eq!(s.field("client_id"), Some(CLIENT_ID));
    assert_eq!(s.field("scope"), Some(OAUTH_SCOPE));
    assert_eq!(s.field("client_secret"), None);
    assert_eq!(s.field("client_assertion_type"), Some(ASSERTION_TYPE));
    let jwt = s.field("client_assertion").unwrap();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);

    let head = b64_json(parts[0]);
    assert_eq!(head["alg"], "RS256");
    assert_eq!(head["typ"], "JWT");
    let cert = CertificateDer::from_pem_slice(rig.cert_pem.as_bytes()).unwrap();
    assert_eq!(
        head["x5t#S256"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(cert.as_ref()))
    );

    let claims = b64_json(parts[1]);
    assert_eq!(claims["aud"], ep.url());
    assert_eq!(claims["iss"], CLIENT_ID);
    assert_eq!(claims["sub"], CLIENT_ID);
    let (nbf, iat, exp) = (
        claims["nbf"].as_u64().unwrap(),
        claims["iat"].as_u64().unwrap(),
        claims["exp"].as_u64().unwrap(),
    );
    assert!(nbf >= before && iat >= before && nbf <= iat && iat < exp);
    assert!(exp - nbf <= 600, "nbf to exp within 10 minutes");
    let jti = claims["jti"].as_str().unwrap();
    assert!(!jti.is_empty());
    let second = b64_json(
        seen[1]
            .field("client_assertion")
            .unwrap()
            .split('.')
            .nth(1)
            .unwrap(),
    );
    assert_ne!(
        second["jti"].as_str().unwrap(),
        jti,
        "a fresh jti per assertion"
    );

    use ring::signature::{KeyPair, RsaKeyPair, UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};
    let key = match PrivateKeyDer::from_pem_slice(rig.key_pem.as_bytes()).unwrap() {
        PrivateKeyDer::Pkcs8(k) => RsaKeyPair::from_pkcs8(k.secret_pkcs8_der()).unwrap(),
        other => panic!("openssl wrote a {other:?} key"),
    };
    let public = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public_key().as_ref());
    let signed = format!("{}.{}", parts[0], parts[1]);
    let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    public
        .verify(signed.as_bytes(), &sig)
        .expect("the assertion verifies with the certificate's key");
    let mut tampered = signed.into_bytes();
    tampered[0] ^= 1;
    assert!(public.verify(&tampered, &sig).is_err());
    rig.assert_all_revoked();
}

#[tokio::test]
async fn an_unsafe_token_url_is_refused_before_any_lease_or_request() {
    let rig = Rig::new();
    let lease = rig.lease(SECRET_SCOPE);
    let refused = |url: &str, trust: Option<Vec<u8>>| {
        let cfg = ClientCredentialsConfig {
            trust_pem: trust,
            ..ClientCredentialsConfig::new(
                url,
                CLIENT_ID,
                OAUTH_SCOPE,
                CredentialKind::Secret,
                lease.clone(),
            )
        };
        match ClientCredentials::new(cfg) {
            Err(TokenError::Config(m)) => m,
            other => panic!("{url} should be refused, got {other:?}"),
        }
    };
    let m = refused("http://login.example.com/t/oauth2/v2.0/token", None);
    assert!(m.contains("not loopback"), "{m}");
    let m = refused(
        "https://login.microsoftonline.com/t/oauth2/v2.0/token",
        None,
    );
    assert!(m.contains("trust_pem"), "{m}");
    let m = refused(
        "https://login.microsoftonline.com/t/oauth2/v2.0/token",
        Some(b"not a pem".to_vec()),
    );
    assert!(m.contains("trust_pem"), "{m}");
    assert!(rig.ops().is_empty(), "no lease was taken");
}

#[tokio::test]
async fn a_400_invalid_client_fails_at_once_with_its_code_and_ids() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![Reply::Status(400, invalid_client_body(), None)]);
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    let e = p.token().await.unwrap_err();
    assert_eq!(
        e,
        TokenError::Refused {
            status: 400,
            code: "invalid_client".into(),
            correlation_id: Some("0b1c2d3e-0000-4000-8000-123456789abc".into()),
            trace_id: Some("9f8e7d6c-0000-4000-8000-cba987654321".into()),
        }
    );
    assert_eq!(ep.seen().len(), 1, "never retried");
    let text = e.to_string();
    assert!(
        text.contains("invalid_client") && text.contains("0b1c2d3e"),
        "{text}"
    );
    assert!(
        !text.contains("AADSTS"),
        "the description is never kept: {text}"
    );
}

#[tokio::test]
async fn a_401_unauthorized_client_fails_at_once() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![Reply::Status(
        401,
        r#"{"error":"unauthorized_client"}"#.into(),
        None,
    )]);
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    assert!(matches!(
        p.token().await,
        Err(TokenError::Refused { status: 401, ref code, .. }) if code == "unauthorized_client"
    ));
    assert_eq!(ep.seen().len(), 1);
}

#[tokio::test]
async fn a_503_with_retry_after_is_retried_within_the_cap() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![
        Reply::Status(503, "{}".into(), Some("3600")),
        Reply::Status(429, "{}".into(), Some("1")),
    ]);
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    let start = Instant::now();
    assert_eq!(p.token().await.unwrap().expose(), TOKEN);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "Retry-After is capped by backoff_cap: {:?}",
        start.elapsed()
    );
    assert_eq!(ep.seen().len(), 3);
    assert_eq!(
        rig.ops(),
        ["issue", "read", "revoke"],
        "one lease per fetch, not per try"
    );
}

#[tokio::test]
async fn a_5xx_past_the_retry_bound_is_unavailable() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![]);
    ep.always(Reply::Status(502, "{}".into(), None));
    let p = ClientCredentials::new(config(&ep, CredentialKind::Secret, rig.lease(SECRET_SCOPE)))
        .unwrap();
    match p.token().await {
        Err(TokenError::Unavailable(m)) => assert!(m.contains("retry bound"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(ep.seen().len(), MAX_ATTEMPTS as usize);
}

#[tokio::test]
async fn a_scope_the_lease_does_not_hold_is_a_credential_error_and_no_request() {
    let rig = Rig::new();
    let ep = Endpoint::new(vec![]);
    let p = ClientCredentials::new(config(
        &ep,
        CredentialKind::Secret,
        rig.lease("no-such-scope"),
    ))
    .unwrap();
    assert!(matches!(p.token().await, Err(TokenError::Credential(_))));
    assert!(ep.seen().is_empty());
}

/// Every path above, with the secret, the private key, the assertion and the token as unique canaries: none shows in
/// any `Debug` output, error string, or lease server log line.
#[tokio::test]
async fn canary_no_secret_key_assertion_or_token_shows_in_debug_errors_or_logs() {
    let rig = Rig::new();
    let mut shown: Vec<String> = Vec::new();

    // Success paths, secret and certificate.
    for (kind, scope) in [
        (CredentialKind::Secret, SECRET_SCOPE),
        (CredentialKind::Certificate, CERT_SCOPE),
    ] {
        let ep = Endpoint::new(vec![]);
        let cfg = config(&ep, kind, rig.lease(scope));
        shown.push(format!("{cfg:?}"));
        let p = ClientCredentials::new(cfg).unwrap();
        let t = p.token().await.unwrap();
        shown.push(format!("{t:?} {p:?} {p:#?}"));
        p.invalidate();
        shown.push(format!("{p:?}"));
    }

    // Failure paths: refused with the secret echoed, retried past the bound, an unknown scope, a bad bundle, a
    // refused config.
    let mut assertions = Vec::new();
    for (kind, scope) in [
        (CredentialKind::Secret, SECRET_SCOPE),
        (CredentialKind::Certificate, CERT_SCOPE),
    ] {
        let ep = Endpoint::new(vec![Reply::Status(400, invalid_client_body(), None)]);
        let p = ClientCredentials::new(config(&ep, kind, rig.lease(scope))).unwrap();
        let e = p.token().await.unwrap_err();
        shown.push(format!("{e} {e:?} {p:?}"));
        let ep = Endpoint::new(vec![]);
        ep.always(Reply::Status(
            503,
            format!(r#"{{"error":"{SECRET}"}}"#),
            None,
        ));
        let p = ClientCredentials::new(config(&ep, kind, rig.lease(scope))).unwrap();
        let e = p.token().await.unwrap_err();
        shown.push(format!("{e} {e:?}"));
        assertions.extend(
            ep.seen()
                .iter()
                .filter_map(|s| s.field("client_assertion").map(str::to_string)),
        );
    }
    let ep = Endpoint::new(vec![]);
    let p = ClientCredentials::new(config(
        &ep,
        CredentialKind::Certificate,
        rig.lease(SECRET_SCOPE),
    ))
    .unwrap();
    let e = p.token().await.unwrap_err();
    assert!(
        matches!(e, TokenError::Credential(_)),
        "a secret is not a PEM bundle: {e:?}"
    );
    shown.push(format!("{e} {e:?}"));
    let e = ClientCredentials::new(ClientCredentialsConfig::new(
        "http://login.example.com/t",
        CLIENT_ID,
        OAUTH_SCOPE,
        CredentialKind::Secret,
        rig.lease(SECRET_SCOPE),
    ))
    .unwrap_err();
    shown.push(format!("{e} {e:?}"));

    shown.extend(rig.log.lock().unwrap().iter().cloned());
    assert!(
        !assertions.is_empty(),
        "the certificate path signed assertions"
    );
    let all = shown.join("\n");
    let mut canaries = vec!["CANARY".to_string(), SECRET.to_string(), TOKEN.to_string()];
    canaries.extend(rig.key_markers());
    canaries.extend(
        assertions
            .iter()
            .map(|a| a.split('.').nth(2).unwrap()[..40].to_string()),
    );
    for c in &canaries {
        assert!(
            !all.contains(c.as_str()),
            "a canary showed: {c:?} in\n{all}"
        );
    }
    rig.assert_all_revoked();
}
