//! `fastenv serve` pulls an image pushed to the node registry (feature
//! `fastenv-serve-pulls-layout-from-node-registry`).
//!
//! Canonical docs: "The node registry pull, as implemented" in `crates/fastenv/docs/service-seam.md`.
//!
//! The image. Two layers, as a `layout` is pushed: a gzip base with this host's `/bin/sh`, its shared
//! objects and `app/stale`, with no `/proc`, `/dev` or `/tmp`, then a gzip layer that adds
//! `app/greeting` and whites `app/stale` out. It is pushed by digest with the requests
//! `melt deploy` makes (`Registry::push_layout`): HEAD, POST and PUT per blob, then PUT of the
//! manifest. The registry is a stand-in in this test process on a loopback port, which keeps what it is
//! sent and checks each digest. It is not flowd's registry, which is pull only.
//!
//! Two tiers.
//! - Everywhere, the CI lane included: the image admission `wire_serve::server_config` wires from the
//!   operator file pulls the pushed image and refuses by name. No job runs.
//! - With `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2 subtree (`grant_host_*`): the shipped
//!   `fastenv serve` with the installed `fastenv-ns` starts the workload from the pulled image, and the
//!   defeat run starts the same workload with the node registry wiring taken out of the operator file.
//!   Elsewhere these print `not run:`. Advisory developer-host evidence, never protected-runner proof.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastenv::backend::ImageRef;
use fastenv::conformance::registry_stand_in::job_root_layer;
use fastenv::socket_grant::AdmittedAuthority;
use fastenv::watcher_token;
use fastenv::wire_serve::{server_config, CgroupPlacement, OperatorConfig};
use fastenv::wire_server::ImageAdmission;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const PRINCIPAL: &str = "melt-deploy";
const DEPLOYMENT: &str = "node-registry";
const GREETING: &str = "from-the-node-registry";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const GZIP_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

fn sha(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

// ---- the node registry stand-in ----------------------------------------------------------------

#[derive(Clone)]
struct NodeRegistry {
    port: u16,
    blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    log: Arc<Mutex<Vec<String>>>,
    /// A request path containing this is answered one byte at a time.
    trickle: Arc<Mutex<Option<String>>>,
}

/// The pause between two bytes of a trickled answer.
const TRICKLE: Duration = Duration::from_millis(200);

impl NodeRegistry {
    fn start() -> NodeRegistry {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let reg = NodeRegistry {
            port: l.local_addr().unwrap().port(),
            blobs: Arc::default(),
            log: Arc::default(),
            trickle: Arc::default(),
        };
        let r = reg.clone();
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                r.answer(conn);
            }
        });
        reg
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn url(&self) -> String {
        format!("http://{}", self.host())
    }

    fn answer(&self, mut conn: std::net::TcpStream) {
        let mut r = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).unwrap();
        let line = line.trim_end().to_owned();
        self.log.lock().unwrap().push(line.clone());
        let mut parts = line.split(' ');
        let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
        let last = path.rsplit('/').next().unwrap();
        let mut blobs = self.blobs.lock().unwrap();
        let (status, extra, out): (&str, String, Vec<u8>) = match method {
            "HEAD" | "GET" => match blobs.get(last) {
                Some(b) => ("200 OK", String::new(), b.clone()),
                None => ("404 Not Found", String::new(), Vec::new()),
            },
            "POST" => ("202 Accepted", format!("Location: {path}u\r\n"), Vec::new()),
            "PUT" => {
                let d = path.split_once("?digest=").map_or(last, |(_, d)| d);
                if sha(&body) == d {
                    blobs.insert(d.to_owned(), body);
                    ("201 Created", String::new(), Vec::new())
                } else {
                    ("400 Bad Request", String::new(), Vec::new())
                }
            }
            _ => ("405 Method Not Allowed", String::new(), Vec::new()),
        };
        let _ = write!(
            conn,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            out.len()
        );
        let slow = self.trickle.lock().unwrap().clone();
        if method == "GET" && slow.is_some_and(|s| path.contains(&s)) {
            std::thread::spawn(move || {
                for byte in out {
                    if conn.write_all(&[byte]).is_err() {
                        break;
                    }
                    std::thread::sleep(TRICKLE);
                }
            });
        } else if method != "HEAD" {
            let _ = conn.write_all(&out);
        }
    }

    /// Push `image` under `repository`, by digest, as `melt deploy` imports a layout.
    fn push(&self, repository: &str, image: &Image) {
        let base = format!("{}/v2/{repository}", self.url());
        for b in &image.blobs {
            let d = sha(b);
            if ureq::head(&format!("{base}/blobs/{d}")).call().is_ok() {
                continue;
            }
            let start = ureq::post(&format!("{base}/blobs/uploads/"))
                .call()
                .unwrap();
            let location = start.header("Location").unwrap();
            ureq::put(&format!("{}{location}?digest={d}", self.url()))
                .send_bytes(b)
                .unwrap();
        }
        for m in &image.manifests {
            ureq::put(&format!("{base}/manifests/{}", sha(m)))
                .set("Content-Type", MANIFEST_TYPE)
                .send_bytes(m)
                .unwrap();
        }
    }

    fn requests(&self, needle: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }
}

// ---- the image ---------------------------------------------------------------------------------

struct Image {
    /// The config and the layers.
    blobs: Vec<Vec<u8>>,
    /// Child manifests first: the last one is the image.
    manifests: Vec<Vec<u8>>,
}

impl Image {
    fn digest(&self) -> String {
        sha(self.manifests.last().unwrap())
    }
    fn layer(&self, n: usize) -> String {
        sha(&self.blobs[n + 1])
    }
}

fn gzip(tar: Vec<u8>) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(&tar).unwrap();
    e.finish().unwrap()
}

fn add(b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(0o644);
    h.set_size(data.len() as u64);
    b.append_data(&mut h, path, data).unwrap();
}

/// The host's `/bin/sh` layer without the launcher mount points, plus `app/stale`.
fn base_layer() -> Vec<u8> {
    let layer = job_root_layer(&["/bin/sh"]).unwrap();
    let mut src = tar::Archive::new(flate2::read::GzDecoder::new(layer.as_slice()));
    let mut out = tar::Builder::new(Vec::new());
    for e in src.entries().unwrap() {
        let mut e = e.unwrap();
        let path = e.path().unwrap().into_owned();
        if ["proc", "dev", "tmp"].iter().any(|m| path == Path::new(m)) {
            continue;
        }
        let mut h = e.header().clone();
        let mut data = Vec::new();
        e.read_to_end(&mut data).unwrap();
        out.append_data(&mut h, path, data.as_slice()).unwrap();
    }
    add(&mut out, "app/stale", b"left behind\n");
    gzip(out.into_inner().unwrap())
}

fn image() -> Image {
    let mut top = tar::Builder::new(Vec::new());
    add(&mut top, "app/greeting", format!("{GREETING}\n").as_bytes());
    add(&mut top, "app/.wh.stale", b"");
    let layers = [base_layer(), gzip(top.into_inner().unwrap())];
    let config = serde_json::to_vec(&json!({"architecture": "amd64", "os": "linux",
        "rootfs": {"type": "layers", "diff_ids": []}}))
    .unwrap();
    let described: Vec<Value> = layers
        .iter()
        .map(|l| json!({"mediaType": GZIP_LAYER, "digest": sha(l), "size": l.len()}))
        .collect();
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2, "mediaType": MANIFEST_TYPE,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                   "digest": sha(&config), "size": config.len()},
        "layers": described,
    }))
    .unwrap();
    let mut blobs = vec![config];
    blobs.extend(layers);
    Image {
        blobs,
        manifests: vec![manifest],
    }
}

/// The same image behind a multi-platform index.
fn indexed(mut image: Image) -> Image {
    let child = image.manifests.last().unwrap().clone();
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let entry = |digest: String, arch: &str| {
        json!({"mediaType": MANIFEST_TYPE, "digest": digest, "size": child.len(),
               "platform": {"os": "linux", "architecture": arch}})
    };
    let index = serde_json::to_vec(&json!({
        "schemaVersion": 2, "mediaType": INDEX_TYPE,
        "manifests": [entry(sha(b"another platform"), "riscv64"), entry(sha(&child), arch)],
    }))
    .unwrap();
    image.manifests.push(index);
    image
}

// ---- the admission `server_config` wires -------------------------------------------------------

fn home_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("nrp-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// Cache trees are sealed read-only: make them removable before the directory goes.
fn unseal(p: &Path) {
    if let Ok(m) = std::fs::symlink_metadata(p) {
        if m.is_dir() {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                unseal(&e.path());
            }
        }
    }
}

fn images_section(dir: &Path, source: (&str, &str), repository: &str, max_secs: u64) -> Value {
    let mut v = json!({
        "cache_dir": dir.join("cache"), "policy_revision": 1,
        "principals": {PRINCIPAL: [repository]},
        "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": max_secs,
    });
    v[source.0] = json!(source.1);
    v
}

fn admission(dir: &Path, source: (&str, &str), repository: &str) -> Arc<dyn ImageAdmission> {
    admission_within(dir, source, repository, 120)
}

fn admission_within(
    dir: &Path,
    source: (&str, &str),
    repository: &str,
    max_secs: u64,
) -> Arc<dyn ImageAdmission> {
    let cfg = OperatorConfig::parse(
        &json!({"state_dir": dir.join("op"),
                "images": images_section(dir, source, repository, max_secs)})
        .to_string(),
    )
    .unwrap();
    let placement = CgroupPlacement {
        root: "/cg".into(),
        reported: "/r".into(),
    };
    server_config(&cfg, "boot", &placement)
        .unwrap()
        .images
        .expect("the images section is wired")
}

fn authority(digest: &str) -> AdmittedAuthority {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    AdmittedAuthority {
        token_id: "t".into(),
        principal: PRINCIPAL.into(),
        incarnation: None,
        job: "j".into(),
        svc_gen: "1".into(),
        // SAFETY: getuid cannot fail.
        host_uid: unsafe { libc::getuid() },
        images: [digest.to_owned()].into(),
        expires_ms: now_ms + 600_000,
    }
}

fn admit(a: &dyn ImageAdmission, who: &str, repo: &str, digest: &str) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let image = ImageRef {
        repository: repo.to_owned(),
        digest: digest.to_owned(),
    };
    a.admit(&authority(who), &image, "inc-1", now)
}

#[test]
fn the_wired_admission_pulls_a_pushed_image_by_digest_and_merges_its_layers() {
    for img in [image(), indexed(image())] {
        let registry = NodeRegistry::start();
        let repo = format!("{}/acme/app", registry.host());
        registry.push("acme/app", &img);
        let dir = home_dir("pull");
        let a = admission(dir.path(), ("node_registry", &registry.url()), &repo);
        let digest = img.digest();
        admit(a.as_ref(), &digest, &repo, &digest).expect("the pushed image is pulled");
        let root = a.job_root("inc-1", true).unwrap().expect("a pinned tree");
        assert_eq!(
            std::fs::read_to_string(root.join("app/greeting")).unwrap(),
            format!("{GREETING}\n")
        );
        assert!(!root.join("app/stale").exists(), "the whiteout applied");
        assert!(root.join("bin/sh").is_file());
        for m in ["proc", "dev", "tmp"] {
            assert!(root.join(m).is_dir(), "{m}");
        }
        a.recheck("inc-1").unwrap();
        assert_eq!(registry.requests("GET /v2/acme/app/blobs/"), 2);
        // A warm hit asks the registry again and fetches no layer.
        let before = registry.requests("GET /v2/acme/app/manifests/");
        admit(a.as_ref(), &digest, &repo, &digest).unwrap();
        assert_eq!(registry.requests("GET /v2/acme/app/manifests/"), before + 1);
        assert_eq!(registry.requests("GET /v2/acme/app/blobs/"), 2);
        // The registry no longer holds the manifest: the warm tree is not permission.
        registry.blobs.lock().unwrap().remove(&digest);
        assert_eq!(
            admit(a.as_ref(), &digest, &repo, &digest),
            Err("not-found".to_owned())
        );
        unseal(dir.path());
    }
}

/// [`image`] with a top layer that holds an absolute link, as a distribution base image does.
fn linked_image() -> Image {
    let mut image = image();
    let mut top = tar::Builder::new(Vec::new());
    add(&mut top, "etc/alternatives/awk", b"the awk\n");
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_mode(0o777);
    h.set_size(0);
    top.append_link(&mut h, "usr/bin/awk", "/etc/alternatives/awk")
        .unwrap();
    let layer = gzip(top.into_inner().unwrap());
    let mut manifest: Value = serde_json::from_slice(&image.manifests.pop().unwrap()).unwrap();
    manifest["layers"]
        .as_array_mut()
        .unwrap()
        .push(json!({"mediaType": GZIP_LAYER, "digest": sha(&layer), "size": layer.len()}));
    image.blobs.push(layer);
    image.manifests.push(serde_json::to_vec(&manifest).unwrap());
    image
}

/// What `melt deploy` leaves in the node registry for an upstream image: an index of which only this host's child
/// was pushed. The image holds an absolute link.
#[test]
fn the_wired_admission_pulls_an_index_with_an_absent_child_and_an_absolute_link() {
    let img = indexed(linked_image());
    let registry = NodeRegistry::start();
    let repo = format!("{}/library/tool", registry.host());
    registry.push("library/tool", &img);
    let absent = sha(b"another platform");
    assert!(!registry.blobs.lock().unwrap().contains_key(&absent));
    let dir = home_dir("link");
    let a = admission(dir.path(), ("node_registry", &registry.url()), &repo);
    let digest = img.digest();
    admit(a.as_ref(), &digest, &repo, &digest).expect("the index is pulled");
    assert_eq!(registry.requests(&absent), 0);
    let root = a.job_root("inc-1", true).unwrap().expect("a pinned tree");
    assert_eq!(
        std::fs::read_link(root.join("usr/bin/awk")).unwrap(),
        Path::new("../../etc/alternatives/awk")
    );
    assert_eq!(
        std::fs::read_to_string(root.join("usr/bin/awk")).unwrap(),
        "the awk\n"
    );
    a.recheck("inc-1").unwrap();
    unseal(dir.path());
}

#[test]
fn the_wired_admission_refuses_by_name_and_publishes_nothing() {
    let img = image();
    let digest = img.digest();
    let cases: [(&str, &str); 6] = [
        ("tampered layer", "blob-digest-mismatch"),
        ("tampered manifest", "corrupt"),
        ("absent layer", "not-found"),
        ("digest outside the token", "not-found"),
        (
            "repository outside the enrollment",
            "repository-not-granted",
        ),
        ("repository on another host", "not-found"),
    ];
    for (case, want) in cases {
        let registry = NodeRegistry::start();
        registry.push("acme/app", &img);
        let mut repo = format!("{}/acme/app", registry.host());
        let enrolled = repo.clone();
        let mut granted = digest.clone();
        let mut enrolled = enrolled.as_str();
        let upstream = "docker.io/library/postgres";
        match case {
            "tampered layer" => {
                let mut blobs = registry.blobs.lock().unwrap();
                let other = img.blobs[2].clone();
                blobs.insert(img.layer(0), other);
            }
            "tampered manifest" => {
                let mut blobs = registry.blobs.lock().unwrap();
                blobs.get_mut(&digest).unwrap().push(b' ');
            }
            "absent layer" => {
                registry.blobs.lock().unwrap().remove(&img.layer(1));
            }
            "digest outside the token" => granted = sha(b"another image"),
            "repository outside the enrollment" => repo = format!("{}/acme/other", registry.host()),
            _ => {
                repo = upstream.to_owned();
                enrolled = upstream;
            }
        }
        let dir = home_dir("refuse");
        let a = admission(dir.path(), ("node_registry", &registry.url()), enrolled);
        assert_eq!(
            admit(a.as_ref(), &granted, &repo, &digest),
            Err(want.to_owned()),
            "{case}"
        );
        let trees = std::fs::read_dir(dir.path().join("cache/trees")).unwrap();
        assert_eq!(trees.count(), 0, "{case}: nothing is published");
        unseal(dir.path());
    }
}

/// A manifest or index the parse or the digest check refuses asks the registry for no blob.
#[test]
fn a_malformed_document_is_refused_before_any_blob_is_requested() {
    let img = image();
    let good: Value = serde_json::from_slice(img.manifests.last().unwrap()).unwrap();
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let index_of = |child: String| {
        json!({"schemaVersion": 2, "mediaType": INDEX_TYPE,
               "manifests": [{"mediaType": MANIFEST_TYPE, "digest": child, "size": 1,
                              "platform": {"os": "linux", "architecture": arch}}]})
    };
    let mut string_size = good.clone();
    string_size["layers"][0]["size"] = json!("1");
    let cases = [
        (
            "malformed digest in the chosen entry",
            index_of("sha256:short".to_owned()),
            "source-error",
        ),
        (
            "sha512 digest in the chosen entry",
            index_of(format!("sha512:{}", "a".repeat(128))),
            "malformed-digest",
        ),
        ("string layer size", string_size, "source-error"),
    ];
    for (case, document, want) in cases {
        let registry = NodeRegistry::start();
        registry.push("acme/app", &img);
        let bytes = serde_json::to_vec(&document).unwrap();
        let digest = sha(&bytes);
        registry.blobs.lock().unwrap().insert(digest.clone(), bytes);
        let repo = format!("{}/acme/app", registry.host());
        let dir = home_dir("malformed");
        let a = admission(dir.path(), ("node_registry", &registry.url()), &repo);
        assert_eq!(
            admit(a.as_ref(), &digest, &repo, &digest),
            Err(want.to_owned()),
            "{case}"
        );
        assert!(
            registry.requests("GET /v2/acme/app/manifests/") > 0,
            "{case}"
        );
        assert_eq!(registry.requests("GET /v2/acme/app/blobs/"), 0, "{case}");
        let trees = std::fs::read_dir(dir.path().join("cache/trees")).unwrap();
        assert_eq!(trees.count(), 0, "{case}: nothing is published");
        unseal(dir.path());
    }
}

/// `max_secs` bounds the whole `prepare`, the registry's answers included: a registry that sends a
/// manifest or a layer one byte at a time, each well inside any per-read timeout, is cut off.
#[test]
fn a_trickling_registry_is_refused_when_the_prepare_deadline_passes() {
    let img = image();
    let digest = img.digest();
    for part in ["/manifests/", "/blobs/"] {
        let registry = NodeRegistry::start();
        registry.push("acme/app", &img);
        *registry.trickle.lock().unwrap() = Some(part.to_owned());
        let repo = format!("{}/acme/app", registry.host());
        let dir = home_dir("trickle");
        let a = admission_within(dir.path(), ("node_registry", &registry.url()), &repo, 1);
        let (done, outcome) = std::sync::mpsc::channel();
        let (r, d) = (repo.clone(), digest.clone());
        std::thread::spawn(move || {
            let _ = done.send(admit(a.as_ref(), &d, &r, &d));
        });
        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(Err("expansion-exceeded".to_owned())),
            "{part}: the prepare did not end at its deadline"
        );
        let trees = std::fs::read_dir(dir.path().join("cache/trees")).unwrap();
        assert_eq!(trees.count(), 0, "{part}: nothing is published");
        unseal(dir.path());
    }
}

/// Defeat run, every host: with the node registry wiring taken out of the operator file, leaving the
/// descriptor socket that no shipped binary serves, the same pushed image is not pulled.
#[test]
fn defeat_without_the_node_registry_wiring_the_pushed_image_is_refused() {
    let img = image();
    let registry = NodeRegistry::start();
    registry.push("acme/app", &img);
    let repo = format!("{}/acme/app", registry.host());
    let dir = home_dir("defeat");
    let socket = dir.path().join("registry.sock");
    let a = admission(
        dir.path(),
        ("registry_socket", socket.to_str().unwrap()),
        &repo,
    );
    let refused = admit(a.as_ref(), &img.digest(), &repo, &img.digest());
    println!("defeat (no node registry wiring): {refused:?}");
    assert_eq!(refused, Err("authority-unavailable".to_owned()));
    assert_eq!(registry.requests("GET "), 0);
    unseal(dir.path());
}

// ---- the shipped `fastenv serve` ---------------------------------------------------------------

/// True when the grant-host runs should run. Each `grant_host_*` test is named in
/// `ci/not-run-in-ci.tsv`, so the CI lane never starts it. With the grant asked for, a missing
/// prerequisite fails the test.
fn host_ready(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{test}: needs the installed fastenv-ns with its AppArmor userns grant, \
             set FASTENV_HOST_GRANT=1 on a grant host"
            ),
        );
        return false;
    }
    if let Err(e) = fastenv::grant::probe() {
        panic!("FASTENV_HOST_GRANT=1, yet the probe refuses: {e}");
    }
    if let Err(e) = fastenv::wire_serve::delegated_placement() {
        panic!("FASTENV_HOST_GRANT=1, yet this uid has no delegated cgroup v2 subtree: {e}");
    }
    true
}

/// A running `fastenv serve` and its watchdog, killed on drop.
struct Serve {
    children: Vec<Child>,
    dir: tempfile::TempDir,
    cfg: PathBuf,
    v1: PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Ok(text) = std::fs::read_to_string(&self.cfg) {
            if let Ok(c) = OperatorConfig::parse(&text) {
                if let Ok(p) = fastenv::wire_serve::placement_for(&c) {
                    let _ = std::fs::remove_dir(&p.root);
                }
            }
        }
        unseal(self.dir.path());
    }
}

fn start_serve(tag: &str, source: (&str, &str), repository: &str, digest: &str) -> (Serve, String) {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let dir = home_dir(tag);
    let config = json!({
        "state_dir": dir.path().join("op"),
        "cgroup_root": format!("fe-nrp-{tag}-{}", std::process::id()),
        "images": images_section(dir.path(), source, repository, 120),
        "capture": {"max_raw_bytes": 1u64 << 20},
        "controllers": {PRINCIPAL: {
            "ops": ["create","prepare","activate","stop","remove","status","operation",
                    "capabilities","events","logs","snapshot"],
            "deployments": [DEPLOYMENT], "images": [digest], "profiles": ["native-worker"],
            "tiers": ["grant"],
            "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                         "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
            "job_prefix": "op-", "job_max_ttl_secs": 600,
        }},
    });
    let cfg = dir.path().join("op.json");
    std::fs::write(&cfg, config.to_string()).unwrap();
    let v1 = dir.path().join("v1.sock");
    let fastenv = fastenv_bin::path();
    let spawn = |args: &[&str]| {
        Command::new(fastenv)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let (c, s) = (cfg.to_str().unwrap(), v1.to_str().unwrap());
    let children = vec![
        spawn(&["serve", "--wire-config", c, "--wire-socket", s]),
        spawn(&["watchdog", "--wire-config", c]),
    ];
    let operator =
        fastenv::wire_serve::operator_socket(&OperatorConfig::parse(&config.to_string()).unwrap());
    let mut serve = Serve {
        children,
        dir,
        cfg,
        v1,
    };
    let until = Instant::now() + Duration::from_secs(30);
    while !(operator.exists() && serve.v1.exists()) {
        if let Some(st) = serve.children[0].try_wait().unwrap() {
            panic!("fastenv serve exited {st}");
        }
        assert!(Instant::now() < until, "fastenv serve opened no sockets");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    watcher_token::request_enroll(&operator, PRINCIPAL, std::process::id(), None).unwrap();
    let token = watcher_token::request_grant_job(&operator, PRINCIPAL, &job(), 600)
        .unwrap()
        .token
        .expose()
        .to_owned();
    (serve, token)
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn job() -> String {
    format!("op-{}", uuid(7))
}

fn lines(serve: &Serve, token: &str, mut request: Value) -> BufReader<UnixStream> {
    let s = UnixStream::connect(&serve.v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    request["protocol"] = json!(1);
    request["token"] = json!(token);
    writeln!(&s, "{request}").unwrap();
    BufReader::new(s)
}

fn call(serve: &Serve, token: &str, request: Value) -> Value {
    let mut line = String::new();
    lines(serve, token, request).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("reply {line:?}: {e}"))
}

fn mutate(
    serve: &Serve,
    token: &str,
    n: u64,
    generation: Option<u64>,
    incarnation: Option<&str>,
    body: Value,
) -> Value {
    call(
        serve,
        token,
        json!({
            "session": uuid(1), "request": uuid(n),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": job()},
            "expected_generation": generation, "incarnation": incarnation, "body": body,
        }),
    )
}

fn succeeded(v: &Value) -> bool {
    v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded")
}

/// Create the workload from the pushed image and return the `prepare` reply.
fn create_and_prepare(serve: &Serve, token: &str, repository: &str, digest: &str) -> Value {
    let script = "read line < /app/greeting; echo \"$line\"; [ ! -e /app/stale ] && echo NO-STALE";
    let spec = json!({
        "image": {"repository": repository, "digest": digest},
        "command": ["/bin/sh", "-c", script],
        "env": {}, "network": {"egress": [], "ingress": []},
        "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                   "disk_bytes": 64u64 << 20, "wall_clock_secs": 120},
        "tier": "grant", "profile": "native-worker",
        "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
    });
    let c = mutate(
        serve,
        token,
        1,
        None,
        None,
        json!({"op": "create", "spec": spec}),
    );
    assert!(succeeded(&c), "create: {c}");
    mutate(serve, token, 2, Some(1), None, json!({"op": "prepare"}))
}

#[test]
fn grant_host_the_shipped_serve_starts_a_workload_from_the_image_pulled_from_the_node_registry() {
    let name = "grant_host_the_shipped_serve_starts_a_workload_from_the_image_pulled_from_the_node_registry";
    if !host_ready(name) {
        return;
    }
    let img = image();
    let registry = NodeRegistry::start();
    registry.push("acme/app", &img);
    let repo = format!("{}/acme/app", registry.host());
    let (serve, token) = start_serve(
        "run",
        ("node_registry", &registry.url()),
        &repo,
        &img.digest(),
    );
    let p = create_and_prepare(&serve, &token, &repo, &img.digest());
    assert!(succeeded(&p), "prepare: {p}");
    let inc = p["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned();
    let a = mutate(
        &serve,
        &token,
        3,
        Some(1),
        Some(&inc),
        json!({"op": "activate"}),
    );
    assert!(succeeded(&a), "activate: {a}");
    let mut stream = lines(
        &serve,
        &token,
        json!({"query": "logs", "incarnation": inc, "from": {"segment": 0, "offset": 0},
               "stream": {"buffer": 8, "deadline_ms": 30_000}}),
    );
    let mut text = String::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let v: Value = serde_json::from_str(&line).unwrap();
        text.push_str(v["item"]["text"].as_str().unwrap_or(""));
        if v.get("end").is_some() {
            break;
        }
    }
    println!("job output: {text:?}");
    println!("registry requests: {:?}", registry.log.lock().unwrap());
    assert!(text.contains(GREETING), "{text:?}");
    assert!(text.contains("NO-STALE"), "{text:?}");
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let v = call(
            &serve,
            &token,
            json!({"query": "snapshot",
                   "scope": {"deployment_id": DEPLOYMENT, "service_id": job()}}),
        );
        if v["result"]["services"][0]["lifecycle"] == json!("exited") {
            assert_eq!(v["result"]["services"][0]["exit"]["code"], json!(0), "{v}");
            break;
        }
        assert!(Instant::now() < until, "the job never exited: {v}");
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(registry.requests("GET /v2/acme/app/blobs/"), 2);
}

#[test]
fn grant_host_defeat_the_shipped_serve_without_the_node_registry_wiring_refuses_the_pull() {
    let name =
        "grant_host_defeat_the_shipped_serve_without_the_node_registry_wiring_refuses_the_pull";
    if !host_ready(name) {
        return;
    }
    let img = image();
    let registry = NodeRegistry::start();
    registry.push("acme/app", &img);
    let repo = format!("{}/acme/app", registry.host());
    let socket_dir = home_dir("nosock");
    let socket = socket_dir.path().join("registry.sock");
    let (serve, token) = start_serve(
        "off",
        ("registry_socket", socket.to_str().unwrap()),
        &repo,
        &img.digest(),
    );
    let p = create_and_prepare(&serve, &token, &repo, &img.digest());
    println!("defeat (no node registry wiring): prepare replied {p}");
    assert!(!succeeded(&p), "{p}");
    assert!(p.to_string().contains("authority-unavailable"), "{p}");
    assert_eq!(registry.requests("GET "), 0);
}
