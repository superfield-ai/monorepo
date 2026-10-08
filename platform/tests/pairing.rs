//! Browser rendezvous against the real binary over a real socket: the bootstrap page, a deterministic pairing
//! address from the installation key, the pairing page and its discovery document, and expiry.
//!
//! No test browser runs here. The test plays the browser's part: it makes a P-256 key, exports the public
//! point, and registers it the way the bootstrap script does.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BOOTSTRAP: &str = "0123456789abcdef0123456789abcdef";
const NO_HUMANS: &str = "No humans allowed: point your agent to this page.";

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

fn start(tag: &str, ttl: Option<&str>) -> Api {
    let dir = std::env::temp_dir().join(format!("platform-pairing-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.env("PLATFORM_TOKEN", BOOTSTRAP)
        .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
        .env("PLATFORM_DATA_DIR", &dir)
        .env("PLATFORM_PUBLIC_ORIGIN", "https://app.superfield.test")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ttl) = ttl {
        cmd.env("PLATFORM_PAIRING_TTL_SECS", ttl);
    }
    let api = Api {
        child: cmd.spawn().unwrap(),
        port,
        dir,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return api;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("API did not start");
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn request(port: u16, method: &str, path: &str, accept: &str, body: &str) -> Reply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAccept: {accept}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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
    // The server may chunk the body. These bodies are small JSON or HTML, so drop chunk size lines.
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
    Reply {
        status,
        head: head.to_string(),
        body,
    }
}

/// What the bootstrap script sends: the public point of a fresh P-256 key, base64url.
fn browser_key() -> (String, String) {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let address = URL_SAFE_NO_PAD.encode(Sha256::digest(&raw));
    (URL_SAFE_NO_PAD.encode(&raw), address)
}

fn register(port: u16, public_key: &str) -> Reply {
    request(
        port,
        "POST",
        "/v1/pairings",
        "application/json",
        &format!("{{\"public_key\":\"{public_key}\"}}"),
    )
}

#[test]
fn bootstrap_page_is_open_and_holds_no_credential() {
    let api = start("bootstrap", None);
    let page = request(api.port, "GET", "/", "text/html", "");
    assert_eq!(page.status, 200);
    assert!(page.body.contains(NO_HUMANS));
    assert!(page.body.contains("generateKey"));
    assert!(
        page.body.contains("false, [\"sign\", \"verify\"]"),
        "the key must be non-extractable"
    );
    let csp = page.header("content-security-policy").unwrap();
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert_eq!(page.header("cache-control").as_deref(), Some("no-store"));
    for word in [BOOTSTRAP, "Bearer", "private_key"] {
        assert!(!page.body.contains(word), "{word}");
    }
    // Opening the pairing routes did not open anything else.
    let repos = request(api.port, "POST", "/v1/repos", "application/json", "{}");
    assert_eq!(repos.status, 401);
}

#[test]
fn the_same_key_always_gets_the_same_pairing_url() {
    let api = start("stable", None);
    let (key, address) = browser_key();
    let first = register(api.port, &key);
    assert_eq!(first.status, 201, "{}", first.body);
    let first = first.json();
    assert_eq!(first["address"], address.as_str());
    let url = format!("https://app.superfield.test/{address}");
    assert_eq!(first["pairing_url"], url.as_str());

    // A reload registers the same key again: same address, same URL, same expiry.
    let again = register(api.port, &key);
    assert_eq!(again.status, 200);
    assert_eq!(again.json(), first);

    // Another browser gets another address.
    let (other, _) = browser_key();
    assert_ne!(
        register(api.port, &other).json()["address"],
        first["address"]
    );
}

#[test]
fn the_pairing_page_shows_only_the_line_and_the_prompt() {
    let api = start("page", None);
    let (key, address) = browser_key();
    assert_eq!(register(api.port, &key).status, 201);
    let url = format!("https://app.superfield.test/{address}");

    let page = request(api.port, "GET", &format!("/{address}"), "text/html", "");
    assert_eq!(page.status, 200);
    let body = &page.body;
    assert!(body.contains(&format!("<p>{NO_HUMANS}</p>")));
    assert_eq!(body.matches("<p>").count(), 1, "one line of text");
    assert_eq!(body.matches("<textarea").count(), 1, "one prompt");
    let prompt = body
        .split("<textarea id=\"prompt\" readonly>")
        .nth(1)
        .and_then(|r| r.split("</textarea>").next())
        .unwrap();
    assert!(prompt.contains(&url), "{prompt}");
    for word in [BOOTSTRAP, "Bearer", "token", "private"] {
        assert!(!prompt.contains(word), "{word} in the prompt");
    }
    // The page embeds the per-pairing document and links the origin one.
    assert!(body.contains("id=\"superfield-discovery\""));
    assert!(page
        .header("link")
        .unwrap()
        .contains("/.well-known/superfield-agent.json"));

    // An agent that asks for JSON gets the document itself.
    let doc = request(
        api.port,
        "GET",
        &format!("/{address}"),
        "application/json",
        "",
    );
    assert_eq!(doc.status, 200);
    let doc = doc.json();
    assert_eq!(doc["document"], "pairing");
    assert_eq!(doc["pairing"]["address"], address.as_str());
    assert_eq!(doc["pairing"]["url"], url.as_str());
    assert!(doc["pairing"]["expires_at"].as_u64().unwrap() > 0);
    assert_eq!(doc["claim"]["submit_path"], "/v1/claims");
}

#[test]
fn bad_keys_and_unknown_addresses_are_refused() {
    let api = start("refuse", None);
    let (key, _) = browser_key();
    let mut raw = URL_SAFE_NO_PAD.decode(&key).unwrap();
    raw[64] ^= 1;
    assert_eq!(
        register(api.port, &URL_SAFE_NO_PAD.encode(&raw)).status,
        400
    );
    assert_eq!(register(api.port, "short").status, 400);
    assert_eq!(
        request(api.port, "POST", "/v1/pairings", "application/json", "{}").status,
        400
    );
    let (_, unknown) = browser_key();
    assert_eq!(
        request(
            api.port,
            "GET",
            &format!("/{unknown}"),
            "application/json",
            ""
        )
        .status,
        404
    );
}

#[test]
fn an_expired_address_is_refused_and_never_revived() {
    let api = start("expiry", Some("1"));
    let (key, address) = browser_key();
    assert_eq!(register(api.port, &key).status, 201);
    std::thread::sleep(Duration::from_millis(2100));

    let gone = request(
        api.port,
        "GET",
        &format!("/{address}"),
        "application/json",
        "",
    );
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["error"], "pairing_address_expired");
    let page = request(api.port, "GET", &format!("/{address}"), "text/html", "");
    assert_eq!(page.status, 410);
    assert!(!page.body.contains("textarea"));

    // Registering the same key again does not bring the address back. The browser must make a new key.
    let again = register(api.port, &key);
    assert_eq!(again.status, 410);
    let (fresh, _) = browser_key();
    assert_eq!(register(api.port, &fresh).status, 201);
}
