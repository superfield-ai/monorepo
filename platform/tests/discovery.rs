//! The agent discovery document: served open at its well-known path, identical to the versioned file in
//! `contracts/`, naming the claim endpoint and key requirements, and carrying no credential. Everything runs
//! against the real binary over a real socket.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BOOTSTRAP: &str = "0123456789abcdef0123456789abcdef";
const PATH: &str = "/.well-known/superfield-agent.json";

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
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let child = Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .env("PLATFORM_TOKEN", BOOTSTRAP)
        .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
        .env("PLATFORM_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let api = Api { child, port };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return api;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("API did not start");
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("platform-discovery-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn request(port: u16, method: &str, path: &str, bearer: Option<&str>) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Accept: application/json\r\nContent-Length: 0\r\n\r\n"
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

fn header<'a>(reply: &'a str, name: &str) -> Option<&'a str> {
    let head = reply.split("\r\n\r\n").next().unwrap_or("");
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(": ")?;
        n.eq_ignore_ascii_case(name).then_some(v)
    })
}

fn body(reply: &str) -> &str {
    reply.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
}

fn source_document() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("contracts/agent-discovery.v1.json");
    std::fs::read_to_string(path).expect("the versioned document in contracts/")
}

#[test]
fn the_discovery_document_is_served_open_and_matches_the_versioned_file() {
    let dir = scratch("served");
    let api = start(&dir);
    let p = api.port;

    let reply = request(p, "GET", PATH, None);
    assert_eq!(status(&reply), 200, "{reply}");
    assert_eq!(header(&reply, "content-type"), Some("application/json"));
    assert_eq!(header(&reply, "superfield-protocol-version"), Some("1"));
    assert!(header(&reply, "cache-control").is_some_and(|v| v.contains("public")));

    // The served bytes are the versioned file, so the document is static and reviewable in the repository.
    assert_eq!(body(&reply), source_document());

    let doc: serde_json::Value = serde_json::from_str(body(&reply)).expect("JSON body");
    assert_eq!(doc["protocol"], "superfield-agent-onboarding");
    assert_eq!(doc["protocol_version"], "1");

    // It names the claim endpoint.
    assert_eq!(doc["claim"]["challenge_path"], "/v1/claims/challenges");
    assert_eq!(doc["claim"]["challenge_method"], "POST");
    assert_eq!(doc["claim"]["submit_path"], "/v1/claims");
    assert_eq!(doc["claim"]["submit_method"], "POST");
    assert_eq!(doc["claim"]["proof"], "signed-fresh-challenge");

    // It names the key requirements.
    assert_eq!(doc["key"]["provider"], "ccsd");
    assert_eq!(doc["key"]["algorithm"], "ES256");
    assert_eq!(doc["key"]["curve"], "P-256");
    assert_eq!(doc["key"]["exportable"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_document_does_not_depend_on_or_leak_a_credential() {
    let dir = scratch("authority");
    let api = start(&dir);
    let p = api.port;

    let anonymous = request(p, "GET", PATH, None);
    let with_bootstrap = request(p, "GET", PATH, Some(BOOTSTRAP));
    let with_garbage = request(p, "GET", PATH, Some("not-a-token"));
    for reply in [&anonymous, &with_bootstrap, &with_garbage] {
        assert_eq!(status(reply), 200, "{reply}");
        // The same bytes for every caller: the document is static and carries nothing about the caller.
        assert_eq!(body(reply), body(&anonymous));
        assert!(!reply.contains(BOOTSTRAP), "the bootstrap token leaked");
    }
    let doc: serde_json::Value = serde_json::from_str(body(&anonymous)).unwrap();
    fn walk(v: &serde_json::Value) {
        if let Some(map) = v.as_object() {
            for (k, v) in map {
                assert!(
                    !["token", "secret", "private_key", "bearer"].contains(&k.as_str()),
                    "credential-shaped key {k}"
                );
                walk(v);
            }
        }
        if let Some(list) = v.as_array() {
            list.iter().for_each(walk);
        }
    }
    walk(&doc);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_versioned_document_is_open_and_other_methods_and_paths_fail() {
    let dir = scratch("failure");
    let api = start(&dir);
    let p = api.port;

    // A known path with another method is refused, not served.
    assert_eq!(status(&request(p, "POST", PATH, None)), 405);

    // Nothing else under .well-known is open. A neighbour path or a trailing segment still needs a token.
    assert_eq!(
        status(&request(p, "GET", "/.well-known/other.json", None)),
        401
    );
    assert_eq!(
        status(&request(
            p,
            "GET",
            "/.well-known/superfield-agent.json/extra",
            None
        )),
        401
    );
    assert_eq!(status(&request(p, "GET", "/.well-known/", None)), 401);

    // The origin document never promises claims, because the origin cannot know whether a database is
    // configured. The claim routes are open and need no token, and an empty claim is refused, never answered.
    // tests/claims.rs covers a server that takes claims.
    let doc: serde_json::Value =
        serde_json::from_str(body(&request(p, "GET", PATH, None))).unwrap();
    assert_eq!(doc["claim"]["available"], false);
    let challenge = doc["claim"]["challenge_path"].as_str().unwrap();
    let submit = doc["claim"]["submit_path"].as_str().unwrap();
    assert_eq!(status(&request(p, "POST", challenge, None)), 400);
    assert_eq!(status(&request(p, "POST", submit, None)), 400);
    let _ = std::fs::remove_dir_all(&dir);
}
