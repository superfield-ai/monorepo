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

use serde::Deserialize;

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
pub(crate) const ENV_NAMES: &[&str] = &[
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

pub(crate) const ENV_TRUNK: &str = "FORGECTL_TRUNK";
pub(crate) const ENV_CI_COMMAND: &str = "FORGECTL_CI_COMMAND";
pub(crate) const ENV_DB: &str = "FORGECTL_DB";
pub(crate) const ENV_ARBITER: &str = "FORGECTL_ARBITER";
pub(crate) const ENV_SANDBOX_IMAGE: &str = "FORGECTL_SANDBOX_IMAGE";
pub(crate) const ENV_NODE_KEY_PATH: &str = "FORGECTL_NODE_KEY_PATH";
pub(crate) const ENV_NODE_LABEL: &str = "FORGECTL_NODE_LABEL";
/// The variable that already carried the caller's identity. This feature makes
/// it the environment layer of `agent_name` rather than a one-off read, so a
/// global `agent_name:` becomes the default and the variable still wins.
pub(crate) const ENV_AGENT: &str = "FORGECTL_AGENT";
pub(crate) const ENV_STATE_DIR: &str = "FORGECTL_STATE_DIR";
pub(crate) const ENV_CLUSTER_SECRET_ENV: &str = "FORGECTL_CLUSTER_SECRET_ENV";
pub(crate) const ENV_LOG_RETENTION_DAYS: &str = "FORGECTL_LOG_RETENTION_DAYS";
pub(crate) const ENV_LOG_GREP_HORIZON_DAYS: &str = "FORGECTL_LOG_GREP_HORIZON_DAYS";
pub(crate) const ENV_LOG_COMPRESS_BEYOND_HORIZON: &str = "FORGECTL_LOG_COMPRESS_BEYOND_HORIZON";
// The caller sets this variable and so chooses the daemon that answers gate requests: the gate is advisory on a
// developer host (CTL-N-5, `forgectl-gate-authority-not-caller-chosen`). Only `merge-feature` and `force-close` still ask flowd.
pub(crate) const ENV_FLOWD_SOCKET: &str = "FLOWD_SOCKET";
pub(crate) const ENV_FLOWD_ENDPOINT: &str = "FLOWD_ENDPOINT";
pub(crate) const ENV_FLOWD_INSTALLATION: &str = "FLOWD_INSTALLATION";
pub(crate) const ENV_FLOWD_TRUST_FILE: &str = "FLOWD_TRUST_FILE";
pub(crate) const ENV_FLOWD_CREDENTIAL_FILE: &str = "FLOWD_CREDENTIAL_FILE";
pub(crate) const ENV_FLOWD_TOKEN: &str = "FLOWD_TOKEN";
pub(crate) const ENV_FLOWD_TLS_DOMAIN: &str = "FLOWD_TLS_DOMAIN";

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

// --- The project and global files ---
//
// The serde shapes live in `crate::config_sections`; the layer appliers in
// `crate::config_layers`. Both are pure moves to stay under the per-file
// ceiling (`tests/source_layout.rs`).
pub(crate) use crate::config_layers::{apply_env, apply_flags, apply_global, apply_project};
pub use crate::config_sections::*;
pub(crate) use crate::config_sections::{current_config_version, default_grep_horizon_days};

// --- Which keys belong to which layer ---
//
// The inventories and the `Which` enum live in `crate::config_keys` — a pure
// data-and-enum extraction with no behaviour moved, made purely to stay under
// this workspace's per-file navigation ceiling (`tests/source_layout.rs`).
use crate::config_keys::{
    check_layer_keys, no_empty_entries, validate_branch, validate_env_pointer, Which,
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
        no_empty_entries(&self.release_tag_patterns, "release_tag_patterns", file)?;
        // A pattern reaches `git tag --list` as an argument: one that starts
        // with '-' would be read as an option, never as a tag glob.
        if let Some(bad) = self
            .release_tag_patterns
            .iter()
            .find(|p| p.starts_with('-') || p.chars().any(char::is_whitespace))
        {
            return Err(format!(
                "{} has '{}' in 'release_tag_patterns'. A tag glob may not start with '-' \
                 or hold whitespace.",
                file, bad
            ));
        }
        no_empty_entries(&self.ci.required_checks, "ci.required_checks", file)?;
        for profile in &self.ci.profiles {
            crate::ci_profile::validate_triggers(profile, file)?;
        }
        for entry in &self.ci.groups {
            if entry.group.trim().is_empty() || entry.command.trim().is_empty() {
                return Err(format!(
                    "{} has a 'ci.groups' entry with an empty 'group' or 'command'.",
                    file
                ));
            }
        }
        validate_workflow_ref(&self.ci.workflow, file)?;
        if !self.ci.command.is_empty() && !self.ci.workflow.is_empty() {
            return Err(format!(
                "{} sets both 'ci.command' and 'ci.workflow', which are two answers to \
                 one question: '{}' as the single step, or the run steps of the flow file \
                 '{}'. Keep one of them.",
                file, self.ci.command, self.ci.workflow
            ));
        }
        capability_names::validate_names(&self.ci.capabilities, file, None)?;
        crate::ci_backend::validate_ci(&self.ci, &self.sandbox.image, file)?;
        crate::ci_prefetch::validate(&self.ci).map_err(|why| format!("{file} {why}"))?;
        crate::cache::validate_mounts(&self.ci.cache)
            .map_err(|why| format!("{} ci.cache: {}", file, why))?;
        for check in &self.ci.required_checks {
            // The step ids live in the flow file, which this parse does not
            // read, so a project that names one cannot be checked here.
            let declared_in_workflow = !self.ci.workflow.is_empty();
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
                    if self.ci.command.is_empty() {
                        "'ci.workflow' names no flow file and 'ci.command' is not set either."
                            .to_string()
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

/// Lives in [`crate::flowd_layout`]; re-exported so callers name it here.
pub use crate::flowd_layout::{FlowdLayout, XdgEnv, NO_USER_LAYOUT_REFUSAL};

// --- Resolution ---

/// The resolved view every consumer reads: one value per key, each stamped
/// with the layer that supplied it.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    // Project-sourced.
    pub trunk: Resolved<String>,
    pub ci_command: Resolved<String>,
    pub ci_capabilities: Resolved<Vec<String>>,
    /// See [`CiSection::sandbox`].
    pub ci_sandbox: Resolved<Vec<String>>,
    /// See [`CiSection::require`].
    pub ci_require: Resolved<String>,
    /// See [`CiSection::cache`].
    pub ci_cache: Resolved<Vec<crate::cache::CacheMount>>,
    /// See [`CiSection::prefetch`].
    pub ci_prefetch: Resolved<Vec<crate::ci_prefetch::PrefetchEntry>>,
    /// `ci.profiles` (`ci-docs-only-profile`); empty means no light profile.
    pub ci_profiles: Resolved<Vec<crate::ci_profile::CiProfile>>,
    /// `ci.workflow`: the repository path of the gate flow file. Empty is unset.
    pub ci_workflow: Resolved<String>,
    pub required_checks: Resolved<Vec<String>>,
    /// Image `run-ci`/`ci-exec` confine the CI command in. Empty means "fall
    /// back to `sandbox_image`" — see [`Config::effective_ci_image`], the one
    /// place that fallback happens, so a resolved-but-unset value here is not
    /// itself "no image configured".
    pub ci_image: Resolved<String>,
    /// See [`CiSection::image_contexts`].
    pub ci_image_contexts: Resolved<Vec<String>>,
    /// The node's grant of named build contexts (global `build_contexts`).
    pub build_context_grants: Resolved<std::collections::BTreeMap<String, String>>,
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
    /// See [`CiSection::oci_registry`].
    pub ci_oci_images: Resolved<Vec<String>>,
    /// Where to look for forge-rustc-cache instead of forgectl's own
    /// directory. Not a config key: a seam for tests only.
    pub rustc_cache_bin_dir: Option<PathBuf>,
    pub ci_max_concurrent: Resolved<Option<usize>>,
    pub ci_cpu_headroom: Resolved<f64>,
    pub ci_memory_headroom: Resolved<f64>,
    /// See [`CiSection::memory_flag_basis`].
    pub ci_memory_flag_basis: Resolved<MemoryFlagBasis>,
    pub ci_disk_headroom: Resolved<f64>,
    pub ci_cache_budget_bytes: Resolved<u64>,
    pub ci_min_free_disk_bytes: Resolved<u64>,
    pub ci_cache_sweep_idle_days: Resolved<u64>,
    pub ci_cache_sweep_keep_runs: Resolved<usize>,
    pub ci_pessimistic_cpu_millicores: Resolved<u64>,
    pub ci_pessimistic_memory_bytes: Resolved<u64>,
    pub ci_pessimistic_disk_bytes: Resolved<u64>,
    pub peers: Resolved<Vec<String>>,
    /// See [`ProjectConfig::release_tag_patterns`].
    pub release_tag_patterns: Resolved<Vec<String>>,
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
    /// decision to a socket of its own choosing. Defaults to the same-user
    /// layout's socket ([`FlowdLayout::user`]: under `$XDG_RUNTIME_DIR`, or
    /// under `$XDG_STATE_HOME` when there is none), never a system path, when
    /// no layer sets one. See [`GlobalConfig::flowd`].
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
            ci_sandbox: Resolved::default_of(Vec::new()),
            ci_require: Resolved::default_of(String::new()),
            ci_cache: Resolved::default_of(Vec::new()),
            ci_prefetch: Resolved::default_of(Vec::new()),
            ci_profiles: Resolved::default_of(Vec::new()),
            ci_workflow: Resolved::default_of(String::new()),
            required_checks: Resolved::default_of(Vec::new()),
            ci_image: Resolved::default_of(String::new()),
            ci_image_contexts: Resolved::default_of(Vec::new()),
            build_context_grants: Resolved::default_of(Default::default()),
            ci_env: Resolved::default_of(Vec::new()),
            ci_docker_args: Resolved::default_of(Vec::new()),
            ci_require_test_evidence: Resolved::default_of(false),
            ci_rustc_cache: Resolved::default_of(false),
            ci_oci_images: Resolved::default_of(Vec::new()),
            rustc_cache_bin_dir: None,
            ci_max_concurrent: Resolved::default_of(None),
            ci_cpu_headroom: Resolved::default_of(0.25),
            ci_memory_headroom: Resolved::default_of(0.25),
            ci_memory_flag_basis: Resolved::default_of(MemoryFlagBasis::DockerStats),
            ci_disk_headroom: Resolved::default_of(0.10),
            ci_cache_budget_bytes: Resolved::default_of(crate::cache_budget::DEFAULT_BUDGET_BYTES),
            ci_min_free_disk_bytes: Resolved::default_of(
                crate::cache_budget::DEFAULT_MIN_FREE_BYTES,
            ),
            ci_cache_sweep_idle_days: Resolved::default_of(crate::target_sweep::DEFAULT_IDLE_DAYS),
            ci_cache_sweep_keep_runs: Resolved::default_of(crate::target_sweep::DEFAULT_KEEP_RUNS),
            ci_pessimistic_cpu_millicores: Resolved::default_of(1000),
            ci_pessimistic_memory_bytes: Resolved::default_of(2 * 1024 * 1024 * 1024),
            ci_pessimistic_disk_bytes: Resolved::default_of(1024 * 1024 * 1024),
            peers: Resolved::default_of(Vec::new()),
            release_tag_patterns: Resolved::default_of(Vec::new()),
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
    /// Hashes `ci_command`, `ci_capabilities`, the `ci.workflow` path,
    /// `ci_env`, and `ci_docker_args`.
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
        bytes.extend(self.ci_workflow.value.as_bytes());
        bytes.push(0);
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
            max_visits: None,
            max_visits_outcome: None,
            wait: None,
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
        // `flowd-ci-prefetch-step`: only when set, so every existing hash holds.
        if !self.ci_prefetch.value.is_empty() {
            encoded.extend(b"\0prefetch\0");
            encoded.extend(serde_json::to_vec(&self.ci_prefetch.value).unwrap_or_default());
        }
        fnv1a_hex(&encoded)
    }
}

/// `ci.workflow` names a file inside the repository: relative, and never
/// leaving it.
fn validate_workflow_ref(path: &str, file: &str) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    if path.trim() != path
        || path.starts_with('/')
        || path.split('/').any(|part| part.is_empty() || part == "..")
    {
        return Err(format!(
            "{file} sets 'ci.workflow' to {path:?}, which is not a repository-relative path to \
             a flow file, such as `.forgectl/gate.yaml`."
        ));
    }
    Ok(())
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

/// The CI workflow hash a project file computes with no environment or flag
/// layer, which is all a daemon can see of a checkout it did not start in.
/// `None` is a commit with no project file, and computes the default hash.
/// `merge-feature` checks a caller's hash against this one, read from trunk
/// (`gate-hash-from-trunk-config`).
pub fn ci_cost_workflow_hash_of(project_text: Option<&str>) -> Result<String, String> {
    let project = project_text.map(ProjectConfig::parse).transpose()?;
    let config = resolve(
        &Overrides::default(),
        &Env::default(),
        project.as_ref(),
        None,
        None,
    )?;
    Ok(config.ci_cost_workflow_hash())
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
    // XDG_CONFIG_HOME and HOME pick the global config, which also names flowd's socket. The caller chooses it, so the
    // gate stays advisory on a developer host (CTL-N-5).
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
