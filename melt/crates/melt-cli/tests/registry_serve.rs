//! `melt registry serve` against the real binary on a loopback port (feature
//! `melt-registry-serve-accepts-digest-push`). The pushes are `melt-runtime`'s, as a native `melt deploy` makes
//! them, and the pull is fastenv's node registry admission as `wire_serve::server_config` wires it.
//!
//! Canonical docs: "Node registry" in `melt/docs/design/deploy.md`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastenv::backend::ImageRef;
use fastenv::socket_grant::AdmittedAuthority;
use fastenv::wire_serve::{server_config, CgroupPlacement, OperatorConfig};
use melt_runtime::{Digest, Registry, Trust};
use serde_json::{json, Value};

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const BLOB_TYPE: &str = "application/octet-stream";
/// What the server claims for a new record file and for each directory a record makes.
const RECORD_COST: u64 = 4096;

// ---- the server ----------------------------------------------------------------------------------

/// A running `melt registry serve`. Drop kills it.
struct Served {
    child: Child,
    host: String,
}

impl Served {
    fn start(store: &Path, listen: &str, extra: &[&str], envs: &[(&str, &str)]) -> Served {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["registry", "serve", "--listen", listen, "--store"])
            .arg(store)
            .args(extra)
            .envs(envs.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let host = line
            .trim_end()
            .strip_prefix("listening: ")
            .unwrap_or_else(|| panic!("no listening line, got {line:?}"))
            .to_owned();
        Served { child, host }
    }

    fn on(store: &Path) -> Served {
        Served::start(store, "127.0.0.1:0", &[], &[])
    }

    fn client(&self) -> Registry {
        Registry::new(&self.host, Trust::PlainHttp).unwrap()
    }

    fn send(&self, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) -> Answer {
        let mut conn = TcpStream::connect(&self.host).unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.host,
            body.len()
        );
        if let Some(t) = content_type {
            head.push_str(&format!("Content-Type: {t}\r\n"));
        }
        head.push_str("\r\n");
        conn.write_all(head.as_bytes()).unwrap();
        conn.write_all(body).unwrap();
        let mut r = BufReader::new(conn);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let status = line.split(' ').nth(1).unwrap().parse().unwrap();
        let mut headers = BTreeMap::new();
        loop {
            let mut h = String::new();
            r.read_line(&mut h).unwrap();
            let Some((k, v)) = h.trim_end().split_once(':') else {
                break;
            };
            headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
        }
        let mut body = Vec::new();
        r.read_to_end(&mut body).unwrap();
        Answer {
            status,
            headers,
            body,
        }
    }

    fn get(&self, path: &str) -> Answer {
        self.send("GET", path, None, b"")
    }

    fn head(&self, path: &str) -> Answer {
        self.send("HEAD", path, None, b"")
    }

    /// `POST` an upload, then `PUT` its location with `?digest=`, as a push does.
    fn upload(&self, repository: &str, digest: &str, body: &[u8]) -> Answer {
        let start = self.send(
            "POST",
            &format!("/v2/{repository}/blobs/uploads/"),
            None,
            b"",
        );
        assert_eq!(start.status, 202);
        let location = start.headers.get("location").expect("a Location");
        self.send(
            "PUT",
            &format!("{location}?digest={digest}"),
            Some(BLOB_TYPE),
            body,
        )
    }

    fn put_manifest(&self, repository: &str, content_type: &str, bytes: &[u8]) -> Answer {
        self.send(
            "PUT",
            &format!("/v2/{repository}/manifests/{}", sha(bytes)),
            Some(content_type),
            bytes,
        )
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

// ---- images ----------------------------------------------------------------------------------------

fn sha(bytes: &[u8]) -> String {
    Digest::of(bytes).to_string()
}

/// A gzip tar of one file.
fn layer(path: &str, text: &[u8]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_ustar();
    h.set_mode(0o644);
    h.set_size(text.len() as u64);
    tar.append_data(&mut h, path, text).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

/// A two-layer image: its manifest, and its config and layers.
struct Image {
    manifest: Vec<u8>,
    blobs: Vec<Vec<u8>>,
}

impl Image {
    fn new() -> Image {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        };
        let config = serde_json::to_vec(&json!({"architecture": arch, "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []}}))
        .unwrap();
        let layers = [
            layer("opt/lower", b"from the lower layer"),
            layer("opt/upper", b"from the upper layer"),
        ];
        let described: Vec<Value> = layers
            .iter()
            .map(|l| {
                json!({"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                       "digest": sha(l), "size": l.len()})
            })
            .collect();
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": sha(&config), "size": config.len()},
            "layers": described,
        }))
        .unwrap();
        let [lower, upper] = layers;
        Image {
            manifest,
            blobs: vec![config, lower, upper],
        }
    }

    fn digest(&self) -> Digest {
        Digest::of(&self.manifest)
    }

    /// Write the image as an OCI image layout at `dir`.
    fn layout(&self, dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        std::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        for b in self.blobs.iter().chain([&self.manifest]) {
            std::fs::write(dir.join("blobs/sha256").join(Digest::of(b).hex()), b).unwrap();
        }
        dir.to_path_buf()
    }

    /// Assert that the manifest and every blob are served under `repository`.
    fn assert_served(&self, server: &Served, repository: &str) {
        let paths = self.blobs.iter().map(|b| ("blobs", b, BLOB_TYPE)).chain([(
            "manifests",
            &self.manifest,
            MANIFEST_TYPE,
        )]);
        for (kind, bytes, content_type) in paths {
            let path = format!("/v2/{repository}/{kind}/{}", sha(bytes));
            let got = server.get(&path);
            assert_eq!(got.status, 200, "GET {path}: {}", got.text());
            assert_eq!(&got.body, bytes, "{path}");
            assert_eq!(got.headers["content-type"], content_type, "{path}");
            let head = server.head(&path);
            assert_eq!(head.status, 200, "HEAD {path}");
            assert_eq!(head.headers["content-length"], bytes.len().to_string());
            assert_eq!(head.headers["content-type"], content_type);
            assert!(head.body.is_empty());
        }
    }
}

// ---- the cases -------------------------------------------------------------------------------------

#[test]
fn a_pushed_layout_is_served_by_digest_and_a_repush_sends_no_blob() {
    let dir = tempfile::tempdir().unwrap();
    let server = Served::on(&dir.path().join("store"));
    let image = Image::new();
    let layout = image.layout(&dir.path().join("layout"));
    assert_eq!(server.get("/v2/").status, 200);
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .expect("the first push");
    image.assert_served(&server, "acme/app");
    // With the blobs gone from the layout, a push that had to send one would fail to read it.
    for b in &image.blobs {
        std::fs::remove_file(layout.join("blobs/sha256").join(Digest::of(b).hex())).unwrap();
    }
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .expect("a second push sends no blob body");
    // The same layout pushed under a new repository does have to send them.
    server
        .client()
        .push_layout(&layout, "acme/second", &image.digest())
        .expect_err("a repository that holds nothing is sent every blob");
}

#[test]
fn tags_bad_digests_and_a_non_loopback_listen_are_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    for listen in ["0.0.0.0:0", "192.0.2.1:5000", "[::]:0", "example.com:5000"] {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["registry", "serve", "--listen", listen, "--store"])
            .arg(dir.path().join("refused"))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{listen}: {err}");
        assert!(err.contains("binds only a loopback address"), "{err}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("listening:"));
    }
    // The one name the rule takes, which binds 127.0.0.1.
    let by_name = ["localhost", "0"].join(":");
    let local = Served::start(&dir.path().join("local"), &by_name, &[], &[]);
    assert!(local.host.starts_with("127.0.0.1:"), "{}", local.host);

    let server = Served::on(&dir.path().join("store"));
    let image = Image::new();
    let layout = image.layout(&dir.path().join("layout"));
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .unwrap();
    let by_tag = "/v2/acme/app/manifests/latest";
    let put = server.send("PUT", by_tag, Some(MANIFEST_TYPE), &image.manifest);
    assert_eq!(put.status, 400);
    assert!(put.text().contains("push by digest"), "{}", put.text());
    let got = server.get(by_tag);
    assert_eq!(got.status, 400);
    assert!(got.text().contains("pull by digest"), "{}", got.text());
    assert_eq!(server.head(by_tag).status, 400);
    for (method, path) in [
        ("PATCH", "/v2/acme/app/blobs/uploads/0"),
        (
            "DELETE",
            &format!("/v2/acme/app/manifests/{}", image.digest()),
        ),
        ("GET", "/v2/_catalog"),
        ("GET", "/v2/acme/app/tags/list"),
    ] {
        assert_eq!(
            server.send(method, path, None, b"x").status,
            405,
            "{method} {path}"
        );
    }
    // A repository path cannot leave the store or collide with a record.
    for repository in ["acme/_blobs", "acme/..", "acme//app", "Acme"] {
        let path = format!("/v2/{repository}/blobs/uploads/");
        assert_eq!(server.send("POST", &path, None, b"").status, 404, "{path}");
    }

    // A blob body that is not what its digest names.
    let named = sha(b"the blob that was promised");
    let refused = server.upload("acme/app", &named, b"another body");
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(
        server.head(&format!("/v2/acme/app/blobs/{named}")).status,
        404
    );
    // A manifest body that is not what its digest names.
    let named = sha(b"the manifest that was promised");
    let refused = server.send(
        "PUT",
        &format!("/v2/acme/app/manifests/{named}"),
        Some(MANIFEST_TYPE),
        &image.manifest,
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(
        server
            .head(&format!("/v2/acme/app/manifests/{named}"))
            .status,
        404
    );
    // Naming a blob the store holds gives another repository nothing without its bytes, whatever their length.
    let held = &image.blobs[1];
    for body in [b"short".to_vec(), vec![0; held.len() + 1]] {
        assert_eq!(server.upload("acme/thief", &sha(held), &body).status, 400);
    }
    assert_eq!(
        server
            .head(&format!("/v2/acme/thief/blobs/{}", sha(held)))
            .status,
        404
    );
    image.assert_served(&server, "acme/app");
}

#[test]
fn content_is_served_only_under_the_repository_that_pushed_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = Served::on(&dir.path().join("store"));
    let image = Image::new();
    let layout = image.layout(&dir.path().join("layout"));
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .unwrap();
    image.assert_served(&server, "acme/app");
    let paths = image
        .blobs
        .iter()
        .map(|b| format!("blobs/{}", sha(b)))
        .chain([format!("manifests/{}", image.digest())]);
    for path in paths {
        for other in ["acme/other", "acme", "acme/app/deeper"] {
            let path = format!("/v2/{other}/{path}");
            assert_eq!(server.get(&path).status, 404, "{path}");
            assert_eq!(server.head(&path).status, 404, "{path}");
        }
    }
    // A manifest that names another repository's blobs is refused, so knowing a digest reads nothing.
    let refused = server.put_manifest("acme/other", MANIFEST_TYPE, &image.manifest);
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.text().contains("never uploaded"),
        "{}",
        refused.text()
    );
    // Holding all but one of them is not enough.
    for b in &image.blobs[..2] {
        assert_eq!(server.upload("acme/other", &sha(b), b).status, 201);
    }
    let refused = server.put_manifest("acme/other", MANIFEST_TYPE, &image.manifest);
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.text().contains(&sha(&image.blobs[2])),
        "{}",
        refused.text()
    );
    let held_back = [
        format!("/v2/acme/other/blobs/{}", sha(&image.blobs[2])),
        format!("/v2/acme/other/manifests/{}", image.digest()),
    ];
    for path in held_back {
        assert_eq!(server.get(&path).status, 404, "{path}");
    }
    // A document that is both an index and an image manifest would name blobs nothing checks.
    let mut both: Value = serde_json::from_slice(&image.manifest).unwrap();
    both["manifests"] = json!([]);
    let both = serde_json::to_vec(&both).unwrap();
    for repository in ["acme/other", "acme/app"] {
        let refused = server.put_manifest(repository, MANIFEST_TYPE, &both);
        assert_eq!(refused.status, 400, "{repository}: {}", refused.text());
        let path = format!("/v2/{repository}/manifests/{}", sha(&both));
        assert_eq!(server.head(&path).status, 404, "{path}");
    }
    // The record keeps the Content-Type, so its length is bounded.
    let long = "a".repeat(256);
    assert_eq!(
        server
            .put_manifest("acme/app", &long, &image.manifest)
            .status,
        400
    );
    // melt's own push of the same layout uploads each blob under the new repository, and is then served.
    server
        .client()
        .push_layout(&layout, "acme/second", &image.digest())
        .expect("a push under a second repository");
    image.assert_served(&server, "acme/second");
}

#[test]
fn an_index_may_lack_children_and_a_manifest_may_not_lack_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let server = Served::on(&dir.path().join("store"));
    let image = Image::new();
    let absent = sha(b"the other platform's manifest");
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": INDEX_TYPE,
    "manifests": [
        {"mediaType": MANIFEST_TYPE, "digest": absent, "size": 29,
         "platform": {"os": "linux", "architecture": "riscv64"}},
        {"mediaType": MANIFEST_TYPE, "digest": image.digest().to_string(),
         "size": image.manifest.len(),
         "platform": {"os": "linux", "architecture":
             if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" }}},
    ]}))
    .unwrap();
    // The image manifest before its layers: refused, and nothing is named.
    let refused = server.put_manifest("acme/app", MANIFEST_TYPE, &image.manifest);
    assert_eq!(refused.status, 400, "{}", refused.text());
    for b in &image.blobs[..2] {
        assert_eq!(server.upload("acme/app", &sha(b), b).status, 201);
    }
    let refused = server.put_manifest("acme/app", MANIFEST_TYPE, &image.manifest);
    assert_eq!(refused.status, 400, "one layer was never pushed");
    assert!(
        refused.text().contains(&sha(&image.blobs[2])),
        "{}",
        refused.text()
    );
    let manifest = format!("/v2/acme/app/manifests/{}", image.digest());
    assert_eq!(server.head(&manifest).status, 404);
    // As `push_host_image` pushes: the host child, then the index, and no other child.
    let last = &image.blobs[2];
    assert_eq!(server.upload("acme/app", &sha(last), last).status, 201);
    assert_eq!(
        server
            .put_manifest("acme/app", MANIFEST_TYPE, &image.manifest)
            .status,
        201
    );
    let put = server.put_manifest("acme/app", INDEX_TYPE, &index);
    assert_eq!(put.status, 201, "{}", put.text());
    let got = server.get(&format!("/v2/acme/app/manifests/{}", sha(&index)));
    assert_eq!((got.status, &got.body), (200, &index));
    assert_eq!(got.headers["content-type"], INDEX_TYPE);
    assert_eq!(
        server
            .get(&format!("/v2/acme/app/manifests/{absent}"))
            .status,
        404
    );
    image.assert_served(&server, "acme/app");
}

#[test]
fn an_upload_over_the_store_bound_is_refused_and_names_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    // 100000 bytes of blobs and manifests, and the 8 records and directories the three pushed blobs make.
    let bound = (100_000 + 8 * RECORD_COST).to_string();
    let server = Served::start(&store, "127.0.0.1:0", &["--max-bytes", &bound], &[]);
    let head = |s: &Served, d: &str| s.head(&format!("/v2/acme/app/blobs/{d}")).status;
    // Far past the bound, and past what one read of the body holds.
    let big = vec![7u8; 40 << 20];
    let refused = server.upload("acme/app", &sha(&big), &big);
    assert_eq!(refused.status, 413, "{}", refused.text());
    assert_eq!(head(&server, &sha(&big)), 404);
    // The refused upload claimed nothing, and the bound is on the whole store.
    let first = vec![1u8; 60_000];
    let second = vec![2u8; 60_000];
    assert_eq!(server.upload("acme/app", &sha(&first), &first).status, 201);
    assert_eq!(
        server.upload("acme/app", &sha(&second), &second).status,
        413
    );
    assert_eq!(head(&server, &sha(&second)), 404);
    // A blob the store holds adds nothing, under any repository.
    assert_eq!(server.upload("acme/two", &sha(&first), &first).status, 201);
    let fits = vec![3u8; 40_000];
    assert_eq!(server.upload("acme/app", &sha(&fits), &fits).status, 201);
    // A manifest counts too.
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": []})).unwrap();
    assert_eq!(
        server.put_manifest("acme/app", INDEX_TYPE, &index).status,
        413
    );
    assert_eq!(
        std::fs::read_dir(store.join("tmp")).unwrap().count(),
        0,
        "nothing is left behind"
    );
    // A restarted server counts what the store holds.
    drop(server);
    let server = Served::start(&store, "127.0.0.1:0", &["--max-bytes", &bound], &[]);
    assert_eq!(server.upload("acme/app", &sha(b"x"), b"x").status, 413);
}

/// The bytes of every file under `dir`.
fn bytes_under(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => bytes_under(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Uploads of a blob the store holds claim nothing from the bound, so they must write nothing while in flight.
#[test]
fn re_uploads_held_open_stay_within_the_store_bound() {
    // 100000 bytes of blobs, and the 65 records and directories of the 21 repositories that name the blob.
    const BOUND: u64 = 100_000 + 65 * RECORD_COST;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let server = Served::start(
        &store,
        "127.0.0.1:0",
        &["--max-bytes", &BOUND.to_string()],
        &[],
    );
    let blob = vec![5u8; 60_000];
    let digest = sha(&blob);
    assert_eq!(server.upload("acme/app", &digest, &blob).status, 201);
    // Twenty uploads of it, each one byte short of done.
    let mut open: Vec<TcpStream> = (0..20)
        .map(|n| {
            let mut conn = TcpStream::connect(&server.host).unwrap();
            write!(
                conn,
                "PUT /v2/acme/r{n}/blobs/uploads/0?digest={digest} HTTP/1.1\r\nHost: {}\r\n\
                 Connection: close\r\nContent-Length: {}\r\n\r\n",
                server.host,
                blob.len()
            )
            .unwrap();
            conn.write_all(&blob[1..]).unwrap();
            conn
        })
        .collect();
    // Watch long enough for the server to have read what it was sent.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        let held = bytes_under(&store);
        assert!(
            held <= BOUND,
            "{held} bytes under a store bounded at {BOUND}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Each then finishes, is hashed, and gives its repository the blob.
    for conn in &mut open {
        conn.write_all(&blob[..1]).unwrap();
        let mut line = String::new();
        BufReader::new(conn).read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 201 "), "{line}");
    }
    assert_eq!(
        server.head(&format!("/v2/acme/r19/blobs/{digest}")).status,
        200
    );
    assert!(bytes_under(&store) <= BOUND);
    // They claimed nothing: the rest of the bound is still free, and no more than that.
    let rest = vec![6u8; 40_000];
    assert_eq!(server.upload("acme/app", &sha(&rest), &rest).status, 201);
    assert_eq!(server.upload("acme/app", &sha(b"x"), b"x").status, 413);
}

#[test]
fn the_store_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let image = Image::new();
    let layout = image.layout(&dir.path().join("layout"));
    let server = Served::on(&store);
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .unwrap();
    // One server per store.
    let second = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["registry", "serve", "--listen", "127.0.0.1:0", "--store"])
        .arg(&store)
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&second.stderr).contains("holds this store"));
    // Drop kills the process: no shutdown runs. A half-written upload is left as a kill leaves it.
    drop(server);
    std::fs::write(store.join("tmp/blob-1-0"), b"half").unwrap();
    let server = Served::on(&store);
    image.assert_served(&server, "acme/app");
    assert!(!store.join("tmp/blob-1-0").exists());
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

#[test]
fn fastenv_admission_pulls_a_pushed_layout_from_melt_registry_serve() {
    let dir = tempfile::tempdir().unwrap();
    let server = Served::on(&dir.path().join("store"));
    let image = Image::new();
    let layout = image.layout(&dir.path().join("layout"));
    server
        .client()
        .push_layout(&layout, "acme/app", &image.digest())
        .unwrap();
    let repository = format!("{}/acme/app", server.host);
    let cfg = OperatorConfig::parse(
        &json!({"state_dir": dir.path().join("op"),
            "images": {"cache_dir": dir.path().join("cache"),
                "node_registry": format!("http://{}", server.host), "policy_revision": 1,
                "principals": {"melt-deploy": [repository]},
                "max_bytes": 1u64 << 30, "max_files": 1000, "max_secs": 60}})
        .to_string(),
    )
    .unwrap();
    let placement = CgroupPlacement {
        root: "/cg".into(),
        reported: "/r".into(),
    };
    let admission = server_config(&cfg, "boot", &placement)
        .unwrap()
        .images
        .unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let authority = AdmittedAuthority {
        token_id: "t".into(),
        principal: "melt-deploy".into(),
        incarnation: None,
        job: "j".into(),
        svc_gen: "1".into(),
        // SAFETY: getuid cannot fail.
        host_uid: unsafe { libc::getuid() },
        images: [image.digest().to_string()].into(),
        expires_ms: now.as_millis() as u64 + 900_000,
    };
    let wanted = ImageRef {
        repository,
        digest: image.digest().to_string(),
    };
    let admitted = admission.admit(&authority, &wanted, "inc-1", now.as_secs());
    let tree = admission.job_root("inc-1", true);
    let read = |root: &Path, p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    let published = admitted.map_err(|e| e.to_string()).and_then(|_| {
        let root = tree
            .map_err(|e| format!("{e:?}"))?
            .ok_or("no pinned tree")?;
        Ok((read(&root, "opt/lower"), read(&root, "opt/upper")))
    });
    unseal(dir.path());
    assert_eq!(
        published,
        Ok((
            "from the lower layer".to_owned(),
            "from the upper layer".to_owned()
        ))
    );
}

/// DEFEAT (`Defeat::SkipVerify`, debug builds): without the digest check the registry stores and serves a body its
/// digest does not name, which `tags_bad_digests_and_a_non_loopback_listen_are_refused_by_name` shows the real
/// path refusing.
#[test]
fn defeat_without_the_digest_check_a_tampered_blob_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let server = Served::start(
        &dir.path().join("store"),
        "127.0.0.1:0",
        &[],
        &[("MELT_DEFEAT_REGISTRY_SKIP_VERIFY", "1")],
    );
    let named = sha(b"the blob that was promised");
    assert_eq!(
        server.upload("acme/app", &named, b"a tampered body").status,
        201
    );
    let got = server.get(&format!("/v2/acme/app/blobs/{named}"));
    assert_eq!((got.status, got.text().as_str()), (200, "a tampered body"));
}

// ---- records count against the bound -----------------------------------------------------------------

/// Every file and directory under `dir`, `dir` itself excluded.
fn entries_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        out.push(e.path());
        if e.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            out.extend(entries_under(&e.path()));
        }
    }
    out.sort();
    out
}

fn record_files(store: &Path) -> usize {
    std::fs::read_dir(store.join("tmp"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("record-"))
        .count()
}

/// Push one byte as a blob under `repository`.
fn push_byte(server: &Served, repository: &str) -> u16 {
    server.upload(repository, &sha(b"x"), b"x").status
}

#[test]
fn records_count_against_the_store_bound() {
    const BOUND: u64 = 100_000;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let server = Served::start(
        &store,
        "127.0.0.1:0",
        &["--max-bytes", &BOUND.to_string()],
        &[],
    );
    // Each name makes a repository directory, `_blobs` and the record: three entries.
    let statuses: Vec<u16> = (0..40)
        .map(|n| push_byte(&server, &format!("repo-{n}")))
        .collect();
    let accepted = statuses.iter().filter(|s| **s == 201).count();
    assert!(accepted > 0 && accepted < 40, "{statuses:?}");
    assert!(
        statuses[accepted..].iter().all(|s| *s == 413),
        "the pushes stop with 413 and stay stopped: {statuses:?}"
    );
    let entries = entries_under(&store.join("repositories")).len() as u64;
    assert!(
        entries * RECORD_COST <= BOUND,
        "{entries} records and directories cost more than {BOUND}"
    );
    assert!(bytes_under(&store) <= BOUND + RECORD_COST);
}

#[test]
fn a_refused_record_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": []})).unwrap();
    // One blob byte, a second blob byte, the index, and four entries: the record of "one" and its two directories,
    // then exactly one more record.
    let bound = (2 + index.len() as u64 + 4 * RECORD_COST).to_string();
    let server = Served::start(&store, "127.0.0.1:0", &["--max-bytes", &bound], &[]);
    assert_eq!(push_byte(&server, "one"), 201);
    let before = entries_under(&store.join("repositories"));
    assert_eq!(before.len(), 3);
    // The blob is held, so only the record is refused. A deeper name would make more directories.
    assert_eq!(push_byte(&server, "two/deeper/still"), 413);
    // A manifest record is refused the same way.
    assert_eq!(server.put_manifest("three", INDEX_TYPE, &index).status, 413);
    assert_eq!(entries_under(&store.join("repositories")), before);
    assert_eq!(record_files(&store), 0);
    // The refusals claimed nothing: the one record that is left in the bound still fits.
    assert_eq!(server.upload("one", &sha(b"y"), b"y").status, 201);
    // A record that exists claims nothing.
    assert_eq!(push_byte(&server, "one"), 201);
}

#[test]
fn an_overlong_repository_name_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let server = Served::on(&store);
    let long = "a".repeat(256);
    let start = server.send("POST", &format!("/v2/{long}/blobs/uploads/"), None, b"");
    assert_eq!(start.status, 400, "{}", start.text());
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": []})).unwrap();
    assert_eq!(server.put_manifest(&long, INDEX_TYPE, &index).status, 400);
    assert!(entries_under(&store.join("repositories")).is_empty());
    assert_eq!(record_files(&store), 0);
    // 255 bytes is the limit and is allowed.
    let edge = "a".repeat(255);
    assert_eq!(
        server
            .send("POST", &format!("/v2/{edge}/blobs/uploads/"), None, b"")
            .status,
        202
    );
}

#[test]
fn the_record_budget_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let bound = (1 + 6 * RECORD_COST).to_string();
    let args = ["--max-bytes", bound.as_str()];
    let server = Served::start(&store, "127.0.0.1:0", &args, &[]);
    assert_eq!(push_byte(&server, "one"), 201);
    assert_eq!(push_byte(&server, "two"), 201);
    assert_eq!(push_byte(&server, "three"), 413);
    let before = entries_under(&store.join("repositories"));
    drop(server);
    // A fresh count would let "three" in.
    let server = Served::start(&store, "127.0.0.1:0", &args, &[]);
    assert_eq!(push_byte(&server, "three"), 413);
    assert_eq!(entries_under(&store.join("repositories")), before);
    // What is on disk still answers, and a record already there claims nothing.
    assert_eq!(push_byte(&server, "two"), 201);
}
