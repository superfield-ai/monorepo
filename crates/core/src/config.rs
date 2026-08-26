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
//! checks, the CI workflow, the log-retention numbers. That silence is
//! deliberate, not an oversight: the features that consume them (peer
//! discovery, the arbiter, the CI log store) land separately, and a key
//! invented later by whoever needs it is a key spelled differently in every
//! file that already exists. What this module refuses to do is *drop* them —
//! an unknown key is an error, so a typo cannot quietly do nothing.
//! `forge_protocol_version` no longer belongs on that silent list:
//! `crate::protocol` is the node that compares it now.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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
const GLOBAL_CONFIG_DISPLAY: &str = "~/.config/forgectl/config.yaml";

/// The node key's name when nothing configures it: beside the config file, the
/// way ssh keeps a key beside the identity that uses it.
const DEFAULT_NODE_KEY_NAME: &str = "node.key";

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
        }
    }
}

/// How this project's CI runs: one command, or named steps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CiSection {
    /// The one-step special case, and the only form anything runs today.
    #[serde(default)]
    pub command: String,
    /// Named steps, for when one command is not enough. Nothing executes these yet.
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
}

/// One named CI step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CiStep {
    pub name: String,
    pub run: String,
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
        }
    }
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

/// The top-level keys `.forgectl.yaml` may hold.
///
/// Sorted, because it is printed in the unknown-key message and because both
/// inventories are searched by `contains`.
const PROJECT_KEYS: &[&str] = &[
    "arbiter",
    "ci",
    "forge_protocol_version",
    "format_version",
    "peers",
    "plan_path",
    "sandbox",
    "trunk",
];

/// The top-level keys the global config may hold.
const GLOBAL_KEYS: &[&str] = &[
    "agent_name",
    "cluster",
    "credentials",
    "format_version",
    "logs",
    "node",
    "sandbox",
    "state_dir",
];

/// The keys each *nested* mapping may hold, addressed by the dotted path a
/// diagnostic prints.
///
/// The two inventories above cover the top level, which is where the layer
/// split lives; these cover everything below it, which is where the typos
/// live. `ci.workflow[]` is one element of the list under `ci.workflow`,
/// spelled with the brackets so a reader is told which thing to go and look
/// at. A mapping with no entry here — an element of `peers`, say — is not
/// checked, because nothing is known about its keys.
const PROJECT_SECTIONS: &[(&str, &[&str])] = &[
    (
        "ci",
        &[
            "command",
            "docker_args",
            "env",
            "image",
            "require_test_evidence",
            "required_checks",
            "workflow",
        ],
    ),
    ("ci.workflow[]", &["name", "run"]),
    ("sandbox", &["image"]),
];

/// The same, for the global file.
const GLOBAL_SECTIONS: &[(&str, &[&str])] = &[
    ("cluster", &["secret_env"]),
    ("credentials", &["env"]),
    (
        "logs",
        &[
            "compress_beyond_horizon",
            "grep_horizon_days",
            "retention_days",
        ],
    ),
    ("node", &["key_path", "label", "labels"]),
    ("sandbox", &["image"]),
];

/// Which file a key came out of, for the two refusal messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Project,
    Global,
}

impl Which {
    /// The top-level inventory of this layer, and of the other one.
    fn inventories(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Which::Project => (PROJECT_KEYS, GLOBAL_KEYS),
            Which::Global => (GLOBAL_KEYS, PROJECT_KEYS),
        }
    }

    fn sections(self) -> &'static [(&'static str, &'static [&'static str])] {
        match self {
            Which::Project => PROJECT_SECTIONS,
            Which::Global => GLOBAL_SECTIONS,
        }
    }

    /// How this layer names itself in the unknown-key message.
    fn word(self) -> &'static str {
        match self {
            Which::Project => "project",
            Which::Global => "global",
        }
    }
}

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
        for step in &self.ci.workflow {
            if step.name.is_empty() || step.run.is_empty() {
                return Err(format!(
                    "{} declares a CI step with an empty 'name' or 'run'. A step with no \
                     name cannot be required and a step with nothing to run cannot go \
                     green, so both halves are mandatory.",
                    file
                ));
            }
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
        Ok(())
    }
}

impl GlobalConfig {
    /// Parse the global file's text, validating it.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::parse_named(text, GLOBAL_CONFIG_DISPLAY)
    }

    fn parse_named(text: &str, file: &str) -> Result<Self, String> {
        let config: GlobalConfig = read(text, file, Which::Global)?;
        config.validate(file)?;
        Ok(config)
    }

    /// Render the global file. Nothing in forgectl writes it today — it is
    /// authored by hand — but the emitter is what the round-trip test uses to
    /// prove no key is silently dropped.
    pub fn render(&self) -> Result<String, String> {
        yaml::emit(self)
    }

    /// Read the global file. A missing file is `Ok(None)`; an operator who has
    /// never written one is the ordinary case.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let Some(text) = read_optional(path)? else {
            return Ok(None);
        };
        Self::parse_named(&text, &path.display().to_string()).map(Some)
    }

    fn validate(&self, file: &str) -> Result<(), String> {
        no_empty_entries(&self.credentials.env, "credentials.env", file)?;
        for name in &self.credentials.env {
            validate_env_pointer(name, "credential pointer", file)?;
        }
        if !self.cluster.secret_env.is_empty() {
            validate_env_pointer(&self.cluster.secret_env, "'cluster.secret_env'", file)?;
        }
        if self.logs.retention_days > 0 && self.logs.grep_horizon_days > self.logs.retention_days {
            return Err(format!(
                "{} keeps CI logs for {} days but sets a grep horizon of {} days. A \
                 horizon outside the retention window describes nothing: no partition \
                 ever lives long enough to be compressed. Lower the horizon, or raise \
                 'logs.retention_days'.",
                file, self.logs.retention_days, self.logs.grep_horizon_days
            ));
        }
        // Equality is the same defect one day short of it, but only once
        // compression is actually asked for. Retention and compression are
        // tested with the same predicate, so a horizon *equal* to the retention
        // window means retention reaches every ordinary partition first and
        // 'logs.compress_beyond_horizon: true' is configuration that can never
        // fire. It is refused only when the flag is set, because the horizon
        // defaults to 30 and refusing it for a file that merely says
        // 'retention_days: 30' would reject a perfectly coherent config over a
        // key its author never wrote.
        if self.logs.compress_beyond_horizon
            && self.logs.retention_days > 0
            && self.logs.grep_horizon_days == self.logs.retention_days
        {
            return Err(format!(
                "{} asks for compression beyond a grep horizon of {} days but keeps CI \
                 logs for exactly {} days. Retention removes a partition on the same day \
                 compression would reach it, so nothing would ever be compressed. Lower \
                 'logs.grep_horizon_days', or raise 'logs.retention_days'.",
                file, self.logs.grep_horizon_days, self.logs.retention_days
            ));
        }
        Ok(())
    }
}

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
/// All offenders are reported at once, sorted by path: a file with three
/// mistakes should cost one round trip, not three.
fn check_layer_keys(text: &str, file: &str, which: Which) -> Result<(), String> {
    let shape: Shape = yaml::parse(text).map_err(|e| format!("{}:\n{}", file, e))?;
    let mut check = KeyCheck {
        file,
        which,
        problems: Vec::new(),
    };
    check.walk(&shape, "");
    if check.problems.is_empty() {
        return Ok(());
    }
    Err(check.problems.join("\n"))
}

/// A configuration file reduced to its shape: which mappings hold which keys,
/// with every scalar collapsed to nothing.
///
/// `untagged` tries the variants in declaration order, so a mapping is a
/// [`Shape::Map`], a list is a [`Shape::Seq`], and everything else is a scalar
/// this check has no opinion about. It is deliberately not the real
/// [`ProjectConfig`], because the whole point is to see the keys serde is
/// about to throw away.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Shape {
    Map(BTreeMap<String, Shape>),
    Seq(Vec<Shape>),
    /// The payload is where serde puts the value it consumed. Nothing reads
    /// it: a scalar's *key* was checked by the mapping that holds it.
    Scalar(#[allow(dead_code)] serde::de::IgnoredAny),
}

/// One walk over one file's shape.
struct KeyCheck<'a> {
    file: &'a str,
    which: Which,
    problems: Vec<String>,
}

impl KeyCheck<'_> {
    fn walk(&mut self, node: &Shape, path: &str) {
        match node {
            Shape::Map(entries) => {
                // A mapping at a path with no inventory is a mapping this
                // build knows nothing about — an element of `peers` if
                // somebody wrote one as a mapping — and guessing at its keys
                // would refuse a file for the wrong reason.
                let Some(allowed) = self.allowed_at(path) else {
                    return;
                };
                for (key, value) in entries {
                    if !allowed.contains(&key.as_str()) {
                        let problem = self.unknown(path, key, allowed);
                        self.problems.push(problem);
                        continue;
                    }
                    self.walk(value, &join(path, key));
                }
            }
            Shape::Seq(items) => {
                let path = format!("{}[]", path);
                for item in items {
                    self.walk(item, &path);
                }
            }
            Shape::Scalar(_) => {}
        }
    }

    /// The keys the mapping at `path` may hold. The empty path is the file
    /// itself, whose inventory is the layer's.
    fn allowed_at(&self, path: &str) -> Option<&'static [&'static str]> {
        if path.is_empty() {
            return Some(self.which.inventories().0);
        }
        self.which
            .sections()
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, keys)| *keys)
    }

    fn unknown(&self, path: &str, key: &str, allowed: &[&str]) -> String {
        let (mine, theirs) = self.which.inventories();
        if path.is_empty() && theirs.contains(&key) {
            return misplaced_key(self.file, key, self.which);
        }
        let inventory = if path.is_empty() {
            format!("The {} keys are: {}", self.which.word(), mine.join(", "))
        } else {
            format!("The keys under '{}' are: {}", path, allowed.join(", "))
        };
        format!(
            "{} sets '{}', which forgectl does not know. {}. A key nobody reads is a \
             setting that silently does nothing, which is why this is an error rather \
             than a warning.",
            self.file,
            join(path, key),
            inventory
        )
    }
}

/// The dotted path of `key` inside the mapping at `path`.
fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{}.{}", path, key)
    }
}

/// The two refusals criterion 4 asks for. Each one names the key, the layer it
/// was found in, and the layer it belongs to — and says *why* the split falls
/// where it does, because the rule is not arbitrary and a reader who
/// understands it will not make the mistake twice.
fn misplaced_key(file: &str, key: &str, which: Which) -> String {
    match which {
        Which::Project => format!(
            "{} sets '{}', but '{}' is a global-only key: it belongs to the operator \
             running this node, not to the project, and this file is committed for every \
             clone to read. Move it to {}.",
            file, key, key, GLOBAL_CONFIG_DISPLAY
        ),
        Which::Global => format!(
            "{} sets '{}', but '{}' is a project-only key: every node working on this \
             repository has to agree on it, so it belongs in the committed {} at the code \
             repo root.",
            file, key, key, PROJECT_CONFIG_NAME
        ),
    }
}

/// Read a file that is allowed not to exist.
fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

fn no_empty_entries(values: &[String], field: &str, file: &str) -> Result<(), String> {
    if values.iter().any(String::is_empty) {
        return Err(format!(
            "{} has an empty entry in '{}'. An empty value is not a setting, and it is \
             almost always a stray '-' left behind by an edit.",
            file, field
        ));
    }
    Ok(())
}

/// A branch name is spliced into `git checkout` and `git merge`, so the two
/// shapes that would be read as something other than a branch are refused
/// here rather than at the git call, where the diagnostic is git's.
fn validate_branch(branch: &str, file: &str) -> Result<(), String> {
    if branch.chars().any(char::is_whitespace) || branch.starts_with('-') {
        return Err(format!(
            "{} sets 'trunk' to '{}', which is not a usable branch name: it is spliced \
             into 'git checkout' and 'git merge', so whitespace in it, or a leading '-', \
             would be read as flags rather than as a branch.",
            file, branch
        ));
    }
    Ok(())
}

/// A credential pointer is the *name* of an environment variable and nothing
/// else. The `=` case gets its own sentence because it is not a typo — it is
/// somebody one commit away from publishing a token.
fn validate_env_pointer(name: &str, what: &str, file: &str) -> Result<(), String> {
    if name.contains('=') {
        return Err(format!(
            "{} sets the {} '{}', which carries a value. These are environment variable \
             names, never values: forgectl reads the value from the environment at the \
             moment it needs it, so the secret never lands in a file that gets copied, \
             committed or backed up. Write the name alone and export the value in your \
             shell.",
            file, what, name
        ));
    }
    let mut chars = name.chars();
    let head_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let tail_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !head_ok || !tail_ok {
        return Err(format!(
            "{} sets the {} '{}', which is not a usable environment variable name. A \
             name is a letter or underscore followed by letters, digits and underscores, \
             because that is what a shell can export.",
            file, what, name
        ));
    }
    Ok(())
}

fn quoted_list<'a>(values: impl Iterator<Item = &'a str>) -> String {
    values
        .map(|v| format!("'{}'", v))
        .collect::<Vec<_>>()
        .join(", ")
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

// --- Resolution ---

/// The resolved view every consumer reads: one value per key, each stamped
/// with the layer that supplied it.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    // Project-sourced.
    pub trunk: Resolved<String>,
    pub ci_command: Resolved<String>,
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
            ci_workflow: Resolved::default_of(Vec::new()),
            required_checks: Resolved::default_of(Vec::new()),
            ci_image: Resolved::default_of(String::new()),
            ci_env: Resolved::default_of(Vec::new()),
            ci_docker_args: Resolved::default_of(Vec::new()),
            ci_require_test_evidence: Resolved::default_of(false),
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
            project_root: None,
            project_file: None,
            global_file: None,
            store_path: None,
        }
    }
}

impl Config {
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

    /// A hash of the parts of this project's CI configuration that determine
    /// what running a step actually *means* — `ci-results-keyed-by-config`'s
    /// half of a result's identity that is not the commit and not the image.
    ///
    /// `ci_command` and `ci_workflow` are what runs; `ci_env` and
    /// `ci_docker_args` are named/flagged inputs to the container that can
    /// change a run's outcome without touching either of those. Two fields on
    /// this same struct are deliberately **excluded**, and both exclusions are
    /// load-bearing rather than oversights:
    ///
    /// - `required_checks` says which recorded steps must be green to merge;
    ///   it names nothing about what a step's own execution consists of, so
    ///   toggling a check in or out of that list must not silently invalidate
    ///   every result already recorded for it.
    /// - `ci_image`/`sandbox_image` are tracked as the *other* half of a
    ///   result's key (see [`Self::effective_ci_image`]) — folding it in here
    ///   would collapse "different workflow" and "different image" into one
    ///   indistinguishable hash, which is exactly the distinction
    ///   `docs/technical/multimaster-forge.md` §6 keys a result on.
    ///
    /// Not cryptographic, and not meant to be: like `forge_sandbox`'s content
    /// tag for a built `dockerfile:` image, this only has to change when the
    /// definition does, not resist being forged by anyone who already has
    /// write access to `.forgectl.yaml`.
    pub fn ci_workflow_hash(&self) -> String {
        let mut bytes = Vec::new();
        bytes.extend(self.ci_command.value.as_bytes());
        bytes.push(0);
        for step in &self.ci_workflow.value {
            bytes.extend(step.name.as_bytes());
            bytes.push(0);
            bytes.extend(step.run.as_bytes());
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
    use super::*;

    use crate::plan::test_support::{lock_process_env, scratch_name};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .expect("failed to run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn in_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        let out = f();
        std::env::set_current_dir(previous).unwrap();
        out
    }

    /// A project file with every key set, and each value deliberately awkward:
    /// two workflow steps rather than one, a required check that names the
    /// second of them, a relative plan path, a protocol version that is not
    /// the default. A round trip over this is what proves the keys nothing
    /// consumes yet are still carried rather than quietly dropped.
    fn populated_project() -> ProjectConfig {
        ProjectConfig {
            format_version: CONFIG_FORMAT_VERSION,
            forge_protocol_version: 4,
            trunk: "trunkish".to_string(),
            plan_path: "../elsewhere.plan".to_string(),
            arbiter: "vm-b".to_string(),
            peers: vec![
                "forge@bob:/srv/forge/ctl".to_string(),
                "forge@carol:/srv/forge/ctl".to_string(),
            ],
            ci: CiSection {
                command: String::new(),
                workflow: vec![
                    CiStep {
                        name: "lint".to_string(),
                        run: "cargo clippy --workspace".to_string(),
                    },
                    CiStep {
                        name: "test".to_string(),
                        run: "cargo test --workspace".to_string(),
                    },
                ],
                required_checks: vec!["test".to_string()],
                image: "ci:1".to_string(),
                env: vec!["CI_TOKEN".to_string()],
                docker_args: vec!["-v cargo-cache:/cache/cargo".to_string()],
                require_test_evidence: true,
            },
            sandbox: SandboxSection {
                image: "forge-agent:2".to_string(),
            },
        }
    }

    fn populated_global() -> GlobalConfig {
        GlobalConfig {
            format_version: CONFIG_FORMAT_VERSION,
            node: NodeSection {
                key_path: "/home/l/.config/forgectl/node.key".to_string(),
                label: "vm-b".to_string(),
                labels: vec!["gpu".to_string(), "linux".to_string()],
            },
            agent_name: "lucas".to_string(),
            state_dir: "/var/lib/forgectl".to_string(),
            sandbox: SandboxSection {
                image: "forge-agent:global".to_string(),
            },
            credentials: CredentialsSection {
                env: vec!["ANTHROPIC_API_KEY".to_string(), "GITHUB_TOKEN".to_string()],
            },
            cluster: ClusterSection {
                secret_env: "FORGE_CLUSTER_SECRET".to_string(),
            },
            logs: LogsSection {
                retention_days: 90,
                grep_horizon_days: 14,
                compress_beyond_horizon: true,
            },
        }
    }

    /// The whole precedence rule in one test, on the one key that is valid in
    /// both files — so all five outcomes are reachable without changing which
    /// key is being asked about.
    #[test]
    fn a_key_present_at_several_layers_resolves_by_precedence() {
        let project = ProjectConfig {
            sandbox: SandboxSection {
                image: "from-project".to_string(),
            },
            ..Default::default()
        };
        let global = GlobalConfig {
            sandbox: SandboxSection {
                image: "from-global".to_string(),
            },
            ..Default::default()
        };
        let env = Env::from_pairs(&[(ENV_SANDBOX_IMAGE, "from-env")]);

        // There is no `--image` flag, so the flag layer is exercised by
        // `trunk` below; here the top live layer is the environment.
        let all = resolve(
            &Overrides::default(),
            &env,
            Some(&project),
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(all.sandbox_image.value, "from-env");
        assert_eq!(all.sandbox_image.layer, Layer::Env);

        let no_env = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(no_env.sandbox_image.value, "from-project");
        assert_eq!(no_env.sandbox_image.layer, Layer::Project);

        let no_project = resolve(
            &Overrides::default(),
            &Env::default(),
            None,
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(no_project.sandbox_image.value, "from-global");
        assert_eq!(no_project.sandbox_image.layer, Layer::Global);

        let nothing = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(nothing.sandbox_image.value, "");
        assert_eq!(nothing.sandbox_image.layer, Layer::Default);
        assert!(!nothing.sandbox_image.is_set());
    }

    /// Test-plan item 4, at the layer that decides it: with no `ci.image` set,
    /// `run-ci`/`ci-exec` fall back to the agent's `sandbox.image`
    /// (`docs/technical/universal-isolation.md`: "defaults to the agent
    /// sandbox image when none is set for CI"); with neither, there is nothing
    /// to fall back to and the caller must refuse by name.
    #[test]
    fn effective_ci_image_falls_back_to_the_agent_sandbox_image() {
        let mut config = Config {
            sandbox_image: Resolved {
                value: "agent:1".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(
            config.effective_ci_image(),
            "agent:1",
            "no ci.image set: falls back to sandbox.image"
        );

        config.ci_image = Resolved {
            value: "ci:1".to_string(),
            layer: Layer::Project,
        };
        assert_eq!(
            config.effective_ci_image(),
            "ci:1",
            "ci.image set: it wins over the agent's image"
        );

        assert_eq!(
            Config::default().effective_ci_image(),
            "",
            "neither set: empty, which the caller reads as a refusal to issue"
        );
    }

    /// The half of a result's key that lives in `ci_workflow_hash` changes
    /// when what a step *does* changes, and only then — this is
    /// `ci-results-keyed-by-config`'s AC1 ("keyed by ... workflow definition
    /// hash ... not sha alone"), pinned directly against the method rather
    /// than inferred from the merge-ready gate that consumes it.
    #[test]
    fn workflow_hash_changes_with_the_command() {
        let mut config = Config::default();
        let base = config.ci_workflow_hash();
        config.ci_command = Resolved {
            value: "cargo test --workspace".to_string(),
            layer: Layer::Project,
        };
        let changed = config.ci_workflow_hash();
        assert_ne!(
            base, changed,
            "a different ci_command must hash differently"
        );

        // Same value again: same hash. Not just "different inputs differ" —
        // the whole point is that an *unchanged* config keeps satisfying a
        // result recorded under it.
        let same = Config {
            ci_command: Resolved {
                value: "cargo test --workspace".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(
            changed,
            same.ci_workflow_hash(),
            "the same command must hash the same way every time"
        );
    }

    #[test]
    fn workflow_hash_changes_with_the_named_steps() {
        let mut config = Config::default();
        let base = config.ci_workflow_hash();
        config.ci_workflow = Resolved {
            value: vec![CiStep {
                name: "test".to_string(),
                run: "cargo test".to_string(),
            }],
            layer: Layer::Project,
        };
        assert_ne!(
            base,
            config.ci_workflow_hash(),
            "adding a named step must change the hash"
        );
    }

    /// `required_checks` is *which* results gate a merge, not what any one of
    /// them consists of — grepped straight off `ci_workflow_hash`'s own doc
    /// comment rather than assumed: toggling it must leave every already
    /// recorded result's key exactly as it was.
    #[test]
    fn workflow_hash_is_unaffected_by_required_checks() {
        let mut config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_workflow_hash();
        config.required_checks = Resolved {
            value: vec!["ci".to_string(), "lint".to_string()],
            layer: Layer::Project,
        };
        assert_eq!(
            base,
            config.ci_workflow_hash(),
            "required_checks names which steps gate a merge, not what a step does"
        );
    }

    /// The image is tracked as a separate key component
    /// (`effective_ci_image`), not folded into this hash — otherwise
    /// "different workflow" and "different image" would be indistinguishable.
    #[test]
    fn workflow_hash_is_unaffected_by_the_image() {
        let mut config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_workflow_hash();
        config.ci_image = Resolved {
            value: "rust:1.75".to_string(),
            layer: Layer::Project,
        };
        assert_eq!(base, config.ci_workflow_hash());
    }

    /// `ci.require_test_evidence` reaches `Config` the way every other
    /// project-only key does: unset resolves to the built-in default
    /// (`false`, at `Layer::Default`), and `true` in the project file resolves
    /// to `true` at `Layer::Project` — the layer `Database::check_merge_ready`
    /// reads (`crates/core/src/db.rs`).
    #[test]
    fn require_test_evidence_resolves_from_the_project_file() {
        let unset = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert!(!unset.ci_require_test_evidence.value);
        assert_eq!(unset.ci_require_test_evidence.layer, Layer::Default);

        let project = ProjectConfig {
            ci: CiSection {
                require_test_evidence: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let set = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert!(set.ci_require_test_evidence.value);
        assert_eq!(set.ci_require_test_evidence.layer, Layer::Project);
    }

    /// `node.labels` resolves from the global file, the same layer
    /// `node.label` uses — unset is empty at `Layer::Default`, set is exactly
    /// what the file declared, at `Layer::Global`. This is the set
    /// `runs-on:` is matched against once a step's `peer-status` reads it
    /// back (`forge_core::protocol::announce_labels`).
    #[test]
    fn node_labels_resolves_from_the_global_file() {
        let unset = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert!(unset.node_labels.value.is_empty());
        assert_eq!(unset.node_labels.layer, Layer::Default);

        let global = GlobalConfig {
            node: NodeSection {
                labels: vec!["gpu".to_string(), "linux".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let set = resolve(
            &Overrides::default(),
            &Env::default(),
            None,
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(
            set.node_labels.value,
            vec!["gpu".to_string(), "linux".to_string()]
        );
        assert_eq!(set.node_labels.layer, Layer::Global);
    }

    /// The flag layer's position, pinned on the one key that has a flag.
    #[test]
    fn the_trunk_flag_beats_the_project_file() {
        let project = ProjectConfig {
            trunk: "filed".to_string(),
            ..Default::default()
        };
        let flags = Overrides {
            trunk: Some("flagged".to_string()),
            plan_path: None,
        };
        let config = resolve(
            &flags,
            &Env::from_pairs(&[(ENV_TRUNK, "envish")]),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.trunk.value, "flagged");
        assert_eq!(config.trunk.layer, Layer::Flag);
    }

    /// A wrapper script that interpolates an unset variable produces
    /// `FORGECTL_TRUNK=`, and that must not blank the trunk for one command.
    #[test]
    fn an_empty_env_var_is_not_an_override() {
        let project = ProjectConfig {
            trunk: "filed".to_string(),
            ..Default::default()
        };
        let config = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_TRUNK, "")]),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.trunk.value, "filed");
        assert_eq!(config.trunk.layer, Layer::Project);
    }

    /// Criterion 4, in the direction that matters most: an operator's identity
    /// must not be committed for every clone to read.
    #[test]
    fn a_global_only_key_in_project_config_is_refused_by_name() {
        let err = ProjectConfig::parse("node:\n  label: 'vm-b'\n").unwrap_err();
        assert!(err.contains(PROJECT_CONFIG_NAME), "{}", err);
        assert!(err.contains("'node'"), "{}", err);
        assert!(err.contains("global-only"), "{}", err);
        assert!(err.contains(GLOBAL_CONFIG_DISPLAY), "{}", err);
    }

    /// And the other direction: a trunk set in one operator's home is a trunk
    /// the rest of the fleet never sees.
    #[test]
    fn a_project_only_key_in_global_config_is_refused_by_name() {
        let err = GlobalConfig::parse("trunk: 'main'\n").unwrap_err();
        assert!(err.contains(GLOBAL_CONFIG_DISPLAY), "{}", err);
        assert!(err.contains("'trunk'"), "{}", err);
        assert!(err.contains("project-only"), "{}", err);
        assert!(err.contains(PROJECT_CONFIG_NAME), "{}", err);
    }

    /// Three mistakes should cost one round trip, not three.
    #[test]
    fn every_misplaced_key_is_named_in_one_message() {
        let err = ProjectConfig::parse("node:\n  label: 'vm-b'\nlogs:\n  retention_days: 7\n")
            .unwrap_err();
        assert!(err.contains("'node'"), "{}", err);
        assert!(err.contains("'logs'"), "{}", err);
        assert_eq!(
            err.lines().count(),
            2,
            "one line per offender, and no more: {}",
            err
        );
    }

    /// The two keys that are legal in both files must be refused in neither,
    /// or `sandbox.image` cannot be a project default with a global fallback.
    #[test]
    fn a_key_valid_in_both_layers_is_refused_in_neither() {
        let text = "format_version: 1\nsandbox:\n  image: 'ci:2'\n";
        let project = ProjectConfig::parse(text).unwrap();
        assert_eq!(project.sandbox.image, "ci:2");
        let global = GlobalConfig::parse(text).unwrap();
        assert_eq!(global.sandbox.image, "ci:2");
    }

    /// A file somebody created and has not filled in yet is not a syntax
    /// error: YAML reads it as null, which is not a struct, and refusing it
    /// would make `touch .forgectl.yaml` break every command in the repo.
    #[test]
    fn an_empty_file_is_the_default_one() {
        assert_eq!(ProjectConfig::parse("").unwrap(), ProjectConfig::default());
        assert_eq!(
            ProjectConfig::parse("\n# nothing but a comment\n").unwrap(),
            ProjectConfig::default()
        );
        assert_eq!(GlobalConfig::parse("").unwrap(), GlobalConfig::default());
    }

    /// A typo must not be a setting that silently does nothing.
    #[test]
    fn an_unknown_key_at_our_own_version_is_refused() {
        let err = ProjectConfig::parse("trunk_branch: 'main'\n").unwrap_err();
        assert!(err.contains("'trunk_branch'"), "{}", err);
        assert!(err.contains("does not know"), "{}", err);
        for key in PROJECT_KEYS {
            assert!(
                err.contains(key),
                "the message must list '{}': {}",
                key,
                err
            );
        }
    }

    /// The same rule one level down, which is where it used to stop holding:
    /// serde drops an unknown *field* without a word, so `ci.comand` parsed
    /// cleanly and `run-ci` then reported no CI command at all.
    #[test]
    fn a_typo_inside_a_section_is_refused_by_its_full_path() {
        let err = ProjectConfig::parse("ci:\n  comand: 'make'\n").unwrap_err();
        assert!(err.contains("'ci.comand'"), "{}", err);
        assert!(err.contains("The keys under 'ci' are:"), "{}", err);
        assert!(err.contains("command"), "{}", err);

        let err = ProjectConfig::parse("sandbox:\n  image: 'ci:2'\n  args: []\n").unwrap_err();
        assert!(err.contains("'sandbox.args'"), "{}", err);

        let err = GlobalConfig::parse("logs:\n  retention: 5\n").unwrap_err();
        assert!(err.contains("'logs.retention'"), "{}", err);
        assert!(err.contains("retention_days"), "{}", err);

        let err = GlobalConfig::parse("node:\n  keypath: '/x'\n").unwrap_err();
        assert!(err.contains("'node.keypath'"), "{}", err);
    }

    /// A list of mappings is walked too: a workflow step is the one place a
    /// third level of keys exists.
    #[test]
    fn a_typo_inside_a_workflow_step_is_refused() {
        let err = ProjectConfig::parse(
            "ci:\n  workflow:\n    - name: 'test'\n      run: 'make'\n      shel: 'bash'\n",
        )
        .unwrap_err();
        assert!(err.contains("'ci.workflow[].shel'"), "{}", err);
        assert!(
            err.contains("The keys under 'ci.workflow[]' are:"),
            "{}",
            err
        );
    }

    /// The writer re-renders the whole struct, which is only safe because a
    /// key it cannot represent was refused on the way in. Before the nested
    /// check that was false: `sandbox.args` loaded as nothing and the first
    /// `set-ci-command` deleted it.
    #[test]
    fn a_nested_key_the_writer_could_not_keep_is_refused_before_it_is_rewritten() {
        let root = scratch("forgectl-config-nested-unknown");
        let original = "sandbox:\n  image: 'forge:1'\n  args:\n    - '--net=none'\n";
        std::fs::write(ProjectConfig::path_in(&root), original).unwrap();

        let err = update_project(&root, |p| p.ci.command = "make check".to_string()).unwrap_err();
        assert!(err.contains("'sandbox.args'"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(ProjectConfig::path_in(&root)).unwrap(),
            original,
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A newer forgectl is entitled to have added a key, or moved one between
    /// layers. Such a file still loads; what it loses is the right to be
    /// rewritten, which `update_project` enforces.
    #[test]
    fn a_config_file_from_a_newer_forgectl_still_loads() {
        let config =
            ProjectConfig::parse("format_version: 99\ntrunk: 'x'\nnode:\n  label: 'vm-b'\n")
                .expect("a newer file must load");
        assert_eq!(config.trunk, "x");
        assert_eq!(config.format_version, 99);

        // And the tolerance reaches all the way down, for the same reason: a
        // key added inside a section by a later build is not this build's
        // business either.
        let config =
            ProjectConfig::parse("format_version: 99\nci:\n  command: 'make'\n  shell: 'bash'\n")
                .expect("a newer file must load, nested keys and all");
        assert_eq!(config.ci.command, "make");
    }

    /// Criterion 6: single-player needs no setup, so no files at all is a
    /// complete, working answer rather than a prompt.
    #[test]
    fn a_repo_with_no_project_config_falls_back_to_defaults() {
        let config = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(config.trunk.value, "main");
        assert_eq!(config.trunk.layer, Layer::Default);
        assert_eq!(config.ci_command.value, "");
        assert_eq!(config.forge_protocol_version.value, 1);
        assert_eq!(config.plan_path.value, None);
        assert_eq!(config.log_retention_days.value, 0, "keep logs forever");
        assert_eq!(config.log_grep_horizon_days.value, 30);
        assert!(!config.log_compress_beyond_horizon.value);
        assert!(config.peers.value.is_empty());
        assert_eq!(config.project_file, None);
        assert_eq!(config.global_file, None);
    }

    /// Every project key survives being written and read back — including the
    /// six that nothing consumes yet, which are exactly the ones a careless
    /// change would drop without any test noticing.
    #[test]
    fn every_project_key_survives_a_write() {
        let value = populated_project();
        let text = value.render().unwrap();
        let back = ProjectConfig::parse(&text).unwrap();
        assert_eq!(back, value, "rendered as:\n{}", text);
    }

    #[test]
    fn every_global_key_survives_a_write() {
        let value = populated_global();
        let text = value.render().unwrap();
        let back = GlobalConfig::parse(&text).unwrap();
        assert_eq!(back, value, "rendered as:\n{}", text);
    }

    /// The bytes a fresh `.forgectl.yaml` is created with. Pinned, because a
    /// change in the emitter's defaults would rewrite the file in every repo
    /// that has one and bury the real edit in the diff.
    #[test]
    fn a_default_project_file_renders_to_exactly_these_bytes() {
        assert_eq!(
            ProjectConfig::default().render().unwrap(),
            "format_version: 1\n\
             forge_protocol_version: 1\n\
             trunk: ''\n\
             plan_path: ''\n\
             arbiter: ''\n\
             peers: []\n\
             ci:\n  \
             command: ''\n  \
             workflow: []\n  \
             required_checks: []\n  \
             image: ''\n  \
             env: []\n  \
             docker_args: []\n  \
             require_test_evidence: false\n\
             sandbox:\n  \
             image: ''\n"
        );
    }

    #[test]
    fn a_command_and_a_workflow_are_two_answers_to_one_question() {
        let err = ProjectConfig::parse(
            "ci:\n  command: 'make'\n  workflow:\n    - name: 'test'\n      run: 'make test'\n",
        )
        .unwrap_err();
        assert!(err.contains("'ci.command'"), "{}", err);
        assert!(err.contains("'ci.workflow'"), "{}", err);
        assert!(err.contains("'make'"), "{}", err);
    }

    #[test]
    fn a_required_check_must_name_a_declared_step() {
        let err = ProjectConfig::parse(
            "ci:\n  workflow:\n    - name: 'test'\n      run: 'make test'\n  \
             required_checks:\n    - 'lint'\n",
        )
        .unwrap_err();
        assert!(err.contains("'lint'"), "{}", err);
        assert!(
            err.contains("'test'"),
            "the declared steps must be listed: {}",
            err
        );
    }

    /// `ci-results-keyed-by-config` review finding (blocker): a plain
    /// `ci.command` plus `required_checks: ['ci']` is the ONLY shape a real
    /// `run_ci` execution can ever satisfy — `run_ci` desugars `ci.command`
    /// into a single step it always writes a result for under the literal
    /// name `"ci"` (`crates/workflow/src/lib.rs`, `record.step = "ci"`) and
    /// never executes a single `ci.workflow` step. Before this fix, `validate`
    /// rejected exactly this shape because `"ci"` named no declared
    /// `ci.workflow` step, making criterion 5 ("required checks... actually
    /// gates a merge") undeliverable through any config that passes
    /// validation. This must parse.
    #[test]
    fn a_plain_ci_command_can_require_its_own_implicit_check() {
        let config = ProjectConfig::parse(
            "forge_protocol_version: 1\n\
             ci:\n  command: 'cargo test'\n  required_checks:\n    - 'ci'\n",
        )
        .unwrap();
        assert_eq!(config.ci.command, "cargo test");
        assert_eq!(config.ci.required_checks, vec!["ci".to_string()]);
    }

    /// The flip side: a plain `ci.command` still cannot satisfy a required
    /// check under any OTHER name, because `run_ci` only ever writes a result
    /// named `"ci"`. Naming anything else must still be refused.
    #[test]
    fn a_plain_ci_command_cannot_require_any_other_check_name() {
        let err = ProjectConfig::parse(
            "ci:\n  command: 'cargo test'\n  required_checks:\n    - 'lint'\n",
        )
        .unwrap_err();
        assert!(err.contains("'lint'"), "{}", err);
        assert!(
            err.contains("'ci.command' is set"),
            "the message should explain the plain-command case: {}",
            err
        );
    }

    /// The pointer rule, in the direction that leaks: a value in the file is a
    /// secret in a backup.
    #[test]
    fn a_credential_pointer_is_a_name_and_never_a_value() {
        let err = GlobalConfig::parse("credentials:\n  env:\n    - 'TOKEN=abc'\n").unwrap_err();
        assert!(err.contains("'TOKEN=abc'"), "{}", err);
        assert!(err.contains("names, never values"), "{}", err);

        let ok = GlobalConfig::parse("credentials:\n  env:\n    - 'ANTHROPIC_API_KEY'\n").unwrap();
        assert_eq!(ok.credentials.env, vec!["ANTHROPIC_API_KEY".to_string()]);
    }

    #[test]
    fn a_grep_horizon_outside_the_retention_window_is_refused() {
        let err = GlobalConfig::parse("logs:\n  retention_days: 7\n  grep_horizon_days: 30\n")
            .unwrap_err();
        assert!(err.contains(" 7 days"), "{}", err);
        assert!(err.contains(" 30 days"), "{}", err);

        // Keeping logs forever is the default, and any horizon is inside it.
        GlobalConfig::parse("logs:\n  retention_days: 0\n  grep_horizon_days: 365\n").unwrap();
    }

    /// A horizon *equal* to the retention window is the same defect one day
    /// short of it — retention and compression are tested with the same
    /// predicate, so retention reaches an ordinary partition on the very day
    /// compression would have — but only once compression is asked for.
    #[test]
    fn compression_at_exactly_the_retention_window_is_refused_only_when_asked_for() {
        let err = GlobalConfig::parse(
            "logs:\n  retention_days: 7\n  grep_horizon_days: 7\n  compress_beyond_horizon: true\n",
        )
        .unwrap_err();
        assert!(err.contains("nothing would ever be compressed"), "{}", err);

        // Without the flag it is merely a horizon nothing reads, which is the
        // default state of every config that never mentions logs at all.
        GlobalConfig::parse("logs:\n  retention_days: 7\n  grep_horizon_days: 7\n").unwrap();
        // And the horizon defaults to 30, so a file that says only
        // `retention_days: 30` must not be refused over a key it never wrote.
        GlobalConfig::parse("logs:\n  retention_days: 30\n").unwrap();
    }

    /// A number forgectl cannot read is a refusal, not a shrug: ignoring it is
    /// how a node keeps logs forever while its operator believes it prunes.
    #[test]
    fn a_bad_number_in_an_env_var_is_refused_by_name() {
        let err = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_LOG_RETENTION_DAYS, "soon")]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains(ENV_LOG_RETENTION_DAYS), "{}", err);
        assert!(err.contains("'soon'"), "{}", err);

        let err = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_LOG_COMPRESS_BEYOND_HORIZON, "yes")]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("'true' or 'false'"), "{}", err);
    }

    /// The XDG rules, without touching the process environment.
    #[test]
    fn the_global_config_path_follows_xdg() {
        let xdg = OsStr::new("/x/cfg");
        let home = OsStr::new("/home/l");
        assert_eq!(
            global_config_path(Some(xdg), Some(home)),
            Some(PathBuf::from("/x/cfg/forgectl/config.yaml"))
        );
        assert_eq!(
            global_config_path(Some(OsStr::new("relative/cfg")), Some(home)),
            Some(PathBuf::from("/home/l/.config/forgectl/config.yaml")),
            "a relative XDG_CONFIG_HOME is not absolute and must be ignored"
        );
        assert_eq!(
            global_config_path(None, Some(home)),
            Some(PathBuf::from("/home/l/.config/forgectl/config.yaml"))
        );
        assert_eq!(global_config_path(None, None), None);
    }

    /// A project file's relative `plan_path` is anchored at the repo root, so
    /// it means the same thing in every clone.
    #[test]
    fn a_relative_plan_path_is_anchored_at_the_repo_root() {
        let project = ProjectConfig {
            plan_path: "../elsewhere.plan".to_string(),
            ..Default::default()
        };
        let root = Path::new("/srv/code/ctl");
        let config = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            None,
            Some(root),
        )
        .unwrap();
        assert_eq!(
            config.plan_path.value,
            Some(PathBuf::from("/srv/code/ctl/../elsewhere.plan"))
        );
        assert_eq!(config.plan_path.layer, Layer::Project);
    }

    #[test]
    fn update_project_creates_the_file_when_it_is_absent() {
        let root = scratch("forgectl-config-create");
        let path = update_project(&root, |p| p.ci.command = "make".to_string()).unwrap();
        assert_eq!(path, ProjectConfig::path_in(&root));

        let written = ProjectConfig::load(&root).unwrap().expect("a file");
        assert_eq!(written.ci.command, "make");
        assert_eq!(written.format_version, CONFIG_FORMAT_VERSION);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The writer re-renders the whole file, so the keys it did not touch have
    /// to come back out of the struct — including the ones no command reads.
    #[test]
    fn update_project_keeps_the_keys_it_did_not_touch() {
        let root = scratch("forgectl-config-preserve");
        std::fs::write(
            ProjectConfig::path_in(&root),
            populated_project().render().unwrap(),
        )
        .unwrap();

        update_project(&root, |p| p.trunk = "renamed".to_string()).unwrap();

        let back = ProjectConfig::load(&root).unwrap().expect("a file");
        assert_eq!(back.trunk, "renamed");
        assert_eq!(back.peers, populated_project().peers);
        assert_eq!(back.arbiter, "vm-b");
        assert_eq!(back.forge_protocol_version, 4);
        assert_eq!(back.ci.workflow, populated_project().ci.workflow);
        assert_eq!(back.ci.required_checks, vec!["test".to_string()]);
        assert_eq!(back.sandbox.image, "forge-agent:2");
        assert_eq!(back.plan_path, "../elsewhere.plan");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file from the future loads, but rewriting it would silently delete
    /// whatever this build cannot see — so the edit is refused and the bytes
    /// on disk are left alone.
    #[test]
    fn update_project_refuses_a_file_from_a_newer_forgectl() {
        let root = scratch("forgectl-config-newer");
        let original = "format_version: 3\ntrunk: 'x'\nunheard_of: 'keep me'\n";
        std::fs::write(ProjectConfig::path_in(&root), original).unwrap();

        let err = update_project(&root, |p| p.trunk = "y".to_string()).unwrap_err();
        assert!(err.contains("format version 3"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(ProjectConfig::path_in(&root)).unwrap(),
            original,
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `set-ci-command` must not be a way to launder a broken file into a
    /// well-formed one that has lost a setting.
    #[test]
    fn update_project_refuses_a_file_it_could_not_load() {
        let root = scratch("forgectl-config-broken");
        std::fs::write(ProjectConfig::path_in(&root), "node:\n  label: 'vm-b'\n").unwrap();

        let err = update_project(&root, |p| p.ci.command = "make".to_string()).unwrap_err();
        assert!(err.contains("global-only"), "{}", err);
        assert!(
            std::fs::read_to_string(ProjectConfig::path_in(&root))
                .unwrap()
                .contains("vm-b"),
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The project file is branch content, so an agent standing in a linked
    /// worktree must read the worktree's own file — not the main checkout's,
    /// which is what the plan store's anchor would answer.
    #[test]
    fn project_root_prefers_the_worktree_over_the_main_checkout() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-worktree");
        let main = root.join("proj");
        std::fs::create_dir_all(&main).unwrap();
        sh(
            &main,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init && git worktree add -q ../wt-foo -b foo",
        );
        let worktree = root.join("wt-foo");

        let from_worktree = in_dir(&worktree, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&from_worktree).unwrap(),
            std::fs::canonicalize(&worktree).unwrap(),
            "a linked worktree's project file is its own, not the main checkout's"
        );

        let from_main = in_dir(&main, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&from_main).unwrap(),
            std::fs::canonicalize(&main).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The plan checkout is a working tree too, and it is the one working tree
    /// that is never the answer: `git -C "$ROOT.plan" log` is a workflow the
    /// skill teaches, and a `set-default-branch` run from there wrote the
    /// project file into the ledger's checkout, where no clone of the code
    /// repo could ever see it.
    #[test]
    fn the_plan_checkout_is_not_the_project_root() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-in-store");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        sh(
            &code,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );
        std::fs::write(ProjectConfig::path_in(&code), "trunk: 'storeish'\n").unwrap();

        let store = root.join("proj.plan");
        std::fs::create_dir_all(&store).unwrap();
        sh(
            &store,
            "git init -qb plan && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );

        let from_store = in_dir(&store, project_root).expect("the code repo one door over");
        assert_eq!(
            std::fs::canonicalize(&from_store).unwrap(),
            std::fs::canonicalize(&code).unwrap(),
            "standing in the store must resolve to the code repo, not to the store"
        );

        // And the value follows the root, which is the fact that actually
        // breaks: the trunk read from inside the store has to be the one the
        // code repo declares.
        let config = in_dir(&store, || {
            resolve_from_process(&Overrides::default()).unwrap()
        });
        assert_eq!(config.trunk.value, "storeish");
        assert_eq!(config.trunk.layer, Layer::Project);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository that merely *looks* like a store keeps its own project
    /// file: the name alone is not proof, which is why the plan branch has to
    /// be there too.
    #[test]
    fn a_code_repo_named_like_a_store_is_still_a_code_repo() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-lookalike");
        let code = root.join("business.plan");
        std::fs::create_dir_all(&code).unwrap();
        sh(
            &code,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );

        let resolved = in_dir(&code, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&code).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any working tree the store is the only thing that can name the
    /// repository, and a caller that passed `--db` has named one. Without this
    /// the supervisor spawn, a cron run and every `forgectl --db … ` from `/tmp`
    /// silently drop to the built-in `main`.
    #[test]
    fn a_named_store_finds_the_project_file_outside_any_working_tree() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-outside");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(
            ProjectConfig::path_in(&code),
            "trunk: 'develop'\nci:\n  command: 'make ci'\n",
        )
        .unwrap();
        assert!(
            in_dir(&root, project_root).is_none(),
            "this test only says anything if the scratch directory is in no repository"
        );

        let flags = Overrides {
            trunk: None,
            plan_path: Some(root.join("proj.plan")),
        };
        let config = in_dir(&root, || resolve_from_process(&flags).unwrap());
        assert_eq!(config.trunk.value, "develop");
        assert_eq!(config.trunk.layer, Layer::Project);
        assert_eq!(config.ci_command.value, "make ci");
        assert_eq!(config.project_root.as_deref(), Some(code.as_path()));

        // And a store whose repo holds no project file names nothing, rather
        // than claiming the directory next door.
        let flags = Overrides {
            trunk: None,
            plan_path: Some(root.join("unrelated.plan")),
        };
        let config = in_dir(&root, || resolve_from_process(&flags).unwrap());
        assert_eq!(config.trunk.layer, Layer::Default);
        assert_eq!(config.project_root, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any working tree there is still an answer, as long as the store
    /// names a repo that actually holds a project file.
    #[test]
    fn a_store_can_name_the_repo_that_holds_the_project_file() {
        let root = scratch("forgectl-config-near");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(ProjectConfig::path_in(&code), "trunk: 'x'\n").unwrap();

        assert_eq!(project_root_near(&root.join("proj.plan")), Some(code));
        assert_eq!(
            project_root_near(&root.join("other.plan")),
            None,
            "a directory next door is not evidence that it is this store's repo"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
