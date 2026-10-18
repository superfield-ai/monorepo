//! flowd as the optional host of the node OCI registry (`ci-node-oci-registry`,
//! `docs/technical/ci-node-oci-registry.md`).
//!
//! Off unless flowd's config has an `oci_registry:` section. With one, flowd
//! stocks a store under its cache root from the pinned digests on the host,
//! then serves it read-only on a loopback listener for the node's docker and
//! FastEnv. CI jobs on an isolated run network reach the same store through a
//! per-run container instead (`crate::docker_api::wiring`).

use forge_oci::fill::Upstream;
use forge_oci::serve::{serve, Registry};
use forge_oci::{Access, Pin, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The node's `oci_registry:` section of flowd's config.yaml.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// `ci.oci_registry.images` against what this node hosts: refused by name,
/// before anything starts, when the node hosts no registry or lacks a name.
pub fn check_project_images(
    node: Option<&OciRegistryNodeConfig>,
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
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the node registry does not hold {} (ci.oci_registry.images); add each to \
             oci_registry.images in flowd's config, pinned by digest",
            missing.join(", ")
        ))
    }
}

/// The store's directory under flowd's cache root.
pub fn store_root(cache_root: &Path) -> PathBuf {
    cache_root.join("oci")
}

/// Stock the store: every pin, verified. Returns one line per pin for the
/// startup log; a pin that fails is reported and leaves nothing behind, and
/// the rest still go in.
pub fn fill_all(config: &OciRegistryNodeConfig, store: &Store) -> Vec<String> {
    config
        .upstreams()
        .iter()
        .map(
            |u| match forge_oci::fill::fill(store, u, &config.platform) {
                Ok(f) => format!(
                    "{}@{}: {} fetched, {} already held",
                    u.repository, u.digest, f.fetched, f.already
                ),
                Err(e) => format!("{}@{}: NOT stocked: {e}", u.repository, u.digest),
            },
        )
        .collect()
}

/// Start the host listener on its own thread. The listener is bound before
/// this returns, so a port already taken is reported at startup.
pub fn start_host_listener(
    config: &OciRegistryNodeConfig,
    store: Store,
) -> Result<std::net::SocketAddr, String> {
    let listener = std::net::TcpListener::bind(&config.listen)
        .map_err(|e| format!("oci_registry: cannot listen on {}: {e}", config.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("oci_registry: {e}"))?;
    let access = Access::compute(&store, &config.pins());
    std::thread::spawn(move || serve(listener, Arc::new(Registry { store, access })));
    Ok(addr)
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
        let lines = fill_all(&config, &store);
        assert!(!lines[0].contains("NOT stocked"), "{lines:?}");
        let addr = start_host_listener(&config, store).unwrap();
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
        let wanted = vec!["postgres:16".to_string(), "greenmail:2".to_string()];
        assert!(check_project_images(None, &[]).is_ok());
        let none = check_project_images(None, &wanted).unwrap_err();
        assert!(none.contains("this node hosts no OCI registry"), "{none}");
        let node = OciRegistryNodeConfig {
            images: [("postgres:16".to_string(), pinned())].into(),
            ..Default::default()
        };
        let missing = check_project_images(Some(&node), &wanted).unwrap_err();
        assert!(missing.contains("does not hold greenmail:2"), "{missing}");
        assert!(!missing.contains("postgres:16"), "{missing}");
        assert!(check_project_images(Some(&node), &wanted[..1]).is_ok());
    }
}
