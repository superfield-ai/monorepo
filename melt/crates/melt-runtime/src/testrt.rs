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
/// As root, the runtime's cgroups live here. Rootless, the same last part is made below the cgroup delegated to
/// the user (`Runtime::cgroup_root` says where).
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
                    "the melt launcher cannot open {} ({e}). Container tests need either root or the rootless prerequisites (docs/design/runtime.md, Host requirements), cgroup v2 with the memory, pids, and cpu controllers, and a runtime root off overlayfs (set MELT_TEST_RUNTIME_ROOT)",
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
            let _ = rt.remove_tree(&e.path());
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

/// Whether the shared runtime is rootless, which runs services on the host network only.
pub(crate) fn rootless() -> bool {
    shared().is_ok_and(|s| s.rt.mode() == crate::Mode::Rootless)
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
    if store.resolve(&digest).is_ok() {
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
    Ok(digest)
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
