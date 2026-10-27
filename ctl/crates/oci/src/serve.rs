//! The registry's HTTP side: `GET`/`HEAD` of `/v2/`, of a manifest by digest
//! and of a blob by digest. One request per connection, blocking, one thread
//! per connection. Nothing here writes.
//!
//! - A manifest by tag: `404` with the body `pull by digest`.
//! - A digest not reachable under the repository asked for: `404`.
//! - Any other method: `405`.
//! - Content that no longer matches its digest: `500` and no body, logged as
//!   `refused: content does not match sha256:<hex>`. The whole blob is hashed
//!   before a header goes out, so a client that does not check digests still
//!   never receives tampered bytes.

use crate::access::{Access, Kind};
use crate::digest::Digest;
use crate::store::{Store, StoreError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, RwLock};

#[derive(Debug)]
pub struct Registry {
    pub store: Store,
    /// Replaced whole as pins finish stocking (`oci-fill-off-the-startup-path`):
    /// a listener bound before its fill serves `404` until then.
    pub(crate) policy: RwLock<Policy>,
}

/// The reachability policy and everything that changes who may read what,
/// kept under one lock so the HTTP path and the descriptor path read one
/// consistent state. `revision` rises on every change.
#[derive(Debug)]
pub(crate) struct Policy {
    pub revision: u64,
    pub access: Access,
    /// Grant ids revoked since start. Checked on every descriptor request.
    pub revoked: std::collections::BTreeSet<String>,
    /// False while the authority that issues grants cannot be reached.
    pub authority_available: bool,
}

impl Registry {
    pub fn new(store: Store, access: Access) -> Registry {
        Registry {
            store,
            policy: RwLock::new(Policy {
                revision: 1,
                access,
                revoked: Default::default(),
                authority_available: true,
            }),
        }
    }

    /// Serve `access` from the next request on. The policy revision rises,
    /// so a descriptor request made under the old revision is refused.
    pub fn set_access(&self, access: Access) {
        let mut p = self.policy.write().unwrap_or_else(|e| e.into_inner());
        p.access = access;
        p.revision += 1;
    }

    /// The current policy revision.
    pub fn policy_revision(&self) -> u64 {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }
}

/// Serve on `listener` until the process ends. Each connection gets a
/// thread; a failed connection never stops the loop.
pub fn serve(listener: TcpListener, registry: Arc<Registry>) {
    for stream in listener.incoming().flatten() {
        let registry = Arc::clone(&registry);
        std::thread::spawn(move || {
            let _ = handle(stream, &registry);
        });
    }
}

/// What one request gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Ok {
        content_type: String,
        digest: Option<Digest>,
        body: Body,
    },
    Status(u16, &'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Body {
    Bytes(Vec<u8>),
    File(std::path::PathBuf, u64),
}

/// Decide the answer for `method path`, with no I/O but the store's.
pub fn answer(registry: &Registry, method: &str, path: &str) -> Answer {
    if method != "GET" && method != "HEAD" {
        return Answer::Status(405, "pull only");
    }
    let path = path.split('?').next().unwrap_or(path);
    if path == "/v2/" || path == "/v2" {
        return Answer::Ok {
            content_type: "application/json".into(),
            digest: None,
            body: Body::Bytes(b"{}".to_vec()),
        };
    }
    let Some(rest) = path.strip_prefix("/v2/") else {
        return Answer::Status(404, "not found");
    };
    let (repo, kind, reference) = if let Some((repo, r)) = rest.rsplit_once("/manifests/") {
        (repo, "manifests", r)
    } else if let Some((repo, r)) = rest.rsplit_once("/blobs/") {
        (repo, "blobs", r)
    } else {
        return Answer::Status(404, "not found");
    };
    let Some(digest) = Digest::parse(reference) else {
        return Answer::Status(404, "pull by digest");
    };
    let kind = if kind == "manifests" {
        Kind::Manifest
    } else {
        Kind::Blob
    };
    let policy = registry.policy.read().unwrap_or_else(|e| e.into_inner());
    let reachable_type = policy.access.reachable(kind, repo, &digest);
    drop(policy);
    let Some(content_type) = reachable_type else {
        return Answer::Status(404, "not found");
    };
    match registry.store.verified(&digest) {
        Ok(file) => {
            let len = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            Answer::Ok {
                content_type,
                digest: Some(digest),
                body: Body::File(file, len),
            }
        }
        Err(StoreError::Missing(_)) => Answer::Status(404, "not found"),
        Err(e) => {
            eprintln!("forge-oci-serve: {e}");
            Answer::Status(500, "")
        }
    }
}

fn handle(stream: TcpStream, registry: &Registry) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    // A client that tries TLS first (docker does, even for a loopback
    // registry) sends a handshake record, which starts with 0x16. Answering
    // it in plain HTTP is what tells the client "this server speaks HTTP",
    // and docker then retries over HTTP for a registry on 127.0.0.0/8.
    // Waiting for a request line instead would hang until the client gave up.
    let mut first = [0u8; 1];
    if stream.peek(&mut first)? == 1 && first[0] == 0x16 {
        let mut out = stream;
        out.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        out.flush()?;
        // Closing with the hello still unread would reset the connection and
        // could discard the answer before the client reads it. Half-close,
        // then drain what the client sent, briefly.
        out.shutdown(std::net::Shutdown::Write)?;
        out.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        let mut sink = [0u8; 4096];
        while matches!(out.read(&mut sink), Ok(n) if n > 0) {}
        return Ok(());
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    // Headers are read and dropped: nothing here depends on them.
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let head = method == "HEAD";
    let mut out = stream;
    match answer(registry, method, path) {
        Answer::Status(code, text) => {
            let reason = match code {
                404 => "Not Found",
                405 => "Method Not Allowed",
                _ => "Internal Server Error",
            };
            write!(
                out,
                "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                 Docker-Distribution-API-Version: registry/2.0\r\nConnection: close\r\n\r\n{}",
                text.len(),
                if head { "" } else { text }
            )?;
        }
        Answer::Ok {
            content_type,
            digest,
            body,
        } => {
            let len = match &body {
                Body::Bytes(b) => b.len() as u64,
                Body::File(_, n) => *n,
            };
            write!(
                out,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n\
                 Docker-Distribution-API-Version: registry/2.0\r\nConnection: close\r\n"
            )?;
            if let Some(d) = &digest {
                write!(out, "Docker-Content-Digest: {d}\r\n")?;
            }
            write!(out, "\r\n")?;
            if !head {
                match body {
                    Body::Bytes(b) => out.write_all(&b)?,
                    Body::File(path, _) => {
                        let mut f = std::fs::File::open(path)?;
                        std::io::copy(&mut (&mut f).take(len), &mut out)?;
                    }
                }
            }
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Pin;
    use crate::manifest::{fixtures, OCI_INDEX, OCI_MANIFEST};

    struct Fixture {
        root: std::path::PathBuf,
        registry: Registry,
        index: Digest,
        image: Digest,
        layer: Digest,
    }

    fn fixture(tag: &str) -> Fixture {
        let root =
            std::env::temp_dir().join(format!("forge-oci-serve-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        let (config, layer) = (b"config".to_vec(), b"layer bytes".to_vec());
        let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
        store.put_verified(&cd, &config).unwrap();
        store.put_verified(&ld, &layer).unwrap();
        let image = fixtures::image(&cd, &[&ld]);
        let id = Digest::of(&image);
        store.put_verified(&id, &image).unwrap();
        let index = fixtures::index(&[(&id, "linux", "amd64")]);
        let xd = Digest::of(&index);
        store.put_verified(&xd, &index).unwrap();
        let access = Access::compute(
            &store,
            &[Pin {
                repository: "library/postgres".into(),
                digest: xd.clone(),
            }],
        );
        Fixture {
            root,
            registry: Registry::new(store, access),
            index: xd,
            image: id,
            layer: ld,
        }
    }

    #[test]
    fn a_pinned_index_its_child_and_its_blobs_are_served_with_their_types() {
        let f = fixture("ok");
        let get = |p: String| answer(&f.registry, "GET", &p);
        let Answer::Ok {
            content_type,
            digest,
            ..
        } = get(format!("/v2/library/postgres/manifests/{}", f.index))
        else {
            panic!()
        };
        assert_eq!(
            (content_type.as_str(), digest),
            (OCI_INDEX, Some(f.index.clone()))
        );
        let Answer::Ok { content_type, .. } =
            get(format!("/v2/library/postgres/manifests/{}", f.image))
        else {
            panic!()
        };
        assert_eq!(content_type, OCI_MANIFEST);
        assert!(matches!(
            get(format!("/v2/library/postgres/blobs/{}", f.layer)),
            Answer::Ok { .. }
        ));
        assert!(matches!(get("/v2/".into()), Answer::Ok { .. }));
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_tag_is_refused_with_pull_by_digest() {
        let f = fixture("tag");
        assert_eq!(
            answer(&f.registry, "GET", "/v2/library/postgres/manifests/16"),
            Answer::Status(404, "pull by digest")
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_digest_under_another_repository_is_not_found() {
        let f = fixture("name");
        for path in [
            format!("/v2/library/redis/manifests/{}", f.index),
            format!("/v2/library/redis/blobs/{}", f.layer),
        ] {
            assert_eq!(
                answer(&f.registry, "GET", &path),
                Answer::Status(404, "not found"),
                "{path}"
            );
        }
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn every_write_method_is_refused() {
        let f = fixture("write");
        for m in ["PUT", "POST", "PATCH", "DELETE"] {
            assert_eq!(
                answer(
                    &f.registry,
                    m,
                    &format!("/v2/library/postgres/blobs/{}", f.layer)
                ),
                Answer::Status(405, "pull only"),
                "{m}"
            );
        }
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_tampered_blob_is_a_500_with_no_body() {
        let f = fixture("tamper");
        std::fs::write(f.registry.store.path_of(&f.layer), b"tampered").unwrap();
        assert_eq!(
            answer(
                &f.registry,
                "GET",
                &format!("/v2/library/postgres/blobs/{}", f.layer)
            ),
            Answer::Status(500, "")
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    /// Over a real socket, as a client sees it: headers, length, body.
    #[test]
    fn the_wire_carries_the_digest_header_and_the_exact_bytes() {
        let f = fixture("wire");
        let layer = f.layer.clone();
        let root = f.root.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let registry = Arc::new(f.registry);
        std::thread::spawn(move || serve(listener, registry));
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "GET /v2/library/postgres/blobs/{layer} HTTP/1.1\r\nHost: x\r\n\r\n"
        )
        .unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(
            text.contains(&format!("Docker-Content-Digest: {layer}\r\n")),
            "{text}"
        );
        assert!(text.ends_with("\r\n\r\nlayer bytes"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A TLS hello gets a plain HTTP answer at once, not a hang.
    #[test]
    fn a_tls_hello_gets_a_plain_http_answer() {
        let f = fixture("tls");
        let root = f.root.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || serve(listener, Arc::new(f.registry)));
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        s.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05, 1, 2, 3, 4, 5])
            .unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        assert!(
            resp.starts_with(b"HTTP/1.1 400"),
            "{}",
            String::from_utf8_lossy(&resp)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
