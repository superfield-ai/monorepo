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
            "capabilities",
            "command",
            "cpu_headroom",
            "disk_headroom",
            "docker_args",
            "env",
            "image",
            "max_concurrent",
            "memory_headroom",
            "pessimistic_cpu_millicores",
            "pessimistic_disk_bytes",
            "pessimistic_memory_bytes",
            "require_test_evidence",
            "required_checks",
            "workflow",
        ],
    ),
    (
        "ci.workflow[]",
        &["cache", "capabilities", "name", "run", "secrets"],
    ),
    ("sandbox", &["image"]),
];

/// The same, for the global file.
pub(crate) const GLOBAL_SECTIONS: &[(&str, &[&str])] = &[
    ("cluster", &["secret_env"]),
    ("credentials", &["env"]),
    ("flowd", &["socket"]),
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
