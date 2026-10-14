//! The two configuration layers, and the rule that decides between them.
//!
//! Configuration used to be database writes: `set-ci-command` and
//! `set-default-branch` edited fields on `Database`, which meant the answer
//! lived in the plan store and a second host reading the same code repository
//! had no way to find it. This module splits those settings into the two files
//! `docs/technical/multimaster-forge.md` §4 asks for, and neither of them is
//! the database:
//!
//! - **`.forgectl.yaml`, committed at the code repo root.** What the *project*
//!   is: trunk, CI, sandbox image, bootstrap peers, trunk arbiter, protocol
//!   version, where the plan store lives. Committed rather than local because
//!   the requirement is multi-host — a fresh clone on a new node has to find
//!   the same trunk, the same image and the same peers without being told
//!   separately.
//! - **`~/.config/forgectl/config.yaml`, per operator, never committed.** What
//!   this *node and this human* are: node key path and label, default agent
//!   name, default image, state directory, credential pointers, and the CI-log
//!   retention numbers, which are a property of this node's disk rather than
//!   of the project.
//!
//! **Secrets are never in either file.** Both hold *pointers* — the name of an
//! environment variable, never its value — which is git's own
//! `.gitmodules`-plus-credential-helper split, and the same rule
//! [`crate::SandboxConfig`]'s `env` already follows.
//!
//! ## Precedence
//!
//! CLI flag → environment → project file → global file → built-in default.
//! [`resolve`] is that rule and nothing else: it takes the four layers as
//! arguments, touches no filesystem, no process environment and no git, and
//! stamps every value with the [`Layer`] that answered so `show-ci-command`
//! can say where it got its answer and a test can assert it. [`resolve_from_process`]
//! is the impure wrapper that finds the two files and calls it.
//!
//! A key valid in only one layer is **refused** in the other, by name, rather
//! than ignored: `trunk` in the global file is a setting that silently does
//! nothing on a machine whose operator believes they set it, and the whole
//! point of committing the project file is that every node reads the same one.
//!
//! ## What is here and what is not
//!
//! Every key both files can hold is parsed, validated and exposed on
//! [`Config`], including some nothing reads yet — peers, arbiter, required
//! checks, the log-retention numbers. That silence is deliberate, not an
//! oversight: the features that consume them (peer discovery, the arbiter,
//! the CI log store) land separately, and a key invented later by whoever
//! needs it is a key spelled differently in every file that already
//! exists. `ci.workflow` no longer belongs on that list: `forge_ci::workflow`
//! (`crates/ci/src/workflow.rs`) executes `CiSection::workflow` now, one
//! `CiStep` at a time through the same `RunExecutor` seam `ci.command`
//! already goes through — sequentially, inside one held worktree/slot for
//! the whole list, a stated interim restriction rather than a second
//! scheduling mode (see that module's doc comment). What this module
//! refuses to do is *drop* an unread key —
//! an unknown key is an error, so a typo cannot quietly do nothing.
//! `forge_protocol_version` no longer belongs on that silent list:
//! `crate::protocol` is the node that compares it now.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::capability_names;
use crate::plan::yaml;

/// Version of the configuration file format, stamped into both files.
///
/// Distinct from `PLAN_FORMAT_VERSION` (the plan store's per-file format) and
/// from `SCHEMA_VERSION` (the export envelope), and distinct again from
/// `forge_protocol_version`, which is a *project's* declaration of the wire
/// protocol its nodes speak rather than a statement about this file.
pub const CONFIG_FORMAT_VERSION: u32 = 1;

/// The project file's name, at the code repo root.
pub const PROJECT_CONFIG_NAME: &str = ".forgectl.yaml";

/// The global file's path below the XDG config directory.
pub const GLOBAL_CONFIG_RELATIVE: &str = "forgectl/config.yaml";

/// How the global file is spelled in a diagnostic when its real path is not
/// known — [`GlobalConfig::parse`] has only the text.
pub(crate) const GLOBAL_CONFIG_DISPLAY: &str = "~/.config/forgectl/config.yaml";

/// The node key's name when nothing configures it: beside the config file, the
/// way ssh keeps a key beside the identity that uses it.
const DEFAULT_NODE_KEY_NAME: &str = "node.key";

pub const DEFAULT_FLOWD_ENDPOINT: &str = "https://127.0.0.1:7443";
pub const DEFAULT_FLOWD_INSTALLATION: &str = "installation-42";

// --- Layers ---

/// Which layer supplied a value.
///
/// `PlanStore` is never produced here. It exists so that `Database`'s two
/// legacy fields — the `ci_command` and `default_branch` that still live in
/// the plan store's `plan.yaml` from before this split — can report themselves
/// as the lowest layer above the built-in default, and so that
/// `show-default-branch` can say out loud that the answer came from a
/// deprecated place and how to move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Flag,
    Env,
    Project,
    Global,
    PlanStore,
    Default,
}

impl Layer {
    /// A phrase naming this layer, for a message of the form "… came from
    /// {describe}". Takes the [`Config`] so the two file layers can name the
    /// file that actually answered rather than a generic path — an
    /// `XDG_CONFIG_HOME` somewhere unusual is otherwise unfindable.
    pub fn describe(&self, config: &Config) -> String {
        match self {
            Layer::Flag => "a command-line flag".to_string(),
            Layer::Env => "the environment".to_string(),
            Layer::Project => match &config.project_file {
                Some(path) => path.display().to_string(),
                None => PROJECT_CONFIG_NAME.to_string(),
            },
            Layer::Global => match &config.global_file {
                Some(path) => path.display().to_string(),
                None => GLOBAL_CONFIG_DISPLAY.to_string(),
            },
            Layer::PlanStore => "plan.yaml in the plan store".to_string(),
            Layer::Default => "the built-in default".to_string(),
        }
    }
}

/// A resolved value and the layer it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved<T> {
    pub value: T,
    pub layer: Layer,
}

impl<T> Resolved<T> {
    fn default_of(value: T) -> Self {
        Resolved {
            value,
            layer: Layer::Default,
        }
    }

    /// Whether any layer above the built-in default answered. This is the
    /// question every consumer actually asks — "did somebody configure this?"
    /// — and it is why the layer is carried on the value rather than being
    /// computed again from the files.
    pub fn is_set(&self) -> bool {
        self.layer != Layer::Default
    }
}

/// The CLI-flag layer.
///
/// Two fields because two flags exist: `--db` has always been able to name the
/// plan store, and `--trunk` is the one key a single invocation plausibly
/// overrides. Adding a third is one field here and one line in
/// [`apply_flags`]; deliberately not a `BTreeMap<String, String>`, which would
/// move the spelling of every flag out of clap and out of the type system.
#[derive(Debug, Default, Clone)]
pub struct Overrides {
    pub trunk: Option<String>,
    pub plan_path: Option<PathBuf>,
}

// --- The environment layer ---

/// `FORGECTL_*` names that stand for a configuration key, paired with nothing:
/// the mapping from name to field is in [`apply_env`], which is the only place
/// that has to know both halves.
const ENV_NAMES: &[&str] = &[
    ENV_TRUNK,
    ENV_CI_COMMAND,
    ENV_DB,
    ENV_ARBITER,
    ENV_SANDBOX_IMAGE,
    ENV_NODE_KEY_PATH,
    ENV_NODE_LABEL,
    ENV_AGENT,
    ENV_STATE_DIR,
    ENV_CLUSTER_SECRET_ENV,
    ENV_LOG_RETENTION_DAYS,
    ENV_LOG_GREP_HORIZON_DAYS,
    ENV_LOG_COMPRESS_BEYOND_HORIZON,
    ENV_FLOWD_SOCKET,
    ENV_FLOWD_ENDPOINT,
    ENV_FLOWD_INSTALLATION,
    ENV_FLOWD_TRUST_FILE,
    ENV_FLOWD_CREDENTIAL_FILE,
    ENV_FLOWD_TOKEN,
    ENV_FLOWD_TLS_DOMAIN,
];

const ENV_TRUNK: &str = "FORGECTL_TRUNK";
const ENV_CI_COMMAND: &str = "FORGECTL_CI_COMMAND";
const ENV_DB: &str = "FORGECTL_DB";
const ENV_ARBITER: &str = "FORGECTL_ARBITER";
const ENV_SANDBOX_IMAGE: &str = "FORGECTL_SANDBOX_IMAGE";
const ENV_NODE_KEY_PATH: &str = "FORGECTL_NODE_KEY_PATH";
const ENV_NODE_LABEL: &str = "FORGECTL_NODE_LABEL";
/// The variable that already carried the caller's identity. This feature makes
/// it the environment layer of `agent_name` rather than a one-off read, so a
/// global `agent_name:` becomes the default and the variable still wins.
const ENV_AGENT: &str = "FORGECTL_AGENT";
const ENV_STATE_DIR: &str = "FORGECTL_STATE_DIR";
const ENV_CLUSTER_SECRET_ENV: &str = "FORGECTL_CLUSTER_SECRET_ENV";
const ENV_LOG_RETENTION_DAYS: &str = "FORGECTL_LOG_RETENTION_DAYS";
const ENV_LOG_GREP_HORIZON_DAYS: &str = "FORGECTL_LOG_GREP_HORIZON_DAYS";
const ENV_LOG_COMPRESS_BEYOND_HORIZON: &str = "FORGECTL_LOG_COMPRESS_BEYOND_HORIZON";
const ENV_FLOWD_SOCKET: &str = "FLOWD_SOCKET";
const ENV_FLOWD_ENDPOINT: &str = "FLOWD_ENDPOINT";
const ENV_FLOWD_INSTALLATION: &str = "FLOWD_INSTALLATION";
const ENV_FLOWD_TRUST_FILE: &str = "FLOWD_TRUST_FILE";
const ENV_FLOWD_CREDENTIAL_FILE: &str = "FLOWD_CREDENTIAL_FILE";
const ENV_FLOWD_TOKEN: &str = "FLOWD_TOKEN";
const ENV_FLOWD_TLS_DOMAIN: &str = "FLOWD_TLS_DOMAIN";

/// A snapshot of the `FORGECTL_*` variables this resolver knows.
///
/// Taken as a value rather than read inside the resolver so that precedence is
/// testable without touching process-global state: the environment is
/// per-process, the test suite is threaded, and a test that had to set a real
/// variable would have to hold `lock_process_env()` and would still be racing
/// every subprocess the suite spawns.
///
/// The four list-valued keys (`peers`, `ci.workflow`, `ci.required_checks`,
/// `credentials.env`) have no variable at all: a comma-joined list in an
/// environment variable is an escaping convention, and nobody has asked for
/// one. `forge_protocol_version` has none either, and that one is a refusal
/// rather than an omission — it is a property of the repository that every
/// node must agree on, and a per-invocation override is exactly how one node
/// comes to claim a different protocol for one command.
#[derive(Debug, Default, Clone)]
pub struct Env(BTreeMap<String, String>);

impl Env {
    /// Read the known names out of this process's environment.
    pub fn from_process() -> Self {
        let mut map = BTreeMap::new();
        for name in ENV_NAMES {
            if let Ok(value) = std::env::var(name) {
                map.insert((*name).to_string(), value);
            }
        }
        Env(map)
    }

    /// Build one from literal pairs, for tests and for callers that have
    /// already captured an environment.
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Env(pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect())
    }

    /// The value of one variable, treating **empty as unset**.
    ///
    /// Every file layer already spells "not configured" as an empty string, so
    /// the environment layer spells it the same way. The alternative — an
    /// empty `FORGECTL_TRUNK`, which is what a shell wrapper produces when the
    /// variable it interpolates is itself unset — would silently blank the
    /// trunk for that one invocation.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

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
    /// The `ci.command` twin of [`CiStep::cache`]. See `crate::cache`.
    #[serde(default)]
    pub cache: Vec<crate::cache::CacheMount>,
    /// Named steps, for when one command is not enough. Executed by
    /// `forge_ci::workflow::ci_exec_workflow` (`crates/ci/src/workflow.rs`):
    /// each step runs through the same `RunExecutor` seam `ci.command`'s
    /// single desugared step already goes through, so a step's
    /// `capabilities:`/`cache:` are for real, not merely parsed. v1 runs
    /// every step strictly sequentially, holding one worktree and one
    /// capacity slot for the whole list rather than one per step — a
    /// stated interim restriction (`CiStep` carries no `needs:` yet), not a
    /// second scheduling mode; see that module's doc comment.
    #[serde(default)]
    pub workflow: Vec<CiStep>,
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
    /// Whether `check_merge_ready` blocks a feature whose test-execution
    /// evidence is unknown (`ci_tests_collected == 0`) — see
    /// [`crate::Config::ci_require_test_evidence`].
    ///
    /// Default `false`, which is load-bearing: nothing populates the counts
    /// unless the `ci_command` writes the `FORGECTL_CI_REPORT` file
    /// (`forge_ci::run_ci_script_in`), so 0 collected is what every feature
    /// reports until an operator opts a project's CI command into the
    /// contract. A blocking default would block every feature on the first
    /// run — see `crates/ci/src/lib.rs`'s `run_review` doc comment for the
    /// prior regression this default is refusing to repeat.
    #[serde(default)]
    pub require_test_evidence: bool,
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

fn current_config_version() -> u32 {
    CONFIG_FORMAT_VERSION
}

/// The serde default for `forge_protocol_version`: the current protocol,
/// spelled once in `crate::protocol::PROTOCOL_VERSION` rather than repeated
/// here as a bare `1`.
fn one() -> u32 {
    crate::protocol::PROTOCOL_VERSION
}

fn default_grep_horizon_days() -> u32 {
    30
}

// --- Which keys belong to which layer ---
//
// The inventories and the `Which` enum live in `crate::config_keys` — a pure
// data-and-enum extraction with no behaviour moved, made purely to stay under
// this workspace's per-file navigation ceiling (`tests/source_layout.rs`).
use crate::config_keys::{
    check_layer_keys, no_empty_entries, quoted_list, validate_branch, validate_env_pointer, Which,
};

// --- Reading a file ---

impl ProjectConfig {
    /// The project file's path below a code repo root.
    pub fn path_in(root: &Path) -> PathBuf {
        root.join(PROJECT_CONFIG_NAME)
    }

    /// Parse the project file's text, validating it. See [`read`] for what the
    /// version dispatch does and [`check_layer_keys`] for the refusals.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::parse_named(text, PROJECT_CONFIG_NAME)
    }

    fn parse_named(text: &str, file: &str) -> Result<Self, String> {
        let config: ProjectConfig = read(text, file, Which::Project)?;
        config.validate(file)?;
        Ok(config)
    }

    /// Render this project file exactly as it will be written.
    pub fn render(&self) -> Result<String, String> {
        yaml::emit(self)
    }

    /// Read `<root>/.forgectl.yaml`. A missing file is `Ok(None)` — a repo
    /// with no project config is the single-player case and needs no setup —
    /// while an unreadable one names the path, because a file that exists and
    /// cannot be read is not the same fact as no file at all.
    pub fn load(root: &Path) -> Result<Option<Self>, String> {
        let path = Self::path_in(root);
        let Some(text) = read_optional(&path)? else {
            return Ok(None);
        };
        Self::parse_named(&text, &path.display().to_string()).map(Some)
    }

    fn validate(&self, file: &str) -> Result<(), String> {
        if self.forge_protocol_version == 0 {
            return Err(format!(
                "{} sets 'forge_protocol_version' to 0, and there is no protocol 0. \
                 Versions start at 1; remove the key to accept the current one.",
                file
            ));
        }
        if !self.trunk.is_empty() {
            validate_branch(&self.trunk, file)?;
        }
        no_empty_entries(&self.peers, "peers", file)?;
        no_empty_entries(&self.ci.required_checks, "ci.required_checks", file)?;
        for entry in &self.ci.groups {
            if entry.group.trim().is_empty() || entry.command.trim().is_empty() {
                return Err(format!(
                    "{} has a 'ci.groups' entry with an empty 'group' or 'command'.",
                    file
                ));
            }
        }
        for step in &self.ci.workflow {
            if step.name.is_empty() || step.run.is_empty() {
                return Err(format!(
                    "{} declares a CI step with an empty 'name' or 'run'. A step with no \
                     name cannot be required and a step with nothing to run cannot go \
                     green, so both halves are mandatory.",
                    file
                ));
            }
            capability_names::validate_names(&step.capabilities, file, Some(&step.name))?;
            crate::cache::validate_mounts(&step.cache)
                .map_err(|why| format!("{} ci.workflow step '{}': {}", file, step.name, why))?;
        }
        if !self.ci.command.is_empty() && !self.ci.workflow.is_empty() {
            return Err(format!(
                "{} sets both 'ci.command' and 'ci.workflow', which are two answers to \
                 one question: '{}' as the single step, or the named steps {}. Keep one \
                 of them.",
                file,
                self.ci.command,
                quoted_list(self.ci.workflow.iter().map(|s| s.name.as_str()))
            ));
        }
        capability_names::validate_names(&self.ci.capabilities, file, None)?;
        crate::cache::validate_mounts(&self.ci.cache)
            .map_err(|why| format!("{} ci.cache: {}", file, why))?;
        for check in &self.ci.required_checks {
            let declared_in_workflow = self.ci.workflow.iter().any(|step| &step.name == check);
            // `"ci"` is satisfiable without any `ci.workflow` step: it is the
            // literal name `run_ci` (`crates/workflow/src/lib.rs`) writes a
            // result under for a plain `ci.command` run — see
            // `forge_core::plan::results::WORKFLOW_NAME` and that function's
            // `record.step = "ci"`. Without this, `ci.command` set plus
            // `required_checks: ['ci']` — the one shape a real `run_ci`
            // execution can ever satisfy — failed validation outright.
            let satisfiable_by_plain_command =
                check == crate::plan::results::WORKFLOW_NAME && !self.ci.command.is_empty();
            if !declared_in_workflow && !satisfiable_by_plain_command {
                return Err(format!(
                    "{} requires the check '{}', but {} A required check that names \
                     nothing can never go green.",
                    file,
                    check,
                    if self.ci.workflow.is_empty() && self.ci.command.is_empty() {
                        "no step in 'ci.workflow' declares that name, 'ci.workflow' declares \
                         no steps at all, and 'ci.command' is not set either."
                            .to_string()
                    } else if !self.ci.workflow.is_empty() {
                        format!(
                            "no step in 'ci.workflow' declares that name. The declared steps \
                             are {}.",
                            quoted_list(self.ci.workflow.iter().map(|s| s.name.as_str()))
                        )
                    } else {
                        format!(
                            "'ci.command' is set, and the only check name a plain \
                             'ci.command' run can ever satisfy is '{}', not '{}'.",
                            crate::plan::results::WORKFLOW_NAME,
                            check
                        )
                    }
                ));
            }
        }
        if let Some(v) = self.ci.max_concurrent {
            if v == 0 {
                return Err(format!(
                    "{} sets 'ci.max_concurrent' to 0, which means run nothing",
                    file
                ));
            }
        }
        for (name, val) in [
            ("ci.cpu_headroom", self.ci.cpu_headroom),
            ("ci.memory_headroom", self.ci.memory_headroom),
            ("ci.disk_headroom", self.ci.disk_headroom),
        ] {
            if let Some(v) = val {
                if !(0.0..=0.9).contains(&v) {
                    return Err(format!(
                        "{} sets '{}' to {}, which must be between 0.0 and 0.9",
                        file, name, v
                    ));
                }
            }
        }
        Ok(())
    }
}

include!("config_global.rs");

/// Read one configuration file: establish its version, then parse it, and run
/// the key checks only when this build owns the version.
///
/// The asymmetry is the plan store's, deliberately, because the failure it
/// avoids is the same one: a file written by a newer forgectl still **loads**
/// — known keys are read, keys this build has never heard of are ignored, and
/// neither the unknown-key check nor the layer check runs, because a newer
/// build is entitled to have added a key or moved one between layers. What
/// such a file loses is the right to be *rewritten*, which [`update_project`]
/// enforces. At this build's own version there are no unknown keys to preserve
/// — they are refused here — which is what makes the writer's "render the
/// whole struct" safe.
fn read<T: serde::de::DeserializeOwned>(text: &str, file: &str, which: Which) -> Result<T, String> {
    if text.trim().is_empty() {
        // An empty file is a file somebody created and has not filled in yet,
        // not a syntax error. YAML would read it as null and refuse to make a
        // struct of it.
        return yaml::parse("{}").map_err(|e| format!("{}:\n{}", file, e));
    }
    if declared_version(text) <= CONFIG_FORMAT_VERSION {
        check_layer_keys(text, file, which)?;
    }
    yaml::parse(text).map_err(|e| format!("{}:\n{}", file, e))
}

/// Just enough of either file to decide which reader is entitled to an opinion
/// about it.
#[derive(Debug, Clone, Default, Deserialize)]
struct VersionProbe {
    #[serde(default = "current_config_version")]
    format_version: u32,
}

/// The `format_version` a configuration file declares.
///
/// Strict reader first so an ordinary file costs one parse, then the
/// permissive one — merge keys, duplicate keys and YAML 1.1 booleans are all
/// legal YAML that [`yaml::parse`] refuses on purpose and a newer writer is
/// under no obligation to avoid — and then this build's version, so a file
/// nothing can read fails as the corruption it is rather than being waved
/// through as "from the future".
fn declared_version(text: &str) -> u32 {
    if let Ok(probe) = yaml::parse::<VersionProbe>(text) {
        return probe.format_version;
    }
    if let Ok(probe) = yaml::parse_leniently::<VersionProbe>(text) {
        return probe.format_version;
    }
    CONFIG_FORMAT_VERSION
}

/// Refuse a key that belongs to the other layer, or to neither — at any depth.
///
/// The layer question is a top-level one: every layer-exclusive key is a
/// top-level key, which is why `sandbox` has the identical one-field shape in
/// both files rather than a different shape in each. The *unknown* question is
/// not, and treating it as one is how `ci: {comand: 'make'}` used to parse
/// cleanly and leave `run-ci` reporting no CI command: serde drops a field it
/// has never heard of without a word, so the file has to be walked for its
/// shape before it is read for its values.
///
/// Read a file that is allowed not to exist.
fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

// --- Finding the files ---

/// The code repo root whose `.forgectl.yaml` applies to this invocation.
///
/// `git rev-parse --show-toplevel`, and deliberately **not** the common-dir
/// walk `resolve_plan_path` uses. The two answer different questions and give
/// different answers inside a linked worktree: the common-dir walk finds the
/// main checkout, which is right for a store (one project, one ledger, no
/// matter which worktree you are standing in), and wrong for the project file,
/// which is *branch content*. An agent working in `wt-foo` must see the CI
/// command on its own branch — that is the whole point of committing the file
/// — so this follows the working tree.
///
/// `None` outside a working tree, including in a bare repo, which has none:
/// this reads the file on disk rather than `git show HEAD:.forgectl.yaml`, so
/// an uncommitted edit takes effect immediately and can be tested before it is
/// committed.
///
/// The plan checkout is the one working tree that is *not* an answer to this
/// question, and it has to be excluded by name. It is a git working tree like
/// any other, so `--show-toplevel` inside it answers the store — and
/// `set-default-branch` run from `ctl.plan`, a directory the skill actively
/// sends agents into, would then write the project file into the ledger's own
/// checkout, where no clone of the code repo will ever see it. Standing in the
/// store, the right answer is the code repo the store belongs to, which is
/// what [`project_root_near`] inverts back out of the store's name.
pub fn project_root() -> Option<PathBuf> {
    let root = working_tree_root()?;
    if crate::plan::is_plan_checkout(&root) {
        return project_root_near(&root);
    }
    Some(root)
}

/// The root of the working tree the current directory is in, whatever kind of
/// repository it belongs to.
fn working_tree_root() -> Option<PathBuf> {
    let result = crate::plan::git::run(Path::new("."), &["rev-parse", "--show-toplevel"]);
    if !result.ok {
        return None;
    }
    let root = result.stdout.trim();
    if root.is_empty() {
        return None;
    }
    Some(PathBuf::from(root))
}

/// The code repo a store belongs to, for the two callers that have a store but
/// no usable working tree: one standing outside every tree (`forgectl --db
/// /srv/x.plan` run from `/tmp`), and one standing *inside the store*, whose
/// own working tree is the ledger's rather than the project's.
///
/// Pure path math, inverting the sibling rule: `<x>.plan` came from `<x>` or
/// from the bare `<x>.git`. A candidate is accepted only when it actually
/// holds a project file, because "the directory next door exists" is not
/// evidence that it is this store's repository.
pub fn project_root_near(store: &Path) -> Option<PathBuf> {
    let parent = store.parent()?;
    let stem = store.file_name()?.to_str()?.strip_suffix(".plan")?;
    [parent.join(stem), parent.join(format!("{stem}.git"))]
        .into_iter()
        .find(|candidate| ProjectConfig::path_in(candidate).is_file())
}

/// Where the global config lives, given the two variables that decide it.
///
/// Pure, so the XDG rules are testable without touching the environment. A
/// relative `XDG_CONFIG_HOME` is ignored rather than honoured — the spec says
/// it must be absolute, and honouring a relative one would put the operator's
/// identity in whatever directory a command happened to be run from.
pub fn global_config_path(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home {
        let path = Path::new(xdg);
        if path.is_absolute() {
            return Some(path.join(GLOBAL_CONFIG_RELATIVE));
        }
    }
    let home = home?;
    let home = Path::new(home);
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".config").join(GLOBAL_CONFIG_RELATIVE))
}

/// This node's state directory when nothing configures one: the XDG state
/// default, or a relative name, which is honest the way `FALLBACK_STORE_NAME`
/// is honest — with no `HOME` there is no home to put it under.
fn default_state_dir(xdg_state_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home {
        let path = Path::new(xdg);
        if path.is_absolute() {
            return Some(path.join("forgectl"));
        }
    }
    let home = Path::new(home?);
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".local").join("state").join("forgectl"))
}

// --- flowd's path layout ---

/// Every path flowd and its clients default to, in one place, so the daemon,
/// `forgectl` and lazy-spawn cannot drift (`flowd-xdg-default-paths`).
///
/// The default is the *same-user* layout ([`FlowdLayout::user`]): superfield
/// tooling runs as the invoking user, in that user's namespaces, and root is
/// only ever an explicit opt-in. The system tree ([`FlowdLayout::system`]) is
/// what the `protected` install profile uses, and nothing else falls back to
/// it: an operator gets it by passing `--config` at a system config whose
/// `profile: protected` names why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowdLayout {
    pub config: PathBuf,
    pub policy: PathBuf,
    pub socket: PathBuf,
    pub run_root: PathBuf,
    pub cache_root: PathBuf,
    pub log_root: PathBuf,
    pub repos_root: PathBuf,
    pub context_root: PathBuf,
    pub durable_root: PathBuf,
}

/// Why no flowd path could be defaulted: no absolute `HOME` and no XDG
/// directory to stand in for it. Callers refuse with exactly this.
pub const NO_USER_LAYOUT_REFUSAL: &str =
    "no HOME or XDG directories to put flowd's files under; pass --config <file> (or set FLOWD_CONFIG)";

/// The four XDG base directories and `HOME`, as read from an environment.
/// Plain data so [`FlowdLayout::user`] stays pure and testable without
/// touching the process environment.
#[derive(Debug, Clone, Default)]
pub struct XdgEnv<'a> {
    pub config_home: Option<&'a OsStr>,
    pub runtime_dir: Option<&'a OsStr>,
    pub cache_home: Option<&'a OsStr>,
    pub state_home: Option<&'a OsStr>,
    pub home: Option<&'a OsStr>,
}

/// An XDG variable's value when the spec lets it count: set, non-empty and
/// absolute. A relative value is ignored, as the spec requires.
fn xdg_dir(value: Option<&OsStr>) -> Option<PathBuf> {
    let value = value.filter(|v| !v.is_empty())?;
    let path = Path::new(value);
    path.is_absolute().then(|| path.to_path_buf())
}

impl FlowdLayout {
    /// The same-user layout. `None` when neither the needed XDG variable nor
    /// an absolute `HOME` is available — there is then no user tree to put
    /// anything under, and the caller must name a config explicitly rather
    /// than be quietly handed the system tree.
    ///
    /// - config, policy: `$XDG_CONFIG_HOME/flowd/` (default `~/.config/flowd/`)
    /// - socket, run records: `$XDG_RUNTIME_DIR/flowd/`; with no
    ///   `XDG_RUNTIME_DIR` the spec leaves the fallback to the application,
    ///   and flowd uses `$XDG_STATE_HOME/flowd/run/` so it never leaves `HOME`
    /// - cache: `$XDG_CACHE_HOME/flowd/` (default `~/.cache/flowd/`)
    /// - logs, repos, context, durable: `$XDG_STATE_HOME/flowd/` (default
    ///   `~/.local/state/flowd/`)
    pub fn user(env: &XdgEnv<'_>) -> Option<Self> {
        let home = xdg_dir(env.home);
        let under_home = |rel: &str| home.as_ref().map(|h| h.join(rel));
        let config_home = xdg_dir(env.config_home).or_else(|| under_home(".config"))?;
        let cache_home = xdg_dir(env.cache_home).or_else(|| under_home(".cache"))?;
        let state_home = xdg_dir(env.state_home).or_else(|| under_home(".local/state"))?;
        let config_dir = config_home.join("flowd");
        let state_dir = state_home.join("flowd");
        let runtime_dir = xdg_dir(env.runtime_dir)
            .map(|dir| dir.join("flowd"))
            .unwrap_or_else(|| state_dir.join("run"));
        Some(Self {
            config: config_dir.join("config.yaml"),
            policy: config_dir.join("policy.yaml"),
            socket: runtime_dir.join("flowd.sock"),
            run_root: runtime_dir.join("runs"),
            cache_root: cache_home.join("flowd"),
            log_root: state_dir.join("log"),
            repos_root: state_dir.join("repos"),
            context_root: state_dir.join("context"),
            durable_root: state_dir.join("durable"),
        })
    }

    /// The system tree of a `protected` install (`docs/technical/daemon.md`
    /// §9). Never a fallback: only `profile: protected` reaches it.
    pub fn system() -> Self {
        Self {
            config: PathBuf::from("/etc/flowd/config.yaml"),
            policy: PathBuf::from("/etc/flowd/policy.yaml"),
            socket: PathBuf::from("/run/flowd/flowd.sock"),
            run_root: PathBuf::from("/run/flowd/runs"),
            cache_root: PathBuf::from("/var/lib/flowd/cache"),
            log_root: PathBuf::from("/var/log/flowd"),
            repos_root: PathBuf::from("/var/lib/flowd/repos"),
            context_root: PathBuf::from("/var/lib/flowd/context"),
            durable_root: PathBuf::from("/var/lib/flowd/durable"),
        }
    }

    /// [`FlowdLayout::user_from_process`], or the refusal that names why
    /// there is none. Never the system tree: that is reached only by an
    /// explicit `--config`/`FLOWD_CONFIG` or `profile: protected`.
    pub fn user_from_process_or_refuse() -> Result<Self, String> {
        Self::user_from_process().ok_or_else(|| NO_USER_LAYOUT_REFUSAL.to_string())
    }

    /// [`FlowdLayout::user`] read from this process's environment.
    pub fn user_from_process() -> Option<Self> {
        let config_home = std::env::var_os("XDG_CONFIG_HOME");
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        let cache_home = std::env::var_os("XDG_CACHE_HOME");
        let state_home = std::env::var_os("XDG_STATE_HOME");
        let home = std::env::var_os("HOME");
        Self::user(&XdgEnv {
            config_home: config_home.as_deref(),
            runtime_dir: runtime_dir.as_deref(),
            cache_home: cache_home.as_deref(),
            state_home: state_home.as_deref(),
            home: home.as_deref(),
        })
    }
}

// --- Resolution ---

/// The resolved view every consumer reads: one value per key, each stamped
/// with the layer that supplied it.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    // Project-sourced.
    pub trunk: Resolved<String>,
    pub ci_command: Resolved<String>,
    pub ci_capabilities: Resolved<Vec<String>>,
    /// See [`CiSection::cache`].
    pub ci_cache: Resolved<Vec<crate::cache::CacheMount>>,
    /// `ci.profiles` (`ci-docs-only-profile`); empty means no light profile.
    pub ci_profiles: Resolved<Vec<crate::ci_profile::CiProfile>>,
    pub ci_workflow: Resolved<Vec<CiStep>>,
    pub required_checks: Resolved<Vec<String>>,
    /// Image `run-ci`/`ci-exec` confine the CI command in. Empty means "fall
    /// back to `sandbox_image`" — see [`Config::effective_ci_image`], the one
    /// place that fallback happens, so a resolved-but-unset value here is not
    /// itself "no image configured".
    pub ci_image: Resolved<String>,
    /// Environment variable names forwarded into the CI container.
    pub ci_env: Resolved<Vec<String>>,
    /// Extra `docker run` flags for the CI container — the cache-mount escape
    /// hatch; see [`CiSection::docker_args`].
    pub ci_docker_args: Resolved<Vec<String>>,
    /// Whether unknown test-execution evidence blocks a merge; see
    /// [`CiSection::require_test_evidence`]. Project-only — there is no
    /// environment-variable layer for it, the same as `required_checks`.
    pub ci_require_test_evidence: Resolved<bool>,
    pub ci_rustc_cache: Resolved<bool>,
    /// Where to look for forge-rustc-cache instead of forgectl's own
    /// directory. Not a config key: a seam for tests only.
    pub rustc_cache_bin_dir: Option<PathBuf>,
    pub ci_max_concurrent: Resolved<Option<usize>>,
    pub ci_cpu_headroom: Resolved<f64>,
    pub ci_memory_headroom: Resolved<f64>,
    pub ci_disk_headroom: Resolved<f64>,
    pub ci_cache_budget_bytes: Resolved<u64>,
    pub ci_min_free_disk_bytes: Resolved<u64>,
    pub ci_pessimistic_cpu_millicores: Resolved<u64>,
    pub ci_pessimistic_memory_bytes: Resolved<u64>,
    pub ci_pessimistic_disk_bytes: Resolved<u64>,
    pub peers: Resolved<Vec<String>>,
    pub arbiter: Resolved<String>,
    pub forge_protocol_version: Resolved<u32>,
    pub plan_path: Resolved<Option<PathBuf>>,
    // Valid in both files.
    pub sandbox_image: Resolved<String>,
    // Global-sourced.
    pub node_key_path: Resolved<PathBuf>,
    pub node_label: Resolved<String>,
    /// Capability labels this node announces via `peer-status`, matched
    /// against a scheduled flow step's `runs-on:`. See [`NodeSection::labels`].
    pub node_labels: Resolved<Vec<String>>,
    pub agent_name: Resolved<String>,
    pub state_dir: Resolved<PathBuf>,
    pub credential_env: Resolved<Vec<String>>,
    pub cluster_secret_env: Resolved<String>,
    pub log_retention_days: Resolved<u32>,
    pub log_grep_horizon_days: Resolved<u32>,
    pub log_compress_beyond_horizon: Resolved<bool>,
    /// Where this node's flowd listens (`docs/technical/daemon.md` §4) —
    /// global-only, by construction: [`apply_project`] never touches this
    /// field, so a project layer cannot redirect a run step's confinement
    /// decision to a socket of its own choosing. Defaults to
    /// `/run/flowd/flowd.sock`, the daemon.md-documented path, when no layer
    /// sets one. See [`GlobalConfig::flowd`].
    pub flowd_socket: Resolved<PathBuf>,
    pub flowd_endpoint: Resolved<String>,
    pub flowd_installation: Resolved<String>,
    pub flowd_trust_file: Resolved<Option<PathBuf>>,
    pub flowd_credential_file: Resolved<Option<PathBuf>>,
    pub flowd_token: Resolved<Option<String>>,
    pub flowd_tls_domain: Resolved<Option<String>>,
    pub flowd_v1_migration_expires_at: Resolved<Option<u64>>,
    pub flowd_v1_refuse: Resolved<bool>,
    // Facts about the resolution rather than keys of it.
    pub project_root: Option<PathBuf>,
    pub project_file: Option<PathBuf>,
    pub global_file: Option<PathBuf>,
    /// The plan store this invocation resolved to — the answer
    /// [`plan_store_path`] gives, recorded once rather than recomputed.
    ///
    /// It is here because it is the only *stable* name this configuration has
    /// for the repository. `project_root` is the checkout a command was run
    /// from, and `forgectl ensure-worktree` means one repository has several of
    /// those; the store is shared by all of them, which is exactly why
    /// `plan::resolve_plan_path` goes through git's common directory to find
    /// it. Anything anchored on "this repository" — the CI log root, and so
    /// what retention deletes — has to be anchored on this rather than on the
    /// cwd's toplevel, or one repository grows one log root per worktree.
    ///
    /// `None` only for a `Config` built by hand: [`resolve_from_process`]
    /// always fills it in.
    pub store_path: Option<PathBuf>,
}

/// Hand-written, and it has to be: the default *is* the bottom layer of the
/// precedence chain, so `trunk` is `main` here rather than empty. A derived
/// `Default` would leave it `""` and quietly reintroduce the hardcoded `"main"`
/// scattered through the call sites that this split exists to remove.
impl Default for Config {
    fn default() -> Self {
        Config {
            trunk: Resolved::default_of("main".to_string()),
            ci_command: Resolved::default_of(String::new()),
            ci_capabilities: Resolved::default_of(Vec::new()),
            ci_cache: Resolved::default_of(Vec::new()),
            ci_profiles: Resolved::default_of(Vec::new()),
            ci_workflow: Resolved::default_of(Vec::new()),
            required_checks: Resolved::default_of(Vec::new()),
            ci_image: Resolved::default_of(String::new()),
            ci_env: Resolved::default_of(Vec::new()),
            ci_docker_args: Resolved::default_of(Vec::new()),
            ci_require_test_evidence: Resolved::default_of(false),
            ci_rustc_cache: Resolved::default_of(false),
            rustc_cache_bin_dir: None,
            ci_max_concurrent: Resolved::default_of(None),
            ci_cpu_headroom: Resolved::default_of(0.25),
            ci_memory_headroom: Resolved::default_of(0.25),
            ci_disk_headroom: Resolved::default_of(0.10),
            ci_cache_budget_bytes: Resolved::default_of(crate::cache_budget::DEFAULT_BUDGET_BYTES),
            ci_min_free_disk_bytes: Resolved::default_of(
                crate::cache_budget::DEFAULT_MIN_FREE_BYTES,
            ),
            ci_pessimistic_cpu_millicores: Resolved::default_of(1000),
            ci_pessimistic_memory_bytes: Resolved::default_of(2 * 1024 * 1024 * 1024),
            ci_pessimistic_disk_bytes: Resolved::default_of(1024 * 1024 * 1024),
            peers: Resolved::default_of(Vec::new()),
            arbiter: Resolved::default_of(String::new()),
            forge_protocol_version: Resolved::default_of(crate::protocol::PROTOCOL_VERSION),
            plan_path: Resolved::default_of(None),
            sandbox_image: Resolved::default_of(String::new()),
            node_key_path: Resolved::default_of(PathBuf::from(".forgectl.node.key")),
            node_label: Resolved::default_of(String::new()),
            node_labels: Resolved::default_of(Vec::new()),
            agent_name: Resolved::default_of(String::new()),
            state_dir: Resolved::default_of(PathBuf::from(".forgectl.state")),
            credential_env: Resolved::default_of(Vec::new()),
            cluster_secret_env: Resolved::default_of(String::new()),
            log_retention_days: Resolved::default_of(0),
            log_grep_horizon_days: Resolved::default_of(default_grep_horizon_days()),
            log_compress_beyond_horizon: Resolved::default_of(false),
            flowd_socket: Resolved::default_of(PathBuf::new()),
            flowd_endpoint: Resolved::default_of(DEFAULT_FLOWD_ENDPOINT.to_string()),
            flowd_installation: Resolved::default_of(DEFAULT_FLOWD_INSTALLATION.to_string()),
            flowd_trust_file: Resolved::default_of(None),
            flowd_credential_file: Resolved::default_of(None),
            flowd_token: Resolved::default_of(None),
            flowd_tls_domain: Resolved::default_of(None),
            flowd_v1_migration_expires_at: Resolved::default_of(None),
            flowd_v1_refuse: Resolved::default_of(false),
            project_root: None,
            project_file: None,
            global_file: None,
            store_path: None,
        }
    }
}

impl Config {
    /// Whether flowd v1 protocol is explicitly configured.
    ///
    /// Per migration invariants, when `flowd.socket` is explicitly configured
    /// without v2 endpoint settings, v1 is used. If v2 endpoint or TLS settings
    /// are configured, or by default, v2 is used.
    pub fn is_flowd_v1(&self) -> bool {
        self.flowd_socket.is_set() && !self.flowd_endpoint.is_set()
    }

    /// Construct the `Endpoint` specification for flowd v2.
    pub fn flowd_endpoint_spec(&self) -> forge_flowd_protocol::Endpoint {
        let address = if self.flowd_endpoint.value.is_empty() {
            DEFAULT_FLOWD_ENDPOINT.to_string()
        } else {
            self.flowd_endpoint.value.clone()
        };
        let installation = if self.flowd_installation.value.is_empty() {
            DEFAULT_FLOWD_INSTALLATION.to_string()
        } else {
            self.flowd_installation.value.clone()
        };
        let trust = self
            .flowd_trust_file
            .value
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("platform-config://flowd/{}/trust", installation));
        let session = self
            .flowd_credential_file
            .value
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "runtime-credential://flowd/current-session".to_string());

        forge_flowd_protocol::Endpoint {
            address,
            installation,
            trust,
            session,
        }
    }

    /// The image `run-ci`/`ci-exec` confine the CI command in: `ci.image` if
    /// any layer set it, else `sandbox.image` — the agent's — else empty,
    /// which the caller reads as "refuse and name both keys". This is the
    /// whole of "defaults to the agent sandbox image when none is set for
    /// CI" (`docs/technical/universal-isolation.md`): one fallback, checked
    /// in one place, so `run_ci` and `ci-exec` cannot answer it differently.
    pub fn effective_ci_image(&self) -> &str {
        if self.ci_image.is_set() {
            &self.ci_image.value
        } else {
            &self.sandbox_image.value
        }
    }

    /// **Deprecated.** Disagrees with `forge_ci::exec::cost_workflow_hash`
    /// (what `run-ci` records under); results written by `run-ci` can never
    /// satisfy a lookup built here. Use [`Self::ci_cost_workflow_hash`]
    /// wherever a hash is compared against a `run-ci` result.
    ///
    /// Hashes `ci_command`, `ci_capabilities`, named `ci.workflow` step
    /// `name`/`run`/`capabilities`/`secrets`, `ci_env`, and `ci_docker_args`.
    /// Excludes `required_checks` and `ci_image`/`sandbox_image` (see
    /// [`Self::effective_ci_image`]).
    #[deprecated(
        since = "0.1.0",
        note = "disagrees with cost_workflow_hash; use ci_cost_workflow_hash instead"
    )]
    pub fn ci_workflow_hash(&self) -> String {
        let mut bytes = Vec::new();
        bytes.extend(self.ci_command.value.as_bytes());
        bytes.push(0);
        for capability in &self.ci_capabilities.value {
            bytes.extend(capability.as_bytes());
            bytes.push(0);
        }
        for step in &self.ci_workflow.value {
            bytes.extend(step.name.as_bytes());
            bytes.push(0);
            bytes.extend(step.run.as_bytes());
            bytes.push(0);
            for capability in &step.capabilities {
                bytes.extend(capability.as_bytes());
                bytes.push(0);
            }
            bytes.push(0);
            for secret in &step.secrets {
                bytes.extend(secret.as_bytes());
                bytes.push(0);
            }
            bytes.push(0);
        }
        bytes.push(0);
        for e in &self.ci_env.value {
            bytes.extend(e.as_bytes());
            bytes.push(0);
        }
        for a in &self.ci_docker_args.value {
            bytes.extend(a.as_bytes());
            bytes.push(0);
        }
        fnv1a_hex(&bytes)
    }

    /// The canonical workflow hash that `run-ci` records CI results under and
    /// that the merge/lookup paths use to check them (`check-merge-ready`,
    /// `merge-feature`, `sync_all`'s write-back).
    ///
    /// Replicates `forge_ci::exec::cost_workflow_hash` inline (forge-core
    /// cannot depend on forge-ci): serializes the desugared `ci_command` step
    /// as JSON via `serde_json`, then appends `ci_env` names and
    /// `ci_docker_args` as NUL-terminated raw bytes when either list is
    /// non-empty. `required_checks` and `ci_image`/`sandbox_image` are
    /// excluded for the same reasons as in the deprecated [`ci_workflow_hash`].
    ///
    /// [`ci_workflow_hash`]: Self::ci_workflow_hash
    pub fn ci_cost_workflow_hash(&self) -> String {
        // Build the FlowStep that forge_ci::exec::ci_command_step produces.
        // forge-core cannot depend on forge-ci (it is a dependency of it),
        // so the step is constructed inline using forge-core's own type.
        let step = crate::FlowStep {
            id: "ci".to_string(),
            prompt: String::new(),
            expect: crate::FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec![self.ci_command.value.clone()],
            needs: Vec::new(),
            runs_on: Vec::new(),
            env: std::collections::BTreeMap::new(),
            working_directory: None,
            shell: None,
            timeout_minutes: None,
            container: None,
            capabilities: self.ci_capabilities.value.clone(),
            secrets: Vec::new(),
            cache: self.ci_cache.value.clone(),
        };
        let mut encoded = match serde_json::to_vec(&step) {
            Ok(b) => b,
            Err(_) => return String::new(),
        };
        if !self.ci_env.value.is_empty() || !self.ci_docker_args.value.is_empty() {
            encoded.push(0);
            for name in &self.ci_env.value {
                encoded.extend(name.as_bytes());
                encoded.push(0);
            }
            encoded.push(0);
            for arg in &self.ci_docker_args.value {
                encoded.extend(arg.as_bytes());
                encoded.push(0);
            }
        }
        fnv1a_hex(&encoded)
    }
}

/// FNV-1a, 64-bit, rendered as 16 lowercase hex digits.
///
/// `forge_sandbox` carries its own private copy of this exact algorithm for
/// its Dockerfile content tag (`crates/sandbox/src/lib.rs`) — duplicated
/// rather than shared because `forge-sandbox` already depends on
/// `forge-core` (for `SandboxConfig`), so a dependency the other way round
/// would be circular. Both copies exist only to produce a tag that changes
/// when its input does; neither is asked to resist forgery.
///
/// `pub` rather than `pub(crate)` since `ci-worker-pull-loop`
/// (`crate::ci_queue::enqueue`): a queued job's `workflow_hash` is folded
/// from the step definition itself, not from this project's single
/// `CiSection`, and `crate::ci_queue` needs the same hash
/// `ci-results-keyed-by-config` already uses for its own `workflow_hash` so
/// the two never disagree about what "the same tag" means. `forge_ci::worker`
/// (a different crate) reads a queued job's already-computed hash back off
/// the record rather than calling this directly, so this crate's own
/// boundary is the only one actually widened.
pub fn fnv1a_hex(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

/// Apply the four layers in precedence order and report what won.
///
/// Pure: no filesystem, no process environment, no git. It starts from
/// [`Config::default`] and overwrites from the *lowest* layer upward — global,
/// project, environment, flags — so the last writer wins and precedence is one
/// pass with no `Option` juggling. `project_root` is here only so a relative
/// `plan_path` can be made absolute against the file that declared it.
///
/// The `Err` is for a malformed environment value: `FORGECTL_LOG_RETENTION_DAYS=soon`
/// is a refusal rather than a fallback, because silently ignoring it is how a
/// node keeps logs forever while its operator believes it prunes them.
pub fn resolve(
    flags: &Overrides,
    env: &Env,
    project: Option<&ProjectConfig>,
    global: Option<&GlobalConfig>,
    project_root: Option<&Path>,
) -> Result<Config, String> {
    let mut config = Config::default();
    if let Some(global) = global {
        apply_global(&mut config, global);
    }
    if let Some(project) = project {
        apply_project(&mut config, project, project_root);
    }
    apply_env(&mut config, env)?;
    apply_flags(&mut config, flags);
    config.project_root = project_root.map(Path::to_path_buf);
    if project.is_some() {
        config.project_file = project_root.map(ProjectConfig::path_in);
    }
    // Only what a layer actually named, and exactly as it named it: deriving
    // the sibling store takes a git subprocess and anchoring a relative one
    // takes the process's working directory, and this function is pure by
    // contract. `resolve_from_process` overwrites this with the derived,
    // absolute answer, and it is the constructor everything but a test uses.
    config.store_path = config.plan_path.value.clone();
    Ok(config)
}

/// [`resolve`], having first found and read the two files.
///
/// The global file's own path is filled in afterwards, along with the two
/// defaults that are environment-derived rather than constant — the node key
/// sits beside the config file, and the state directory follows XDG — so that
/// [`resolve`] itself stays a pure function of its arguments.
///
/// Outside any working tree — the supervisor spawn, a cron run, `forgectl --db
/// /srv/x.plan` from `/tmp` — there is no cwd to ask, so the store steps in:
/// a `--db` or `$FORGECTL_DB` that names `<x>.plan` names `<x>` as the repo it
/// belongs to, and [`project_root_near`] accepts that repo only if it actually
/// holds a project file. Without it the trunk and the CI command of a project
/// whose trunk is not `main` are simply unreachable from outside the tree,
/// which is worse than it sounds: `save` scans trunk for merge markers, so an
/// out-of-tree run would scan the wrong branch and file a wrong completion
/// date. A `plan_path` that came out of the project file cannot seed this, and
/// is not asked to — that would be circular.
pub fn resolve_from_process(flags: &Overrides) -> Result<Config, String> {
    let env = Env::from_process();
    let root = project_root().or_else(|| {
        let store = flags
            .plan_path
            .clone()
            .or_else(|| env.get(ENV_DB).map(PathBuf::from))?;
        project_root_near(&store)
    });
    let project = match root.as_deref() {
        Some(root) => ProjectConfig::load(root)?,
        None => None,
    };
    let global_path = global_config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    );
    let global = match global_path.as_deref() {
        Some(path) => GlobalConfig::load(path)?,
        None => None,
    };

    let mut config = resolve(
        flags,
        &env,
        project.as_ref(),
        global.as_ref(),
        root.as_deref(),
    )?;
    if global.is_some() {
        config.global_file = global_path.clone();
    }
    if !config.node_key_path.is_set() {
        if let Some(dir) = global_path.as_deref().and_then(Path::parent) {
            config.node_key_path.value = dir.join(DEFAULT_NODE_KEY_NAME);
        }
    }
    if !config.flowd_socket.is_set() {
        if let Some(layout) = FlowdLayout::user_from_process() {
            config.flowd_socket.value = layout.socket;
        }
    }
    if !config.state_dir.is_set() {
        if let Some(dir) = default_state_dir(
            std::env::var_os("XDG_STATE_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ) {
            config.state_dir.value = dir;
        }
    }
    // Resolved here, where a git subprocess is allowed, so that every consumer
    // of "which repository is this" reads one recorded answer instead of asking
    // again and possibly getting a different one.
    config.store_path = Some(plan_store_path(&config));
    Ok(config)
}

/// The plan store this invocation edits, given its resolved configuration.
///
/// The one function **both** binaries call, for the reason
/// `plan::resolve_plan_path` was the one function both binaries used to call:
/// `forgectl` and `workctl` hand each other a store path across six subprocess
/// boundaries and share a working directory, so a second opinion about which
/// ledger is being edited is a second, silent plan. `plan_path` is a
/// configuration key now — `--db`, `$FORGECTL_DB` and the project file are its
/// flag, environment and project layers — so the shared function has to be the
/// one that reads the resolved key, not the one underneath it.
///
/// `plan::resolve_plan_path` stays exactly where it is and keeps deriving the
/// sibling store, which is the answer whenever no layer named one — and it is
/// also where a relative store becomes absolute, which is why the layered
/// answer is handed *to* it rather than returned around it. A store path that
/// stayed relative is one `git -C <store>` resolves twice and cannot find, so
/// there is exactly one function that may produce a store path and exactly one
/// place inside it where that stops being possible.
pub fn plan_store_path(config: &Config) -> PathBuf {
    crate::plan::resolve_plan_path(config.plan_path.value.clone())
}

fn set_str(slot: &mut Resolved<String>, value: &str, layer: Layer) {
    if !value.is_empty() {
        slot.value = value.to_string();
        slot.layer = layer;
    }
}

fn set_list<T: Clone>(slot: &mut Resolved<Vec<T>>, values: &[T], layer: Layer) {
    if !values.is_empty() {
        slot.value = values.to_vec();
        slot.layer = layer;
    }
}

fn apply_global(config: &mut Config, global: &GlobalConfig) {
    set_str(
        &mut config.sandbox_image,
        &global.sandbox.image,
        Layer::Global,
    );
    set_str(&mut config.node_label, &global.node.label, Layer::Global);
    set_list(&mut config.node_labels, &global.node.labels, Layer::Global);
    set_str(&mut config.agent_name, &global.agent_name, Layer::Global);
    set_str(
        &mut config.cluster_secret_env,
        &global.cluster.secret_env,
        Layer::Global,
    );
    if !global.node.key_path.is_empty() {
        config.node_key_path = Resolved {
            value: PathBuf::from(&global.node.key_path),
            layer: Layer::Global,
        };
    }
    if !global.state_dir.is_empty() {
        config.state_dir = Resolved {
            value: PathBuf::from(&global.state_dir),
            layer: Layer::Global,
        };
    }
    set_list(
        &mut config.credential_env,
        &global.credentials.env,
        Layer::Global,
    );
    if !global.flowd.socket.is_empty() {
        config.flowd_socket = Resolved {
            value: PathBuf::from(&global.flowd.socket),
            layer: Layer::Global,
        };
    }
    if !global.flowd.endpoint.is_empty() {
        config.flowd_endpoint = Resolved {
            value: global.flowd.endpoint.clone(),
            layer: Layer::Global,
        };
    }
    if !global.flowd.installation.is_empty() {
        config.flowd_installation = Resolved {
            value: global.flowd.installation.clone(),
            layer: Layer::Global,
        };
    }
    if !global.flowd.trust_file.is_empty() {
        config.flowd_trust_file = Resolved {
            value: Some(PathBuf::from(&global.flowd.trust_file)),
            layer: Layer::Global,
        };
    }
    if !global.flowd.credential_file.is_empty() {
        config.flowd_credential_file = Resolved {
            value: Some(PathBuf::from(&global.flowd.credential_file)),
            layer: Layer::Global,
        };
    }
    if !global.flowd.token.is_empty() {
        config.flowd_token = Resolved {
            value: Some(global.flowd.token.clone()),
            layer: Layer::Global,
        };
    }
    if !global.flowd.tls_domain.is_empty() {
        config.flowd_tls_domain = Resolved {
            value: Some(global.flowd.tls_domain.clone()),
            layer: Layer::Global,
        };
    }
    if global.flowd.v1_migration_expires_at != 0 {
        config.flowd_v1_migration_expires_at = Resolved {
            value: Some(global.flowd.v1_migration_expires_at),
            layer: Layer::Global,
        };
    }
    if global.flowd.v1_downgrade == "refuse" {
        config.flowd_v1_refuse = Resolved {
            value: true,
            layer: Layer::Global,
        };
    }
    // The log numbers are the one place where "set" cannot be read off the
    // value: `0` days and `false` are meaningful settings, not absence. So the
    // section is compared against its own default as a whole — a file that
    // says exactly what the default says has configured nothing, and the
    // reported layer stays `Default`.
    if global.logs != LogsSection::default() {
        config.log_retention_days = Resolved {
            value: global.logs.retention_days,
            layer: Layer::Global,
        };
        config.log_grep_horizon_days = Resolved {
            value: global.logs.grep_horizon_days,
            layer: Layer::Global,
        };
        config.log_compress_beyond_horizon = Resolved {
            value: global.logs.compress_beyond_horizon,
            layer: Layer::Global,
        };
    }
}

fn apply_project(config: &mut Config, project: &ProjectConfig, root: Option<&Path>) {
    set_str(&mut config.trunk, &project.trunk, Layer::Project);
    set_str(&mut config.ci_command, &project.ci.command, Layer::Project);
    set_list(
        &mut config.ci_capabilities,
        &project.ci.capabilities,
        Layer::Project,
    );
    set_list(&mut config.ci_cache, &project.ci.cache, Layer::Project);
    set_list(
        &mut config.ci_profiles,
        &project.ci.profiles,
        Layer::Project,
    );
    set_list(
        &mut config.ci_workflow,
        &project.ci.workflow,
        Layer::Project,
    );
    set_list(
        &mut config.required_checks,
        &project.ci.required_checks,
        Layer::Project,
    );
    set_str(&mut config.ci_image, &project.ci.image, Layer::Project);
    set_list(&mut config.ci_env, &project.ci.env, Layer::Project);
    set_list(
        &mut config.ci_docker_args,
        &project.ci.docker_args,
        Layer::Project,
    );
    // Same reasoning as `forge_protocol_version`: the serde default is
    // already `false`, so a file that declares `false` has stated the
    // default rather than overridden it.
    if project.ci.require_test_evidence {
        config.ci_require_test_evidence = Resolved {
            value: true,
            layer: Layer::Project,
        };
    }
    if project.ci.rustc_cache {
        config.ci_rustc_cache = Resolved {
            value: true,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.max_concurrent {
        config.ci_max_concurrent = Resolved {
            value: Some(v),
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cpu_headroom {
        config.ci_cpu_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.memory_headroom {
        config.ci_memory_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.disk_headroom {
        config.ci_disk_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cache_budget_bytes {
        config.ci_cache_budget_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.min_free_disk_bytes {
        config.ci_min_free_disk_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_cpu_millicores {
        config.ci_pessimistic_cpu_millicores = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_memory_bytes {
        config.ci_pessimistic_memory_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_disk_bytes {
        config.ci_pessimistic_disk_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    set_list(&mut config.peers, &project.peers, Layer::Project);
    set_str(&mut config.arbiter, &project.arbiter, Layer::Project);
    set_str(
        &mut config.sandbox_image,
        &project.sandbox.image,
        Layer::Project,
    );
    // Same reasoning as the log numbers: the serde default already put
    // `crate::protocol::PROTOCOL_VERSION` here, so a file that declares that
    // same value has stated the default rather than overridden it.
    if project.forge_protocol_version != crate::protocol::PROTOCOL_VERSION {
        config.forge_protocol_version = Resolved {
            value: project.forge_protocol_version,
            layer: Layer::Project,
        };
    }
    if !project.plan_path.is_empty() {
        // Relative to the file that declared it, not to the current
        // directory: the point of the key is that every clone reads the same
        // answer, and `../ctl.plan` means the same thing in every clone only
        // if it is anchored at the repo root.
        let path = PathBuf::from(&project.plan_path);
        let path = match root {
            Some(root) if path.is_relative() => root.join(path),
            _ => path,
        };
        config.plan_path = Resolved {
            value: Some(path),
            layer: Layer::Project,
        };
    }
}

fn apply_env(config: &mut Config, env: &Env) -> Result<(), String> {
    if let Some(value) = env.get(ENV_TRUNK) {
        set_str(&mut config.trunk, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_CI_COMMAND) {
        set_str(&mut config.ci_command, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_ARBITER) {
        set_str(&mut config.arbiter, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_SANDBOX_IMAGE) {
        set_str(&mut config.sandbox_image, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_NODE_LABEL) {
        set_str(&mut config.node_label, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_AGENT) {
        set_str(&mut config.agent_name, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_CLUSTER_SECRET_ENV) {
        set_str(&mut config.cluster_secret_env, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_NODE_KEY_PATH) {
        config.node_key_path = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_STATE_DIR) {
        config.state_dir = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_DB) {
        config.plan_path = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_RETENTION_DAYS) {
        config.log_retention_days = Resolved {
            value: parse_days(ENV_LOG_RETENTION_DAYS, value)?,
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_GREP_HORIZON_DAYS) {
        config.log_grep_horizon_days = Resolved {
            value: parse_days(ENV_LOG_GREP_HORIZON_DAYS, value)?,
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_COMPRESS_BEYOND_HORIZON) {
        config.log_compress_beyond_horizon = Resolved {
            value: parse_flag(ENV_LOG_COMPRESS_BEYOND_HORIZON, value)?,
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_SOCKET) {
        config.flowd_socket = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_ENDPOINT) {
        config.flowd_endpoint = Resolved {
            value: value.to_string(),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_INSTALLATION) {
        config.flowd_installation = Resolved {
            value: value.to_string(),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TRUST_FILE) {
        config.flowd_trust_file = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_CREDENTIAL_FILE) {
        config.flowd_credential_file = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TOKEN) {
        config.flowd_token = Resolved {
            value: Some(value.to_string()),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TLS_DOMAIN) {
        config.flowd_tls_domain = Resolved {
            value: Some(value.to_string()),
            layer: Layer::Env,
        };
    }
    Ok(())
}

fn parse_days(name: &str, value: &str) -> Result<u32, String> {
    value.parse::<u32>().map_err(|_| {
        format!(
            "{} is '{}', which is not a number of days. Unset it or give it a whole \
             number.",
            name, value
        )
    })
}

fn parse_flag(name: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "{} is '{}', which is not 'true' or 'false'. Those two spellings are the \
             whole vocabulary, the same way the YAML files spell a boolean.",
            name, other
        )),
    }
}

fn apply_flags(config: &mut Config, flags: &Overrides) {
    if let Some(trunk) = &flags.trunk {
        set_str(&mut config.trunk, trunk, Layer::Flag);
    }
    if let Some(path) = &flags.plan_path {
        // Verbatim, relative or not, because this slot records *what the flag
        // said*, and two readers want that rather than a resolved store.
        // `forgectl`'s `flags_from` rebuilds an `Overrides` out of an
        // already-resolved `Config` by picking up whatever is stamped
        // `Layer::Flag`, so that a setter which rewrites `.forgectl.yaml` can
        // re-resolve and still have `--db` out-vote the file it just wrote —
        // a value rewritten here would go back out as a flag nobody typed.
        // `resolve_from_process` reads the same raw value to find the project
        // root near a store named from outside any working tree.
        //
        // It is emphatically not the path anything opens. That is
        // `config.store_path`, which `plan_store_path` anchors at this
        // process's working directory before any consumer sees it: a store
        // that stayed relative is resolved twice — once by the OS starting the
        // child, once by `git -C <store>` from inside where it landed — and
        // names a directory that is not there. The six subprocess hand-offs
        // inherit this process's working directory, so a relative value would
        // happen to survive *them*; it is git that it does not survive.
        config.plan_path = Resolved {
            value: Some(path.clone()),
            layer: Layer::Flag,
        };
    }
}

// --- Writing the project file ---

/// Read `<root>/.forgectl.yaml`, apply `edit`, and write it back. The only
/// writer of either file.
///
/// Three properties, and each of them is a refusal rather than a best effort:
///
/// - **A file this build cannot own is not rewritten.** A newer
///   `format_version` means keys this build would drop, so the edit is refused
///   and the file is left exactly as it was.
/// - **A file this build cannot read is not rewritten.** The full
///   [`ProjectConfig::parse`] runs first, misplaced-key check included, so
///   `set-ci-command` cannot launder a broken file into a well-formed one that
///   silently lost a setting.
/// - **The write is atomic.** Same staging-plus-rename the plan files get: a
///   config file truncated by a full disk is a repo whose trunk just became
///   `main`.
///
/// The file is re-rendered whole, so comments and hand-chosen key order are
/// **not** preserved. That is a real cost and it is accepted deliberately: the
/// alternative is a comment-preserving YAML editor, which is new machinery
/// with its own nested-key failure mode, and every file the plan store writes
/// already works this way. Unknown keys cannot be lost, because at this
/// build's version they are refused on read and above it nothing is written.
pub fn update_project<F>(root: &Path, edit: F) -> Result<PathBuf, String>
where
    F: FnOnce(&mut ProjectConfig),
{
    let path = ProjectConfig::path_in(root);
    let mut config = match read_optional(&path)? {
        Some(text) => {
            let declared = declared_version(&text);
            if declared > CONFIG_FORMAT_VERSION {
                return Err(format!(
                    "{} is at format version {} and this forgectl writes version {}. \
                     Rewriting it would drop the keys this build does not know about. \
                     Upgrade forgectl, or edit the file by hand.",
                    path.display(),
                    declared,
                    CONFIG_FORMAT_VERSION
                ));
            }
            ProjectConfig::parse_named(&text, &path.display().to_string())?
        }
        None => ProjectConfig::default(),
    };
    edit(&mut config);
    config.format_version = CONFIG_FORMAT_VERSION;
    // Validate what we are about to write, so a bad edit fails here rather
    // than at the next command's load, with the file already on disk.
    config.validate(&path.display().to_string())?;
    let text = config.render()?;
    crate::plan::write_atomically(&path, &text)?;
    Ok(path)
}

// --- Tests ---

#[cfg(test)]
mod tests {
    include!("config_tests/resolution.rs");
}

#[cfg(test)]
mod flowd_layout_tests {
    include!("config_tests/flowd_layout.rs");
}
