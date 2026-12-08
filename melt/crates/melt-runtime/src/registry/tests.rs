//! The registry client's refusals, against loopback stand-ins: plain HTTP ones, and TLS ones trusted through a test
//! authority made by `openssl` the way melt's other TLS tests make theirs.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use super::*;
use crate::store::BlobSource;

#[test]
fn challenge_with_a_comma_inside_quotes() {
    let p = parse_challenge(
        r#"realm="https://auth.example/token",service="reg.example",scope="repository:a/b:pull,push""#,
    );
    assert_eq!(
        p,
        vec![
            ("realm".into(), "https://auth.example/token".into()),
            ("service".into(), "reg.example".into()),
            ("scope".into(), "repository:a/b:pull,push".into()),
        ]
    );
}

#[test]
fn an_origin_is_scheme_host_and_port() {
    let base = "http://127.0.0.1:5000";
    assert!(same_origin(base, "http://127.0.0.1:5000/v2/x"));
    assert!(same_origin(base, "HTTP://127.0.0.1:5000"));
    assert!(!same_origin(base, "http://127.0.0.1:5001/v2/x"));
    assert!(!same_origin(base, "https://127.0.0.1:5000/v2/x"));
    assert!(!same_origin(base, "http://localhost/v2/x"));
    assert!(!same_origin(base, "http://127.0.0.1:5000@evil.example/"));
    assert!(same_origin(
        "http://registry.example",
        "http://registry.example:80/x"
    ));
    assert!(same_origin("https://r.example", "https://r.example/x?y=1"));
}

// ---------------------------------------------------------------------------------------------------------------
// Stand-in servers.

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    authorization: Option<String>,
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn status(status: u16) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
    fn with(mut self, k: &str, v: &str) -> Reply {
        self.headers.push((k.into(), v.into()));
        self
    }
    fn body(mut self, b: &[u8]) -> Reply {
        self.body = b.to_vec();
        self
    }
    fn redirect(to: &str) -> Reply {
        Reply::status(307).with("Location", to)
    }
}

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn seen(&self) -> Vec<Req> {
        self.log.lock().unwrap().clone()
    }
}

fn handle(stream: impl Read + Write, log: &Mutex<Vec<Req>>, handler: &dyn Fn(&Req) -> Reply) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut authorization = None;
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            match k.to_ascii_lowercase().as_str() {
                "authorization" => authorization = Some(v.trim().to_string()),
                "content-length" => length = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; length];
    let _ = reader.read_exact(&mut body);
    let req = Req {
        method,
        path,
        authorization,
    };
    log.lock().unwrap().push(req.clone());
    let reply = handler(&req);
    let mut out = format!("HTTP/1.1 {} X\r\n", reply.status);
    for (k, v) in &reply.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        reply.body.len()
    ));
    let stream = reader.get_mut();
    let _ = stream.write_all(out.as_bytes());
    if req.method != "HEAD" {
        let _ = stream.write_all(&reply.body);
    }
    let _ = stream.flush();
}

/// A stand-in on a free loopback port. `tls` makes it an HTTPS one. The threads end with the test process.
fn serve(
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: impl Fn(&Req) -> Reply + Send + Sync + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let l = log.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(tcp) = conn else { continue };
            let (l, h, tls) = (l.clone(), handler.clone(), tls.clone());
            std::thread::spawn(move || match tls {
                None => handle(tcp, &l, &*h),
                Some(config) => {
                    let Ok(conn) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    handle(rustls::StreamOwned::new(conn, tcp), &l, &*h)
                }
            });
        }
    });
    Server { port, log }
}

struct Certs {
    dir: PathBuf,
    leaf: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
}

impl Drop for Certs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "melt-runtime-registry-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn openssl(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("the TLS registry tests need the openssl command");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real authority that signs a leaf for 127.0.0.1.
fn make_certs() -> Certs {
    let dir = scratch("certs");
    let p = dir.as_path();
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    let mut ca = vec!["req", "-x509"];
    ca.extend(ec);
    ca.extend([
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "2",
        "-subj",
        "/CN=melt-runtime-registry-test-ca",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign",
    ]);
    openssl(p, &ca);
    let mut leaf = vec!["req"];
    leaf.extend(ec);
    leaf.extend([
        "-keyout",
        "leaf.key",
        "-out",
        "leaf.csr",
        "-subj",
        "/CN=127.0.0.1",
    ]);
    openssl(p, &leaf);
    std::fs::write(
        p.join("ext.cnf"),
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "leaf.pem",
            "-days",
            "2",
            "-extfile",
            "ext.cnf",
        ],
    );
    let read = |n: &str| std::fs::read(p.join(n)).unwrap();
    Certs {
        leaf: read("leaf.pem"),
        key: read("leaf.key"),
        ca: read("ca.pem"),
        dir,
    }
}

fn server_config(certs: &Certs) -> Arc<rustls::ServerConfig> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&certs.leaf)
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_slice(&certs.key).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap(),
    )
}

const BLOB: &[u8] = b"the bytes of one blob";

fn blob_path(d: &Digest) -> String {
    format!("/v2/team/app/blobs/{d}")
}

fn read_blob(reg: &Registry, d: &Digest) -> Result<Vec<u8>> {
    let src = RegistrySource::new(reg, "team/app");
    let mut bytes = Vec::new();
    src.blob(d)?.read_to_end(&mut bytes).unwrap();
    Ok(bytes)
}

// ---------------------------------------------------------------------------------------------------------------

#[test]
fn redirects_are_https_only_and_bounded() {
    let certs = make_certs();
    let d = Digest::of(BLOB);
    let cfg = server_config(&certs);

    // A redirect to plain http is refused by name, and the plain server is never reached.
    let plain = serve(None, |_| Reply::status(200).body(BLOB));
    let to_plain = format!("http://{}{}", plain.host(), blob_path(&d));
    let first = serve(Some(cfg.clone()), move |_| Reply::redirect(&to_plain));
    let reg = Registry::new(&first.host(), Trust::Authority(certs.ca.clone())).unwrap();
    match read_blob(&reg, &d) {
        Err(Error::Registry(m)) => assert!(m.contains("https-only"), "{m}"),
        other => panic!("expected the https-only refusal, got {other:?}"),
    }
    assert!(plain.seen().is_empty(), "the downgraded request was sent");

    // A redirect to another HTTPS host on loopback is followed, and the blob verifies.
    let second = serve(Some(cfg.clone()), |_| Reply::status(200).body(BLOB));
    let to_second = format!("https://{}{}", second.host(), blob_path(&d));
    let first = serve(Some(cfg.clone()), move |_| Reply::redirect(&to_second));
    let reg = Registry::new(&first.host(), Trust::Authority(certs.ca.clone())).unwrap();
    let bytes = read_blob(&reg, &d).unwrap();
    assert_eq!(Digest::of(&bytes), d);
    assert_eq!(second.seen().len(), 1);

    // A chain of five redirects is followed, and a sixth is refused.
    let chain = |hops: u32| {
        let me = Arc::new(Mutex::new(0u16));
        let me2 = me.clone();
        let s = serve(Some(cfg.clone()), move |req| {
            let port = *me2.lock().unwrap();
            let hop: u32 = req
                .path
                .strip_prefix("/hop/")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if hop < hops {
                Reply::redirect(&format!("https://127.0.0.1:{port}/hop/{}", hop + 1))
            } else {
                Reply::status(200).body(BLOB)
            }
        });
        *me.lock().unwrap() = s.port;
        s
    };
    let five = chain(5);
    let reg = Registry::new(&five.host(), Trust::Authority(certs.ca.clone())).unwrap();
    assert_eq!(read_blob(&reg, &d).unwrap(), BLOB);
    let six = chain(6);
    let reg = Registry::new(&six.host(), Trust::Authority(certs.ca.clone())).unwrap();
    match read_blob(&reg, &d) {
        Err(Error::Registry(m)) => assert!(m.contains("limit of 5 redirects"), "{m}"),
        other => panic!("expected the redirect limit, got {other:?}"),
    }
}

/// The defeat run: without `https_only`, the downgrade the rule refuses is followed.
#[test]
fn defeat_without_https_only_a_downgrade_is_followed() {
    let certs = make_certs();
    let d = Digest::of(BLOB);
    let plain = serve(None, |_| Reply::status(200).body(BLOB));
    let to_plain = format!("http://{}{}", plain.host(), blob_path(&d));
    let first = serve(Some(server_config(&certs)), move |_| {
        Reply::redirect(&to_plain)
    });
    let reg = Registry::new_defeated(
        &first.host(),
        Trust::Authority(certs.ca.clone()),
        Defeat::NoHttpsOnly,
    )
    .unwrap();
    assert_eq!(read_blob(&reg, &d).unwrap(), BLOB);
    assert_eq!(plain.seen().len(), 1, "the http redirect was followed");
}

#[test]
fn the_token_is_never_sent_after_a_redirect() {
    let certs = make_certs();
    let d = Digest::of(BLOB);
    let cfg = server_config(&certs);
    let second = serve(Some(cfg.clone()), |_| Reply::status(200).body(BLOB));
    let to_second = format!("https://{}{}", second.host(), blob_path(&d));
    let port = Arc::new(Mutex::new(0u16));
    let p2 = port.clone();
    let first = serve(Some(cfg), move |req| {
        let port = *p2.lock().unwrap();
        if req.path.starts_with("/token") {
            return Reply::status(200).body(br#"{"token":"secret-token"}"#);
        }
        match req.authorization.as_deref() {
            Some("Bearer secret-token") => Reply::redirect(&to_second),
            _ => Reply::status(401).with(
                "WWW-Authenticate",
                &format!(
                    r#"Bearer realm="https://127.0.0.1:{port}/token",service="s",scope="repository:team/app:pull""#
                ),
            ),
        }
    });
    *port.lock().unwrap() = first.port;
    let reg = Registry::new(&first.host(), Trust::Authority(certs.ca.clone())).unwrap();
    assert_eq!(read_blob(&reg, &d).unwrap(), BLOB);
    assert!(
        first
            .seen()
            .iter()
            .any(|r| r.authorization.as_deref() == Some("Bearer secret-token")),
        "the token reached the registry itself"
    );
    let at_second = second.seen();
    assert_eq!(at_second.len(), 1);
    assert_eq!(at_second[0].authorization, None, "{at_second:?}");
}

fn layout_with(blob: &[u8]) -> (PathBuf, Digest) {
    let dir = scratch("layout");
    std::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    let d = Digest::of(blob);
    std::fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
    std::fs::write(dir.join("blobs/sha256").join(d.hex()), blob).unwrap();
    (dir, d)
}

#[test]
fn an_upload_location_on_another_host_is_refused() {
    let (dir, d) = layout_with(BLOB);
    let elsewhere = serve(None, |_| Reply::status(201));
    let location = Arc::new(Mutex::new(String::new()));
    let l2 = location.clone();
    let registry = serve(None, move |req| match req.method.as_str() {
        "HEAD" => Reply::status(404),
        "POST" => Reply::status(202).with("Location", &l2.lock().unwrap()),
        _ => Reply::status(201),
    });
    let reg = Registry::new(&registry.host(), Trust::PlainHttp).unwrap();

    // An absolute Location on another port: refused, and that port is never asked.
    *location.lock().unwrap() = format!("http://{}/upload/1", elsewhere.host());
    match reg.push_blob(&dir, "team/app", &d) {
        Err(Error::Registry(m)) => assert!(m.contains("not on this registry"), "{m}"),
        other => panic!("expected the Location refusal, got {other:?}"),
    }
    assert!(elsewhere.seen().is_empty(), "the blob was sent elsewhere");
    assert!(!registry.seen().iter().any(|r| r.method == "PUT"));

    // A Location that is neither an absolute URL nor a path from the root would change the host when joined.
    for bad in [
        "@evil.example/up",
        ".evil.example/up",
        "//evil.example/up",
        "up/2",
    ] {
        *location.lock().unwrap() = bad.to_string();
        match reg.push_blob(&dir, "team/app", &d) {
            Err(Error::Registry(m)) => assert!(m.contains("not on this registry"), "{bad}: {m}"),
            other => panic!("{bad}: expected the Location refusal, got {other:?}"),
        }
    }
    assert!(!registry.seen().iter().any(|r| r.method == "PUT"));

    // An absolute Location in capitals is the same scheme and host, and one with the registry as userinfo is not.
    *location.lock().unwrap() = format!("HTTP://{}/upload/4", registry.host());
    reg.push_blob(&dir, "team/app", &d).unwrap();
    *location.lock().unwrap() = format!("http://{}@evil.example/up", registry.host());
    assert!(reg.push_blob(&dir, "team/app", &d).is_err());

    // A relative Location, and an absolute one on the registry's own host and port, both push.
    for (n, loc) in [
        (2, "/upload/2".to_string()),
        (3, format!("http://{}/upload/3", registry.host())),
    ] {
        *location.lock().unwrap() = loc;
        reg.push_blob(&dir, "team/app", &d).unwrap();
        assert!(
            registry
                .seen()
                .iter()
                .any(|r| r.method == "PUT" && r.path.starts_with(&format!("/upload/{n}?digest="))),
            "{:?}",
            registry.seen()
        );
    }
    assert!(elsewhere.seen().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_image_is_held_only_when_the_child_and_every_blob_are() {
    let config = b"{}".to_vec();
    let layer = b"one layer".to_vec();
    let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
    let child = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cd.to_string(), "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": ld.to_string(), "size": layer.len()}],
    }))
    .unwrap();
    let child_d = Digest::of(&child);
    let index = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": child_d.to_string(),
            "size": child.len(),
            "platform": {"os": "linux", "architecture": crate::store::host_arch()},
        }],
    }))
    .unwrap();
    let index_d = Digest::of(&index);

    // What the stand-in holds, by digest, and whether it still answers for the one lost entry.
    let held: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>> = Arc::default();
    for (d, b) in [
        (&index_d, &index),
        (&child_d, &child),
        (&cd, &config),
        (&ld, &layer),
    ] {
        held.lock().unwrap().insert(d.to_string(), b.clone());
    }
    let h = held.clone();
    let server = serve(None, move |req| {
        let digest = req.path.rsplit('/').next().unwrap_or("").to_string();
        match h.lock().unwrap().get(&digest) {
            Some(b) => Reply::status(200).body(b),
            None => Reply::status(404),
        }
    });
    let reg = Registry::new(&server.host(), Trust::PlainHttp).unwrap();
    assert!(reg.holds_host_image("team/app", &index_d).unwrap());

    for lost in [&ld, &cd, &child_d, &index_d] {
        let kept = held.lock().unwrap().remove(&lost.to_string()).unwrap();
        assert!(
            !reg.holds_host_image("team/app", &index_d).unwrap(),
            "{lost} was lost and the image still counts as held"
        );
        held.lock().unwrap().insert(lost.to_string(), kept);
    }

    // A manifest that does not hash to its name is not held.
    held.lock()
        .unwrap()
        .insert(child_d.to_string(), b"{}".to_vec());
    assert!(!reg.holds_host_image("team/app", &index_d).unwrap());
}
