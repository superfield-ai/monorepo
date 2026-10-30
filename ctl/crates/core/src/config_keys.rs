//! Which top-level and nested keys `.forgectl.yaml`/`~/.config/forgectl/config.yaml`
//! may hold, and which layer each belongs to.
//!
//! Split out of `crate::config` (which reads this) purely to stay under this
//! workspace's per-file navigation ceiling (`tests/source_layout.rs`) — a
//! pure data-and-enum extraction, no behaviour moved. `crate::config::read`/
//! `check_layer_keys` are still the only things that walk a parsed file
//! against these inventories.

// --- Which keys belong to which layer ---

/// The top-level keys `.forgectl.yaml` may hold.
///
/// Sorted, because it is printed in the unknown-key message and because both
/// inventories are searched by `contains`.
pub(crate) const PROJECT_KEYS: &[&str] = &[
    "arbiter",
    "ci",
    "forge_protocol_version",
    "format_version",
    "peers",
    "plan_path",
    "sandbox",
    "sparse",
    "trunk",
];

/// The top-level keys the global config may hold.
///
/// `capability_grants` is deliberately absent, from both this layer's
/// inventory and [`PROJECT_KEYS`]: `flowd-switch-run-executor` moved the
/// operator's allow-list for per-step container capability requests off
/// forgectl's own config entirely, into `/etc/flowd/config.yaml`'s own
/// `capability_grants` section (`docs/technical/daemon.md` §5.1) — a
/// different file, owned by flowd, not forgectl. `check_layer_keys`'s
/// `unknown` path special-cases this exact key so a config still carrying it
/// gets a load-time error naming the new location rather than a generic
/// "unknown key" message, since an operator upgrading from before this
/// feature is the one person certain to hit it.
pub(crate) const GLOBAL_KEYS: &[&str] = &[
    "agent_name",
    "cluster",
    "credentials",
    "flowd",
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
/// checked, because nothing is known about its keys. `ci.cache[]` and
/// `ci.workflow[].cache[]` are two more such unchecked mappings, on purpose:
/// `crate::cache::CacheMount::paths` has no `#[serde(default)]`, so a typo'd
/// key inside a `cache:` entry already fails to deserialize as a missing
/// required field rather than silently vanishing, and the extra inventory
/// entries this would take are not worth the file's remaining line budget.
pub(crate) const PROJECT_SECTIONS: &[(&str, &[&str])] = &[
    (
        "ci",
        &[
            "cache",
            "cache_budget_bytes",
            "cache_sweep_idle_days",
            "cache_sweep_keep_runs",
            "capabilities",
            "command",
            "cpu_headroom",
            "disk_headroom",
            "docker_args",
            "env",
            "evidence_reuse",
            "groups",
            "image",
            "max_concurrent",
            "memory_headroom",
            "min_free_disk_bytes",
            "oci_registry",
            "pessimistic_cpu_millicores",
            "pessimistic_disk_bytes",
            "pessimistic_memory_bytes",
            "prefetch",
            "profiles",
            "require_independent_review",
            "require_test_evidence",
            "require",
            "required_checks",
            "rustc_cache",
            "sandbox",
            "waive_review",
            "workflow",
        ],
    ),
    (
        "ci.workflow[]",
        &["cache", "capabilities", "name", "run", "secrets"],
    ),
    ("ci.groups[]", &["command", "group"]),
    (
        "ci.evidence_reuse",
        &["barriers", "max_age_hours", "mode", "non_reusable"],
    ),
    ("ci.oci_registry", &["images"]),
    (
        "ci.prefetch[]",
        &[
            "cache",
            "crates",
            "image",
            "manifest",
            "run",
            "sha256",
            "toolchain",
        ],
    ),
    (
        "ci.profiles[]",
        &[
            "capabilities",
            "command",
            "name",
            "on_tag",
            "schedule",
            "secrets",
            "when_only",
        ],
    ),
    ("sandbox", &["image"]),
    ("sparse", &["shared"]),
];

/// The same, for the global file.
pub(crate) const GLOBAL_SECTIONS: &[(&str, &[&str])] = &[
    ("cluster", &["secret_env"]),
    ("credentials", &["env"]),
    (
        "flowd",
        &[
            "credential_file",
            "endpoint",
            "installation",
            "socket",
            "tls_domain",
            "token",
            "trust_file",
            "v1_downgrade",
            "v1_migration_expires_at",
        ],
    ),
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
pub(crate) enum Which {
    Project,
    Global,
}

impl Which {
    /// The top-level inventory of this layer, and of the other one.
    pub(crate) fn inventories(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Which::Project => (PROJECT_KEYS, GLOBAL_KEYS),
            Which::Global => (GLOBAL_KEYS, PROJECT_KEYS),
        }
    }

    pub(crate) fn sections(self) -> &'static [(&'static str, &'static [&'static str])] {
        match self {
            Which::Project => PROJECT_SECTIONS,
            Which::Global => GLOBAL_SECTIONS,
        }
    }

    /// How this layer names itself in the unknown-key message.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Which::Project => "project",
            Which::Global => "global",
        }
    }
}

use crate::config::{GLOBAL_CONFIG_DISPLAY, PROJECT_CONFIG_NAME};
use crate::plan::yaml;
use serde::Deserialize;
use std::collections::BTreeMap;

/// All offenders are reported at once, sorted by path: a file with three
/// mistakes should cost one round trip, not three.
pub(crate) fn check_layer_keys(text: &str, file: &str, which: Which) -> Result<(), String> {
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
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Shape {
    Map(BTreeMap<String, Shape>),
    Seq(Vec<Shape>),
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
        if path.is_empty() && key == "capability_grants" {
            return format!(
                "{} sets 'capability_grants', which is no longer a forgectl config key. \
                 Capability grants live in flowd's own config.yaml 'capability_grants' \
                 section now (docs/technical/daemon.md \u{a7}5.1) \u{2014} flowd's config, not \
                 forgectl's. Move it there and remove it from {}.",
                self.file, self.file
            );
        }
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

pub(crate) fn no_empty_entries(values: &[String], field: &str, file: &str) -> Result<(), String> {
    if values.iter().any(String::is_empty) {
        return Err(format!(
            "{} has an empty entry in '{}'. An empty value is not a setting, and it is \
             almost always a stray '-' left behind by an edit.",
            file, field
        ));
    }
    Ok(())
}

pub(crate) fn validate_branch(branch: &str, file: &str) -> Result<(), String> {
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

pub(crate) fn validate_env_pointer(name: &str, what: &str, file: &str) -> Result<(), String> {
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

pub(crate) fn quoted_list<'a>(values: impl Iterator<Item = &'a str>) -> String {
    values
        .map(|v| format!("'{}'", v))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `flowd.v1_downgrade` is `allow` (the default, also spelled empty) or `refuse`.
pub(crate) fn check_v1_downgrade(value: &str, file: &str) -> Result<(), String> {
    match value {
        "" | "allow" | "refuse" => Ok(()),
        other => Err(format!(
            "{file} sets 'flowd.v1_downgrade' to '{other}', which is neither 'allow' nor 'refuse'."
        )),
    }
}
