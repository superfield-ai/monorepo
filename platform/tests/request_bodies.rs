//! Request bodies are read by serde_json into typed structs. A JSON escape reads as the character it names. A
//! value that fails validation is refused by validation, never by a parser quirk. A body with an unknown or
//! missing field is refused with 400. Everything runs against the real binary over a real socket, with no
//! database. The repositories live in a scratch data directory, never in this checkout.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const BOOTSTRAP: &str = "0123456789abcdef0123456789abcdef";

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

fn start(tag: &str) -> Api {
    let dir = std::env::temp_dir().join(format!("platform-bodies-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (child, port) = common::spawn_ready(
        Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        )
        .env("PLATFORM_TOKEN", BOOTSTRAP)
        .env("PLATFORM_DATA_DIR", &dir)
        .env("PLATFORM_PUBLIC_ORIGIN", "https://app.superfield.test")
        .stderr(Stdio::null()),
    );
    Api { child, port, dir }
}

/// The status and the body of one request.
fn post(port: u16, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "POST {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let (head, rest) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    // The server may chunk the body. These bodies are small, so drop the chunk size lines.
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        rest.split("\r\n")
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
            .join("")
    } else {
        rest.to_string()
    };
    (status, body)
}

fn mint(port: u16) -> String {
    let (status, body) = post(
        port,
        "/v1/tokens",
        Some(BOOTSTRAP),
        r#"{"sub":"tester","scopes":["repo:create"]}"#,
    );
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    doc["token"].as_str().unwrap().to_string()
}

/// Every character of `text` as a JSON `\uXXXX` escape.
fn escaped(text: &str) -> String {
    text.chars()
        .map(|c| format!("\\u{:04x}", c as u32))
        .collect()
}

#[test]
fn a_repository_name_with_json_escapes_is_read_as_its_characters() {
    let api = start("repos");
    let token = mint(api.port);
    let create = |body: &str| post(api.port, "/v1/repos", Some(&token), body);

    // The defeat run: the hand-written reader this replaced refused every backslash, so this was a 400.
    let (status, body) = create(r#"{"owner":"acme","name":"a\u0062c"}"#);
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(doc["name"], "abc");
    assert_eq!(doc["git_path"], "/git/acme/abc.git");
    assert!(api.dir.join("repos/acme/abc.git/HEAD").is_file());

    // An escaped quote, a line break, or a non-ASCII letter parses. Validation then refuses it.
    for body in [
        r#"{"owner":"a\"b","name":"x"}"#,
        r#"{"owner":"acme","name":"x\nacme\ny"}"#,
        r#"{"owner":"acme","name":"caf\u00e9"}"#,
        "{\"owner\":\"acme\",\"name\":\"caf\u{e9}\"}",
    ] {
        assert_eq!(
            create(body),
            (400, "invalid owner or name".to_string()),
            "{body}"
        );
    }

    // An unknown field, a missing name, or a name of the wrong type is a body of the wrong shape.
    for body in [
        r#"{"owner":"acme","name":"x","private":true}"#,
        r#"{"owner":"acme"}"#,
        r#"{"owner":"acme","name":7}"#,
    ] {
        assert_eq!(
            create(body),
            (400, "the body is a name and an optional owner".to_string()),
            "{body}"
        );
    }
    for body in ["", "not json", r#"{"owner":"acme","name":"x""#] {
        assert_eq!(
            create(body),
            (400, "the body must be JSON".to_string()),
            "{body}"
        );
    }
}

#[test]
fn a_pairing_key_with_json_escapes_registers_like_the_plain_key() {
    let api = start("pairings");
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let (public_key, address) = (
        URL_SAFE_NO_PAD.encode(&raw),
        URL_SAFE_NO_PAD.encode(Sha256::digest(&raw)),
    );
    let register = |body: &str| post(api.port, "/v1/pairings", None, body);

    // The defeat run: the hand-written reader this replaced refused every backslash, so this was a 400.
    let (status, body) = register(&format!("{{\"public_key\":\"{}\"}}", escaped(&public_key)));
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(doc["address"], address.as_str());
    // The same key, written plainly, is the same live address.
    let (status, body) = register(&format!("{{\"public_key\":\"{public_key}\"}}"));
    assert_eq!(status, 200, "{body}");

    // A non-ASCII letter or an escaped quote parses. The worker's key check then refuses it.
    for body in [
        format!("{{\"public_key\":\"{public_key}\u{e9}\"}}"),
        format!("{{\"public_key\":\"{public_key}\\\"\"}}"),
    ] {
        assert_eq!(
            register(&body),
            (400, "public_key is not a P-256 point".to_string()),
            "{body}"
        );
    }
    for body in [
        format!("{{\"public_key\":\"{public_key}\",\"name\":\"x\"}}"),
        "{}".to_string(),
    ] {
        assert_eq!(
            register(&body),
            (400, "the body is one public_key".to_string()),
            "{body}"
        );
    }
}

#[test]
fn claim_bodies_are_typed_and_refuse_unknown_fields() {
    let api = start("claims");
    let challenge = |body: &str| post(api.port, "/v1/claims/challenges", None, body);
    let code = |(status, body): (u16, String)| {
        let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
        (status, doc["error"].as_str().unwrap_or("").to_string())
    };

    // A well-shaped body with escapes reaches the worker. Without a database the worker refuses claims.
    let ok = r#"{"pairing_address":"a\u0062c","public_key":"x\"y\nz","recovery_public_key":"r"}"#;
    assert_eq!(code(challenge(ok)), (503, "claims_unavailable".to_string()));
    // A claim challenge names the owner's recovery key: without it the body is refused before the worker.
    for body in [
        r#"{"pairing_address":"abc","public_key":"x","recovery_public_key":"r","origin":"https://evil.test"}"#,
        r#"{"pairing_address":"abc","public_key":"x"}"#,
        r#"{"pairing_address":"abc"}"#,
        r#"{"pairing_address":"abc","public_key":7,"recovery_public_key":"r"}"#,
    ] {
        assert_eq!(
            code(challenge(body)),
            (
                400,
                "pairing_address_public_key_and_recovery_public_key_required".to_string()
            ),
            "{body}"
        );
    }
    // A claim submission carries the recovery key's proof: without it the body is refused before the worker.
    let submit = |body: &str| post(api.port, "/v1/claims", None, body);
    for body in [
        r#"{"claim_id":"a","public_key":"b","signature":"c"}"#,
        r#"{"claim_id":"a","public_key":"b","signature":"c","recovery_proof":{"challenge_id":"d"}}"#,
    ] {
        assert_eq!(
            code(submit(body)),
            (
                400,
                "claim_id_public_key_signature_and_recovery_proof_required".to_string()
            ),
            "{body}"
        );
    }
    let whole = r#"{"claim_id":"a","public_key":"b","signature":"c","recovery_proof":{"challenge_id":"d","public_key":"e","signature":"f"}}"#;
    assert_eq!(code(submit(whole)), (503, "claims_unavailable".to_string()));
    assert_eq!(
        code(challenge("not json")),
        (400, "body_must_be_json".to_string())
    );
    let extra = r#"{"challenge_id":"a","public_key":"b","signature":"c","agent_id":"d"}"#;
    assert_eq!(
        code(post(api.port, "/v1/sessions", None, extra)),
        (
            400,
            "challenge_id_public_key_and_signature_required".to_string()
        )
    );
}

#[test]
fn token_bodies_are_typed_and_refuse_unknown_fields() {
    let api = start("tokens");
    let mint = |body: &str| post(api.port, "/v1/tokens", Some(BOOTSTRAP), body).0;
    assert_eq!(mint(r#"{"sub":"a\u0062","scopes":["git\u003aread"]}"#), 201);
    assert_eq!(
        mint(r#"{"sub":"ab","scopes":["git:read"],"admin":true}"#),
        400
    );
}
