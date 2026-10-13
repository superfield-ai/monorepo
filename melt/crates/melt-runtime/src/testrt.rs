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
//! client itself has no system roots (docs/design/runtime.md, "Pulling").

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
    let r = ImageRef::parse(reference).map_err(|e| format!("{reference}: {e}"))?;
    let digest = r.digest().clone();
    let _one_pull_at_a_time = PULL.lock().unwrap_or_else(|p| p.into_inner());
    let store = shared.rt.store();
    if store.resolve(&digest).is_ok() {
        return Ok(digest);
    }
    let host = r
        .registry()
        .ok_or_else(|| format!("{reference} names no registry"))?;
    let registry = Registry::new(host, Trust::Authority(system_roots()?))
        .map_err(|e| format!("registry {host}: {e}"))?;
    store
        .pull(&registry, &r)
        .map_err(|e| format!("pull {reference}: {e}"))?;
    store
        .resolve(&digest)
        .map_err(|e| format!("{reference} pulled but does not resolve: {e}"))?;
    Ok(digest)
}
