//! Image handling that needs no privileges: references, layout import, registry pull, and digest verification.
//! Every image here is built in the test, so its digest is known before the runtime sees it.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use melt_runtime::{Digest, Error, ImageRef, ImageStore, RefError, Registry, Trust};
use serde_json::json;
use support::*;

fn small_image(version: &str) -> Image {
    let mut image = Image::new(vec![vec![
        Entry::Dir("app"),
        file("app/version", version.as_bytes(), 0o644),
    ]]);
    image.entrypoint = vec!["/app/run".into()];
    image.env = vec![format!("HELLO_VERSION={version}")];
    image
}

#[test]
fn a_tag_alone_is_refused() {
    for r in [
        "hello",
        "hello:latest",
        "registry.example:5000/team/app:v2",
        "127.0.0.1:5000/app",
    ] {
        assert!(
            matches!(ImageRef::parse(r), Err(RefError::TagOnly(_))),
            "{r} must be refused"
        );
    }
    let msg = ImageRef::parse("hello:latest").unwrap_err().to_string();
    assert!(msg.contains("no digest"), "{msg}");
}

#[test]
fn references_with_a_digest_are_accepted() {
    let d = Digest::of(b"x");
    let r = ImageRef::parse(&format!("ghcr.io/org/app:1.2@{d}")).unwrap();
    assert_eq!(r.digest(), &d);
    assert_eq!(r.registry(), Some("ghcr.io"));
    assert_eq!(r.repository(), Some("org/app"));
    assert_eq!(r.tag(), Some("1.2"));
    assert_eq!(ImageRef::parse(&d.to_string()).unwrap().digest(), &d);
    assert!(matches!(
        ImageRef::parse(&format!("App@{d}")),
        Err(RefError::BadName(_))
    ));
}

#[test]
fn layout_import_follows_the_digest_and_ignores_index_tags() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &{
        let mut i = small_image("a");
        i.tag = Some("latest".into());
        i
    });
    // B is written second and takes the tag. Importing A by digest must still give A.
    let b = write_image(src.path(), &{
        let mut i = small_image("b");
        i.tag = Some("latest".into());
        i
    });
    assert_ne!(a.digest, b.digest);
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    let got = store
        .import_layout(src.path(), &a.reference("hello"))
        .unwrap();
    assert_eq!(got, a.digest);
    let resolved = store.resolve(&a.digest).unwrap();
    assert_eq!(resolved.manifest, a.digest);
    assert_eq!(resolved.config_digest, a.config);
    assert_eq!(
        resolved
            .layers
            .iter()
            .map(|l| l.digest.clone())
            .collect::<Vec<_>>(),
        a.layers
    );
    let env = resolved
        .config
        .config()
        .as_ref()
        .unwrap()
        .env()
        .clone()
        .unwrap();
    assert!(env.contains(&"HELLO_VERSION=a".to_string()), "{env:?}");
    assert!(!store.has_blob(&b.digest), "B was never asked for");
}

#[test]
fn a_tampered_layer_in_the_layout_is_refused() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &small_image("a"));
    flip_byte(&src.path().join("blobs/sha256").join(a.layers[0].hex()));
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    let err = store
        .import_layout(src.path(), &a.reference("hello"))
        .unwrap_err();
    match err {
        Error::DigestMismatch { expected, actual } => {
            assert_eq!(expected, a.layers[0]);
            assert_ne!(actual, a.layers[0]);
        }
        other => panic!("expected a digest mismatch, got {other}"),
    }
    assert!(
        !store.has_blob(&a.layers[0]),
        "a refused blob must not be stored"
    );
    assert_eq!(
        std::fs::read_dir(store_dir.path().join("tmp"))
            .unwrap()
            .count(),
        0,
        "no temporary file is left behind"
    );
}

#[test]
fn a_layer_of_the_wrong_length_is_refused() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &small_image("a"));
    let p = src.path().join("blobs/sha256").join(a.layers[0].hex());
    let mut bytes = std::fs::read(&p).unwrap();
    bytes.push(0);
    std::fs::write(&p, bytes).unwrap();
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    assert!(matches!(
        store.import_layout(src.path(), &a.reference("hello")),
        Err(Error::SizeMismatch { .. })
    ));
}

#[test]
fn a_tampered_manifest_is_refused() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &small_image("a"));
    let p = src.path().join("blobs/sha256").join(a.digest.hex());
    let text = std::fs::read_to_string(&p)
        .unwrap()
        .replace("\"schemaVersion\":2", "\"schemaVersion\":2 ");
    std::fs::write(&p, text).unwrap();
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    assert!(matches!(
        store.import_layout(src.path(), &a.reference("hello")),
        Err(Error::DigestMismatch { .. })
    ));
}

#[test]
fn a_tampered_blob_in_the_store_is_refused_on_read() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &small_image("a"));
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    store
        .import_layout(src.path(), &a.reference("hello"))
        .unwrap();
    flip_byte(&store.blob_path(&a.config));
    assert!(matches!(
        store.resolve(&a.digest),
        Err(Error::DigestMismatch { .. })
    ));
}

#[test]
fn an_index_resolves_to_the_host_platform() {
    let src = TempDir::new("layout");
    let a = write_image(src.path(), &small_image("a"));
    let other = write_image(src.path(), &small_image("other"));
    let man_size = |d: &Digest| {
        std::fs::metadata(src.path().join("blobs/sha256").join(d.hex()))
            .unwrap()
            .len()
    };
    let foreign = if host_arch() == "amd64" {
        "s390x"
    } else {
        "amd64"
    };
    let index = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": other.digest.to_string(),
             "size": man_size(&other.digest), "platform": {"os": "linux", "architecture": foreign}},
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": a.digest.to_string(),
             "size": man_size(&a.digest), "platform": {"os": "linux", "architecture": host_arch()}},
        ],
    });
    let (index_digest, _) = put_blob(src.path(), &serde_json::to_vec(&index).unwrap());
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    let r = ImageRef::parse(&format!("hello@{index_digest}")).unwrap();
    store.import_layout(src.path(), &r).unwrap();
    let resolved = store.resolve(&index_digest).unwrap();
    assert_eq!(resolved.digest, index_digest);
    assert_eq!(resolved.manifest, a.digest);
    assert!(
        !store.has_blob(&other.digest),
        "the foreign platform is not fetched"
    );
}

#[test]
fn a_zstd_layer_is_refused_by_name() {
    let src = TempDir::new("layout");
    let mut image = small_image("a");
    image.layer_media_type = "application/vnd.oci.image.layer.v1.tar+zstd";
    let a = write_image(src.path(), &image);
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    match store.import_layout(src.path(), &a.reference("hello")) {
        Err(Error::Unsupported(m)) => assert!(m.contains("zstd"), "{m}"),
        other => panic!("expected unsupported, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A registry in the test: the distribution API's two GET routes, served from a layout, with an optional bearer
// challenge and an optional tampered blob.

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Open,
    Token,
    Tamper,
}

struct FakeRegistry {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

const TOKEN: &str = "t0k3n";

fn serve_registry(layout: PathBuf, mode: Mode) -> FakeRegistry {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let _ = answer(stream, &layout, mode, port, &log);
        }
    });
    FakeRegistry { port, requests }
}

fn answer(
    mut s: TcpStream,
    layout: &std::path::Path,
    mode: Mode,
    port: u16,
    log: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut auth = None;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h
            .strip_prefix("Authorization:")
            .or_else(|| h.strip_prefix("authorization:"))
        {
            auth = Some(v.trim().to_string());
        }
    }
    log.lock().unwrap().push(path.clone());
    let send = |s: &mut TcpStream, status: &str, extra: &str, body: &[u8]| {
        write!(
            s,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
            body.len()
        )?;
        s.write_all(body)
    };
    if path.starts_with("/token") {
        return send(
            &mut s,
            "200 OK",
            "Content-Type: application/json\r\n",
            format!("{{\"token\":\"{TOKEN}\"}}").as_bytes(),
        );
    }
    if mode == Mode::Token && auth.as_deref() != Some(&format!("Bearer {TOKEN}")) {
        let challenge = format!(
            "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"fake\",scope=\"repository:team/hello:pull\"\r\n"
        );
        return send(&mut s, "401 Unauthorized", &challenge, b"");
    }
    let parts: Vec<&str> = path.split('/').collect();
    // /v2/team/hello/(manifests|blobs)/sha256:<hex>
    let (kind, digest) = match parts.as_slice() {
        ["", "v2", "team", "hello", kind, digest] => (*kind, *digest),
        _ => return send(&mut s, "404 Not Found", "", b""),
    };
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return send(&mut s, "404 Not Found", "", b"");
    };
    let Ok(mut body) = std::fs::read(layout.join("blobs/sha256").join(hex)) else {
        return send(&mut s, "404 Not Found", "", b"");
    };
    let is_layer = kind == "blobs" && body.len() > 2 && body[0] == 0x1f && body[1] == 0x8b;
    if mode == Mode::Tamper && is_layer {
        let i = body.len() / 2;
        body[i] ^= 0xff;
    }
    let ct = if kind == "manifests" {
        "Content-Type: application/vnd.oci.image.manifest.v1+json\r\n"
    } else {
        "Content-Type: application/octet-stream\r\n"
    };
    send(&mut s, "200 OK", ct, &body)
}

fn pull_from(mode: Mode) -> (Built, FakeRegistry, TempDir, Result<Digest, Error>) {
    let src = TempDir::new("registry-layout");
    let a = write_image(src.path(), &small_image("a"));
    let reg = serve_registry(src.path().to_path_buf(), mode);
    let store_dir = TempDir::new("store");
    let store = ImageStore::open(store_dir.path()).unwrap();
    let host = format!("127.0.0.1:{}", reg.port);
    let r = ImageRef::parse(&format!("{host}/team/hello:v1@{}", a.digest)).unwrap();
    let registry = Registry::new(r.registry().unwrap(), Trust::PlainHttp).unwrap();
    let result = store.pull(&registry, &r);
    (a, reg, store_dir, result)
}

#[test]
fn pull_by_digest_from_a_registry() {
    let (a, reg, store_dir, result) = pull_from(Mode::Open);
    assert_eq!(result.unwrap(), a.digest);
    let store = ImageStore::open(store_dir.path()).unwrap();
    let resolved = store.resolve(&a.digest).unwrap();
    assert_eq!(resolved.layers[0].digest, a.layers[0]);
    let requests = reg.requests.lock().unwrap();
    assert!(!requests.is_empty());
    for r in requests.iter() {
        assert!(
            r.contains("sha256:"),
            "every fetch names a digest, never the tag: {r}"
        );
        assert!(!r.contains("v1"), "the tag is never sent: {r}");
    }
}

#[test]
fn pull_answers_a_bearer_challenge() {
    let (a, reg, _store, result) = pull_from(Mode::Token);
    assert_eq!(result.unwrap(), a.digest);
    let requests = reg.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|r| r.starts_with("/token?") && r.contains("scope=repository")),
        "{requests:?}"
    );
}

#[test]
fn a_tampered_blob_from_the_registry_is_refused() {
    let (a, _reg, store_dir, result) = pull_from(Mode::Tamper);
    match result {
        Err(Error::DigestMismatch { expected, .. }) => assert_eq!(expected, a.layers[0]),
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
    let store = ImageStore::open(store_dir.path()).unwrap();
    assert!(!store.has_blob(&a.layers[0]));
}

#[test]
fn https_needs_a_real_authority() {
    assert!(matches!(
        Registry::new("registry.example", Trust::Authority(b"not pem".to_vec())),
        Err(Error::Registry(_))
    ));
}
