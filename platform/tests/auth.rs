//! The edge's authentication: the bootstrap token only mints, minted tokens carry scopes and expire, and a token
//! from another key is refused. Everything runs against the real binary over a real socket.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const BOOTSTRAP: &str = "0123456789abcdef0123456789abcdef";

struct Api {
    child: Child,
    port: u16,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &PathBuf) -> Api {
    let (child, port) = common::spawn_ready(
        Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
            .env("PLATFORM_TOKEN", BOOTSTRAP)
            .env("PLATFORM_DATA_DIR", dir)
            .stderr(Stdio::null()),
    );
    Api { child, port }
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("platform-auth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn request(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

fn status(reply: &str) -> u16 {
    reply
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

fn mint_reply(port: u16, body: &str) -> String {
    request(port, "POST", "/v1/tokens", Some(BOOTSTRAP), body)
}

fn token_of(reply: &str) -> String {
    let start = reply.find("\"token\":\"").expect("a token in the reply") + 9;
    reply[start..].split('"').next().unwrap().to_string()
}

fn mint(port: u16, scopes: &str) -> String {
    let reply = mint_reply(
        port,
        &format!("{{\"sub\":\"agent-1\",\"scopes\":[{scopes}]}}"),
    );
    assert_eq!(status(&reply), 201, "{reply}");
    token_of(&reply)
}

const REFS_READ: &str = "/git/acme/none.git/info/refs?service=git-upload-pack";
const REFS_WRITE: &str = "/git/acme/none.git/info/refs?service=git-receive-pack";
const NEW_REPO: &str = r#"{"owner":"acme","name":"scoped"}"#;

#[test]
fn the_bootstrap_token_only_mints_and_a_minted_token_cannot_mint() {
    let dir = scratch("bootstrap");
    let api = start(&dir);
    let p = api.port;

    // The bootstrap token is not a credential for anything else.
    assert_eq!(
        status(&request(p, "POST", "/v1/repos", Some(BOOTSTRAP), NEW_REPO)),
        401
    );
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(BOOTSTRAP), "")),
        401
    );
    // Minting needs it, and only it.
    assert_eq!(status(&request(p, "POST", "/v1/tokens", None, "{}")), 401);
    let agent = mint(p, "\"repo:create\",\"git:read\",\"git:write\"");
    assert_eq!(
        status(&request(p, "POST", "/v1/tokens", Some(&agent), "{}")),
        401
    );
    // Another spelling of the path is no way around the bootstrap check (MELT-N-1). Each odd spelling, with an agent
    // token or with none, answers 401 or 404 and mints nothing, even with a body that would mint.
    let wants = r#"{"sub":"other-tenant","scopes":["repo:create","git:read","git:write","deploy:operate"]}"#;
    for path in [
        "/v1/tokens/",
        "//v1/tokens",
        "/v1//tokens",
        "/v1/./tokens",
        "/v1/x/../tokens",
        "/./v1/tokens",
    ] {
        for bearer in [Some(agent.as_str()), None] {
            let reply = request(p, "POST", path, bearer, wants);
            let code = status(&reply);
            assert!(code == 401 || code == 404, "{path} {bearer:?}: {reply}");
            assert!(
                !reply.contains("\"token\""),
                "{path} minted a token: {reply}"
            );
        }
    }
    // Health stays open.
    assert_eq!(status(&request(p, "GET", "/health", None, "")), 200);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scopes_decide_what_a_token_may_do() {
    let dir = scratch("scopes");
    let api = start(&dir);
    let p = api.port;
    let reader = mint(p, "\"git:read\"");
    let creator = mint(p, "\"repo:create\"");
    let writer = mint(p, "\"git:write\"");

    // Creating a repository needs repo:create.
    assert_eq!(
        status(&request(p, "POST", "/v1/repos", Some(&reader), NEW_REPO)),
        403
    );
    assert_eq!(
        status(&request(p, "POST", "/v1/repos", Some(&writer), NEW_REPO)),
        403
    );
    assert_eq!(
        status(&request(p, "POST", "/v1/repos", Some(&creator), NEW_REPO)),
        201
    );

    // Fetching needs git:read, and pushing needs git:write. The check passes before the repository is looked up, so a
    // missing repository is a 404 for a token that may ask, and a 403 for one that may not.
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(&reader), "")),
        404
    );
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(&creator), "")),
        403
    );
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(&writer), "")),
        403
    );
    assert_eq!(
        status(&request(p, "GET", REFS_WRITE, Some(&writer), "")),
        404
    );
    assert_eq!(
        status(&request(p, "GET", REFS_WRITE, Some(&reader), "")),
        403
    );
    assert_eq!(
        status(&request(
            p,
            "POST",
            "/git/acme/none.git/git-receive-pack",
            Some(&reader),
            ""
        )),
        403
    );
    assert_eq!(
        status(&request(
            p,
            "POST",
            "/git/acme/none.git/git-upload-pack",
            Some(&reader),
            ""
        )),
        404
    );
    // A path the check does not know gets the stronger scope for its method.
    assert_eq!(
        status(&request(
            p,
            "POST",
            "/git/acme/none.git/other",
            Some(&reader),
            ""
        )),
        403
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bad_mint_requests_are_refused_and_lifetimes_are_capped() {
    let dir = scratch("mint");
    let api = start(&dir);
    let p = api.port;
    for body in [
        "not json",
        "{}",
        r#"{"sub":"a","scopes":[]}"#,
        r#"{"sub":"a","scopes":["admin:*"]}"#,
        r#"{"sub":"a","scopes":["git:read"],"ttl_secs":0}"#,
        r#"{"sub":"a","scopes":["git:read"],"ttl_secs":86401}"#,
        r#"{"sub":"a","scopes":["git:read"],"ttl_secs":"soon"}"#,
        r#"{"sub":"../x","scopes":["git:read"]}"#,
        r#"{"sub":"","scopes":["git:read"]}"#,
    ] {
        assert_eq!(status(&mint_reply(p, body)), 400, "{body}");
    }
    let ok = mint_reply(p, r#"{"sub":"a","scopes":["git:read"],"ttl_secs":86400}"#);
    assert_eq!(status(&ok), 201, "{ok}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The clock as fractional seconds, to compare against a whole-second expiry.
fn clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn expires_at(reply: &str) -> u64 {
    let start = reply
        .find("\"expires_at\":")
        .expect("an expiry in the reply")
        + 13;
    reply[start..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

// SCOUT(melt-http-bearer-auth-checks-revocation) ADD: a new test `a_revoked_token_is_refused_at_the_edge` beside
// this one (leave this test as it is): mint a token, revoke it through melt-auth's revocation store, and show the
// next request with it answers 401. `start()` above sets no `MELT_DB_*`, and `RevocationStore::new` needs a
// `melt_pg::Pool`, so the new test needs a Postgres-backed start as tests/claims.rs has (or lives there).
// Defeat: pass the bare Verifier to `auth_layer` again and this test fails.
#[test]
fn an_expired_token_is_refused_and_so_is_one_signed_by_another_key() {
    let dir = scratch("expiry");
    let api = start(&dir);
    let p = api.port;

    // Two tokens from the edge's own key that differ only in expiry, both set from the observed clock. One expires
    // ten minutes from now, the other expired nine seconds ago, so neither check can race a second boundary.
    let key = std::fs::read_to_string(dir.join("signing.key")).unwrap();
    let own = melt_auth::token::Issuer::new(
        p256::ecdsa::SigningKey::from_slice(&hex::decode(key.trim()).unwrap()).unwrap(),
        "platform-1",
    );
    let now = clock() as u64;
    let own_token = |ttl: u64, issued: u64| {
        own.issue(
            &melt_auth::token::IssueRequest::new(
                melt_auth::token::TokenKind::Agent,
                "a",
                ttl,
                issued,
            )
            .scopes(&["git:read"]),
        )
        .unwrap()
        .0
    };
    assert_eq!(
        status(&request(
            p,
            "GET",
            REFS_READ,
            Some(&own_token(600, now)),
            ""
        )),
        404,
        "live"
    );
    assert_eq!(
        status(&request(
            p,
            "GET",
            REFS_READ,
            Some(&own_token(1, now - 10)),
            ""
        )),
        401,
        "expired"
    );

    // A token the edge mints lives its whole ttl from the moment it was asked for, however late in a second.
    let asked = clock();
    let reply = mint_reply(p, r#"{"sub":"a","scopes":["git:read"],"ttl_secs":1}"#);
    assert_eq!(status(&reply), 201, "{reply}");
    let exp = expires_at(&reply);
    assert!(
        exp as f64 >= asked + 1.0,
        "a 1-second token asked for at {asked} expires at {exp}"
    );
    // Once the clock reaches its expiry, the edge refuses it. The wait is computed from the token, not a guess.
    let left = exp as f64 - clock();
    if left > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(left));
    }
    assert!(clock() >= exp as f64);
    let short = token_of(&reply);
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(&short), "")),
        401,
        "the minted token expired"
    );

    // A well-formed token from a key the edge does not hold.
    let other = melt_auth::token::Issuer::new(
        melt_auth::token::generate_signing_key().unwrap(),
        "platform-1",
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (forged, _) = other
        .issue(
            &melt_auth::token::IssueRequest::new(melt_auth::token::TokenKind::Agent, "a", 600, now)
                .scopes(&["git:read", "git:write", "repo:create"]),
        )
        .unwrap();
    assert_eq!(
        status(&request(p, "GET", REFS_READ, Some(&forged), "")),
        401
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_signing_key_survives_a_restart_so_minted_tokens_stay_valid() {
    let dir = scratch("restart");
    let token = {
        let api = start(&dir);
        mint(api.port, "\"git:read\"")
    };
    assert!(dir.join("signing.key").is_file());
    let api = start(&dir);
    assert_eq!(
        status(&request(api.port, "GET", REFS_READ, Some(&token), "")),
        404
    );
    let _ = std::fs::remove_dir_all(&dir);
}
