//! GitHub App adapter tests against a FIXTURE GitHub App server.
//!
//! Honest scope: the server below is an in-process TLS fixture that imitates
//! the installation-token calls. No real GitHub host, App, key, installation
//! or token is used. The App JWT signature is a fixture signature, because the
//! real RS256 signer is core's typed operation and is not built. The daemon,
//! the provider wire and the core validator are the real ones.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ccsd_protocol as p;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::provider_client::{ProviderClient, WireIssue, WireMint};
use crate::provider_wire::provider_wire_tests::{start, Env};
use crate::proxy::PerRunCa;

const APP_ID: u64 = 123_456;
const INSTALLATION: u64 = 42;
const HOST: &str = "api.github.test";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Honest,
    /// Grants a permission that was not asked for.
    BroaderPermissions,
    /// Expires later than one hour.
    LongerExpiry,
    /// Refuses the App JWT.
    Unauthorized,
    /// Creates the token, then closes without an answer.
    DropAfterCreate,
    /// Loses the request before it creates a token.
    DropBeforeCreate,
    ServerError,
}

struct Fixture {
    time: Arc<AtomicU64>,
    mode: Mutex<Mode>,
    tokens: Mutex<Vec<(String, bool)>>,
    /// (operation id, token) of every token the server created.
    ops: Mutex<Vec<(String, String)>>,
    /// Whether the fixture serves the operation lookup `inspect` asks for.
    lookup: AtomicBool,
    /// Whether the lookup answer is lost (a timeout).
    lookup_drops: AtomicBool,
    /// (method, path, auth kind) of every request the server saw.
    seen: Mutex<Vec<(String, String, &'static str)>>,
}

/// The fixture signature: a hash over the signing input and a fixture key.
fn fixture_sig(input: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"fixture-app-key");
    h.update(input);
    h.finalize().to_vec()
}

struct FixtureSigner;

impl AppJwtSigner for FixtureSigner {
    fn sign_rs256(&self, input: &[u8]) -> Option<Vec<u8>> {
        Some(fixture_sig(input))
    }
}

fn b64url_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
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
    // Inverse of `parse_utc` for the fixture.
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
    fn handle(
        &self,
        method: &str,
        path: &str,
        auth: &str,
        op: &str,
        body: &[u8],
    ) -> Option<(u16, String)> {
        let mode = *self.mode.lock().unwrap();
        let kind = if auth.split('.').count() == 3 {
            "jwt"
        } else {
            "token"
        };
        self.seen
            .lock()
            .unwrap()
            .push((method.into(), path.into(), kind));
        let now = self.time.load(Ordering::SeqCst);
        match (method, path) {
            ("POST", p) if p == format!("/app/installations/{INSTALLATION}/access_tokens") => {
                let parts: Vec<&str> = auth.split('.').collect();
                let valid = parts.len() == 3 && {
                    let head: Value = serde_json::from_slice(&b64url_decode(parts[0])).ok()?;
                    let pay: Value = serde_json::from_slice(&b64url_decode(parts[1])).ok()?;
                    head["alg"] == "RS256"
                        && pay["iss"] == APP_ID
                        && pay["exp"].as_u64()? - pay["iat"].as_u64()? <= 600
                        && b64url_decode(parts[2])
                            == fixture_sig(format!("{}.{}", parts[0], parts[1]).as_bytes())
                };
                if mode == Mode::Unauthorized || !valid {
                    return Some((401, r#"{"message":"Bad credentials"}"#.into()));
                }
                if mode == Mode::ServerError {
                    return Some((502, String::new()));
                }
                let asked: Value = serde_json::from_slice(body).ok()?;
                let mut perms = asked["permissions"].clone();
                if mode == Mode::BroaderPermissions {
                    perms["administration"] = json!("write");
                }
                if mode == Mode::DropBeforeCreate {
                    return None;
                }
                let mut tokens = self.tokens.lock().unwrap();
                let token = format!("ghs_FIXTURE_TOKEN_{}_a91f", tokens.len());
                tokens.push((token.clone(), false));
                self.ops.lock().unwrap().push((op.into(), token.clone()));
                if mode == Mode::DropAfterCreate {
                    return None;
                }
                let life = if mode == Mode::LongerExpiry {
                    7200
                } else {
                    3600
                };
                Some((
                    201,
                    json!({"token": token, "expires_at": utc(now + life), "permissions": perms})
                        .to_string(),
                ))
            }
            ("GET", p) if p.starts_with("/ccsd/operations/") => {
                if !self.lookup.load(Ordering::SeqCst) {
                    return Some((404, r#"{"message":"Not Found"}"#.into()));
                }
                if self.lookup_drops.load(Ordering::SeqCst) {
                    return None;
                }
                let wanted = &p["/ccsd/operations/".len()..];
                let ops = self.ops.lock().unwrap();
                Some((
                    200,
                    match ops.iter().find(|(o, _)| o == wanted) {
                        Some((_, token)) => json!({
                            "issued": true,
                            "token": token,
                            "expires_at": utc(now + 3600),
                        }),
                        None => json!({ "issued": false }),
                    }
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
                let op = head
                    .lines()
                    .find_map(|l| l.strip_prefix("X-CCSD-Operation: "))
                    .unwrap_or("");
                let body = &raw[head_end..head_end + clen];
                if let Some((status, text)) = fx.handle(method, path, auth, op, body) {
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

fn app(env: &Env, addr: SocketAddr, ca: &PerRunCa) -> GithubApp<TlsTransport, FixtureSigner> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            ca.cert_der().to_vec(),
        ))
        .unwrap();
    let t = Arc::clone(&env.time);
    GithubApp {
        app_id: APP_ID,
        installation_id: INSTALLATION,
        transport: TlsTransport {
            addr,
            server_name: HOST.into(),
            roots,
        },
        signer: FixtureSigner,
        clock: Arc::new(move || t.load(Ordering::SeqCst)),
        scopes: BTreeSet::from(["contents:read".to_string(), "issues:read".to_string()]),
    }
}

fn fixture(env: &Env, mode: Mode) -> Arc<Fixture> {
    Arc::new(Fixture {
        time: Arc::clone(&env.time),
        mode: Mutex::new(mode),
        tokens: Mutex::new(Vec::new()),
        ops: Mutex::new(Vec::new()),
        lookup: AtomicBool::new(true),
        lookup_drops: AtomicBool::new(false),
        seen: Mutex::new(Vec::new()),
    })
}

fn issue(
    env: &Env,
    gh: &GithubApp<TlsTransport, FixtureSigner>,
) -> Result<WireIssue, crate::provider_client::WireError> {
    let scopes = BTreeSet::from(["contents:read".to_string()]);
    ProviderClient::new(&env.socket).issue(
        gh,
        WireMint {
            session_id: env.session,
            path: "/app/key",
            scopes: &scopes,
            destination: Some("api.example"),
            upstream_lifetime_secs: 3600,
            incarnation_id: [101; 16],
            observed_at: env.time.load(Ordering::SeqCst),
        },
    )
}

/// A store whose policy names the one hour GitHub window explicitly.
fn env_for_github() -> Env {
    start(
        crate::provider::RevocationMode::Supported,
        true,
        false,
        3600,
    )
}

#[test]
fn an_installation_token_is_minted_through_the_wire_with_the_providers_own_expiry() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::Honest);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    let WireIssue::Accepted {
        credential,
        provider_expires_at,
        local_expires_at,
        ..
    } = issue(&env, &gh).unwrap()
    else {
        panic!("not accepted");
    };
    assert_eq!(provider_expires_at, 1_000 + 3600, "GitHub's own expiry");
    assert!(local_expires_at < provider_expires_at);
    assert!(credential.secret.starts_with(b"ghs_FIXTURE_TOKEN_"));
    // The JWT went to the token endpoint only. The token never did.
    let seen = fx.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].2, "jwt");
    // Core and the lease list know the expiry and a digest, never the token.
    let leases = ProviderClient::new(&env.socket).leases().unwrap();
    assert_eq!(leases[0].provider_expires_at, 1_000 + 3600);
    assert_eq!(leases[0].granted_scopes, vec!["contents:read".to_string()]);
    let disk = crate::provider_wire::provider_wire_tests::dir_bytes(&env);
    assert!(!disk.windows(18).any(|w| w == b"ghs_FIXTURE_TOKEN_"));
}

#[test]
fn a_grant_broader_than_asked_is_rejected_and_the_token_is_revoked_at_the_provider() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::BroaderPermissions);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    match issue(&env, &gh).unwrap() {
        WireIssue::Rejected { revoke, .. } => {
            assert_eq!(revoke, Some(RevokeOutcome::Confirmed));
        }
        _ => panic!("a broader grant must be rejected"),
    }
    assert!(
        fx.tokens.lock().unwrap()[0].1,
        "the provider token is revoked"
    );
    let seen = fx.seen.lock().unwrap().clone();
    assert_eq!(seen.last().unwrap().0, "DELETE");
    assert_eq!(
        seen.last().unwrap().2,
        "token",
        "revoked with the token itself"
    );
    let l = &ProviderClient::new(&env.socket).leases().unwrap()[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_REJECTED);
    assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_CONFIRMED);
}

#[test]
fn a_longer_expiry_than_reserved_is_rejected_and_revoked() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::LongerExpiry);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    assert!(matches!(
        issue(&env, &gh).unwrap(),
        WireIssue::Rejected { .. }
    ));
    assert!(fx.tokens.lock().unwrap()[0].1);
}

#[test]
fn a_refused_jwt_is_not_issued_and_a_lost_answer_is_unknown_and_never_retried() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::Unauthorized);
    // Like real GitHub, this server cannot say what an operation created.
    fx.lookup.store(false, Ordering::SeqCst);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    assert!(matches!(issue(&env, &gh).unwrap(), WireIssue::NotIssued));
    assert!(fx.tokens.lock().unwrap().is_empty());

    // The server creates a token and the answer is lost: core records an
    // unknown outcome with its latest possible exposure and blocks a blind retry.
    *fx.mode.lock().unwrap() = Mode::DropAfterCreate;
    match issue(&env, &gh).unwrap() {
        WireIssue::Unknown { exposure_until } => assert!(exposure_until >= 1_000),
        _ => panic!("a lost answer must be unknown"),
    }
    assert_eq!(fx.tokens.lock().unwrap().len(), 1);
    *fx.mode.lock().unwrap() = Mode::Honest;
    assert!(
        issue(&env, &gh).is_err(),
        "no blind retry while the outcome is unknown"
    );
    assert_eq!(
        fx.tokens.lock().unwrap().len(),
        1,
        "no second mint reached the provider"
    );

    // A server error is ambiguous too.
    let env2 = env_for_github();
    let fx2 = fixture(&env2, Mode::ServerError);
    fx2.lookup.store(false, Ordering::SeqCst);
    let (addr2, ca2) = serve(Arc::clone(&fx2));
    let gh2 = app(&env2, addr2, &ca2);
    assert!(matches!(
        issue(&env2, &gh2).unwrap(),
        WireIssue::Unknown { .. }
    ));
}

#[test]
fn an_untrusted_server_certificate_sends_no_request() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::Honest);
    let (addr, _ca) = serve(Arc::clone(&fx));
    let other = PerRunCa::generate().unwrap();
    let gh = app(&env, addr, &other);
    assert!(matches!(issue(&env, &gh).unwrap(), WireIssue::NotIssued));
    assert!(
        fx.seen.lock().unwrap().is_empty(),
        "the JWT must not be sent to a server that failed validation"
    );
}

#[test]
fn a_scope_that_is_not_a_permission_level_is_never_sent() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::Honest);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    let intent = crate::provider::MintIntent {
        operation_id: [1; 16],
        session_id: [2; 16],
        identity: "github".into(),
        path: "/app/key".into(),
        scopes: BTreeSet::from(["contents:admin".to_string()]),
        requested_upstream_secs: 3600,
        issued_at: 1_000,
        deadline: 1_010,
    };
    assert_eq!(gh.mint(&intent).err(), Some(ProviderError::NotIssued));
    assert!(fx.seen.lock().unwrap().is_empty());
}

#[test]
fn utc_parsing_matches_known_instants_and_refuses_other_shapes() {
    assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_utc("2026-11-15T00:00:00Z"), Some(1_794_700_800));
    assert_eq!(utc(1_794_700_800), "2026-11-15T00:00:00Z");
    assert_eq!(parse_utc("2026-11-15 00:00:00"), None);
    assert_eq!(parse_utc("2026-13-15T00:00:00Z"), None);
}

#[test]
fn defeat_run_without_the_core_validator_the_broader_grant_stays_usable() {
    let env = start(crate::provider::RevocationMode::Supported, true, true, 3600);
    let fx = fixture(&env, Mode::BroaderPermissions);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    assert!(
        matches!(issue(&env, &gh).unwrap(), WireIssue::Accepted { .. }),
        "the unsafe variant accepts a broader grant"
    );
    assert!(
        !fx.tokens.lock().unwrap()[0].1,
        "and the token is never revoked"
    );
}

/// The adapter with `inspect` switched off: what the broker did before inspect
/// reconciliation existed.
struct NoInspect<'a>(&'a GithubApp<TlsTransport, FixtureSigner>);

impl ProviderAdapter for NoInspect<'_> {
    fn capabilities(&self, identity: &str) -> Option<ProviderCapabilities> {
        self.0.capabilities(identity)
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        self.0.mint(intent)
    }

    fn revoke(&self, handle: &[u8], operation_id: &[u8; 16]) -> RevokeOutcome {
        self.0.revoke(handle, operation_id)
    }
}

fn issue_with(
    env: &Env,
    adapter: &dyn ProviderAdapter,
) -> Result<WireIssue, crate::provider_client::WireError> {
    let scopes = BTreeSet::from(["contents:read".to_string()]);
    ProviderClient::new(&env.socket).issue(
        adapter,
        WireMint {
            session_id: env.session,
            path: "/app/key",
            scopes: &scopes,
            destination: Some("api.example"),
            upstream_lifetime_secs: 3600,
            incarnation_id: [101; 16],
            observed_at: env.time.load(Ordering::SeqCst),
        },
    )
}

#[test]
fn a_lost_mint_reply_is_found_by_inspect_and_the_token_is_revoked_at_the_provider() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::DropAfterCreate);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    let WireIssue::Found { revoke, handle, .. } = issue(&env, &gh).unwrap() else {
        panic!("inspect must find the token the lost reply left");
    };
    assert_eq!(revoke, RevokeOutcome::Confirmed);
    assert!(handle.starts_with(b"ghs_FIXTURE_TOKEN_"));
    assert!(fx.tokens.lock().unwrap()[0].1, "the token is revoked");
    // Inspect asked with the App JWT, and the revoke used the token itself.
    let seen = fx.seen.lock().unwrap().clone();
    let kinds: Vec<(&str, &str)> = seen.iter().map(|s| (s.0.as_str(), s.2)).collect();
    assert_eq!(
        kinds,
        [("POST", "jwt"), ("GET", "jwt"), ("DELETE", "token")]
    );
    // Core recorded the unknown lease with the found credential, revoked.
    let l = &ProviderClient::new(&env.socket).leases().unwrap()[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_UNKNOWN);
    assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_CONFIRMED);
    assert_eq!(l.provider_expires_at, 1_000 + 3600);
    // Revoked, so the session may mint again.
    *fx.mode.lock().unwrap() = Mode::Honest;
    assert!(matches!(
        issue(&env, &gh).unwrap(),
        WireIssue::Accepted { .. }
    ));
    // Neither core's files nor its journal hold the token.
    let disk = crate::provider_wire::provider_wire_tests::dir_bytes(&env);
    assert!(!disk.windows(18).any(|w| w == b"ghs_FIXTURE_TOKEN_"));
}

#[test]
fn a_mint_that_never_created_a_token_is_closed_by_inspect() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::DropBeforeCreate);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    assert!(matches!(
        issue(&env, &gh).unwrap(),
        WireIssue::Closed { .. }
    ));
    assert!(fx.tokens.lock().unwrap().is_empty());
    let l = &ProviderClient::new(&env.socket).leases().unwrap()[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_NOT_ISSUED);
    *fx.mode.lock().unwrap() = Mode::Honest;
    assert!(matches!(
        issue(&env, &gh).unwrap(),
        WireIssue::Accepted { .. }
    ));
}

#[test]
fn an_inspect_that_times_out_stays_unknown_and_the_lease_is_shown_unknown() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::DropAfterCreate);
    fx.lookup_drops.store(true, Ordering::SeqCst);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    match issue(&env, &gh).unwrap() {
        WireIssue::Unknown { exposure_until } => assert!(exposure_until >= 1_000),
        _ => panic!("a failed inspect must stay unknown"),
    }
    assert!(!fx.tokens.lock().unwrap()[0].1, "nothing revoked it");
    let l = &ProviderClient::new(&env.socket).leases().unwrap()[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_UNKNOWN);
    assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_NONE);
    assert!(l.provider_expires_at >= 1_000);
    assert!(crate::provider_client::display_lease(l).contains("state=unknown"));
    *fx.mode.lock().unwrap() = Mode::Honest;
    assert!(
        issue(&env, &gh).is_err(),
        "no blind retry while the outcome is unknown"
    );
}

#[test]
fn defeat_run_without_the_inspect_call_the_lost_token_stays_live() {
    let env = env_for_github();
    let fx = fixture(&env, Mode::DropAfterCreate);
    let (addr, ca) = serve(Arc::clone(&fx));
    let gh = app(&env, addr, &ca);
    assert!(matches!(
        issue_with(&env, &NoInspect(&gh)).unwrap(),
        WireIssue::Unknown { .. }
    ));
    assert!(
        !fx.tokens.lock().unwrap()[0].1,
        "with inspect disabled the token is never revoked"
    );
    assert!(
        fx.seen.lock().unwrap().iter().all(|s| s.0 != "GET"),
        "no inspect request was made"
    );
}
