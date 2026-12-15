//! The serde shapes of `.forgectl.yaml` and `~/.config/forgectl/config.yaml`:
//! the project file's sections (CI, sparse, sandbox) and the global file's
//! (flowd, node, credentials, cluster, logs).
//!
//! Split out of `crate::config` (which re-exports every public item here)
//! purely to stay under this workspace's per-file navigation ceiling
//! (`tests/source_layout.rs`) — a pure move, no behaviour changed.

use crate::config::CONFIG_FORMAT_VERSION;

use serde::{Deserialize, Serialize};

// --- The project file ---

/// `.forgectl.yaml`: what the project is, committed for every clone to read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// This file's own format, not the protocol's. Absent means the current
    /// version: unlike a plan file, this format has no ancestor to upgrade
    /// from, and a hand-written file should not have to declare one.
    #[serde(default = "current_config_version")]
    pub format_version: u32,
    /// The protocol a node must speak to sync with this repo (§8), compared
    /// against a peer's own declaration by `crate::protocol` — see that
    /// module for what "compatible" means (a range, not exact equality) and
    /// how a peer's value is learned.
    #[serde(default = "one")]
    pub forge_protocol_version: u32,
    /// Trunk branch. Empty means unset, and the built-in default is `main`.
    #[serde(default)]
    pub trunk: String,
    /// Where the plan store is. Empty means "derive it" — the existing sibling
    /// rule. A relative path resolves against this file's directory, so the
    /// derived default is spelled `../<name>.plan`, and that one key covers
    /// both the location and the name §4 asks for.
    #[serde(default)]
    pub plan_path: String,
    /// The node whose trunk ref is canonical (§5), as a node id or its label.
    /// Empty means nobody has been elected, which is what single-master looks
    /// like.
    #[serde(default)]
    pub arbiter: String,
    /// Bootstrap seeds — enough to find the fleet from a fresh clone. Not an
    /// authoritative roster and not a grant of trust: the roster is
    /// `peers/<id>.yaml` in the plan repo, and a URL whose key is not in it is
    /// refused like an unknown `known_hosts` entry (§7).
    #[serde(default)]
    pub peers: Vec<String>,
    /// The tag globs `forgectl backup` pushes with trunk, such as `v*` or
    /// `melt/v*`. Empty, the default, pushes no tags. A plan group names no
    /// tag: each repo names and cuts its own releases
    /// (`forgectl-groups-are-not-releases`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub release_tag_patterns: Vec<String>,
    #[serde(default)]
    pub ci: CiSection,
    #[serde(default)]
    pub sandbox: SandboxSection,
    #[serde(default, skip_serializing_if = "SparseSection::is_empty")]
    pub sparse: SparseSection,
}

/// Which paths every sparse worktree keeps besides its group's own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SparseSection {
    /// Path globs checked out in every sparse `ensure-worktree`, in addition
    /// to the feature's group paths. Cargo needs every workspace member
    /// manifest present, so a shared monorepo workspace lists the root
    /// manifest, lockfile and the dependents' manifests here.
    #[serde(default)]
    pub shared: Vec<String>,
}

impl SparseSection {
    fn is_empty(&self) -> bool {
        self.shared.is_empty()
    }
}

/// Hand-written rather than derived, because a derived `Default` would give
/// `format_version: 0` — and this value is what [`update_project`] starts from
/// when it creates the file, so a zero there would write a file that claims to
/// predate the only format there is.
impl Default for ProjectConfig {
    fn default() -> Self {
        ProjectConfig {
            format_version: CONFIG_FORMAT_VERSION,
            forge_protocol_version: crate::protocol::PROTOCOL_VERSION,
            trunk: String::new(),
            plan_path: String::new(),
            arbiter: String::new(),
            peers: Vec::new(),
            release_tag_patterns: Vec::new(),
            ci: CiSection::default(),
            sandbox: SandboxSection::default(),
            sparse: SparseSection::default(),
        }
    }
}

/// How this project's CI runs: one command, or named steps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CiSection {
    /// The one-step special case, and the only form anything runs today.
    #[serde(default)]
    pub command: String,
    /// A CI command per plan group (`path-scoped-ci`). `run-ci` runs the
    /// commands of the groups a diff touches, plus their dependents; `command`
    /// stays the default for a diff no group owns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::ci_queue::CiGroupCommand>,
    /// Lighter commands gated on the whole diff (`ci-docs-only-profile`,
    /// [`crate::ci_profile`]). Absent means `command` runs for every change,
    /// exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<crate::ci_profile::CiProfile>,
    /// The `ci.command` twin of [`CiStep::capabilities`].
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// CI isolation backends, in order (`flowd-ci-sandbox-without-docker`,
    /// [`crate::ci_backend`]). The first entry, or [`CiSection::require`],
    /// is the one backend for every run; no later entry is a fallback.
    /// Declaring this or `require` also refuses `nested_containers` and
    /// privileged `docker_args` at load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox: Vec<String>,
    /// Pins the backend from [`CiSection::sandbox`]. Empty means its first.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub require: String,
    /// The `ci.command` twin of [`CiStep::cache`]. See `crate::cache`.
    #[serde(default)]
    pub cache: Vec<crate::cache::CacheMount>,
    /// Networked fetches verified before a network-less job
    /// (`flowd-ci-prefetch-step`, [`crate::ci_prefetch`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefetch: Vec<crate::ci_prefetch::PrefetchEntry>,
    /// The gate flow file: a repository-relative path, such as
    /// `.forgectl/gate.yaml`. Its `run:` steps are the gate's only step
    /// list (`flowd-gate-steps-from-pinned-flow-file`). A node with a flowd v2
    /// listener lets flowd read the file from the trunk object and check it
    /// against the digest an operator pinned. A node with no v2 listener
    /// runs the same steps from the commit under test through
    /// `forge_flow::gate`, the parser flowd uses, so both paths give the
    /// same ordered ids and commands.
    ///
    /// Empty means unset. The inline list of steps this key once held is
    /// refused (`deserialize_workflow_ref`): it was a second copy of the
    /// step list.
    #[serde(
        default,
        deserialize_with = "deserialize_workflow_ref",
        skip_serializing_if = "String::is_empty"
    )]
    pub workflow: String,
    /// Which step names must be green before a merge. Every name here must
    /// either name a declared `ci.workflow` step, or be the literal `"ci"`
    /// while `ci.command` is set — `"ci"` (`forge_core::plan::results::WORKFLOW_NAME`)
    /// is the one step name a plain `ci.command` run ever writes a result
    /// for, so it is the one name satisfiable without a workflow at all.
    #[serde(default)]
    pub required_checks: Vec<String>,
    /// The image `run-ci`/`ci-exec` confine this project's CI command in — a
    /// local image, a remote reference, or `dockerfile:<path>` naming a
    /// Dockerfile for the harness to build (`forge_sandbox::resolve_image`).
    /// Empty means "use `sandbox.image`" — see
    /// [`Config::effective_ci_image`] — which is what makes the common case
    /// (the agent and the gate share one toolchain) need no separate key at
    /// all. Set this only when CI genuinely needs a different image than the
    /// agent does.
    #[serde(default)]
    pub image: String,
    /// `forgectl-ci-image-named-build-contexts`: extra named build contexts a
    /// `dockerfile:` image copies from (`COPY --from=<name> ...`). Names
    /// only: the node maps each name to a host directory in its global
    /// `build_contexts`. A name the node does not grant refuses the build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_contexts: Vec<String>,
    /// Environment variable **names** forwarded from the host into the CI
    /// container — the CI-side twin of [`crate::SandboxConfig`]'s `env`.
    /// Names only, never values, for the same reason: `docker run -e NAME`
    /// reads the host's value at run time, so a secret named here is never
    /// written into this committed file.
    #[serde(default)]
    pub env: Vec<String>,
    /// Extra `docker run` flags for the CI container, inserted before the
    /// image — the CI-side twin of [`crate::SandboxConfig`]'s `docker_args`.
    /// This is the escape hatch a cache mount needs
    /// (`docs/technical/universal-isolation.md`, "What it costs, stated up
    /// front": a cache mount is not optional ergonomics, it is what keeps a
    /// containerised `cargo test`/`npm test` fast enough to stay the path
    /// people actually use) — e.g. a `-v <host cache dir>:<container path>`
    /// naming wherever the image's toolchain looks for its cache.
    /// A flag named here suppresses the default this crate would otherwise
    /// supply for it, the same rule the agent sandbox's `docker_args` follows.
    #[serde(default)]
    pub docker_args: Vec<String>,
    /// `rustc-cache-provided-by-forgectl`: mount the forge-rustc-cache installed
    /// next to forgectl into the CI container (`forge_ci::rustc_cache`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rustc_cache: bool,
    /// `ci-node-oci-registry`: the node registry images this project's CI
    /// needs, by the names the node's `oci_registry.images` gives them
    /// (`docs/technical/ci-node-oci-registry.md`). It cannot add an image the
    /// node lacks; a missing one refuses the run by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oci_registry: Option<CiOciRegistry>,
    /// Whether `check_merge_ready` blocks a feature whose test-execution
    /// evidence is unknown (`ci_tests_collected == 0`) — see
    /// [`crate::Config::ci_require_test_evidence`].
    ///
    /// Default `false`, which is load-bearing: nothing populates the counts
    /// unless the `ci_command` writes the `FORGECTL_CI_REPORT` file
    /// (`forge_ci::run_ci_script_in`), so 0 collected is what every feature
    /// reports until an operator opts a project's CI command into the
    /// contract. A blocking default would block every feature on the first
    /// run.
    #[serde(default)]
    pub require_test_evidence: bool,
    /// Per-check evidence carry-forward (`ci-per-check-evidence-carry-forward`,
    /// [`crate::evidence_reuse`]). forgectl reads it from trunk only. Absent
    /// is `off`; `enforce` acts as `shadow` in this build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_reuse: Option<crate::evidence_reuse::EvidenceReuseSection>,
    /// Fixed slot count overriding derived capacity. `None` means derived from
    /// host capacity and pessimistic defaults — the same derivation
    /// `peer-status` announces, so the fleet and the host never disagree on
    /// how full this node is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    /// Headroom fractions reserved for the operator (0.0-0.9). `None` means the
    /// built-in non-zero default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_headroom: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_headroom: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_headroom: Option<f64>,
    /// `ci-build-footprint-budget`: the most the persistent CI caches of this
    /// project may hold (compile store, registry, git, legacy partitions).
    /// `None` means [`crate::cache_budget::DEFAULT_BUDGET_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_budget_bytes: Option<u64>,
    /// The free space CI refuses to dip below on the state directory's disk,
    /// after evicting what it may. `None` means
    /// [`crate::cache_budget::DEFAULT_MIN_FREE_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_bytes: Option<u64>,
    /// `ci-cache-target-sweep`: a build unit inside a cargo target is swept,
    /// before a run is refused over budget, once it is unused for this many
    /// days. `None` means [`crate::target_sweep::DEFAULT_IDLE_DAYS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_sweep_idle_days: Option<u64>,
    /// ... and used by none of this many most recent runs. `None` means
    /// [`crate::target_sweep::DEFAULT_KEEP_RUNS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_sweep_keep_runs: Option<usize>,
    /// Pessimistic defaults for a step with no cost history — used both for
    /// local admission (`ci capacity`) and for the fleet's `peer-status`
    /// snapshot, so a second node's placement decision matches what the
    /// receiving node would have said locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pessimistic_cpu_millicores: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pessimistic_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pessimistic_disk_bytes: Option<u64>,
    /// `forgectl-ci-memory-limit-binary-units-and-working-set-flag`: which
    /// memory figure the `memory=HIGH` flag compares with the limit. Absent is
    /// `docker_stats`, the figure the flag has always used. An unknown value
    /// is refused when the file is read.
    #[serde(default, skip_serializing_if = "MemoryFlagBasis::is_default")]
    pub memory_flag_basis: MemoryFlagBasis,
}

/// The memory figure CI's `memory=HIGH` flag is defined on (`ci.memory_flag_basis`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryFlagBasis {
    /// The `docker stats` peak: usage minus inactive file. It counts active
    /// page cache, which the kernel can reclaim.
    #[default]
    DockerStats,
    /// The working-set peak: `anon` plus `shmem` from the cgroup's `memory.stat`.
    WorkingSet,
}

impl MemoryFlagBasis {
    /// The value as `.forgectl.yaml` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryFlagBasis::DockerStats => "docker_stats",
            MemoryFlagBasis::WorkingSet => "working_set",
        }
    }

    fn is_default(&self) -> bool {
        *self == MemoryFlagBasis::default()
    }
}

/// `ci.workflow` is a path to the gate flow file. An empty list is the
/// unset value an older file wrote, and still reads as unset. A non-empty
/// inline list is refused with the form to use instead.
fn deserialize_workflow_ref<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Form {
        Path(String),
        Inline(Vec<serde::de::IgnoredAny>),
    }
    match Form::deserialize(deserializer)? {
        Form::Path(path) => Ok(path),
        Form::Inline(steps) if steps.is_empty() => Ok(String::new()),
        Form::Inline(_) => Err(serde::de::Error::custom(
            "'ci.workflow' is a path to a flow file now, such as `workflow: .forgectl/gate.yaml`, \
             not an inline list of steps: the flow file's `run:` steps are the gate's only step \
             list. Move the steps into the file and name it here",
        )),
    }
}

/// One named CI step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CiStep {
    pub name: String,
    pub run: String,
    /// Container capabilities this step requests beyond the default confined
    /// sandbox — e.g. `network`. A *request*, never a grant: see
    /// `crate::capability_names`'s module doc. `ci.workflow` is committed,
    /// untrusted-author content, the same as everything else in this section,
    /// so a request here only takes effect against a matching
    /// `GlobalConfig::capability_grants` entry on the node that runs it.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Secrets this step requests be delivered into its container
    /// (`flowd-secrets`) — same field, same meaning, as
    /// [`crate::FlowStep::secrets`]: a request, checked against flowd's own
    /// `secret_grants` as part of the same all-or-nothing set
    /// `capabilities` is checked in, never against anything in this
    /// committed file.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Caches this step wants restored/saved — never a capability request;
    /// see `crate::cache` for why it is a separate mechanism.
    #[serde(default)]
    pub cache: Vec<crate::cache::CacheMount>,
}

/// The sandbox image, and only the image.
///
/// Deliberately not [`crate::SandboxConfig`]: that one is node-local state in
/// `local.json`, carrying docker arguments and credential names for this host.
/// This is the single key a configuration layer has an opinion about, and it
/// has the same shape in both files so that `sandbox` can be valid in both
/// without the two meaning different things.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SandboxSection {
    #[serde(default)]
    pub image: String,
}

// --- The global file ---

/// `~/.config/forgectl/config.yaml`: what this operator and this node are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalConfig {
    #[serde(default = "current_config_version")]
    pub format_version: u32,
    #[serde(default)]
    pub node: NodeSection,
    /// Default agent name. The agent id is `<node-id>/<agent_name>` (§7), so
    /// this is half of an identity and the reason it cannot be project-scoped.
    #[serde(default)]
    pub agent_name: String,
    /// Where this node keeps CI logs and other bulk. Empty means the XDG state
    /// default.
    #[serde(default)]
    pub state_dir: String,
    #[serde(default)]
    pub sandbox: SandboxSection,
    #[serde(default)]
    pub credentials: CredentialsSection,
    #[serde(default)]
    pub cluster: ClusterSection,
    #[serde(default)]
    pub logs: LogsSection,
    /// Where this node's flowd listens, and everything else this operator
    /// wants forgectl to know about it. `capability_grants` used to live
    /// here (`GlobalConfig::capability_grants`, pre-`flowd-switch-run-executor`)
    /// — it is gone, not renamed: grants are flowd's own config now
    /// (`/etc/flowd/config.yaml`'s `capability_grants`,
    /// `docs/technical/daemon.md` §5.1), and `check_layer_keys`'s `unknown`
    /// path names the new location if a leftover entry is ever seen here.
    #[serde(default)]
    pub flowd: FlowdSection,
    /// `forgectl-ci-image-named-build-contexts`: the node's grant of named
    /// extra build contexts, name to host directory. A project's
    /// `ci.image_contexts` can name only these.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub build_contexts: std::collections::BTreeMap<String, String>,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        GlobalConfig {
            format_version: CONFIG_FORMAT_VERSION,
            node: NodeSection::default(),
            agent_name: String::new(),
            state_dir: String::new(),
            sandbox: SandboxSection::default(),
            credentials: CredentialsSection::default(),
            cluster: ClusterSection::default(),
            logs: LogsSection::default(),
            flowd: FlowdSection::default(),
            build_contexts: Default::default(),
        }
    }
}

/// Where this node's flowd listens — `docs/technical/daemon.md` §4: "the
/// real caller reads it from wherever this process's own config keeps it."
/// Empty `socket` means the same-user default,
/// `$XDG_RUNTIME_DIR/flowd/flowd.sock` — see [`FlowdLayout::user`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowdSection {
    #[serde(default)]
    pub socket: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub installation: String,
    #[serde(default)]
    pub trust_file: String,
    #[serde(default)]
    pub credential_file: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub tls_domain: String,
    /// Unix seconds the v1 migration period ends; 0 is unset.
    #[serde(default)]
    pub v1_migration_expires_at: u64,
    /// `refuse` or `allow` (default): whether v1 needs an unexpired expiry.
    #[serde(default)]
    pub v1_downgrade: String,
}

/// This node's identity on disk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeSection {
    /// Path to this node's private key. Empty means the default, `node.key`
    /// beside the config file.
    ///
    /// The node *id* is this key's fingerprint (§7) and is deliberately not a
    /// configuration key at all: an id somebody can write down is an id
    /// somebody can claim.
    #[serde(default)]
    pub key_path: String,
    /// Human alias for this node — `vm-b`. An alias, never the id.
    #[serde(default)]
    pub label: String,
    /// Capability labels this node announces via `peer-status`
    /// (`forge_core::protocol::announce_labels`), matched against a flow
    /// step's `runs-on:` (`docs/technical/statemachine-dsl-unification.md`
    /// §3). Unlike `label`, which is a display alias, these are read back by
    /// something: the scheduler's `runs-on:` match.
    ///
    /// No environment-variable layer, on purpose — see [`Env`]'s doc comment
    /// on why the other list-valued keys have none: a comma-joined list in
    /// an environment variable is an escaping convention nobody has asked
    /// for, and this key does not get to be the first exception.
    #[serde(default)]
    pub labels: Vec<String>,
}

/// Where credentials come from, as pointers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CredentialsSection {
    /// Environment variable **names** an agent's credentials arrive in. Names
    /// only, never values — the same rule and the same vocabulary as
    /// [`crate::SandboxConfig`]'s `env`. A value containing `=` is refused,
    /// because it is somebody about to commit a token.
    #[serde(default)]
    pub env: Vec<String>,
}

/// Cluster-wide admission, for unattended joins.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterSection {
    /// Name of the environment variable holding the shared admission secret
    /// (§7). The secret itself is never written to any file.
    #[serde(default)]
    pub secret_env: String,
}

/// What this node does with its CI logs.
///
/// Operator-scoped rather than project-scoped because it describes this
/// machine's disk: two nodes working the same repository can reasonably keep
/// logs for a week and for a year.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogsSection {
    /// Days to keep CI log day-partitions. `0` means keep forever, and that is
    /// the default: a retention rule that appears by itself is a retention
    /// rule that deletes the run somebody is reading.
    #[serde(default)]
    pub retention_days: u32,
    /// Partitions newer than this stay uncompressed, so `grep -r` over the log
    /// root keeps working. Days.
    #[serde(default = "default_grep_horizon_days")]
    pub grep_horizon_days: u32,
    /// Compress partitions older than the horizon. Off by default, because
    /// compression breaks the one interface that matters.
    #[serde(default)]
    pub compress_beyond_horizon: bool,
}

impl Default for LogsSection {
    fn default() -> Self {
        LogsSection {
            retention_days: 0,
            grep_horizon_days: default_grep_horizon_days(),
            compress_beyond_horizon: false,
        }
    }
}

pub(crate) fn current_config_version() -> u32 {
    CONFIG_FORMAT_VERSION
}

/// The serde default for `forge_protocol_version`: the current protocol,
/// spelled once in `crate::protocol::PROTOCOL_VERSION` rather than repeated
/// here as a bare `1`.
pub(crate) fn one() -> u32 {
    crate::protocol::PROTOCOL_VERSION
}

pub(crate) fn default_grep_horizon_days() -> u32 {
    30
}

/// `ci.oci_registry:` in `.forgectl.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiOciRegistry {
    #[serde(default)]
    pub images: Vec<String>,
}
