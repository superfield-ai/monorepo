//! The launcher behind `testpg` and `testmail`: one process-wide [`Runtime`] on a persistent root, and the pinned
//! images pulled into it once.
//!
//! The root is `target/melt-test-runtime` of the build that holds this test binary, or the directory named by
//! `MELT_TEST_RUNTIME_ROOT`. It must not be on overlayfs. Under forgectl the target directory is a cache mount on
//! the host's file system, so the images are pulled once per checkout, not once per run. The runtime holds the
//! root's lock for the life of the process, so a second test process on the same root waits for the first. A test
//! process that died leaves containers and cgroups behind, and the next one to open the root removes them while it
//! holds the lock, because no live runtime can own them.
//!
//! Images are named by digest. They are pulled from their registry over TLS, trusting the certificates in the
//! host's CA bundle, which this file reads and hands to the registry client as an explicit authority. The registry
//! client itself has no system roots (docs/design/runtime.md, "Pulling"). When `FORGE_OCI_REGISTRY` names the node
//! registry (`http://name[:port]`), they are pulled from it instead, over plain HTTP, with the same repository and
//! digest. Every byte is still checked against its digest (docs/design/runtime.md, "Test helpers").

use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::cgroup::Cgroup;
use crate::reference::{Digest, ImageRef};
use crate::registry::{Registry, Trust};
use crate::service::{Runtime, RuntimeConfig};
use crate::Error;

/// How long a process waits for another test process to release the runtime root.
const ROOT_WAIT: Duration = Duration::from_secs(30 * 60);
/// The root tier's cgroups live here.
const CGROUP_ROOT: &str = "/sys/fs/cgroup/melt-test-runtime";
const BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

pub(crate) struct Shared {
    pub rt: Runtime,
    /// Containers and cgroups a dead process left behind, removed when the root was opened.
    pub swept: usize,
}

static SHARED: OnceLock<std::result::Result<Shared, String>> = OnceLock::new();
static PULL: Mutex<()> = Mutex::new(());

fn root_dir() -> std::result::Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("MELT_TEST_RUNTIME_ROOT") {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
    exe.ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == "target"))
        .map(|t| t.join("melt-test-runtime"))
        .ok_or_else(|| {
            format!(
                "{} is not under a target directory; set MELT_TEST_RUNTIME_ROOT to a directory on ext4, xfs, or tmpfs",
                exe.display()
            )
        })
}

fn open() -> std::result::Result<Shared, String> {
    let root = root_dir()?;
    fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let deadline = Instant::now() + ROOT_WAIT;
    let rt = loop {
        let config = RuntimeConfig {
            root: root.clone(),
            cgroup_root: PathBuf::from(CGROUP_ROOT),
        };
        match Runtime::open(config) {
            Ok(rt) => break rt,
            Err(Error::Host(m)) if m.contains("another runtime holds") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                return Err(format!(
                    "the melt launcher cannot open {} ({e}). Container tests need root (docs/design/runtime.md, Host requirements), cgroup v2 with the memory, pids, and cpu controllers, and a runtime root off overlayfs (set MELT_TEST_RUNTIME_ROOT)",
                    root.display()
                ))
            }
        }
    };
    let swept = sweep(&rt);
    Ok(Shared { rt, swept })
}

/// Remove every container directory and cgroup under this root. The caller holds the root's lock, so none is live.
fn sweep(rt: &Runtime) -> usize {
    let mut n = 0;
    if let Ok(entries) = fs::read_dir(rt.cgroup_root()) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                let cg = Cgroup::existing(e.path());
                cg.kill();
                for _ in 0..50 {
                    if cg.remove().is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                n += 1;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(rt.root().join("containers")) {
        for e in entries.flatten() {
            let _ = crate::unpack::remove_tree(&e.path());
        }
    }
    n
}

pub(crate) fn shared() -> std::result::Result<&'static Shared, String> {
    SHARED.get_or_init(open).as_ref().map_err(|e| e.clone())
}

/// Containers of this root's cgroup that exist now.
pub(crate) fn running() -> usize {
    let Ok(shared) = shared() else {
        return 0;
    };
    fs::read_dir(shared.rt.cgroup_root())
        .map(|d| d.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0)
}

fn system_roots() -> std::result::Result<Vec<u8>, String> {
    let mut tried = Vec::new();
    if let Some(p) = std::env::var_os("SSL_CERT_FILE") {
        tried.push(PathBuf::from(p));
    }
    tried.extend(BUNDLES.iter().map(PathBuf::from));
    for p in &tried {
        if let Ok(bytes) = fs::read(p) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
    }
    Err(format!(
        "no CA bundle found to trust the image registry; tried {}",
        tried
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Make sure the image named by `reference` (a name with a tag and a digest) is in the runtime's store, pulling it
/// by digest when it is not. Returns the digest.
pub(crate) fn image(reference: &str) -> std::result::Result<Digest, String> {
    let shared = shared()?;
    pull(shared.rt.store(), reference)
}

/// The node registry a docker_api CI job reaches (ctl's `docs/technical/ci-node-oci-registry.md`). When it is set,
/// every pull goes there and nowhere else.
pub(crate) const NODE_REGISTRY: &str = "FORGE_OCI_REGISTRY";

/// Make sure the image is in `store`, pulling it by digest when it is not. Used by the root path (the runtime's
/// store) and the unprivileged path (`plain`, a store in the user's cache).
///
/// With `FORGE_OCI_REGISTRY` set, the image comes from that registry over plain HTTP, under the reference's own
/// repository and digest. There is no fallback to the image's own registry while it is set. Unset, the image comes
/// from its own registry over TLS.
pub(crate) fn pull(
    store: &crate::store::ImageStore,
    reference: &str,
) -> std::result::Result<Digest, String> {
    let node = match std::env::var_os(NODE_REGISTRY) {
        None => None,
        Some(v) => Some(v.into_string().map_err(|v| {
            format!("{NODE_REGISTRY}={v:?} is not UTF-8; it must be http://name[:port]")
        })?),
    };
    pull_from(store, reference, node.as_deref())
}

/// The `name[:port]` of a `FORGE_OCI_REGISTRY` value, which must be `http://name[:port]`. Anything else is refused
/// by name: another scheme, a path, a user, an empty host or a bad port.
fn node_registry_host(value: &str) -> std::result::Result<&str, String> {
    let refuse = |why: &str| {
        format!("{NODE_REGISTRY}={value:?} is refused: {why}; it must be http://name[:port]")
    };
    let host = value
        .strip_prefix("http://")
        .ok_or_else(|| refuse("the scheme is not http://"))?;
    let (name, port) = match host.rsplit_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    if name.is_empty() {
        return Err(refuse("it names no host"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(refuse("the host is not a plain name"));
    }
    if let Some(p) = port {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) || p.parse::<u16>().is_err() {
            return Err(refuse("the port is not a number from 0 to 65535"));
        }
    }
    Ok(host)
}

/// [`pull`] with the node registry given, not read from the environment.
fn pull_from(
    store: &crate::store::ImageStore,
    reference: &str,
    node: Option<&str>,
) -> std::result::Result<Digest, String> {
    let r = ImageRef::parse(reference).map_err(|e| format!("{reference}: {e}"))?;
    let digest = r.digest().clone();
    // Checked before the store, so a bad value fails every run, not only the first.
    let node_host = node.map(node_registry_host).transpose()?;
    let _one_pull_at_a_time = PULL.lock().unwrap_or_else(|p| p.into_inner());
    // Present means the manifest, the config and every layer blob: `resolve` alone checks only the first two. A
    // complete store is reused without a lock, so a read-only store (the seeded one in the CI image) still works.
    if store.is_complete(&digest) {
        return Ok(digest);
    }
    // A second test process on this store waits here, so it never sees a manifest whose layers are still being
    // written. The lock goes when `_store_pull_lock` is dropped, which includes a process that died mid-pull.
    let _store_pull_lock = lock_store_pull(store)?;
    // The holder before us may have finished the pull. An image a pull left half done is pulled again, and the
    // pull fetches only the blobs that are missing.
    if store.is_complete(&digest) {
        return Ok(digest);
    }
    let (host, registry) = match node_host {
        Some(host) => (
            host,
            Registry::new(host, Trust::PlainHttp)
                .map_err(|e| format!("node registry {host} ({NODE_REGISTRY}): {e}"))?,
        ),
        None => {
            let host = r
                .registry()
                .ok_or_else(|| format!("{reference} names no registry"))?;
            (
                host,
                Registry::new(host, Trust::Authority(system_roots()?))
                    .map_err(|e| format!("registry {host}: {e}"))?,
            )
        }
    };
    let via = if node_host.is_some() {
        format!(" from the node registry {host} ({NODE_REGISTRY})")
    } else {
        String::new()
    };
    store
        .pull(&registry, &r)
        .map_err(|e| format!("pull {reference}{via}: {e}"))?;
    store
        .resolve(&digest)
        .map_err(|e| format!("{reference} pulled but does not resolve: {e}"))?;
    if !store.is_complete(&digest) {
        return Err(format!(
            "{reference} pulled but a layer is not in the store"
        ));
    }
    Ok(digest)
}

/// Take an exclusive `flock` on `pull.lock` in the store's root, waiting for a holder in this or another process.
fn lock_store_pull(store: &crate::store::ImageStore) -> std::result::Result<fs::File, String> {
    use std::os::fd::AsRawFd;
    let path = store.root().join("pull.lock");
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    loop {
        // SAFETY: `f` is an open file for the whole call.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("lock {}: {e}", path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    fn scratch(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home)
            .join("tmp")
            .join(format!("testrt-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A registry that records each request line and answers 404 to all of them.
    fn recording_registry() -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { continue };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                log.lock().unwrap().push(line.trim_end().to_string());
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let _ = conn.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[test]
    fn node_registry_gets_the_pinned_digest_under_the_upstream_repository_and_never_a_tag() {
        let (endpoint, seen) = recording_registry();
        let dir = scratch("node-registry");
        let store = crate::store::ImageStore::open(dir.join("images")).unwrap();
        let err = pull_from(&store, crate::testpg::IMAGE, Some(&endpoint)).unwrap_err();
        assert!(err.contains(NODE_REGISTRY), "{err}");
        let pin = crate::testpg::IMAGE.split_once('@').unwrap().1;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![format!("GET /v2/library/postgres/manifests/{pin} HTTP/1.1")],
            "the pull asked the node registry for something else"
        );
        assert!(
            seen.iter().all(|l| !l.contains(":16")),
            "a tag was sent: {seen:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// One small image built by hand: a manifest, a config for this host and one layer. Layers are checked by
    /// digest, never unpacked, by the pull.
    struct Fixture {
        reference: String,
        digest: Digest,
        layer: Digest,
        blobs: std::collections::HashMap<String, Vec<u8>>,
    }

    fn fixture() -> Fixture {
        let config = serde_json::json!({
            "architecture": crate::store::host_arch(), "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []}, "config": {}
        })
        .to_string()
        .into_bytes();
        let layer = vec![0x1f, 0x8b, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": cd.to_string(), "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                        "digest": ld.to_string(), "size": layer.len()}]
        })
        .to_string()
        .into_bytes();
        let md = Digest::of(&manifest);
        let mut blobs = std::collections::HashMap::new();
        blobs.insert(format!("manifests/{md}"), manifest);
        blobs.insert(format!("blobs/{cd}"), config);
        blobs.insert(format!("blobs/{ld}"), layer);
        Fixture {
            reference: format!("registry.example/library/fixture:1@{md}"),
            digest: md,
            layer: ld,
            blobs,
        }
    }

    /// Serves the fixture, one thread a connection, `delay` before each answer. Returns `host:port` and the log.
    fn fixture_registry(f: &Fixture, delay: Duration) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let host = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let blobs = Arc::new(f.blobs.clone());
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { continue };
                let (log, blobs) = (log.clone(), blobs.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    log.lock().unwrap().push(path.clone());
                    std::thread::sleep(delay);
                    let key = path.strip_prefix("/v2/library/fixture/").unwrap_or("");
                    let _ = match blobs.get(key) {
                        Some(body) => {
                            let _ = write!(
                                conn,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            conn.write_all(body)
                        }
                        None => conn.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        ),
                    };
                });
            }
        });
        (host, seen)
    }

    fn layer_requests(seen: &Arc<Mutex<Vec<String>>>, f: &Fixture) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with(&f.layer.to_string()))
            .count()
    }

    #[test]
    fn a_store_with_a_manifest_and_config_but_no_layer_is_repaired_by_the_next_pull() {
        let f = fixture();
        let (host, seen) = fixture_registry(&f, Duration::ZERO);
        let dir = scratch("half-pulled");
        let store = crate::store::ImageStore::open(dir.join("images")).unwrap();
        // The state a pull leaves when it stops after the config: every blob but the layer.
        for (k, body) in &f.blobs {
            if !k.ends_with(&f.layer.to_string()) {
                fs::write(store.blob_path(&Digest::of(body)), body).unwrap();
            }
        }
        assert!(store.resolve(&f.digest).is_ok(), "resolve alone is fooled");
        assert!(!store.is_complete(&f.digest));
        let node = format!("http://{host}");
        let got = pull_from(&store, &f.reference, Some(&node)).unwrap();
        assert_eq!(got, f.digest);
        assert!(
            store.has_blob(&f.layer),
            "the missing layer was not fetched"
        );
        assert!(store.is_complete(&f.digest));
        assert_eq!(layer_requests(&seen, &f), 1);
        // Defeat: a complete store is reused, so a pull that always fetched would fail this.
        pull_from(&store, &f.reference, Some(&node)).unwrap();
        assert_eq!(
            layer_requests(&seen, &f),
            1,
            "a complete image was pulled again"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_complete_read_only_store_is_reused_without_a_lock_file() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let (host, seen) = fixture_registry(&f, Duration::ZERO);
        let dir = scratch("read-only");
        let root = dir.join("images");
        let store = crate::store::ImageStore::open(&root).unwrap();
        let node = format!("http://{host}");
        pull_from(&store, &f.reference, Some(&node)).unwrap();
        fs::remove_file(root.join("pull.lock")).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        let again = pull_from(&store, &f.reference, Some(&node));
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(again.unwrap(), f.digest);
        assert_eq!(layer_requests(&seen, &f), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Child half of the two-process test: pulls into the store the parent names, then exits.
    #[test]
    fn two_process_pull_child() {
        let (Some(root), Some(node), Some(r)) = (
            std::env::var_os("TESTRT_CHILD_ROOT"),
            std::env::var_os("TESTRT_CHILD_NODE"),
            std::env::var_os("TESTRT_CHILD_REF"),
        ) else {
            return;
        };
        let store = crate::store::ImageStore::open(root).unwrap();
        let d = pull_from(&store, r.to_str().unwrap(), node.to_str()).unwrap();
        assert!(store.is_complete(&d));
    }

    #[test]
    fn two_processes_pulling_one_store_both_get_a_whole_image_and_the_layer_is_fetched_once() {
        let f = fixture();
        let (host, seen) = fixture_registry(&f, Duration::from_millis(400));
        let dir = scratch("two-process");
        let root = dir.join("images");
        crate::store::ImageStore::open(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let spawn = || {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "testrt::tests::two_process_pull_child",
                    "--nocapture",
                ])
                .env("TESTRT_CHILD_ROOT", &root)
                .env("TESTRT_CHILD_NODE", format!("http://{host}"))
                .env("TESTRT_CHILD_REF", &f.reference)
                .output()
                .unwrap()
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(spawn);
            let b = s.spawn(spawn);
            (a.join().unwrap(), b.join().unwrap())
        });
        for o in [&a, &b] {
            assert!(
                o.status.success(),
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
        }
        assert_eq!(
            layer_requests(&seen, &f),
            1,
            "the second process pulled the layer again: {:?}",
            seen.lock().unwrap()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn node_registry_nothing_listens_fails_by_name() {
        let port = {
            let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        let dir = scratch("node-registry-closed");
        let store = crate::store::ImageStore::open(dir.join("images")).unwrap();
        let err = pull_from(
            &store,
            crate::testpg::IMAGE,
            Some(&format!("http://127.0.0.1:{port}")),
        )
        .unwrap_err();
        assert!(
            err.contains(&format!("node registry 127.0.0.1:{port} ({NODE_REGISTRY})")),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "GET http://127.0.0.1:{port}/v2/library/postgres/manifests/"
            )),
            "{err}"
        );
        assert!(
            !err.contains("https://"),
            "fell back to the image's own registry: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn node_registry_that_is_not_http_name_port_is_refused_by_name() {
        for bad in [
            "https://x",
            "/srv/registry",
            "x",
            "",
            "http://",
            "http://x/v2",
            "http://user@x",
            "http://x:",
            "http://x:99999",
            "http://x:5000/",
        ] {
            let err = node_registry_host(bad).unwrap_err();
            assert!(
                err.starts_with(NODE_REGISTRY) && err.contains("refused"),
                "{bad}: {err}"
            );
        }
        assert_eq!(
            node_registry_host("http://forge-registry:5000").unwrap(),
            "forge-registry:5000"
        );
        assert_eq!(
            node_registry_host("http://127.0.0.1:5005").unwrap(),
            "127.0.0.1:5005"
        );
        assert_eq!(node_registry_host("http://registry").unwrap(), "registry");
    }

    #[test]
    fn a_refused_node_registry_fails_before_any_pull() {
        let dir = scratch("node-registry-refused");
        let store = crate::store::ImageStore::open(dir.join("images")).unwrap();
        let err = pull_from(&store, crate::testpg::IMAGE, Some("https://x")).unwrap_err();
        assert!(
            err.contains(NODE_REGISTRY) && err.contains("refused"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Backend selection for the helpers (feature `melt-runtime-testhelpers-native`).
//
// `testpg` and `testmail` run on melt-runtime's own launcher. They may be asked, explicitly, to run on the native
// fastenv provider instead. The legacy launcher stays the default and nothing falls back to it from a refused native
// request. A native request is judged against what the native client has been observed to do, field by field. An
// unobserved capability is unsupported, never passed (docs/design/deploy.md, "Native deployment client, as
// implemented"; docs/design/runtime.md, "Test helpers").
// ---------------------------------------------------------------------------------------------------------------

/// The environment variable that names a helper backend. Unset, or `legacy`, is the launcher in this crate.
/// `fastenv` asks for the native provider. Any other value is an error, so a misspelling cannot select a backend.
pub const BACKEND_VAR: &str = "MELT_TEST_BACKEND";

/// Which backend a helper starts its server on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperBackend {
    /// melt-runtime's own launcher (root or plain process). The default.
    Legacy,
    /// The native fastenv provider, grant tier. Explicit selection only.
    Native,
}

impl HelperBackend {
    /// The backend named by [`BACKEND_VAR`]. Unset is [`HelperBackend::Legacy`].
    pub fn from_env() -> Result<HelperBackend, String> {
        Self::parse(std::env::var(BACKEND_VAR).ok().as_deref())
    }

    /// Parse the variable's value. Exposed so a test need not mutate the process environment.
    pub fn parse(value: Option<&str>) -> Result<HelperBackend, String> {
        match value {
            None | Some("") | Some("legacy") => Ok(HelperBackend::Legacy),
            Some("fastenv") => Ok(HelperBackend::Native),
            Some(other) => Err(format!(
                "{BACKEND_VAR}={other:?} is not a backend: use `legacy` (the default) or `fastenv`"
            )),
        }
    }
}

/// What a helper needs from the backend that runs it. Each field is a requirement of the real server, taken from
/// the image and from the helper's acceptance cases, never from a stand-in.
#[derive(Debug, Clone)]
pub struct HelperProfile {
    pub helper: &'static str,
    /// The image reference. It must carry a digest.
    pub image: String,
    /// A user the image must start as, when it is not the invoking user's. Postgres's entrypoint starts as root and
    /// drops to `postgres` itself (docs/decisions.md, 2026-10-12).
    pub startup_user: Option<&'static str>,
    /// The helper needs the image's file tree mounted as the job's root.
    pub needs_image_tree: bool,
    /// The helper needs a writable data volume (`PGDATA`).
    pub needs_data_volume: bool,
    /// Loopback ports the host client reaches the server on.
    pub loopback_ports: &'static [u16],
    /// How readiness is proved. `postgres-login` is a real authenticated login, `tcp` is a connect.
    pub readiness: &'static str,
}

/// One refused request: the field, the reason, and the capability the native client lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub field: &'static str,
    pub reason: String,
    pub capability: &'static str,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} (missing capability {})",
            self.field, self.reason, self.capability
        )
    }
}

/// What the native client is recorded to do for a helper. Every flag is false because none has been observed on the
/// real fastenv server: the launcher holds and fences the image tree and volume data but does not mount them
/// (`HoldLauncher::prepare_relayed` takes only argv, a barrier and relay fds), the spec mapping has no `user`, no
/// ports and only `tcp` and `http` health, and no run used the real server (docs/design/deploy.md, "Native
/// deployment client, as implemented"). Change a flag only with an observed run that names its evidence.
#[derive(Debug, Clone, Copy)]
pub struct NativeObserved {
    pub image_tree_mounted: bool,
    pub data_volume_mounted: bool,
    pub startup_user_override: bool,
    pub loopback_publication: bool,
    pub tcp_health: bool,
    pub login_health: bool,
}

/// The recorded observation. See [`NativeObserved`].
pub const NATIVE_OBSERVED: NativeObserved = NativeObserved {
    image_tree_mounted: false,
    data_volume_mounted: false,
    startup_user_override: false,
    loopback_publication: false,
    tcp_health: false,
    login_health: false,
};

/// Judge `profile` against `observed`. Every unsupported field is named, all at once. An empty list means the
/// request is supported. Nothing here starts anything.
pub fn native_refusals(profile: &HelperProfile, observed: &NativeObserved) -> Vec<Refusal> {
    let mut out = Vec::new();
    if !profile.image.contains("@sha256:") {
        out.push(Refusal {
            field: "image",
            reason: format!("{:?} has no digest", profile.image),
            capability: "image-admission",
        });
    }
    if let Some(user) = profile.startup_user {
        if !observed.startup_user_override {
            out.push(Refusal {
                field: "user",
                reason: format!("the image must start as {user:?} and the native job runs as the invoking user, which is not changed"),
                capability: "startup-user",
            });
        }
    }
    if profile.needs_image_tree && !observed.image_tree_mounted {
        out.push(Refusal {
            field: "image",
            reason: "the image tree is held and fenced but not mounted into the job".into(),
            capability: "image-tree-mount",
        });
    }
    if profile.needs_data_volume && !observed.data_volume_mounted {
        out.push(Refusal {
            field: "volumes",
            reason: "volume data is fenced but not mounted into the job".into(),
            capability: "volume-mount",
        });
    }
    if !profile.loopback_ports.is_empty() && !observed.loopback_publication {
        out.push(Refusal {
            field: "ingress",
            reason: format!(
                "loopback ports {:?} are not published by the native provider",
                profile.loopback_ports
            ),
            capability: "loopback-publication",
        });
    }
    match profile.readiness {
        "tcp" if !observed.tcp_health => out.push(Refusal {
            field: "health",
            reason: "a tcp probe has not been observed against the real server".into(),
            capability: "network-and-health",
        }),
        "postgres-login" if !observed.login_health => out.push(Refusal {
            field: "health",
            reason: "a Postgres login probe is not a version 1 health kind (only tcp and http map)"
                .into(),
            capability: "network-and-health",
        }),
        _ => {}
    }
    out
}

/// The message of a native request that was refused. It names each field and says that the legacy launcher was not
/// used in its place.
pub fn native_unsupported(profile: &HelperProfile, refusals: &[Refusal]) -> String {
    let fields: Vec<String> = refusals.iter().map(|r| r.to_string()).collect();
    format!(
        "unsupported: {} on the native fastenv provider ({BACKEND_VAR}=fastenv) is refused before any pull or start: {}. No fallback to the legacy launcher was made: unset {BACKEND_VAR} to use it",
        profile.helper,
        fields.join("; ")
    )
}

/// Decide a helper's start on `backend`. `Ok(())` means the caller starts on the legacy launcher. A native request
/// returns the refusal text unless every field is supported.
pub fn decide(
    backend: HelperBackend,
    profile: &HelperProfile,
    observed: &NativeObserved,
) -> Result<(), String> {
    match backend {
        HelperBackend::Legacy => Ok(()),
        HelperBackend::Native => {
            let r = native_refusals(profile, observed);
            if r.is_empty() {
                // Supported fields exist only after an observed run. This crate starts no native server, so a
                // supported verdict cannot be acted on and is refused by name rather than faked.
                Err(format!(
                    "unsupported: {} passed the field check but no native server start is implemented in melt-runtime; nothing was started",
                    profile.helper
                ))
            } else {
                Err(native_unsupported(profile, &r))
            }
        }
    }
}
