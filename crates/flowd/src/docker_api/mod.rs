//! The CI docker API proxy (`ci-docker-test-lane`,
//! `docs/technical/ci-docker-proxy.md`).
//!
//! flowd serves one unix socket per `docker_api` run. The job reaches docker
//! only through it, never through the real `docker.sock`. This module is the
//! policy half: what a request may ask for, what is forced or rewritten, and
//! what is refused by name. The transport half (socket, forwarding,
//! teardown) builds on it.

pub mod binds;
#[cfg(test)]
mod binds_tests;
pub mod create_policy;
#[cfg(test)]
mod create_policy_tests;
pub mod engine;
pub mod http;
#[cfg(test)]
mod job_networks_tests;
pub mod ownership;
#[cfg(test)]
mod ownership_tests;
pub mod registry_container;
pub mod run_network;
#[cfg(test)]
mod run_network_tests;
pub mod server;
#[cfg(test)]
mod server_tests;
pub mod supply;
#[cfg(test)]
mod supply_tests;
pub mod wiring;
#[cfg(test)]
mod wiring_tests;

use crate::oci_registry::OciRegistryNodeConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The uid and gid every child container runs as. Never the host user's
/// uid: a child is a second set of untrusted processes, and 65534 owns
/// nothing on the host.
pub const CHILD_UID: u32 = 65534;
/// See [`CHILD_UID`].
pub const CHILD_GID: u32 = 65534;

/// The label every object the proxy creates carries.
pub const LABEL_OWNED: &str = "forge.owned";
/// The run an object belongs to. The ownership fact.
pub const LABEL_RUN: &str = "forge.ci.run";
/// The project an object belongs to, for operators and teardown queries.
pub const LABEL_PROJECT: &str = "forge.ci.project";
/// The flowd instance that created it, so a second flowd never reaps the
/// first's runs.
pub const LABEL_FLOWD: &str = "forge.ci.flowd";
/// The prefix a job may never set itself.
pub const RESERVED_LABEL_PREFIX: &str = "forge.";

/// The resource share of the job. A child never exceeds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLimits {
    /// Bytes.
    pub memory: i64,
    /// Billionths of a CPU.
    pub nano_cpus: i64,
    /// Processes.
    pub pids: i64,
}

/// Everything the policy needs to know about one run.
#[derive(Debug, Clone)]
pub struct RunScope {
    pub run_id: String,
    pub project: String,
    pub flowd_instance: String,
    /// Reference a test writes (`alpine:3`) to the local reference the
    /// proxy substitutes: the pinned digest the daemon holds, or the node
    /// registry's pull reference. From node config only, resolved at run
    /// start by [`supply::supply`].
    pub images: BTreeMap<String, String>,
    pub limits: ChildLimits,
    /// Ids and names of containers this run created.
    pub containers: BTreeSet<String>,
    /// Names of volumes this run created.
    pub volumes: BTreeSet<String>,
    /// Ids and names of networks this run owns, its job network included.
    pub networks: BTreeSet<String>,
    /// The host path of the job's `TMPDIR`. Bind sources must be under it.
    pub bind_root: PathBuf,
    /// Projects whose runs may create a non-internal (granted) network.
    /// From node config (`docker_api.egress_projects`) only, never inferred
    /// from a grant or a project's own file. A granted network's children
    /// can reach host ports through its gateway, so this list is short.
    pub egress_projects: BTreeSet<String>,
}

/// The node's `docker_api:` section of flowd's config.yaml. Node config
/// only: a project's own files never add to it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerApiNodeConfig {
    /// The reference a test writes (`alpine:3`) to its pinned reference
    /// (`alpine@sha256:<64 hex>`).
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// Projects whose runs may create a non-internal network.
    #[serde(default)]
    pub egress_projects: Vec<String>,
    /// Where bound directories are moved while a child uses them: on the
    /// same filesystem as the worktrees, with every ancestor 0755 or
    /// stricter and owned by flowd or root. Unset: binds are refused.
    #[serde(default)]
    pub binds_root: Option<PathBuf>,
}

impl DockerApiNodeConfig {
    /// A value that is not a digest may name an `oci_registry.images` entry
    /// instead; it takes that entry's pinned value. Anything else is left
    /// for [`Self::validate`] to refuse.
    pub fn resolve_registry_names(&mut self, registry: Option<&OciRegistryNodeConfig>) {
        let Some(registry) = registry else {
            return;
        };
        for pinned in self.images.values_mut() {
            if !pinned.contains("@sha256:") {
                if let Some(entry) = registry.images.get(pinned.as_str()) {
                    *pinned = entry.clone();
                }
            }
        }
    }

    /// Every allowlisted image must be pinned by digest, after
    /// [`Self::resolve_registry_names`].
    pub fn validate(&self) -> Result<(), String> {
        for (name, pinned) in &self.images {
            let digest = pinned
                .split_once("@sha256:")
                .map(|(_, d)| d)
                .unwrap_or_default();
            if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "docker_api.images.{name} is '{pinned}', which is not pinned by digest \
                     (name@sha256:<64 hex>) and names no oci_registry.images entry"
                ));
            }
        }
        Ok(())
    }
}

/// The facts a run's summary reports about its docker objects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    /// Non-internal networks the run created under a `network` grant.
    pub granted_networks: Vec<String>,
    /// Requests served, and how many were refused.
    pub requests: u64,
    pub refused: u64,
    /// Measured peaks of live objects, for tuning the quotas.
    pub peak_containers: usize,
    pub peak_volumes: usize,
    pub peak_networks: usize,
    /// Objects teardown could not remove.
    pub leaked: Vec<String>,
    /// Bound directories that could not be returned, with where they are.
    pub bind_problems: Vec<String>,
}

impl RunReport {
    /// Lines for the run summary. The granted-network warning appears only
    /// for a run that created one.
    pub fn summary_lines(&self) -> Vec<String> {
        self.granted_networks
            .iter()
            .map(|n| {
                format!(
                    "docker proxy: granted network {n} is not internal; this run's children could                      reach host ports through its gateway (docs/technical/ci-docker-proxy.md)"
                )
            })
            .collect()
    }
}

/// A refusal. Its text is what the job's docker CLI prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// A stable short tag, one per rule, for logs and tests.
    pub rule: &'static str,
    /// What was refused, in the job's own words.
    pub what: String,
    /// Why.
    pub why: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "forge docker proxy refuses {}: {} (docs/technical/ci-docker-proxy.md)",
            self.what, self.why
        )
    }
}

impl std::error::Error for Refusal {}
