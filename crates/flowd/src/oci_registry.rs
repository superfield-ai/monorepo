//! flowd as the optional host of the node OCI registry (`ci-node-oci-registry`,
//! `docs/technical/ci-node-oci-registry.md`).
//!
//! Off unless flowd's config has an `oci_registry:` section. With one, flowd
//! serves a store under its cache root read-only on a loopback listener for
//! the node's docker and FastEnv, and stocks it from the pinned digests on
//! the host on a thread of its own (`oci-fill-off-the-startup-path`), so a
//! slow or unreachable upstream never holds flowd's socket closed. CI jobs on an isolated run network reach the same store through a
//! per-run container instead (`crate::docker_api::wiring`).

use forge_oci::fill::{stocked, Upstream};
use forge_oci::serve::{serve, Registry};
use forge_oci::{Access, Pin, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The node's `oci_registry:` section of flowd's config.yaml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OciRegistryNodeConfig {
    /// The reference a project names (`postgres:16`) -> the pinned upstream
    /// (`docker.io/library/postgres@sha256:<hex>`). A tag value is refused.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// The host listener, loopback only. Default `127.0.0.1:5005`.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// The platform an index's child is chosen for. Default `linux/amd64`.
    #[serde(default = "default_platform")]
    pub platform: String,
    /// The static `forge-oci-serve` a run's registry container runs. Unset:
    /// the one installed next to flowd (`scripts/install-release.sh`).
    #[serde(default)]
    pub server: Option<PathBuf>,
}

/// The same defaults a config that sets only `images:` loads with: an empty
/// platform would match no index child, so nothing would ever count as
/// stocked.
impl Default for OciRegistryNodeConfig {
    fn default() -> Self {
        OciRegistryNodeConfig {
            images: BTreeMap::new(),
            listen: default_listen(),
            platform: default_platform(),
            server: None,
        }
    }
}

fn default_listen() -> String {
    "127.0.0.1:5005".to_string()
}

fn default_platform() -> String {
    "linux/amd64".to_string()
}

impl OciRegistryNodeConfig {
    /// Every value pinned by digest, and the listener on loopback only.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in &self.images {
            Upstream::parse(value).map_err(|e| format!("oci_registry.images.{name}: {e}"))?;
        }
        let addr: std::net::SocketAddr = self
            .listen
            .parse()
            .map_err(|e| format!("oci_registry.listen {}: {e}", self.listen))?;
        if !addr.ip().is_loopback() {
            return Err(format!(
                "oci_registry.listen {} is not a loopback address; the host listener serves \
                 this node only",
                self.listen
            ));
        }
        Ok(())
    }

    /// The upstream of every image, in name order.
    pub fn upstreams(&self) -> Vec<Upstream> {
        self.images
            .values()
            .filter_map(|v| Upstream::parse(v).ok())
            .collect()
    }

    /// What the server serves: each upstream's repository path and digest.
    pub fn pins(&self) -> Vec<Pin> {
        self.upstreams()
            .into_iter()
            .map(|u| Pin {
                repository: u.repository,
                digest: u.digest,
            })
            .collect()
    }

    /// The pins `store` holds in full. Only these are served: a fill still
    /// running, or one that failed part way, is not a partial image anyone
    /// can pull.
    pub fn stocked_pins(&self, store: &Store) -> Vec<Pin> {
        self.pins()
            .into_iter()
            .filter(|p| stocked(store, &p.digest, &self.platform))
            .collect()
    }
}

/// `ci.oci_registry.images` against what this node hosts: refused by name,
/// before anything starts, when the node hosts no registry, lacks a name,
/// or has not finished stocking one in `store`.
pub fn check_project_images(
    node: Option<&OciRegistryNodeConfig>,
    store: &Store,
    wanted: &[String],
) -> Result<(), String> {
    if wanted.is_empty() {
        return Ok(());
    }
    let Some(node) = node else {
        return Err(format!(
            "this node hosts no OCI registry (oci_registry: is not in flowd's config), and the \
             project lists ci.oci_registry.images: {}",
            wanted.join(", ")
        ));
    };
    let missing: Vec<&str> = wanted
        .iter()
        .filter(|w| !node.images.contains_key(w.as_str()))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "the node registry does not hold {} (ci.oci_registry.images); add each to \
             oci_registry.images in flowd's config, pinned by digest",
            missing.join(", ")
        ));
    }
    let unstocked: Vec<&str> = wanted
        .iter()
        .filter(|w| {
            Upstream::parse(&node.images[w.as_str()])
                .map_or(true, |u| !stocked(store, &u.digest, &node.platform))
        })
        .map(String::as_str)
        .collect();
    if unstocked.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the node registry has not stocked {} yet (ci.oci_registry.images): flowd fills \
             it after startup, and flowd's log has an `oci registry:` line for each pin once \
             its fill ends; retry after it reads `fetched`, or fix the pin it reports NOT \
             stocked",
            unstocked.join(", ")
        ))
    }
}

/// The store's directory under flowd's cache root.
pub fn store_root(cache_root: &Path) -> PathBuf {
    cache_root.join("oci")
}

/// Stock the store: every pin, verified, one after another. `report` gets
/// one line per pin as its fill ends, for flowd's log; a pin that fails is
/// reported and the rest still go in. `registry` serves each pin from the
/// moment it is held in full.
pub fn fill_all(
    config: &OciRegistryNodeConfig,
    store: &Store,
    registry: &Registry,
    mut report: impl FnMut(String),
) {
    for u in config.upstreams() {
        report(match forge_oci::fill::fill(store, &u, &config.platform) {
            Ok(f) => format!(
                "{}@{}: {} fetched, {} already held",
                u.repository, u.digest, f.fetched, f.already
            ),
            Err(e) => format!("{}@{}: NOT stocked: {e}", u.repository, u.digest),
        });
        registry.set_access(Access::compute(store, &config.stocked_pins(store)));
    }
}

/// [`fill_all`] on a thread of its own, so it never holds startup.
pub fn fill_in_background(
    config: OciRegistryNodeConfig,
    store: Store,
    registry: Arc<Registry>,
    report: impl FnMut(String) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || fill_all(&config, &store, &registry, report))
}

/// Start the host listener on its own thread, serving what `store` already
/// holds in full. The listener is bound before this returns, so a port
/// already taken is reported at startup; the returned registry is what
/// [`fill_in_background`] widens as pins are stocked.
pub fn start_host_listener(
    config: &OciRegistryNodeConfig,
    store: Store,
) -> Result<(std::net::SocketAddr, Arc<Registry>), String> {
    let listener = std::net::TcpListener::bind(&config.listen)
        .map_err(|e| format!("oci_registry: cannot listen on {}: {e}", config.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("oci_registry: {e}"))?;
    let access = Access::compute(&store, &config.stocked_pins(&store));
    let registry = Arc::new(Registry::new(store, access));
    let served = Arc::clone(&registry);
    std::thread::spawn(move || serve(listener, served));
    Ok((addr, registry))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned() -> String {
        format!("docker.io/library/postgres@sha256:{}", "a".repeat(64))
    }

    #[test]
    fn a_tag_or_a_routable_listener_is_refused_at_load() {
        let mut c = OciRegistryNodeConfig {
            images: [("postgres:16".to_string(), pinned())].into(),
            listen: default_listen(),
            platform: default_platform(),
            server: None,
        };
        assert!(c.validate().is_ok());
        c.images
            .insert("redis:7".into(), "docker.io/library/redis:7".into());
        assert!(c
            .validate()
            .unwrap_err()
            .contains("oci_registry.images.redis:7"));
        c.images.remove("redis:7");
        c.listen = "0.0.0.0:5005".into();
        assert!(c.validate().unwrap_err().contains("not a loopback address"));
    }

    #[test]
    fn pins_carry_the_upstream_repository_path() {
        let c = OciRegistryNodeConfig {
            images: [("postgres:16".to_string(), pinned())].into(),
            ..Default::default()
        };
        assert_eq!(c.pins()[0].repository, "library/postgres");
    }

    /// Defeat run 9 of the design: the node's docker pulls from the host
    /// listener by digest with no daemon config, and the same pull by tag is
    /// refused. Fills a real alpine index from Docker Hub first, so it needs
    /// egress and docker: `cargo test -p forge-flowd --lib -- --ignored
    /// host_docker`.
    #[test]
    #[ignore = "needs egress to Docker Hub and a docker daemon"]
    fn host_docker_pulls_by_digest_from_the_loopback_listener_and_not_by_tag() {
        let digest = "sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d";
        let root = std::env::temp_dir().join(format!("flowd-oci-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = OciRegistryNodeConfig {
            images: [(
                "alpine:3".to_string(),
                format!("docker.io/library/alpine@{digest}"),
            )]
            .into(),
            listen: "127.0.0.1:0".into(),
            platform: default_platform(),
            server: None,
        };
        let store = Store::new(&root);
        let (addr, registry) = start_host_listener(&config, store.clone()).unwrap();
        let mut lines = vec![];
        fill_all(&config, &store, &registry, |l| lines.push(l));
        assert!(!lines[0].contains("NOT stocked"), "{lines:?}");
        let by_digest = format!("127.0.0.1:{}/library/alpine@{digest}", addr.port());
        let pull = std::process::Command::new("docker")
            .args(["pull", "-q", &by_digest])
            .output()
            .unwrap();
        assert!(
            pull.status.success(),
            "{}",
            String::from_utf8_lossy(&pull.stderr)
        );
        let run = std::process::Command::new("docker")
            .args(["run", "--rm", "--network", "none", &by_digest, "true"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let by_tag = format!("127.0.0.1:{}/library/alpine:3", addr.port());
        let tag = std::process::Command::new("docker")
            .args(["pull", "-q", &by_tag])
            .output()
            .unwrap();
        assert!(!tag.status.success(), "a pull by tag must be refused");
        let _ = std::process::Command::new("docker")
            .args(["rmi", &by_digest])
            .output();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_images_are_refused_by_name_when_the_node_lacks_them() {
        let store = Store::new(&std::env::temp_dir().join("flowd-oci-no-such-store"));
        let wanted = vec!["postgres:16".to_string(), "greenmail:2".to_string()];
        assert!(check_project_images(None, &store, &[]).is_ok());
        let none = check_project_images(None, &store, &wanted).unwrap_err();
        assert!(none.contains("this node hosts no OCI registry"), "{none}");
        let node = OciRegistryNodeConfig {
            images: [("postgres:16".to_string(), pinned())].into(),
            ..Default::default()
        };
        let missing = check_project_images(Some(&node), &store, &wanted).unwrap_err();
        assert!(missing.contains("does not hold greenmail:2"), "{missing}");
        assert!(!missing.contains("postgres:16"), "{missing}");
    }

    /// A plain HTTP GET of `path` on `addr`; the status code.
    fn status_of(addr: std::net::SocketAddr, path: &str) -> u16 {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut head = [0u8; 12];
        s.read_exact(&mut head).unwrap();
        String::from_utf8_lossy(&head[9..12]).parse().unwrap()
    }

    /// `oci-fill-off-the-startup-path`: an upstream that accepts and never
    /// answers (Docker Hub having a bad day) holds neither the listener nor
    /// the caller. Until the pin is held the listener answers `404` for it
    /// and a run needing it is refused by name; the fill's line reaches the
    /// log when it ends.
    #[test]
    fn a_stalled_upstream_holds_neither_startup_nor_the_listener() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = vec![];
            for s in upstream.incoming().flatten() {
                held.push(s);
                let _ = accepted_tx.send(());
            }
        });
        let digest = format!("sha256:{}", "c".repeat(64));
        let config = OciRegistryNodeConfig {
            images: [(
                "stall:1".to_string(),
                format!("http://{up_addr}/library/stall@{digest}"),
            )]
            .into(),
            listen: "127.0.0.1:0".into(),
            platform: default_platform(),
            server: None,
        };
        let root = std::env::temp_dir().join(format!("flowd-oci-stall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);

        let started = std::time::Instant::now();
        let (addr, registry) = start_host_listener(&config, store.clone()).unwrap();
        let (line_tx, line_rx) = std::sync::mpsc::channel();
        let _fill = fill_in_background(config.clone(), store.clone(), registry, move |l| {
            let _ = line_tx.send(l);
        });
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "startup waited {:?} on the fill",
            started.elapsed()
        );
        accepted_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the fill reached the upstream");

        assert_eq!(status_of(addr, "/v2/"), 200);
        assert_eq!(
            status_of(addr, &format!("/v2/library/stall/manifests/{digest}")),
            404
        );
        let refused =
            check_project_images(Some(&config), &store, &["stall:1".to_string()]).unwrap_err();
        assert!(refused.contains("has not stocked stall:1 yet"), "{refused}");
        assert!(
            line_rx.try_recv().is_err(),
            "the stalled fill has not ended, so it has no line yet"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The log still names each pin's result: one that cannot be fetched is
    /// reported NOT stocked, and stays unserved.
    #[test]
    fn each_pins_fill_result_reaches_the_log() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap();
        drop(closed);
        let digest = format!("sha256:{}", "d".repeat(64));
        let config = OciRegistryNodeConfig {
            images: [(
                "gone:1".to_string(),
                format!("http://{dead}/library/gone@{digest}"),
            )]
            .into(),
            listen: "127.0.0.1:0".into(),
            platform: default_platform(),
            server: None,
        };
        let root = std::env::temp_dir().join(format!("flowd-oci-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        let (addr, registry) = start_host_listener(&config, store.clone()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        fill_in_background(config.clone(), store.clone(), registry, move |l| {
            let _ = tx.send(l);
        })
        .join()
        .unwrap();
        let lines: Vec<String> = rx.try_iter().collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with(&format!("library/gone@{digest}: NOT stocked")),
            "{lines:?}"
        );
        assert!(config.stocked_pins(&store).is_empty());
        assert_eq!(
            status_of(addr, &format!("/v2/library/gone/manifests/{digest}")),
            404
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
