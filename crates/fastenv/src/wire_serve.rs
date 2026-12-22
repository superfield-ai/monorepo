//! `fastenv serve` opening the version 1 wire server from the operator's configuration
//! (feature `fastenv-hold-launcher-mounts-implementation`).
//!
//! Canonical docs: "The production launcher, as implemented" in `crates/fastenv/docs/service-seam.md`.
//!
//! The operator writes one JSON file. Each integration is present only when the operator wrote it:
//! `images` opens the authorized layer cache over the node registry or the registry descriptor
//! socket, `volumes` opens the
//! operator's volume registry, `relay` loads the bounded TCP relay table (`relay::Declarations`): every
//! endpoint a spec may name in `network.egress` or `network.ingress`, and every readiness endpoint. A
//! bad table is refused at load with the relay's own refusal name. An absent section is an integration
//! the server refuses as unsupported, never defaulted on. The file never names a secret and never widens the rootless policy: `host_binds`
//! must be read-only, and the launcher is the one binary the grant covers.
//!
//! What opens here is advisory until a grant-host run. Which callers may use the socket is the server's
//! own authority (`Server::authority`), which this module does not populate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::launcher::barrier::HoldLauncher;
use crate::launcher::ns_hold::NsHold;
use crate::layer_cache::{ExpansionLimits, LayerCache};
use crate::native_foundation::LiveImageAdmission;
use crate::node_registry::NodeRegistry;
use crate::ns::Bind;
use crate::quota::volume::Volumes;
use crate::recovery::ProcessProbe;
use crate::registry_source::{
    LiveRegistrySource, RegistryAuthority, RegistryEnrollment, UnixDescriptorTransport,
};
use crate::wire_server::{Config, ImageAdmission, Server};

/// The operator's file. Unknown fields are refused so a typo cannot silently disable an integration.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperatorConfig {
    /// The daemon's state root: the journal, the admission ledger and the generation specs.
    pub state_dir: PathBuf,
    /// The installed launcher. Default: `grant::GRANT_PATH`.
    #[serde(default)]
    pub launcher: Option<PathBuf>,
    /// A directory bound read-write at `/workspace` in a job with no admitted image.
    /// Default: `<state_dir>/workspace`.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    /// Read-only host paths a job with no admitted image sees. Default: none.
    #[serde(default)]
    pub host_binds: Vec<HostBind>,
    #[serde(default)]
    pub images: Option<ImagesConfig>,
    #[serde(default)]
    pub volumes: Option<VolumesConfig>,
    /// The job output capture (feature `fastenv-ns-job-output-capture`): the bounded spool every job's
    /// stdout and stderr goes to, and what the version 1 `logs` stream serves. Absent: job output is
    /// drained and discarded and `logs` is not advertised.
    #[serde(default)]
    pub capture: Option<CaptureConfig>,
    /// The replica ceiling per worker type.
    #[serde(default)]
    pub worker_max: BTreeMap<String, u64>,
    /// The bounded TCP relay table (`relay::Declared`, one per endpoint). Absent: a job has loopback and
    /// nothing else, and a spec that names an endpoint is refused by name.
    #[serde(default)]
    pub relay: Option<Vec<crate::relay::Declared>>,
    /// CCSD's enrolled receipt issuer and the operator-owned record of its lifecycle watcher
    /// principals (feature `fastenv-issues-token-to-ccsd`). Absent: no `ccsd-proxy` job is served,
    /// `attest`, `attest_snapshot` and `present_receipt` are refused, and no watcher token is issued.
    #[serde(default)]
    pub ccsd: Option<CcsdConfig>,
    /// The operator-owned controllers record (feature `fastenv-operator-enroll-controller-by-pid`): the
    /// host controller principals the operator socket may enroll by pid (`enroll-controller`), each with
    /// the one grant its token carries. A principal outside it is refused `controller-not-recorded`. The
    /// operator socket is bound when this record is not empty, as well as when `ccsd` is present.
    #[serde(default)]
    pub controllers: BTreeMap<String, ControllerGrant>,
    /// The reserved cgroup root under the delegated subtree: one plain name. Default `fastenv-wire`.
    /// Every `serve` and `watchdog` on one root shares it, and a server's open-time recovery kills the
    /// members of any `inc-` child that is not in its own journal. Two servers that run at once on one
    /// host (parallel tests) therefore each need their own name.
    #[serde(default)]
    pub cgroup_root: Option<String>,
    /// A recorded `Native` run (`conformance::native::NativeRun`, as `NativeRun::write_to` writes it;
    /// feature `fastenv-serve-advertises-proven-profiles`). The server advertises that run's profile,
    /// after `native-worker`, only when the run passes the profile-evidence gate
    /// ([`proven_profile_evidence`]) against this server's own launcher, checked again at every open.
    /// A run that does not pass refuses the open by name (`profile-evidence`), before either socket is
    /// bound. Absent: the server advertises `native-worker` only.
    #[serde(default)]
    pub profile_evidence: Option<PathBuf>,
    /// What a CI job needs beyond a service (feature `fastenv-ci-parity-with-docker`). Absent: a mount point
    /// must be in the image, and disk is only observed.
    #[serde(default)]
    pub ci: Option<CiConfig>,
}

/// The `ci` section. Each part is off until it is written.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CiConfig {
    /// Make a mount point or a delivered file's place that the pinned image lacks, outside the pinned tree
    /// (`launcher::mount_points`). Needs `images`.
    #[serde(default)]
    pub make_mount_points: bool,
    /// Project ids the operator gave hard limits on the volume filesystem (`quota::projects`). The server then
    /// declares a hard disk bound, and refuses every job that could write a place without one. Needs `images`
    /// and `volumes`. The open is refused when a limit is not proven.
    #[serde(default)]
    pub hard_disk: Option<Vec<crate::quota::projects::ProjectClass>>,
}

/// What one recorded controller's token may do, written by the operator. Every field but `ops` may be left
/// out and then grants nothing. `tiers` admits only `grant`, the one native tier (feature
/// `fastenv-operator-native-deploy-token`): a deploy's create and replace name it. The `trusted` tier is not
/// supported, and any other value refuses the file at load.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ControllerGrant {
    pub ops: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub deployments: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub services: std::collections::BTreeSet<String>,
    /// Replica families: `F` admits the service names `F-r<seq>` and no other
    /// (`socket_grant::Grant::admits_service`). An older `fastenv serve` refuses a file that holds it.
    #[serde(default)]
    pub replica_families: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub images: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub endpoints: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub mounts: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub profiles: std::collections::BTreeSet<String>,
    /// The tiers the token holds: empty or `["grant"]`, nothing else.
    #[serde(default)]
    pub tiers: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub ceilings: BTreeMap<String, u64>,
    #[serde(default)]
    pub mutation_budget: Option<u64>,
    /// The prefix of every job name `grant-job` may issue to this principal, such as `op-`. Without it
    /// the principal is granted no job token.
    #[serde(default)]
    pub job_prefix: Option<String>,
    /// The most seconds one job token may live. Required with `job_prefix`, at most 3600.
    #[serde(default)]
    pub job_max_ttl_secs: Option<u64>,
    /// The prefixes of every volume id `register-volume` may make for this principal, such as `src-` and
    /// `out-`. Without them the principal registers no volume.
    #[serde(default)]
    pub volume_prefixes: Vec<String>,
    /// The most bytes one registered volume may be budgeted. Required with `volume_prefixes`.
    #[serde(default)]
    pub volume_max_bytes: Option<u64>,
    /// The most inodes one registered volume may be budgeted. Required with `volume_prefixes`.
    #[serde(default)]
    pub volume_max_inodes: Option<u64>,
}

impl ControllerGrant {
    /// The socket grant this record describes.
    pub fn grant(&self) -> crate::socket_grant::Grant {
        crate::socket_grant::Grant {
            ops: self.ops.clone(),
            deployments: self.deployments.clone(),
            services: self.services.clone(),
            replica_families: self.replica_families.clone(),
            images: self.images.clone(),
            endpoints: self.endpoints.clone(),
            mounts: self.mounts.clone(),
            tiers: self.tiers.clone(),
            profiles: self.profiles.clone(),
            ceilings: self.ceilings.clone(),
            mutation_budget: self.mutation_budget,
        }
    }
}

/// The `ccsd` section: what `Config::activation` holds, written by the operator, and the principals
/// `fastenv issue-watcher-token` may issue a watcher token to. Nothing here is a secret: the public
/// key is the one `ccsd-ctl receipt-key create` prints.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CcsdConfig {
    /// The receipt issuer id, 32 hex digits.
    pub issuer_id: String,
    pub key_epoch: u64,
    /// This runtime's name in CCSD's enrollment. Every receipt names it.
    pub audience: String,
    pub domain: String,
    /// The uncompressed SEC1 P-256 point, 130 hex digits.
    pub public_key: String,
    /// The policy epoch CCSD signs receipts under.
    pub policy_epoch: u64,
    /// The slots a `ccsd-proxy` service must bind before it prepares.
    #[serde(default)]
    pub slots: Vec<String>,
    /// The resources a caller may attach.
    #[serde(default)]
    pub resources: Vec<String>,
    /// A prepared job with no verified receipt after this long is abandoned.
    pub prepare_ttl_ms: u64,
    /// The operator-owned principal record of CCSD's lifecycle watchers (runtime chapter 9, "A host
    /// controller is enrolled through an operator-owned principal record"). A watcher token is
    /// issued only to a principal named here.
    pub watchers: Vec<String>,
}

fn hex_array<const N: usize>(what: &str, s: &str) -> Result<[u8; N], OpenRefusal> {
    hex::decode(s)
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| {
            OpenRefusal(format!(
                "operator config: ccsd.{what} must be {} hex digits",
                N * 2
            ))
        })
}

impl CcsdConfig {
    /// The activation configuration this section describes, or the field that is wrong.
    pub fn activation(&self) -> Result<crate::activation::ActivationConfig, OpenRefusal> {
        let issuer_id = hex_array::<16>("issuer_id", &self.issuer_id)?;
        let public_key = hex_array::<65>("public_key", &self.public_key)?;
        if public_key[0] != 0x04 {
            return refuse(
                "operator config: ccsd.public_key must be an uncompressed point (04...)",
            );
        }
        let name_ok = |s: &str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        if !name_ok(&self.audience) || !name_ok(&self.domain) {
            return refuse(
                "operator config: ccsd.audience and ccsd.domain must be non-empty names",
            );
        }
        if self.prepare_ttl_ms == 0 {
            return refuse("operator config: ccsd.prepare_ttl_ms must be above zero");
        }
        Ok(crate::activation::ActivationConfig {
            enrollment: crate::activation::Enrollment {
                issuer_id,
                key_epoch: self.key_epoch,
                audience: self.audience.clone(),
                domain: self.domain.clone(),
                public_key,
            },
            policy_epoch: self.policy_epoch,
            slots: self.slots.clone(),
            resources: self.resources.iter().cloned().collect(),
            prepare_ttl_ms: self.prepare_ttl_ms,
        })
    }

    /// The watcher principal record.
    pub fn watchers(&self) -> std::collections::BTreeSet<String> {
        self.watchers.iter().cloned().collect()
    }
}

/// The operator socket under a state directory: `<state_dir>/operator/operator.sock`, mode 0600 in a
/// 0700 directory. It is served only when the `ccsd` section is present or the `controllers` record is
/// not empty. It answers the watcher token request and `enroll-controller` (`watcher_token.rs`).
pub fn operator_socket(cfg: &OperatorConfig) -> PathBuf {
    cfg.state_dir.join("operator").join("operator.sock")
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostBind {
    pub source: PathBuf,
    pub target: PathBuf,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImagesConfig {
    /// The layer cache root. Expanded trees are pinned and immutable here.
    pub cache_dir: PathBuf,
    /// The authorized registry's descriptor socket. The path is configuration, never guessed.
    /// Exactly one of this and `node_registry` is written.
    #[serde(default)]
    pub registry_socket: Option<PathBuf>,
    /// The node registry a layout is pushed to, as `http://<loopback>[:port]`
    /// (`crate::node_registry`). An image whose repository starts with that `host[:port]/` is
    /// pulled from it by digest. Never guessed.
    #[serde(default)]
    pub node_registry: Option<String>,
    /// The policy revision callers are authorized under.
    pub policy_revision: u64,
    /// Host controllers and the repositories each may pull. An image outside them is refused.
    pub principals: BTreeMap<String, Vec<String>>,
    pub max_bytes: u64,
    pub max_files: u64,
    pub max_secs: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfig {
    /// The spool directory, owner-only. Default: `<state_dir>/state/logs`.
    #[serde(default)]
    pub spool_dir: Option<PathBuf>,
    /// The most raw bytes one job's spool retains. Output past it is dropped with a counted gap record
    /// and the job is neither killed nor blocked.
    pub max_raw_bytes: u64,
    /// The most redacted bytes one job's public stream retains. Default: `max_raw_bytes`.
    #[serde(default)]
    pub max_public_bytes: Option<u64>,
    /// How long an ended job's closed capture stays readable before retention releases it. Default: 7 days
    /// (`log_pipeline::DEFAULT_ENDED_RETENTION_SECS`). A new job's capture that would not fit releases the oldest
    /// closed captures sooner.
    #[serde(default)]
    pub ended_retention_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VolumesConfig {
    /// The volume registry directory. A name that is not in it is refused `unknown-volume`.
    pub dir: PathBuf,
}

/// Why the wire server did not open. Each names the field or prerequisite.
#[derive(Debug)]
pub struct OpenRefusal(pub String);

impl std::fmt::Display for OpenRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for OpenRefusal {}

fn refuse<T>(s: impl Into<String>) -> Result<T, OpenRefusal> {
    Err(OpenRefusal(s.into()))
}

impl OperatorConfig {
    pub fn parse(text: &str) -> Result<OperatorConfig, OpenRefusal> {
        let c: OperatorConfig =
            serde_json::from_str(text).map_err(|e| OpenRefusal(format!("operator config: {e}")))?;
        c.check()?;
        Ok(c)
    }

    /// Structural checks that need no host: absolute paths, and nothing that widens the policy.
    pub fn check(&self) -> Result<(), OpenRefusal> {
        let abs = |what: &str, p: &Path| {
            if p.is_absolute() {
                Ok(())
            } else {
                refuse(format!("operator config: {what} must be an absolute path"))
            }
        };
        abs("state_dir", &self.state_dir)?;
        if let Some(n) = &self.cgroup_root {
            valid_cgroup_root(n)?;
        }
        if let Some(p) = &self.launcher {
            abs("launcher", p)?;
        }
        if let Some(p) = &self.workspace {
            abs("workspace", p)?;
        }
        if let Some(p) = &self.profile_evidence {
            abs("profile_evidence", p)?;
        }
        for b in &self.host_binds {
            abs("host_binds.source", &b.source)?;
            abs("host_binds.target", &b.target)?;
            if b.target
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return refuse("operator config: host_binds.target climbs with ..");
            }
            if b.target == Path::new("/") || b.target == Path::new("/workspace") {
                return refuse("operator config: host_binds.target cannot be / or /workspace");
            }
        }
        if let Some(c) = &self.capture {
            if let Some(d) = &c.spool_dir {
                abs("capture.spool_dir", d)?;
            }
            if c.max_raw_bytes == 0 || c.max_public_bytes == Some(0) {
                return refuse("operator config: capture needs max_raw_bytes above zero");
            }
            if c.ended_retention_secs == Some(0) {
                return refuse("operator config: capture.ended_retention_secs must be above zero");
            }
        }
        if let Some(i) = &self.images {
            abs("images.cache_dir", &i.cache_dir)?;
            match (&i.registry_socket, &i.node_registry) {
                (Some(s), None) => abs("images.registry_socket", s)?,
                (None, Some(url)) => {
                    NodeRegistry::at(url).map_err(|e| {
                        OpenRefusal(format!("operator config: images.node_registry: {e}"))
                    })?;
                }
                _ => {
                    return refuse(
                        "operator config: images needs exactly one of node_registry and \
                         registry_socket",
                    )
                }
            }
            if i.principals.values().any(|r| r.is_empty()) {
                return refuse(
                    "operator config: images.principals names a principal with no repository",
                );
            }
            if i.max_bytes == 0 || i.max_files == 0 || i.max_secs == 0 {
                return refuse(
                    "operator config: images needs max_bytes, max_files and max_secs above zero",
                );
            }
        }
        if let Some(v) = &self.volumes {
            abs("volumes.dir", &v.dir)?;
        }
        if let Some(ci) = &self.ci {
            if ci.make_mount_points && self.images.is_none() {
                return refuse("operator config: ci.make_mount_points needs images");
            }
            if let Some(classes) = &ci.hard_disk {
                if self.images.is_none() || self.volumes.is_none() {
                    return refuse("operator config: ci.hard_disk needs images and volumes");
                }
                crate::quota::projects::check_classes(classes)
                    .map_err(|e| OpenRefusal(format!("operator config: ci.hard_disk: {e}")))?;
            }
        }
        if let Some(r) = &self.relay {
            crate::relay::Declarations::load(r.clone())
                .map_err(|e| OpenRefusal(format!("operator config: relay: {e}")))?;
        }
        if let Some(c) = &self.ccsd {
            c.activation()?;
            if c.watchers
                .iter()
                .any(|w| !crate::watcher_token::valid_principal(w))
            {
                return refuse(
                    "operator config: ccsd.watchers names a principal that is not a label",
                );
            }
        }
        for (principal, grant) in &self.controllers {
            if !crate::watcher_token::valid_principal(principal) {
                return refuse(
                    "operator config: controllers names a principal that is not a label",
                );
            }
            if grant.ops.is_empty() {
                return refuse(format!(
                    "operator config: controllers.{principal} grants no operation"
                ));
            }
            if grant.tiers.iter().any(|t| t != "grant") {
                return refuse(format!(
                    "operator config: controllers.{principal}.tiers admits only grant"
                ));
            }
            if grant.job_prefix.is_some() != grant.job_max_ttl_secs.is_some() {
                return refuse(format!(
                    "operator config: controllers.{principal} needs job_prefix and job_max_ttl_secs together"
                ));
            }
            if let (Some(prefix), Some(ttl)) = (&grant.job_prefix, grant.job_max_ttl_secs) {
                if prefix.is_empty()
                    || prefix.len() > 64
                    || !prefix
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                {
                    return refuse(format!(
                        "operator config: controllers.{principal}.job_prefix is not a label prefix"
                    ));
                }
                if ttl == 0 || ttl > 3600 {
                    return refuse(format!(
                        "operator config: controllers.{principal}.job_max_ttl_secs must be 1 to 3600"
                    ));
                }
            }
            let vol_fields = [
                !grant.volume_prefixes.is_empty(),
                grant.volume_max_bytes.is_some(),
                grant.volume_max_inodes.is_some(),
            ];
            if vol_fields.iter().any(|b| *b) && !vol_fields.iter().all(|b| *b) {
                return refuse(format!(
                    "operator config: controllers.{principal} needs volume_prefixes, volume_max_bytes and volume_max_inodes together"
                ));
            }
            if grant.volume_prefixes.iter().any(|p| {
                p.is_empty()
                    || p.len() > 64
                    || !p
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
            }) || grant.volume_max_bytes == Some(0)
                || grant.volume_max_inodes == Some(0)
            {
                return refuse(format!(
                    "operator config: controllers.{principal}.volume_prefixes must be label prefixes and the ceilings above zero"
                ));
            }
            if !grant.volume_prefixes.is_empty() && self.volumes.is_none() {
                return refuse(format!(
                    "operator config: controllers.{principal} records volume_prefixes but the file has no volumes section"
                ));
            }
            if self
                .ccsd
                .as_ref()
                .is_some_and(|c| c.watchers.contains(principal))
            {
                return refuse(format!(
                    "operator config: {principal} is in both ccsd.watchers and controllers"
                ));
            }
        }
        Ok(())
    }

    /// The grant each recorded controller's token carries.
    pub fn controller_grants(&self) -> BTreeMap<String, crate::socket_grant::Grant> {
        self.controllers
            .iter()
            .map(|(p, g)| (p.clone(), g.grant()))
            .collect()
    }

    /// The job policy of each recorded controller that names a `job_prefix`.
    pub fn job_policies(&self) -> BTreeMap<String, crate::watcher_token::JobPolicy> {
        self.controllers
            .iter()
            .filter_map(|(p, g)| {
                Some((
                    p.clone(),
                    crate::watcher_token::JobPolicy {
                        prefix: g.job_prefix.clone()?,
                        max_ttl_secs: g.job_max_ttl_secs?,
                    },
                ))
            })
            .collect()
    }

    /// The volume policy of each recorded controller that names `volume_prefixes`.
    pub fn volume_policies(&self) -> BTreeMap<String, crate::watcher_token::VolumePolicy> {
        self.controllers
            .iter()
            .filter(|(_, g)| !g.volume_prefixes.is_empty())
            .filter_map(|(p, g)| {
                Some((
                    p.clone(),
                    crate::watcher_token::VolumePolicy {
                        prefixes: g.volume_prefixes.clone(),
                        max_bytes: g.volume_max_bytes?,
                        max_inodes: g.volume_max_inodes?,
                    },
                ))
            })
            .collect()
    }

    /// Whether the operator socket is served: a `ccsd` section or a controllers record.
    pub fn serves_operator_socket(&self) -> bool {
        self.ccsd.is_some() || !self.controllers.is_empty()
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace
            .clone()
            .unwrap_or_else(|| self.state_dir.join("workspace"))
    }
}

/// The launcher path this config names: `launcher`, else `grant::GRANT_PATH`.
pub fn launcher_path(cfg: &OperatorConfig) -> PathBuf {
    cfg.launcher
        .clone()
        .unwrap_or_else(|| PathBuf::from(crate::grant::GRANT_PATH))
}

/// The profile the recorded run at `path` proves for a server launching with `launcher`: the one check
/// both `fastenv serve` (`server_config`) and the throwaway server (`crate::throwaway`) make. It reads
/// the run and gates it with `native_foundation::proven_profile(run, Some(launcher))`. A refusal starts
/// `profile-evidence:`, then the run's profile when the file parses, then the path, then every
/// `ProfileRefusal` by its text, which carries its short name (`receipt`, `launcher-differs`,
/// `case-not-executed`, `not-supported`, `overclaim`, `not-provable`). A file that cannot be read or
/// parsed has no profile to name: the refusal names the path and `unreadable`.
pub fn proven_profile_evidence(path: &Path, launcher: &Path) -> Result<String, OpenRefusal> {
    use crate::native_foundation::{proven_profile, ProfileRefusal};
    let unreadable = |why: String| {
        OpenRefusal(format!(
            "profile-evidence: {}: {}",
            path.display(),
            ProfileRefusal::Unreadable { why }
        ))
    };
    let text = std::fs::read_to_string(path).map_err(|e| unreadable(e.to_string()))?;
    let run: crate::conformance::native::NativeRun =
        serde_json::from_str(&text).map_err(|e| unreadable(e.to_string()))?;
    proven_profile(&run, Some(launcher)).map_err(|e| {
        OpenRefusal(format!(
            "profile-evidence: {} run {}: {}",
            run.report.profile,
            path.display(),
            e.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ))
    })
}

/// The production launcher this config describes. Observes the installed launcher's features.
pub fn launcher_for(cfg: &OperatorConfig) -> NsHold {
    let path = launcher_path(cfg);
    let mut h = NsHold::observe(path, cfg.workspace(), cfg.state_dir.join("scratch"));
    // Every operator bind is read-only: nothing here can hand a job a writable host path.
    h.host_binds = cfg
        .host_binds
        .iter()
        .map(|b| Bind {
            source: b.source.clone(),
            target: b.target.clone(),
            read_only: true,
        })
        .collect();
    h.make_mount_points = cfg.ci.as_ref().is_some_and(|ci| ci.make_mount_points);
    h
}

/// Where the daemon's run cgroups live: the reserved root under the delegated subtree.
#[derive(Debug, Clone)]
pub struct CgroupPlacement {
    pub root: PathBuf,
    /// The same root as a member of it reports in `/proc/<pid>/cgroup`.
    pub reported: String,
}

/// Make the daemon's reserved cgroup root under this user's delegated subtree. Refused, by name, on a
/// host with no delegation: there is no fallback that runs jobs outside a cgroup.
pub fn delegated_placement() -> Result<CgroupPlacement, OpenRefusal> {
    delegated_placement_named(DEFAULT_CGROUP_ROOT)
}

/// The reserved cgroup root when the operator config names none.
pub const DEFAULT_CGROUP_ROOT: &str = "fastenv-wire";

/// One plain name: letters, digits, dash and underscore. No slash, no dot, so it cannot climb or nest.
fn valid_cgroup_root(name: &str) -> Result<(), OpenRefusal> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        refuse("operator config: cgroup_root must be one plain name of letters, digits, - and _")
    }
}

/// The placement the operator config names: its `cgroup_root`, else the default.
pub fn placement_for(cfg: &OperatorConfig) -> Result<CgroupPlacement, OpenRefusal> {
    delegated_placement_named(cfg.cgroup_root.as_deref().unwrap_or(DEFAULT_CGROUP_ROOT))
}

/// As [`delegated_placement`], under the reserved root `name`. A throwaway server
/// (`crate::throwaway`) takes a private name so it never shares the daemon's root.
pub fn delegated_placement_named(name: &str) -> Result<CgroupPlacement, OpenRefusal> {
    let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(delegated) = crate::run_cgroup::delegation_root(&mine, Path::new("/sys/fs/cgroup"))
    else {
        return refuse(
            "needs a cgroup v2 subtree delegated to this uid (user@UID.service) with the cpu, memory \
             and pids controllers",
        );
    };
    let root = delegated.join(name);
    if let Err(e) = std::fs::create_dir(&root) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return refuse(format!(
                "cannot make the reserved cgroup {}: {e}",
                root.display()
            ));
        }
    }
    for c in ["cpu", "memory", "pids"] {
        let _ = std::fs::write(root.join("cgroup.subtree_control"), format!("+{c}"));
    }
    let reported_delegated = delegated
        .strip_prefix("/sys/fs/cgroup")
        .map(|p| format!("/{}", p.display()))
        .unwrap_or_else(|_| "/".to_owned());
    Ok(CgroupPlacement {
        root,
        reported: format!("{}/{name}", reported_delegated.trim_end_matches('/')),
    })
}

/// The `Config` the operator's file describes, with the integrations it names and no others.
/// The capture the operator's `capture` section asks for. No monitor is enrolled by `serve`, so the only
/// honest setting is the profile that declares the unmonitored-output gap: it publishes to the capture
/// frontier, drops over the bound with a counted gap record, and never reports complete coverage. The
/// redaction key is fresh per daemon start and registers no secret: CCSD's adapter supplies leases.
fn capture_for(
    cap: &CaptureConfig,
    grant_node: &str,
) -> Result<crate::wire_server::LogCapture, OpenRefusal> {
    use std::io::Read;
    let mut key = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut key))
        .map_err(|e| OpenRefusal(format!("capture: no redaction key: {e}")))?;
    let mut settings = crate::log_pipeline::Settings::new(grant_node);
    settings.max_raw_bytes = cap.max_raw_bytes;
    // The default leaves one segment above the raw bound for loss markers and what redaction adds, so
    // they do not push the first output of a job that filled its spool out of the public stream.
    settings.max_public_bytes = cap
        .max_public_bytes
        .unwrap_or_else(|| cap.max_raw_bytes.saturating_add(settings.max_segment_bytes));
    if let Some(secs) = cap.ended_retention_secs {
        settings.ended_retention_secs = secs;
    }
    Ok(crate::wire_server::LogCapture {
        settings,
        monitoring: crate::log_pipeline::Monitoring::Declared,
        redactor: crate::log_pipeline::detect::Redactor::new(
            crate::log_pipeline::detect::Fingerprints::new(key),
        ),
        spool_dir: cap.spool_dir.clone(),
    })
}

pub fn server_config(
    cfg: &OperatorConfig,
    boot_id: &str,
    placement: &CgroupPlacement,
) -> Result<Config, OpenRefusal> {
    cfg.check()?;
    let mut c = Config::new(
        cfg.state_dir.join("state"),
        boot_id,
        placement.root.clone(),
        &placement.reported,
    );
    c.worker_max = cfg.worker_max.clone();
    if let Some(path) = &cfg.profile_evidence {
        let proven = proven_profile_evidence(path, &launcher_path(cfg))?;
        if !c.profiles.contains(&proven) {
            c.profiles.push(proven);
        }
    }
    if let Some(i) = &cfg.images {
        let authority = RegistryAuthority::new();
        for (principal, repos) in &i.principals {
            let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
            authority
                .enroll(RegistryEnrollment::controller(principal, &repos))
                .map_err(|e| OpenRefusal(format!("images.principals {principal}: {e}")))?;
        }
        let cache = LayerCache::open(&i.cache_dir)
            .map_err(|e| OpenRefusal(format!("images.cache_dir: {}", e.name())))?;
        let limits = ExpansionLimits {
            max_bytes: i.max_bytes,
            max_files: i.max_files,
            max_time: Duration::from_secs(i.max_secs),
        };
        let images: Arc<dyn ImageAdmission> = match (&i.node_registry, &i.registry_socket) {
            (Some(url), _) => Arc::new(LiveImageAdmission::new(
                cache,
                NodeRegistry::at(url)
                    .map_err(|e| OpenRefusal(format!("images.node_registry: {e}")))?,
                authority,
                i.policy_revision,
                limits,
            )),
            (None, Some(socket)) => Arc::new(LiveImageAdmission::new(
                cache,
                LiveRegistrySource::new(UnixDescriptorTransport::at(socket)),
                authority,
                i.policy_revision,
                limits,
            )),
            // `check` refuses this file above.
            (None, None) => return refuse("operator config: images names no registry"),
        };
        c.images = Some(images);
    }
    if let Some(v) = &cfg.volumes {
        let volumes =
            Volumes::open(&v.dir).map_err(|e| OpenRefusal(format!("volumes.dir: {e}")))?;
        c.volumes = Some(Arc::new(volumes));
        if let Some(classes) = cfg.ci.as_ref().and_then(|ci| ci.hard_disk.clone()) {
            let pool = crate::quota::projects::ProjectPool::open(&v.dir.join("data"), classes)
                .map_err(|e| OpenRefusal(format!("ci.hard_disk: {e}")))?;
            c.project_pool = Some(Arc::new(pool));
            c.storage = crate::quota::admission::StorageCapability::Hard;
        }
    }
    if let Some(cap) = &cfg.capture {
        c.capture = Some(capture_for(cap, &c.grant_node)?);
    }
    if let Some(r) = &cfg.relay {
        let table = crate::relay::Declarations::load(r.clone())
            .map_err(|e| OpenRefusal(format!("relay: {e}")))?;
        c.relay = Some(Arc::new(table));
    }
    if let Some(cc) = &cfg.ccsd {
        c.activation = Some(cc.activation()?);
    }
    Ok(c)
}

/// Open the wire server for `cfg` with `launcher` and `probe`. The launcher and probe are arguments so
/// a test can open the same server with a fixture host.
pub fn open_server(
    cfg: &OperatorConfig,
    boot_id: &str,
    placement: &CgroupPlacement,
    launcher: Arc<dyn HoldLauncher>,
    probe: Box<dyn ProcessProbe + Send + Sync>,
) -> Result<Arc<Server>, OpenRefusal> {
    open_server_tuned(cfg, boot_id, placement, launcher, probe, |_| {})
}

/// [`open_server`] with `tune` applied to the server configuration before it opens. Only a test
/// harness tunes one (`throwaway::Hooks`): a served configuration is exactly the operator file's.
pub fn open_server_tuned(
    cfg: &OperatorConfig,
    boot_id: &str,
    placement: &CgroupPlacement,
    launcher: Arc<dyn HoldLauncher>,
    probe: Box<dyn ProcessProbe + Send + Sync>,
    tune: impl FnOnce(&mut Config),
) -> Result<Arc<Server>, OpenRefusal> {
    let mut config = server_config(cfg, boot_id, placement)?;
    tune(&mut config);
    std::fs::create_dir_all(cfg.workspace()).map_err(|e| OpenRefusal(format!("workspace: {e}")))?;
    std::fs::create_dir_all(cfg.state_dir.join("scratch"))
        .map_err(|e| OpenRefusal(format!("scratch: {e}")))?;
    Server::open(config, launcher, probe).map_err(|e| OpenRefusal(format!("open: {e}")))
}

/// Open the wire server on this host: the observed launcher, the delegated cgroup, the Linux probe.
/// Returns the server and a line per launcher shortfall the operator must know about.
pub fn open_on_host(cfg: &OperatorConfig) -> Result<(Arc<Server>, Vec<String>), OpenRefusal> {
    // SAFETY: getuid cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return refuse("the wire server never runs as host root");
    }
    let placement = placement_for(cfg)?;
    let boot = crate::launcher::barrier::host_boot_id()
        .map_err(|e| OpenRefusal(format!("boot id: {e}")))?;
    let launcher = launcher_for(cfg);
    let mut notes = Vec::new();
    match launcher.features() {
        Err(why) => notes.push(format!(
            "launcher: {why}: every job is refused until the launcher is installed"
        )),
        Ok(_) => {
            let missing = launcher.missing_features();
            if !missing.is_empty() {
                notes.push(format!(
                    "launcher {} does not list {missing:?}: a job that needs an image root, a \
                     volume or a relay is refused as unsupported until it is reinstalled from this \
                     commit (scripts/fastenv-host-grant.sh)",
                    launcher.launcher.display()
                ));
            }
        }
    }
    let probe = Box::new(crate::recovery::LinuxProbe::new(
        Path::new("/sys/fs/cgroup"),
        &placement.reported,
    ));
    let server = open_server(cfg, &boot, &placement, Arc::new(launcher), probe)?;
    Ok((server, notes))
}

/// The domain watchdog's directory for the server `cfg` opens: `<state_dir>/state/watchdog`, the one the
/// server's `Config::dir` enrolls deadlines under. The server and its watchdog agree on it only through
/// this function.
pub fn watchdog_dir(cfg: &OperatorConfig) -> PathBuf {
    cfg.state_dir.join("state").join(crate::watchdog::DIR)
}

/// Take the domain of the server `fastenv serve --wire-config` opens, as its one watchdog, on this host:
/// the same state directory, the same delegated cgroup root (`fastenv-wire`) and the same uid. Refused
/// as host root, on a host with no delegation, and while another watchdog holds the domain. The caller
/// runs it (`Supervisor::run`); `fastenv watchdog` is that caller.
pub fn open_watchdog_on_host(
    cfg: &OperatorConfig,
) -> Result<crate::watchdog::Supervisor, OpenRefusal> {
    // SAFETY: getuid cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return refuse("the domain watchdog never runs as host root: it runs as the daemon's uid");
    }
    cfg.check()?;
    let placement = placement_for(cfg)?;
    let boot = crate::launcher::barrier::host_boot_id()
        .map_err(|e| OpenRefusal(format!("boot id: {e}")))?;
    let probe = Box::new(crate::recovery::LinuxProbe::new(
        Path::new("/sys/fs/cgroup"),
        &placement.reported,
    ));
    crate::watchdog::Supervisor::open(
        &watchdog_dir(cfg),
        &boot,
        probe,
        Arc::new(crate::journal::SystemClock),
        crate::watchdog::Settings::default(),
    )
    .map_err(|e| OpenRefusal(format!("watchdog: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cgroup_root_is_one_plain_name() {
        for good in ["fastenv-wire", "t_1-ab"] {
            assert!(valid_cgroup_root(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "../x", "/x", "a.b", "a b"] {
            assert!(valid_cgroup_root(bad).is_err(), "{bad}");
        }
        let mut cfg = OperatorConfig::parse(&base()).unwrap();
        assert_eq!(cfg.cgroup_root, None);
        cfg.cgroup_root = Some("../x".into());
        assert!(cfg.check().is_err());
    }

    #[test]
    fn the_watchdog_directory_is_the_one_the_server_enrolls_under() {
        let cfg = OperatorConfig::parse(&base()).unwrap();
        let placement = CgroupPlacement {
            root: PathBuf::from("/sys/fs/cgroup/x"),
            reported: "/x".into(),
        };
        let c = server_config(&cfg, "boot", &placement).unwrap();
        assert_eq!(watchdog_dir(&cfg), c.dir.join(crate::watchdog::DIR));
    }

    fn base() -> String {
        r#"{"state_dir":"/var/lib/fastenv"}"#.to_owned()
    }

    #[test]
    fn operator_config_takes_an_absolute_profile_evidence_path() {
        let c = OperatorConfig::parse(
            r#"{"state_dir":"/s","profile_evidence":"/opt/fpe/fastenv-native-native-service.native.json"}"#,
        )
        .unwrap();
        assert_eq!(
            c.profile_evidence,
            Some(PathBuf::from(
                "/opt/fpe/fastenv-native-native-service.native.json"
            ))
        );
        let e = OperatorConfig::parse(r#"{"state_dir":"/s","profile_evidence":"run.json"}"#)
            .unwrap_err();
        assert!(e.0.contains("profile_evidence"), "{e}");
        assert!(OperatorConfig::parse(&base())
            .unwrap()
            .profile_evidence
            .is_none());
    }

    #[test]
    fn server_config_without_profile_evidence_advertises_only_native_worker() {
        let c = OperatorConfig::parse(&base()).unwrap();
        let p = CgroupPlacement {
            root: "/cg".into(),
            reported: "/r".into(),
        };
        let s = server_config(&c, "boot", &p).unwrap();
        assert_eq!(s.profiles, vec!["native-worker".to_owned()]);
    }

    /// A run of `profile` built from the journal fixture under a synthetic `Native` subject, with a
    /// receipt naming `launcher`: the kind of hand-built record the gate exists to refuse.
    fn hand_built_run(profile: &str, launcher: &Path) -> crate::conformance::native::NativeRun {
        use crate::conformance::native::{GrantEvidence, NativeRun, PROVIDER};
        use crate::conformance::{
            fixture::JournalFixture, run_profile, EvidenceTier, HostInfo, ProviderKind, Report,
            Subject,
        };
        let r = run_profile(&JournalFixture::new(), profile);
        let subject = Subject {
            provider: PROVIDER.to_owned(),
            kind: ProviderKind::Native,
            tier_label: "grant".to_owned(),
            evidence: EvidenceTier::Grant,
            backend_version: 1,
            protected: false,
            host: HostInfo::observe(),
        };
        NativeRun {
            report: Report::assemble(profile, subject, r.capabilities, r.results, r.method),
            evidence: GrantEvidence {
                launcher: launcher.to_path_buf(),
                launcher_sha256: format!("sha256:{}", "0".repeat(64)),
                features: vec!["barrier".into(), "relay".into(), "pinned-root".into()],
                probe: "ok".into(),
                boot_id: "forged".into(),
                kernel: String::new(),
                uid: 0,
            },
        }
    }

    #[test]
    fn server_config_refuses_profile_evidence_that_fails_the_gate_by_name() {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("fe-serve-fpe-")
            .tempdir_in(&base)
            .unwrap();
        let launcher = PathBuf::from(crate::grant::GRANT_PATH);
        let write = |name: &str, run: &crate::conformance::native::NativeRun| {
            let f = tmp.path().join(name);
            std::fs::write(&f, serde_json::to_string(run).unwrap()).unwrap();
            f
        };
        let cases = [
            (tmp.path().join("absent.native.json"), None, "unreadable"),
            (
                write(
                    "forged.native.json",
                    &hand_built_run("native-service", &launcher),
                ),
                Some("native-service"),
                "receipt",
            ),
            (
                write(
                    "other.native.json",
                    &hand_built_run("native-agent-proxy", &launcher),
                ),
                Some("native-agent-proxy"),
                "not-provable",
            ),
            (
                write(
                    "elsewhere.native.json",
                    &hand_built_run("native-service", Path::new("/bin/true")),
                ),
                Some("native-service"),
                "launcher-differs",
            ),
        ];
        let p = CgroupPlacement {
            root: "/cg".into(),
            reported: "/r".into(),
        };
        for (path, profile, cause) in cases {
            let c = OperatorConfig::parse(
                &serde_json::json!({
                    "state_dir": "/s",
                    "launcher": launcher,
                    "profile_evidence": path,
                })
                .to_string(),
            )
            .unwrap();
            let e = match server_config(&c, "boot", &p) {
                Ok(s) => panic!("{cause}: the server opened advertising {:?}", s.profiles),
                Err(e) => e.0,
            };
            assert!(e.starts_with("profile-evidence:"), "{cause}: {e}");
            assert!(e.contains(&format!("({cause})")), "{cause}: {e}");
            assert!(e.contains(&path.display().to_string()), "{cause}: {e}");
            if let Some(profile) = profile {
                assert!(e.contains(profile), "{cause}: {e}");
            }
        }
        // The shared check says the same thing the server does.
        let e =
            proven_profile_evidence(&tmp.path().join("absent.native.json"), &launcher).unwrap_err();
        assert!(e.0.starts_with("profile-evidence:") && e.0.contains("(unreadable)"));
    }

    #[test]
    fn a_config_with_no_integration_section_wires_none() {
        let c = OperatorConfig::parse(&base()).unwrap();
        assert!(c.images.is_none() && c.volumes.is_none());
        let p = CgroupPlacement {
            root: "/cg".into(),
            reported: "/r".into(),
        };
        let s = server_config(&c, "boot", &p).unwrap();
        assert!(s.images.is_none() && s.volumes.is_none());
    }

    #[test]
    fn a_capture_section_wires_the_log_capture_and_none_keeps_it_off() {
        let none = OperatorConfig::parse(&base()).unwrap();
        let p = CgroupPlacement {
            root: "/cg".into(),
            reported: "/r".into(),
        };
        assert!(server_config(&none, "boot", &p).unwrap().capture.is_none());
        let some = OperatorConfig::parse(
            r#"{"state_dir":"/s","capture":{"spool_dir":"/spool","max_raw_bytes":4096}}"#,
        )
        .unwrap();
        let c = server_config(&some, "boot", &p).unwrap().capture.unwrap();
        assert_eq!(c.settings.max_raw_bytes, 4096);
        assert_eq!(c.settings.max_public_bytes, 4096 + 64 * 1024);
        assert_eq!(c.spool_dir, Some("/spool".into()));
        assert_eq!(
            c.settings.ended_retention_secs,
            crate::log_pipeline::DEFAULT_ENDED_RETENTION_SECS
        );
        let kept = OperatorConfig::parse(
            r#"{"state_dir":"/s","capture":{"max_raw_bytes":4096,"ended_retention_secs":3600}}"#,
        )
        .unwrap();
        let c = server_config(&kept, "boot", &p).unwrap().capture.unwrap();
        assert_eq!(c.settings.ended_retention_secs, 3600);
        for bad in [
            r#"{"state_dir":"/s","capture":{"max_raw_bytes":0}}"#,
            r#"{"state_dir":"/s","capture":{"max_raw_bytes":1,"ended_retention_secs":0}}"#,
            r#"{"state_dir":"/s","capture":{"spool_dir":"rel","max_raw_bytes":1}}"#,
            r#"{"state_dir":"/s","capture":{}}"#,
            r#"{"state_dir":"/s","capture":{"max_raw_bytes":1,"max_bytes":2}}"#,
        ] {
            let e = OperatorConfig::parse(bad).and_then(|c| c.check());
            assert!(e.is_err(), "{bad} was accepted");
        }
    }

    fn ccsd(extra: &str) -> String {
        format!(
            r#"{{"state_dir":"/s","ccsd":{{"issuer_id":"{}","key_epoch":3,"audience":"a","domain":"d",
                "public_key":"04{}","policy_epoch":1,"prepare_ttl_ms":1000,"watchers":["ccsd-watcher"]{extra}}}}}"#,
            "07".repeat(16),
            "11".repeat(64)
        )
    }

    #[test]
    fn a_ccsd_section_enrolls_the_receipt_issuer_and_names_the_operator_socket() {
        let c = OperatorConfig::parse(&ccsd("")).unwrap();
        let cc = c.ccsd.as_ref().unwrap();
        let a = cc.activation().unwrap();
        assert_eq!(a.enrollment.issuer_id, [7; 16]);
        assert_eq!(a.enrollment.public_key[0], 4);
        assert_eq!(cc.watchers(), ["ccsd-watcher".to_owned()].into());
        assert_eq!(
            operator_socket(&c),
            PathBuf::from("/s/operator/operator.sock")
        );
        // Absent, no receipt issuer is enrolled.
        assert!(OperatorConfig::parse(&base()).unwrap().ccsd.is_none());
    }

    #[test]
    fn a_controllers_record_binds_the_operator_socket_and_names_each_grant() {
        let c = OperatorConfig::parse(
            r#"{"state_dir":"/s","controllers":{"platform-worker":{"ops":["exec","status"],"deployments":["d"]}}}"#,
        )
        .unwrap();
        assert!(c.ccsd.is_none() && c.serves_operator_socket());
        let g = &c.controller_grants()["platform-worker"];
        assert_eq!(g.ops.len(), 2);
        assert!(g.tiers.is_empty() && g.services.is_empty());
        // No record and no ccsd: no operator socket.
        assert!(!OperatorConfig::parse(&base())
            .unwrap()
            .serves_operator_socket());
    }

    #[test]
    fn a_bad_controllers_record_is_refused_by_field() {
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","controllers":{"two words":{"ops":["exec"]}}}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("controllers"), "{e}");
        let e = OperatorConfig::parse(r#"{"state_dir":"/s","controllers":{"w":{"ops":[]}}}"#)
            .unwrap_err();
        assert!(e.0.contains("controllers.w"), "{e}");
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","controllers":{"w":{"ops":["exec"],"tiers":["trusted"]}}}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("tiers"), "{e}");
        let mut both = ccsd("");
        both.pop();
        both.push_str(r#","controllers":{"ccsd-watcher":{"ops":["exec"]}}}"#);
        let e = OperatorConfig::parse(&both).unwrap_err();
        assert!(e.0.contains("both ccsd.watchers and controllers"), "{e}");
    }

    #[test]
    fn a_controllers_tiers_field_admits_only_grant() {
        let with = |tiers: &str| {
            OperatorConfig::parse(&format!(
                r#"{{"state_dir":"/s","controllers":{{"deployer":{{"ops":["create"],"tiers":{tiers}}}}}}}"#
            ))
        };
        for bad in [
            r#"["trusted"]"#,
            r#"["grant","trusted"]"#,
            r#"["root"]"#,
            r#"[""]"#,
        ] {
            let e = with(bad).unwrap_err();
            assert!(e.0.contains("controllers.deployer.tiers"), "{bad}: {e}");
        }
        let c = with(r#"["grant"]"#).unwrap();
        let g = &c.controller_grants()["deployer"];
        assert_eq!(
            g.tiers,
            std::collections::BTreeSet::from(["grant".to_owned()])
        );
        // Left out, the token holds no tier, as before.
        let c = with("[]").unwrap();
        assert!(c.controller_grants()["deployer"].tiers.is_empty());
    }

    #[test]
    fn a_bad_ccsd_section_is_refused_by_field() {
        let short = ccsd("").replace(&"07".repeat(16), "07");
        assert!(OperatorConfig::parse(&short)
            .unwrap_err()
            .0
            .contains("ccsd.issuer_id"));
        let compressed = ccsd("").replace("\"04", "\"02");
        assert!(OperatorConfig::parse(&compressed)
            .unwrap_err()
            .0
            .contains("ccsd.public_key"));
        let bad_watcher = ccsd("").replace("ccsd-watcher", "two words");
        assert!(OperatorConfig::parse(&bad_watcher)
            .unwrap_err()
            .0
            .contains("ccsd.watchers"));
        let unknown = ccsd(r#","uid":0"#);
        assert!(OperatorConfig::parse(&unknown).is_err());
    }

    #[test]
    fn a_typo_or_a_relative_path_is_refused_by_name() {
        let e = OperatorConfig::parse(r#"{"state_dir":"/s","imagez":{}}"#).unwrap_err();
        assert!(e.0.contains("imagez"), "{e}");
        let e = OperatorConfig::parse(r#"{"state_dir":"s"}"#).unwrap_err();
        assert!(e.0.contains("state_dir"), "{e}");
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","host_binds":[{"source":"/usr","target":"/"}]}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("host_binds.target"), "{e}");
    }

    #[test]
    fn a_host_bind_cannot_ask_for_write_access() {
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","host_binds":[{"source":"/usr","target":"/usr","read_only":false}]}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("read_only"), "{e}");
        let c = OperatorConfig::parse(
            r#"{"state_dir":"/s","host_binds":[{"source":"/usr","target":"/usr"}]}"#,
        )
        .unwrap();
        let h = launcher_for(&c);
        assert!(h.host_binds.iter().all(|b| b.read_only));
    }

    #[test]
    fn images_take_exactly_one_of_the_node_registry_and_the_descriptor_socket() {
        let with = |source: &str| {
            OperatorConfig::parse(&format!(
                r#"{{"state_dir":"/s","images":{{"cache_dir":"/c",{source}"policy_revision":1,
                    "principals":{{"p":["a/b"]}},"max_bytes":1,"max_files":1,"max_secs":1}}}}"#
            ))
        };
        let node = with(r#""node_registry":"http://127.0.0.1:5005","#).unwrap();
        let images = node.images.unwrap();
        assert_eq!(
            images.node_registry.as_deref(),
            Some("http://127.0.0.1:5005")
        );
        assert!(images.registry_socket.is_none());
        assert!(with(r#""registry_socket":"/r","#).is_ok());
        for bad in [
            "",
            r#""registry_socket":"/r","node_registry":"http://127.0.0.1:5005","#,
        ] {
            let e = with(bad).unwrap_err();
            assert!(e.0.contains("exactly one of node_registry"), "{e}");
        }
        let e = with(r#""node_registry":"http://registry.example","#).unwrap_err();
        assert!(e.0.contains("images.node_registry"), "{e}");
        let e = with(r#""registry_socket":"r","#).unwrap_err();
        assert!(e.0.contains("images.registry_socket"), "{e}");
    }

    #[test]
    fn images_need_a_registry_a_principal_with_a_repository_and_bounds() {
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","images":{"cache_dir":"/c","registry_socket":"/r","policy_revision":1,
                "principals":{"p":[]},"max_bytes":1,"max_files":1,"max_secs":1}}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("no repository"), "{e}");
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","images":{"cache_dir":"/c","registry_socket":"/r","policy_revision":1,
                "principals":{"p":["a/b"]},"max_bytes":0,"max_files":1,"max_secs":1}}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("above zero"), "{e}");
    }

    /// A relay table whose health endpoint scopes no path loads, and the
    /// server the operator's config opens reports that endpoint with an empty
    /// path list: it serves a `tcp` readiness probe only
    /// (`fastenv-daemon-tcp-probe-is-tcp`).
    #[test]
    fn a_relay_table_with_a_health_endpoint_and_no_path_loads_and_is_served() {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("fe-serve-tcp-")
            .tempdir_in(&base)
            .unwrap();
        let state = tmp.path().join("state");
        let c = OperatorConfig::parse(
            &serde_json::json!({ "state_dir": state.display().to_string() }).to_string(),
        )
        .unwrap();
        let host = crate::wire_server::fixture::Host::new(&tmp.path().join("host")).unwrap();
        let p = CgroupPlacement {
            root: host.cgroup_root().to_path_buf(),
            reported: host.reported_root(),
        };
        let table = r#"[{
            "name": "db-health",
            "class": "health",
            "protocol": "tcp",
            "to": { "kind": "job_port", "port": 15433 },
            "slots": 2,
            "max_buffer_bytes": 4096,
            "health_paths": []
        }]"#;
        let boot = crate::launcher::barrier::host_boot_id().unwrap();
        let mut s = server_config(&c, &boot, &p).unwrap();
        s.relay = Some(Arc::new(
            crate::relay::Declarations::from_json(table).expect("an empty path list loads"),
        ));
        let job = tmp.path().join("job");
        std::fs::create_dir_all(&job).unwrap();
        let launcher = Arc::new(crate::launcher::barrier::conformance::PlainHold {
            dir: job,
            defeat: None,
        });
        let server = Server::open(s, launcher, Box::new(host.probe())).expect("open");
        assert_eq!(
            server.capabilities().health_endpoints,
            vec![crate::relay::HealthEndpoint {
                name: "db-health".to_owned(),
                port: 15433,
                paths: vec![],
            }]
        );
        // What a deploy client's preflight reads (`Capabilities::admit_relay_grant`).
        assert_eq!(
            server.capabilities().job_endpoints,
            vec![crate::relay::JobEndpoint {
                name: "db-health".to_owned(),
                role: crate::relay::JobRole::Health,
                port: 15433,
            }]
        );
    }

    #[test]
    fn a_relay_table_is_loaded_whole_and_a_bad_one_is_refused_by_name() {
        let c = OperatorConfig::parse(
            r#"{"state_dir":"/s","relay":[
                {"name":"db","class":"database","listen_port":15433,
                 "to":{"kind":"addr","addr":"127.0.0.1","port":6000},"slots":4,"max_buffer_bytes":65536},
                {"name":"hc","class":"health","to":{"kind":"job_port","port":8080},"slots":4,
                 "max_buffer_bytes":65536,"health_paths":["/healthz"]}]}"#,
        )
        .unwrap();
        let p = CgroupPlacement {
            root: "/cg".into(),
            reported: "/r".into(),
        };
        let s = server_config(&c, "boot", &p).unwrap();
        let table = s.relay.expect("the relay table is wired");
        assert_eq!(table.egress_names(), vec!["db".to_owned()]);
        assert_eq!(table.health().len(), 1);
        // A health endpoint with a listener is refused at parse, before anything opens.
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","relay":[{"name":"hc","class":"health","listen_port":9,
                "to":{"kind":"job_port","port":8080},"slots":4,"max_buffer_bytes":65536,
                "health_paths":["/healthz"]}]}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("relay"), "{e}");
        assert!(e.0.contains(crate::relay::CLASS_FLOW_MISMATCH), "{e}");
        // An unknown field in an entry is refused too, so a typo never drops a bound.
        let e = OperatorConfig::parse(
            r#"{"state_dir":"/s","relay":[{"name":"db","class":"database","listen_port":15433,
                "to":{"kind":"addr","addr":"127.0.0.1","port":6000},"slots":4,"max_buffer_bytes":65536,
                "max_bufer_bytes":1}]}"#,
        )
        .unwrap_err();
        assert!(e.0.contains("max_bufer_bytes"), "{e}");
        // With no relay section the server carries no endpoint.
        let none = server_config(&OperatorConfig::parse(&base()).unwrap(), "boot", &p).unwrap();
        assert!(none.relay.is_none());
    }
}
