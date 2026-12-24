//! Serving, headers, the previous bundle, forwarding and every start refusal, on real loopback sockets. Bundles are
//! signed with a P-256 key made in memory. Never skips.

#[path = "../../melt-web-bundle/tests/support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use melt_http::{Request, Router, Server};
use melt_web_bundle::{sign, SignOptions};
#[cfg(debug_assertions)]
use melt_web_host::{Config, Defeat, Host};
use support::*;

const HASH_A: &str = "'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='";
const HASH_B: &str = "'sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ='";

const INDEX_NOW: &[u8] = b"<!doctype html><title>now</title>";

fn csp_json() -> Vec<u8> {
    format!("{{\"script-src\": [\"{HASH_A}\", \"{HASH_B}\"]}}").into_bytes()
}

fn csp_header() -> String {
    format!(
        "default-src 'self'; script-src 'self' {HASH_A} {HASH_B}; style-src 'self'; connect-src 'self'; \
         img-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'self'"
    )
}

/// A signer, its public key file, and a directory to sign bundles into.
struct World {
    tmp: TempDir,
    signer: TestSigner,
    key: PathBuf,
}

impl World {
    fn new() -> World {
        let tmp = TempDir::new().unwrap();
        let signer = TestSigner::new();
        let key = tmp.path().join("trusted.pem");
        signer.write_public_pem(&key);
        World { tmp, signer, key }
    }

    /// Writes `files` as the signed bundle `<tmp>/<dir>` without `sign`, so it may hold a file `sign` refuses.
    fn unchecked(&mut self, dir: &str, version: u64, files: &[(&str, &[u8])]) -> PathBuf {
        let out = self.tmp.path().join(dir);
        let options = SignOptions {
            version,
            ..golden_options()
        };
        write_bundle(&out, files, &options, &mut self.signer);
        out
    }

    /// Signs `files` as `<tmp>/<dir>`, version `version`.
    fn bundle(&mut self, dir: &str, version: u64, files: &[(&str, &[u8])]) -> PathBuf {
        let dist = self.tmp.path().join(format!("{dir}-dist"));
        let out = self.tmp.path().join(dir);
        write_dist(&dist, files);
        let options = SignOptions {
            version,
            ..golden_options()
        };
        sign(&dist, &out, &options, &mut self.signer).unwrap();
        out
    }

    fn current(&mut self) -> PathBuf {
        let csp = csp_json();
        self.bundle(
            "current",
            7,
            &[
                ("index.html", INDEX_NOW),
                ("csp.json", &csp),
                ("index-0a1b2c3d.js", b"now();"),
                ("style-0a1b2c3d.css", b"body{}"),
                ("favicon.svg", b"<svg/>"),
            ],
        )
    }

    /// A good bundle under another directory and version.
    fn current_as(&mut self, dir: &str, version: u64) -> PathBuf {
        let csp = csp_json();
        self.bundle(
            dir,
            version,
            &[("index.html", INDEX_NOW), ("csp.json", &csp)],
        )
    }

    fn previous(&mut self) -> PathBuf {
        let csp = csp_json();
        self.bundle(
            "previous",
            6,
            &[
                ("index.html", b"<!doctype html><title>before</title>"),
                ("csp.json", &csp),
                ("index-9f8e7d6c.js", b"before();"),
                ("index-0a1b2c3d.js", b"a stale copy"),
                ("only-before.svg", b"old"),
            ],
        )
    }

    /// Replaces the manifest of `bundle` and signs the new bytes with the trusted key.
    fn resign(&self, bundle: &Path, manifest: &[u8]) {
        use base64::Engine as _;
        let signature = self.signer.sign_raw(&ccsd_bytes(manifest));
        std::fs::write(bundle.join("manifest.json"), manifest).unwrap();
        std::fs::write(
            bundle.join("manifest.sig"),
            format!(
                "es256 {} {}\n",
                self.signer.fingerprint(),
                base64::engine::general_purpose::STANDARD.encode(signature)
            ),
        )
        .unwrap();
    }
}

/// The command line of a host. `listen` and `upstream` are addresses.
fn args(world: &World, bundle: &Path, listen: &str, upstream: &str) -> Vec<String> {
    [
        "--listen",
        listen,
        "--bundle",
        bundle.to_str().unwrap(),
        "--trusted-key",
        world.key.to_str().unwrap(),
        "--env",
        "dev",
        "--name",
        "web",
        "--api-upstream",
        &format!("http://{upstream}"),
    ]
    .map(str::to_string)
    .to_vec()
}

/// A running `melt-web-host` process.
struct Running {
    child: Child,
    address: SocketAddr,
    line: String,
}

impl Running {
    fn start(args: &[String]) -> Running {
        let mut child =
            Command::new(&*std::env::var("CARGO_BIN_EXE_melt-web-host").unwrap().leak())
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let Some(address) = line.trim_end().rsplit_once("listen=").map(|(_, a)| a) else {
            let _ = child.kill();
            let mut err = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("the host did not start: {line:?} {err}");
        };
        let address = address.parse().unwrap();
        Running {
            child,
            address,
            line,
        }
    }

    fn get(&self, path: &str) -> Answer {
        call(self.address, "GET", path, &[], b"")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Answer {
    status: u16,
    /// Names in lower case, each with every value it had.
    headers: BTreeMap<String, Vec<String>>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        let values = self.headers.get(name)?;
        assert_eq!(values.len(), 1, "{name}: {values:?}");
        Some(&values[0])
    }
}

/// One HTTP/1.1 request, written byte for byte so the path reaches the host as it stands.
fn call(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Answer {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: web.test\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        headers
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(value.trim().to_string());
    }
    Answer {
        status: status.parse().unwrap(),
        headers,
        body: raw[end + 4..].to_vec(),
    }
}

fn assert_guarded(answer: &Answer, what: &str) {
    assert_eq!(
        answer.header("content-security-policy"),
        Some(csp_header().as_str()),
        "{what}"
    );
    assert_eq!(
        answer.header("x-content-type-options"),
        Some("nosniff"),
        "{what}"
    );
}

/// A port nothing listens on.
const DEAD: &str = "127.0.0.1:1";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

#[test]
fn the_index_is_served_uncached_with_the_exact_policy() {
    let mut world = World::new();
    let bundle = world.current();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    for want in [
        "environment=dev",
        "name=web",
        "version=7",
        "build_id=2026.11.23-1",
        &format!("key={}", world.signer.fingerprint()),
    ] {
        assert!(host.line.contains(want), "{want}: {}", host.line);
    }
    for path in ["/", "/index.html", "/?q=1"] {
        let answer = host.get(path);
        assert_eq!(answer.status, 200, "{path}");
        assert_eq!(answer.body, INDEX_NOW, "{path}");
        assert_eq!(answer.header("cache-control"), Some("no-cache"), "{path}");
        assert_eq!(
            answer.header("content-type"),
            Some("text/html; charset=utf-8")
        );
        assert_guarded(&answer, path);
    }
    let head = call(host.address, "HEAD", "/", &[], b"");
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(
        head.header("content-length"),
        Some(INDEX_NOW.len().to_string().as_str())
    );
    assert_guarded(&head, "HEAD /");
    for method in ["POST", "PUT", "DELETE", "OPTIONS", "TRACE"] {
        let answer = call(host.address, method, "/", &[], b"");
        assert_eq!(answer.status, 405, "{method}");
        assert_guarded(&answer, method);
    }
}

#[test]
fn hashed_assets_are_immutable_and_the_previous_release_answers_only_for_them() {
    let mut world = World::new();
    let bundle = world.current();
    let previous = world.previous();
    let mut line = args(&world, &bundle, "127.0.0.1:0", DEAD);
    line.extend(["--previous".into(), previous.display().to_string()]);
    let host = Running::start(&line);

    for (path, body, kind, cache) in [
        (
            "/index-0a1b2c3d.js",
            "now();",
            "text/javascript; charset=utf-8",
            IMMUTABLE,
        ),
        (
            "/style-0a1b2c3d.css",
            "body{}",
            "text/css; charset=utf-8",
            IMMUTABLE,
        ),
        ("/favicon.svg", "<svg/>", "image/svg+xml", "no-cache"),
        // Only in the previous release.
        (
            "/index-9f8e7d6c.js",
            "before();",
            "text/javascript; charset=utf-8",
            IMMUTABLE,
        ),
    ] {
        let answer = host.get(path);
        assert_eq!(answer.status, 200, "{path}");
        assert_eq!(answer.body, body.as_bytes(), "{path}");
        assert_eq!(answer.header("content-type"), Some(kind), "{path}");
        assert_eq!(answer.header("cache-control"), Some(cache), "{path}");
        assert_guarded(&answer, path);
    }
    assert_eq!(host.get("/").body, INDEX_NOW);
    assert_eq!(host.get("/index.html").body, INDEX_NOW);
    for path in [
        "/only-before.svg",
        "/nothing",
        "/index-ffffffff.js",
        "/assets/index-0a1b2c3d.js",
        "/index%2Ehtml",
        "/manifest.json",
        "/manifest.sig",
    ] {
        let answer = host.get(path);
        assert_eq!(answer.status, 404, "{path}");
        assert_eq!(answer.header("cache-control"), None, "{path}");
        assert_guarded(&answer, path);
    }
}

#[test]
fn hidden_paths_answer_404() {
    let mut world = World::new();
    let bundle = world.current();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    for path in [
        "/.env",
        "/%2Eenv",
        "/%2eenv",
        "/assets/.git/config",
        "/assets/%2Egit/config",
        "/assets%2F.git%2Fconfig",
        "/.well-known/security.txt",
    ] {
        let answer = host.get(path);
        assert_eq!(answer.status, 404, "{path}");
        assert_guarded(&answer, path);
    }
    // melt-http itself refuses a dot segment, before the host sees it.
    for path in ["/..", "/%2e%2e/.env", "/assets/../.env", "/%2E/index.html"] {
        assert_eq!(host.get(path).status, 404, "{path}");
    }
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    headers: BTreeMap<String, Vec<String>>,
    body: Vec<u8>,
}

/// A request header that asks the fake API for one `Cache-Control` header with its value.
const SEND_CACHE_CONTROL: &str = "x-send-cache-control";

/// A fake API server on loopback that records each request. Its answer has no `Cache-Control` unless the request
/// asks for one.
fn upstream() -> (SocketAddr, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let (ready, address) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            ready.send(listener.local_addr().unwrap()).unwrap();
            // The stand-in takes the same path shapes the host forwards.
            let server = Server::new(Router::new()).forward_prefix("/api/");
            let server = server.layer(Arc::new(move |req: Request, _| {
                let record = record.clone();
                Box::pin(async move {
                    let method = req.head.method.to_string();
                    let target = req.head.uri.to_string();
                    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for (name, value) in &req.head.headers {
                        headers
                            .entry(name.to_string())
                            .or_default()
                            .push(value.to_str().unwrap().to_string());
                    }
                    let asked = req.head.headers.get_all(SEND_CACHE_CONTROL);
                    let cache: Vec<http::HeaderValue> = asked.iter().cloned().collect();
                    let body = req.read_body(1 << 22).await.unwrap().to_vec();
                    let echo = body.clone();
                    record.lock().unwrap().push(Seen {
                        method,
                        target,
                        headers,
                        body,
                    });
                    let mut res = http::Response::new(melt_http::full(echo));
                    *res.status_mut() = http::StatusCode::IM_A_TEAPOT;
                    for (name, value) in [
                        ("set-cookie", "a=1; HttpOnly"),
                        ("set-cookie", "b=2; Secure"),
                        ("x-api", "yes"),
                        ("keep-alive", "timeout=5"),
                    ] {
                        res.headers_mut()
                            .append(name, http::HeaderValue::from_static(value));
                    }
                    for value in cache {
                        res.headers_mut().append("cache-control", value);
                    }
                    res
                })
            }));
            server
                .serve(listener, std::future::pending())
                .await
                .unwrap();
        });
    });
    (address.recv().unwrap(), seen)
}

#[test]
fn api_requests_and_answers_pass_through_unchanged() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, seen) = upstream();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", &api.to_string()));

    // Larger than one read, with every byte value.
    let body: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let answer = call(
        host.address,
        "POST",
        "/api/x?a=1",
        &[
            ("Cookie", "session=abc; other=2"),
            ("Content-Type", "application/octet-stream"),
            ("X-Custom", "kept"),
            ("X-Forwarded-For", "203.0.113.9"),
            ("Proxy-Authorization", "Basic eDp5"),
            ("TE", "trailers"),
        ],
        &body,
    );
    assert_eq!(answer.status, 418);
    assert_eq!(answer.body, body);
    assert_eq!(
        answer.headers["set-cookie"],
        ["a=1; HttpOnly", "b=2; Secure"]
    );
    assert_eq!(answer.header("x-api"), Some("yes"));
    for absent in [
        "content-security-policy",
        "x-content-type-options",
        "cache-control",
        "keep-alive",
    ] {
        assert_eq!(answer.header(absent), None, "{absent}");
    }

    let first = seen.lock().unwrap()[0].clone();
    assert_eq!(first.method, "POST");
    assert_eq!(first.target, "/api/x?a=1");
    assert_eq!(first.body, body);
    assert_eq!(first.headers["cookie"], ["session=abc; other=2"]);
    assert_eq!(first.headers["x-custom"], ["kept"]);
    assert_eq!(first.headers["content-type"], ["application/octet-stream"]);
    assert_eq!(first.headers["x-forwarded-for"], ["203.0.113.9, 127.0.0.1"]);
    assert_eq!(first.headers["host"], [api.to_string()]);
    assert!(first.headers.contains_key("traceparent"));
    assert!(first.headers.contains_key("x-request-id"));
    for absent in ["proxy-authorization", "te", "connection"] {
        assert!(!first.headers.contains_key(absent), "{absent}");
    }

    for method in ["GET", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        let answer = call(host.address, method, "/api", &[], b"");
        assert_eq!(answer.status, 418, "{method}");
        let last = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            (last.method.as_str(), last.target.as_str()),
            (method, "/api")
        );
    }
    assert_eq!(call(host.address, "HEAD", "/api/h", &[], b"").status, 418);
    let calls = seen.lock().unwrap().len();
    let refused = call(host.address, "TRACE", "/api/x", &[], b"");
    assert_eq!(refused.status, 405);
    assert_eq!(seen.lock().unwrap().len(), calls);
    // A name that only starts like the API is a static path.
    assert_eq!(host.get("/apix").status, 404);
    assert_eq!(seen.lock().unwrap().len(), calls);
}

#[test]
fn every_api_path_shape_is_forwarded_unchanged() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, seen) = upstream();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", &api.to_string()));
    let shapes = [
        ("GET", "/api/items/", ""),
        ("POST", "/api//items?x=1", "a body"),
        ("GET", "/api", ""),
    ];
    for (method, target, body) in shapes {
        let answer = call(host.address, method, target, &[], body.as_bytes());
        assert_eq!(answer.status, 418, "{target}");
        assert_eq!(answer.body, body.as_bytes(), "{target}");
        assert_eq!(answer.header("x-api"), Some("yes"), "{target}");
        assert_eq!(
            answer.headers["set-cookie"],
            ["a=1; HttpOnly", "b=2; Secure"],
            "{target}"
        );
        for absent in ["content-security-policy", "x-content-type-options"] {
            assert_eq!(answer.header(absent), None, "{target} {absent}");
        }
        let last = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            (last.method.as_str(), last.target.as_str()),
            (method, target)
        );
        assert_eq!(last.body, body.as_bytes(), "{target}");
    }
    assert_eq!(seen.lock().unwrap().len(), shapes.len());
}

#[test]
fn a_dot_segment_under_api_is_refused_and_never_forwarded() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, seen) = upstream();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", &api.to_string()));
    for path in ["/api/../index.html", "/api/%2E%2e/index.html", "/api/./x"] {
        let answer = host.get(path);
        assert_eq!(answer.status, 404, "{path}");
        assert_guarded(&answer, path);
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn every_answer_the_host_makes_carries_nosniff_and_the_csp() {
    let mut world = World::new();
    let bundle = world.current();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    for (method, path, status) in [
        ("GET", "/healthz", 200),
        ("GET", "/readyz", 200),
        ("GET", "/a/", 404),
        ("GET", "//a", 404),
        ("TRACE", "/api/x", 405),
        ("GET", "/api/x", 502),
        ("GET", "/api//x/", 502),
    ] {
        let what = format!("{method} {path}");
        let answer = call(host.address, method, path, &[], b"");
        assert_eq!(answer.status, status, "{what}");
        assert_guarded(&answer, &what);
    }
}

#[test]
fn an_mjs_file_is_served_as_javascript() {
    let mut world = World::new();
    let csp = csp_json();
    let module: &[u8] = b"export const worker = 1;\n";
    let bundle = world.bundle(
        "current",
        7,
        &[
            ("index.html", INDEX_NOW),
            ("csp.json", &csp),
            ("index-pxtgym3d.mjs", module),
        ],
    );
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    let answer = host.get("/index-pxtgym3d.mjs");
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(answer.header("cache-control"), Some(IMMUTABLE));
    assert_eq!(answer.body, module);
    assert_guarded(&answer, "mjs");
}

/// A bundle signed before `sign` refused a file with no content type.
fn untyped_bundle(world: &mut World, dir: &str, version: u64) -> PathBuf {
    let csp = csp_json();
    world.unchecked(
        dir,
        version,
        &[
            ("index.html", INDEX_NOW),
            ("csp.json", &csp),
            ("notes.txt", b"notes"),
        ],
    )
}

#[test]
fn a_bundle_with_an_untyped_file_is_refused_before_bind() {
    // The current bundle. `refusal` holds the port, so a host that bound first would name the port.
    let mut world = World::new();
    let bundle = untyped_bundle(&mut world, "current", 7);
    let mut line = args(&world, &bundle, "", DEAD);
    assert_refused(&mut line, "content type notes.txt");

    // The previous bundle.
    let mut world = World::new();
    let bundle = world.current();
    let previous = untyped_bundle(&mut world, "previous", 6);
    let mut line = args(&world, &bundle, "", DEAD);
    line.extend(["--previous".into(), previous.display().to_string()]);
    assert_refused(&mut line, "content type notes.txt");
}

/// Defeat run: a host that skips the type check starts on the same bundle and serves the file as bytes of no type.
#[cfg(debug_assertions)]
#[test]
fn defeat_with_the_octet_stream_fallback_an_untyped_bundle_starts() {
    let mut world = World::new();
    let bundle = untyped_bundle(&mut world, "current", 7);
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        bundle,
        trusted_keys: vec![world.key.clone()],
        environment: "dev".into(),
        name: "web".into(),
        api_upstream: format!("http://{DEAD}"),
        previous: None,
        no_transform: false,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let host = runtime
        .block_on(Host::start_defeated(config, Defeat::SkipTypeCheck))
        .unwrap();
    let answer = call(host.address(), "GET", "/notes.txt", &[], b"");
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(answer.body, b"notes");
    runtime.block_on(host.shutdown());
}

/// Defeat run: a host built without `forward_prefix` answers a trailing-slash API path 404 and forwards nothing.
#[cfg(debug_assertions)]
#[test]
fn defeat_without_forward_prefix_a_trailing_slash_api_path_is_404() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, seen) = upstream();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        bundle,
        trusted_keys: vec![world.key.clone()],
        environment: "dev".into(),
        name: "web".into(),
        api_upstream: format!("http://{api}"),
        previous: None,
        no_transform: false,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let host = runtime
        .block_on(Host::start_defeated(config, Defeat::NoForwardPrefix))
        .unwrap();
    let answer = call(host.address(), "GET", "/api/items/", &[], b"");
    assert_eq!(answer.status, 404);
    assert!(seen.lock().unwrap().is_empty());
    runtime.block_on(host.shutdown());
}

#[test]
fn a_dead_upstream_gives_502_with_the_fixed_body() {
    let mut world = World::new();
    let bundle = world.current();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    let answer = call(host.address, "POST", "/api/x?a=1", &[], b"{}");
    assert_eq!(answer.status, 502);
    assert_eq!(
        String::from_utf8(answer.body.clone()).unwrap(),
        r#"{"error": "the web host could not reach the API"}"#
    );
    assert_eq!(answer.header("content-type"), Some("application/json"));
    assert_guarded(&answer, "502");
}

#[test]
fn sigterm_stops_the_host_with_exit_zero() {
    let mut world = World::new();
    let bundle = world.current();
    let mut host = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    // The shell's builtin: the CI image need not carry a `kill` program.
    let kill = Command::new("sh")
        .args(["-c", &format!("kill -TERM {}", host.child.id())])
        .status()
        .unwrap();
    assert!(kill.success());
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = host.child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(0));
            return;
        }
        assert!(Instant::now() < end, "the host did not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs the host on a port the test already holds. A host that bound before it refused would fail on the port, not
/// with the refusal. Returns standard error.
fn refusal(args: &mut [String]) -> String {
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    args[1] = held.local_addr().unwrap().to_string();
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_melt-web-host").unwrap().leak())
        .args(&*args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the host served instead of refusing: {args:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(out.stdout.is_empty(), "{err}");
    err
}

fn assert_refused(args: &mut [String], name: &str) {
    assert_eq!(refusal(args), format!("refused: {name}\n"));
}

/// Signs a good bundle, lets `break_it` change it, and expects `name`.
fn refused_after(break_it: impl FnOnce(&World, &Path), name: impl FnOnce(&World) -> String) {
    let mut world = World::new();
    let bundle = world.current();
    break_it(&world, &bundle);
    let mut line = args(&world, &bundle, "", DEAD);
    assert_refused(&mut line, &name(&world));
}

#[test]
fn the_held_port_is_what_a_good_bundle_is_refused_for() {
    // The control for every refusal below: with nothing broken, the only complaint is the port.
    let mut world = World::new();
    let bundle = world.current();
    let err = refusal(&mut args(&world, &bundle, "", DEAD));
    assert!(err.starts_with("refused: listen 127.0.0.1:"), "{err}");
}

#[test]
fn a_bundle_signed_by_another_key_is_refused() {
    let mut world = World::new();
    let bundle = world.current();
    let signed_by = world.signer.fingerprint();
    let other = TestSigner::new();
    other.write_public_pem(&world.key);
    let mut line = args(&world, &bundle, "", DEAD);
    assert_refused(&mut line, &format!("untrusted key {signed_by}"));
}

#[test]
fn a_second_trusted_key_is_enough() {
    let mut world = World::new();
    let bundle = world.current();
    let other = world.tmp.path().join("other.pem");
    TestSigner::new().write_public_pem(&other);
    let mut line = args(&world, &bundle, "127.0.0.1:0", DEAD);
    line.extend(["--trusted-key".into(), other.display().to_string()]);
    assert_eq!(Running::start(&line).get("/").status, 200);
}

#[test]
fn changed_bundles_are_refused() {
    refused_after(
        |_, b| {
            let path = b.join("manifest.json");
            let mut bytes = std::fs::read(&path).unwrap();
            let at = bytes.len() / 2;
            bytes[at] ^= 1;
            std::fs::write(path, bytes).unwrap();
        },
        |w| format!("signature does not verify (key {})", w.signer.fingerprint()),
    );
    refused_after(
        |_, b| std::fs::write(b.join("index-0a1b2c3d.js"), b"mod();").unwrap(),
        |_| "contents".into(),
    );
    refused_after(
        |_, b| std::fs::remove_file(b.join("favicon.svg")).unwrap(),
        |_| "files".into(),
    );
    refused_after(
        |_, b| std::fs::write(b.join("extra.js"), b"x").unwrap(),
        |_| "files".into(),
    );
}

#[test]
fn another_environment_or_name_is_refused() {
    for (flag, name) in [("--env", "environment"), ("--name", "name")] {
        let mut world = World::new();
        let bundle = world.current();
        let mut line = args(&world, &bundle, "", DEAD);
        let at = line.iter().position(|a| a == flag).unwrap();
        line[at + 1] = "other".into();
        assert_refused(&mut line, name);
    }
}

#[test]
fn a_previous_bundle_must_be_older_and_verify() {
    for version in [7, 8] {
        let mut world = World::new();
        let bundle = world.current();
        let previous = world.bundle("previous", version, &[("a-0a1b2c3d.js", b"a")]);
        let mut line = args(&world, &bundle, "", DEAD);
        line.extend(["--previous".into(), previous.display().to_string()]);
        assert_refused(&mut line, "previous version");
    }
    let mut world = World::new();
    let bundle = world.current();
    let previous = world.previous();
    std::fs::write(previous.join("index-9f8e7d6c.js"), b"changed!!").unwrap();
    let mut line = args(&world, &bundle, "", DEAD);
    line.extend(["--previous".into(), previous.display().to_string()]);
    assert_refused(&mut line, "contents");
}

#[test]
fn a_trusted_key_from_inside_a_bundle_is_refused() {
    for from_previous in [false, true] {
        let mut world = World::new();
        let bundle = world.current();
        let previous = world.previous();
        let dir = if from_previous { &previous } else { &bundle };
        let inside = dir.join("key.pem");
        world.signer.write_public_pem(&inside);
        let link = world.tmp.path().join("outside-link.pem");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        for key in [inside, link] {
            let mut line = args(&world, &bundle, "", DEAD);
            line[5] = key.display().to_string();
            line.extend(["--previous".into(), previous.display().to_string()]);
            assert_refused(
                &mut line,
                &format!("trusted key {} is inside a bundle", key.display()),
            );
        }
    }
}

#[test]
fn a_file_that_is_not_a_p256_public_key_is_refused() {
    let mut world = World::new();
    let bundle = world.current();
    std::fs::write(&world.key, "not a key\n").unwrap();
    let name = format!("trusted key {}", world.key.display());
    assert_refused(&mut args(&world, &bundle, "", DEAD), &name);
}

#[test]
fn a_malformed_or_missing_csp_json_is_refused() {
    for csp in [
        "not json".to_string(),
        "{}".to_string(),
        "[[]]".to_string(),
        "{\"script-src\": \"x\"}".to_string(),
        "{\"script-src\": [], \"style-src\": []}".to_string(),
        "{\"script-src\": [\"'unsafe-inline'\"]}".to_string(),
        "{\"script-src\": [\"'sha256-abc='\"]}".to_string(),
        format!("{{\"script-src\": [\"{}\"]}}", HASH_A.trim_matches('\'')),
        format!("{{\"script-src\": [\"{HASH_A}; script-src *\"]}}"),
    ] {
        let mut world = World::new();
        let bundle = world.bundle(
            "current",
            7,
            &[("index.html", INDEX_NOW), ("csp.json", csp.as_bytes())],
        );
        assert_refused(&mut args(&world, &bundle, "", DEAD), "csp.json");
    }
    let mut world = World::new();
    let bundle = world.bundle("current", 7, &[("index.html", INDEX_NOW)]);
    assert_refused(&mut args(&world, &bundle, "", DEAD), "csp.json");
    let mut world = World::new();
    let bundle = world.bundle("current", 7, &[("csp.json", &csp_json())]);
    assert_refused(&mut args(&world, &bundle, "", DEAD), "index.html");
}

/// A signed bundle whose manifest also lists `path`, which `sign` itself may not be able to write.
fn listing(world: &mut World, dir: &str, version: u64, path: &str) -> PathBuf {
    let csp = csp_json();
    let bundle = world.bundle(
        dir,
        version,
        &[
            ("index.html", INDEX_NOW),
            ("csp.json", &csp),
            ("zzz.js", b""),
        ],
    );
    let manifest = std::fs::read_to_string(bundle.join("manifest.json")).unwrap();
    let manifest = manifest.replace("\"path\":\"zzz.js\"", &format!("\"path\":\"{path}\""));
    world.resign(&bundle, manifest.as_bytes());
    bundle
}

#[test]
fn a_bundle_that_lists_a_hidden_file_is_refused() {
    // `.env` is a name a manifest holds. `sign` refuses both names for their type, and the host names them as hidden.
    for path in [".env", ".well-known"] {
        let mut world = World::new();
        let csp = csp_json();
        let files: &[(&str, &[u8])] = &[
            ("index.html", INDEX_NOW),
            ("csp.json", &csp),
            (path, b"SECRET=1"),
        ];
        let bundle = world.unchecked("current", 7, files);
        let mut line = args(&world, &bundle, "", DEAD);
        assert_refused(&mut line, &format!("hidden file {path}"));

        let current = world.current_as("other", 8);
        let mut line = args(&world, &current, "", DEAD);
        line.extend(["--previous".into(), bundle.display().to_string()]);
        assert_refused(&mut line, &format!("hidden file {path}"));
    }
    // A path with a `/` is outside the manifest rules. A hidden one is still named.
    for path in ["assets/.git/config", "assets/.env"] {
        let mut world = World::new();
        let bundle = listing(&mut world, "current", 7, path);
        let mut line = args(&world, &bundle, "", DEAD);
        assert_refused(&mut line, &format!("hidden file {path}"));

        let current = world.current_as("other", 8);
        let mut line = args(&world, &current, "", DEAD);
        line.extend(["--previous".into(), bundle.display().to_string()]);
        assert_refused(&mut line, &format!("hidden file {path}"));
    }
    // Not hidden, so the manifest rules alone refuse them.
    for path in [".well-known/security.txt", "assets/app.js"] {
        let mut world = World::new();
        let bundle = listing(&mut world, "current", 7, path);
        assert_refused(&mut args(&world, &bundle, "", DEAD), "manifest");
    }
}

#[test]
fn an_unsigned_hidden_path_is_not_named() {
    let mut world = World::new();
    let bundle = listing(&mut world, "current", 7, "assets/.env");
    let other = TestSigner::new();
    other.write_public_pem(&world.key);
    let signed_by = world.signer.fingerprint();
    let mut line = args(&world, &bundle, "", DEAD);
    assert_refused(&mut line, &format!("untrusted key {signed_by}"));
}

#[test]
fn a_wrong_command_line_exits_2() {
    let mut world = World::new();
    let bundle = world.current();
    let good = args(&world, &bundle, "127.0.0.1:0", DEAD);
    let mut cases = vec![
        [good.clone(), vec!["--verbose".into()]].concat(),
        [good.clone(), vec!["--env".into(), "dev".into()]].concat(),
        [good.clone(), vec!["--previous".into()]].concat(),
    ];
    // Without one required flag.
    for at in (0..good.len()).step_by(2) {
        let mut line = good.clone();
        line.drain(at..at + 2);
        cases.push(line);
    }
    for line in cases {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt-web-host").unwrap().leak())
            .args(&line)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{line:?}");
    }
    for upstream in [
        "https://api:1",
        "http://u@api:1",
        "http://api:1/v1",
        "api:1",
        "http://api",
    ] {
        let mut line = good.clone();
        let at = line.iter().position(|a| a == "--api-upstream").unwrap();
        line[at + 1] = upstream.into();
        assert_refused(&mut line, &format!("api upstream {upstream}"));
    }
}

const NO_CACHE_UNTRANSFORMED: &str = "no-cache, no-transform";
const IMMUTABLE_UNTRANSFORMED: &str = "public, max-age=31536000, immutable, no-transform";

/// Asks the fake API, through the host, for an answer with one `Cache-Control` header for each of `sent`.
fn api_answer(host: &Running, sent: &[&str]) -> Answer {
    let headers: Vec<_> = sent.iter().map(|v| (SEND_CACHE_CONTROL, *v)).collect();
    call(host.address, "GET", "/api/x", &headers, b"")
}

#[test]
fn no_transform_marks_every_static_answer() {
    let mut world = World::new();
    let bundle = world.current();
    let previous = world.previous();
    let mut line = args(&world, &bundle, "127.0.0.1:0", DEAD);
    // The flag takes no value, so the flag after it is read as one.
    line.extend([
        "--no-transform".into(),
        "--previous".into(),
        previous.display().to_string(),
    ]);
    let host = Running::start(&line);

    let assets: [(&str, &[u8], &str); 6] = [
        ("/", INDEX_NOW, NO_CACHE_UNTRANSFORMED),
        ("/index.html", INDEX_NOW, NO_CACHE_UNTRANSFORMED),
        ("/favicon.svg", b"<svg/>", NO_CACHE_UNTRANSFORMED),
        ("/index-0a1b2c3d.js", b"now();", IMMUTABLE_UNTRANSFORMED),
        ("/style-0a1b2c3d.css", b"body{}", IMMUTABLE_UNTRANSFORMED),
        // Only in the previous release.
        ("/index-9f8e7d6c.js", b"before();", IMMUTABLE_UNTRANSFORMED),
    ];
    for (path, body, cache) in assets {
        for method in ["GET", "HEAD"] {
            let what = format!("{method} {path}");
            let answer = call(host.address, method, path, &[], b"");
            assert_eq!(answer.status, 200, "{what}");
            let want: &[u8] = if method == "GET" { body } else { b"" };
            assert_eq!(answer.body, want, "{what}");
            assert_eq!(answer.header("cache-control"), Some(cache), "{what}");
            assert_guarded(&answer, &what);
        }
    }
}

#[test]
fn no_transform_marks_every_own_answer() {
    let mut world = World::new();
    let bundle = world.current();
    let mut line = args(&world, &bundle, "127.0.0.1:0", DEAD);
    line.push("--no-transform".into());
    let host = Running::start(&line);
    for (method, path, status) in [
        // melt-http answers these before the host sees them.
        ("GET", "/healthz", 200),
        ("GET", "/readyz", 200),
        ("GET", "/a/", 404),
        ("GET", "//a", 404),
        ("GET", "/api/../x", 404),
        // The host answers these.
        ("GET", "/nothing", 404),
        ("POST", "/", 405),
        ("POST", "/index-0a1b2c3d.js", 405),
        ("TRACE", "/api/x", 405),
        ("GET", "/api/x", 502),
        ("GET", "/api//x/", 502),
    ] {
        let what = format!("{method} {path}");
        let answer = call(host.address, method, path, &[], b"");
        assert_eq!(answer.status, status, "{what}");
        assert_eq!(
            answer.header("cache-control"),
            Some("no-transform"),
            "{what}"
        );
        assert_guarded(&answer, &what);
    }
}

#[test]
fn no_transform_merges_into_forwarded_cache_control() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, seen) = upstream();
    let mut line = args(&world, &bundle, "127.0.0.1:0", &api.to_string());
    line.push("--no-transform".into());
    let host = Running::start(&line);
    let cases: [(&[&str], &[&str]); 6] = [
        (
            &["private, max-age=0"],
            &["private, max-age=0, no-transform"],
        ),
        (&[], &["no-transform"]),
        (&["no-store, no-transform"], &["no-store, no-transform"]),
        (&["private, No-Transform"], &["private, No-Transform"]),
        // Repeated headers keep every directive.
        (
            &["private", "max-age=0"],
            &["private, max-age=0, no-transform"],
        ),
        (&["private", "NO-TRANSFORM"], &["private", "NO-TRANSFORM"]),
    ];
    for (sent, want) in cases {
        let answer = api_answer(&host, sent);
        assert_eq!(answer.status, 418, "{sent:?}");
        assert_eq!(answer.headers["cache-control"], want, "{sent:?}");
        assert_eq!(
            answer.headers["set-cookie"],
            ["a=1; HttpOnly", "b=2; Secure"],
            "{sent:?}"
        );
        for absent in ["content-security-policy", "x-content-type-options"] {
            assert_eq!(answer.header(absent), None, "{sent:?} {absent}");
        }
    }
    assert_eq!(seen.lock().unwrap().len(), cases.len());
}

#[test]
fn without_no_transform_answers_are_unchanged() {
    let mut world = World::new();
    let bundle = world.current();
    let (api, _) = upstream();
    let host = Running::start(&args(&world, &bundle, "127.0.0.1:0", &api.to_string()));

    for (path, cache) in [
        ("/", "no-cache"),
        ("/index.html", "no-cache"),
        ("/index-0a1b2c3d.js", IMMUTABLE),
    ] {
        assert_eq!(
            host.get(path).header("cache-control"),
            Some(cache),
            "{path}"
        );
    }
    let dead = Running::start(&args(&world, &bundle, "127.0.0.1:0", DEAD));
    for (method, path, status) in [
        ("GET", "/healthz", 200),
        ("GET", "/readyz", 200),
        ("GET", "/a/", 404),
        ("GET", "//a", 404),
        ("GET", "/nothing", 404),
        ("POST", "/", 405),
        ("TRACE", "/api/x", 405),
        ("GET", "/api/x", 502),
    ] {
        let what = format!("{method} {path}");
        let answer = call(dead.address, method, path, &[], b"");
        assert_eq!(answer.status, status, "{what}");
        assert_eq!(answer.header("cache-control"), None, "{what}");
    }

    let forwarded: [&[&str]; 3] = [&[], &["private, max-age=0"], &["private", "max-age=0"]];
    for sent in forwarded {
        let answer = api_answer(&host, sent);
        assert_eq!(answer.status, 418, "{sent:?}");
        let got = answer.headers.get("cache-control");
        assert_eq!(got.map_or(&[][..], Vec::as_slice), sent, "{sent:?}");
    }
}

#[test]
fn no_transform_is_a_bare_flag_given_at_most_once() {
    let mut world = World::new();
    let bundle = world.current();
    // The port is held, so a command line the host wrongly accepts exits 1, and no run waits on a serving host.
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = held.local_addr().unwrap().to_string();
    let good = args(&world, &bundle, &listen, DEAD);
    let run = |extra: &[&str]| {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt-web-host").unwrap().leak())
            .args(&good)
            .args(extra)
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };

    // The control: one flag is accepted, and the only complaint is the port.
    let (code, err) = run(&["--no-transform"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.starts_with("refused: listen "), "{err}");

    let cases: [(&[&str], &str); 3] = [
        (
            &["--no-transform", "--no-transform"],
            "--no-transform is given twice",
        ),
        // The word after the flag is read as the next flag, never as its value.
        (&["--no-transform", "true"], "unknown argument true"),
        (&["--no-transform", "false"], "unknown argument false"),
    ];
    for (extra, message) in cases {
        let (code, err) = run(extra);
        assert_eq!(code, Some(2), "{extra:?} {err}");
        assert!(
            err.starts_with(&format!("melt-web-host: {message}\n")),
            "{extra:?} {err}"
        );
    }
}
