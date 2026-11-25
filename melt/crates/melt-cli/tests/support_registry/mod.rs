//! An upstream image registry for tests (feature `melt-deploy-imports-upstream-images-into-node-registry`): TLS on
//! loopback with a certificate from an authority this process makes, serving a two-platform index by digest. A test
//! trusts it through `SSL_CERT_FILE`, as a deploy trusts a real registry. Used by `native_deploy::tests` and by
//! `tests/native_upstream_import_real.rs`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

pub fn sha(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// A two-platform image: an index over this host's linux manifest and another platform's.
pub struct UpstreamImage {
    /// The index digest, which a spec pins.
    pub index: String,
    /// The digests a deploy imports: the index, this host's manifest, its config and its layers.
    pub host: Vec<String>,
    /// The digests of the other platform only.
    pub other: Vec<String>,
    /// Every blob and manifest by digest.
    pub blobs: BTreeMap<String, Vec<u8>>,
}

pub fn two_platform_image(layers: &[Vec<u8>]) -> UpstreamImage {
    let (host_arch, other_arch) = if cfg!(target_arch = "aarch64") {
        ("arm64", "amd64")
    } else {
        ("amd64", "arm64")
    };
    let mut blobs = BTreeMap::new();
    let mut manifest = |arch: &str, layers: &[Vec<u8>]| {
        let config = serde_json::to_vec(&json!({"architecture": arch, "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []}}))
        .unwrap();
        let mut digests = Vec::new();
        let described: Vec<Value> = layers
            .iter()
            .map(|l| {
                blobs.insert(sha(l), l.clone());
                digests.push(sha(l));
                json!({"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                       "digest": sha(l), "size": l.len()})
            })
            .collect();
        let m = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": sha(&config), "size": config.len()},
            "layers": described,
        }))
        .unwrap();
        digests.extend([sha(&config), sha(&m)]);
        let entry = json!({"mediaType": MANIFEST_TYPE, "digest": sha(&m), "size": m.len(),
                           "platform": {"os": "linux", "architecture": arch}});
        blobs.insert(sha(&config), config);
        blobs.insert(sha(&m), m);
        (entry, digests)
    };
    let (other_entry, other) = manifest(other_arch, &[b"the other platform's layer".to_vec()]);
    let (host_entry, mut host) = manifest(host_arch, layers);
    let index = serde_json::to_vec(&json!({
        "schemaVersion": 2, "mediaType": INDEX_TYPE, "manifests": [other_entry, host_entry],
    }))
    .unwrap();
    let digest = sha(&index);
    blobs.insert(digest.clone(), index);
    host.push(digest.clone());
    UpstreamImage {
        index: digest,
        host,
        other,
        blobs,
    }
}

/// The running registry.
#[derive(Clone)]
pub struct Upstream {
    pub port: u16,
    pub blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// Every request line.
    pub log: Arc<Mutex<Vec<String>>>,
    /// Answer every request 500.
    pub broken: Arc<AtomicBool>,
}

impl Upstream {
    /// Serve `image` and write the authority that signed the registry's certificate to `ca_file`.
    pub fn start(image: &UpstreamImage, ca_file: &Path) -> Upstream {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        std::fs::write(ca_file, ca.self_signed(&ca_key).unwrap().pem()).unwrap();
        let issuer = Issuer::new(ca, ca_key);
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let reg = Upstream {
            port: listener.local_addr().unwrap().port(),
            blobs: Arc::new(Mutex::new(image.blobs.clone())),
            log: Arc::default(),
            broken: Arc::default(),
        };
        let r = reg.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let Ok(conn) = rustls::ServerConnection::new(config.clone()) else {
                    continue;
                };
                let mut tls = rustls::StreamOwned::new(conn, stream);
                if r.answer(&mut tls).is_ok() {
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                }
            }
        });
        reg
    }

    pub fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn answer<S: Read + Write>(&self, s: &mut S) -> std::io::Result<()> {
        // The request head, one byte at a time. A pull sends only GETs, which have no body.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 16384 {
            if s.read(&mut byte)? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let line = head.lines().next().unwrap_or("").to_string();
        let path = line.split(' ').nth(1).unwrap_or("").to_string();
        self.log.lock().unwrap().push(line);
        let digest = path.rsplit('/').next().unwrap_or("");
        let body = self.blobs.lock().unwrap().get(digest).cloned();
        let (status, body) = match body {
            _ if self.broken.load(Ordering::SeqCst) => ("500 Internal Server Error", Vec::new()),
            Some(b) => ("200 OK", b),
            None => ("404 Not Found", Vec::new()),
        };
        write!(
            s,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        s.write_all(&body)?;
        s.flush()
    }
}
