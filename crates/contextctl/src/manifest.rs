use serde::{Deserialize, Serialize};

/// Trust classification. Derived only from the role the caller assigned to
/// the item, never from file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Instruction hierarchy: declared instruction roots and the task spec.
    Instruction,
    /// Retrieved repository data read from a committed revision.
    RetrievedData,
    /// Retrieved repository data read from a mutable working tree.
    WorkingTreeMutable,
}

/// Where an item's bytes came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provenance {
    /// Read from a committed revision through git.
    Commit { sha: String },
    /// Read from a working tree. `snapshot_digest` hashes every regular file
    /// under the declared roots at assembly time; it is not a commit.
    WorkingTree { snapshot_digest: String },
    /// Supplied directly by the caller (the task spec).
    Caller { revision: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionReason {
    TaskSpec,
    /// Zero-based precedence: lower wins conflicts.
    InstructionRoot {
        precedence: u32,
    },
    DeclaredTouchpoint,
    RelevantTest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncation {
    pub original_bytes: u64,
    pub kept_bytes: u64,
    pub original_tokens_estimate: u64,
    pub kept_tokens_estimate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Position in the bundle, zero-based.
    pub ordinal: u32,
    /// Relative source path, or `task://<id>` for the task spec.
    pub path: String,
    /// SHA-256 of the full (untruncated) content.
    pub content_digest: String,
    pub provenance: Provenance,
    pub reason: SelectionReason,
    pub trust: Trust,
    /// True when the bytes came from a working tree and may change.
    pub mutable: bool,
    /// Bytes delivered in the bundle (after truncation).
    pub bytes: u64,
    /// Estimated tokens delivered; see `Manifest::token_counts_are_estimates`.
    pub tokens_estimate: u64,
    pub truncation: Option<Truncation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OmitReason {
    Missing,
    NotRegularFile,
    NotUtf8,
    OutsideSourceRoots,
    PathDenied { detail: String },
    SecretPattern { pattern: String },
    BudgetExhausted,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Omitted {
    pub path: String,
    pub reason_selected: SelectionReason,
    pub omitted_because: OmitReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetReport {
    pub max_tokens: u64,
    pub tokenizer: String,
    pub bytes_per_token: u32,
    pub used_tokens_estimate: u64,
    pub instruction_tokens_estimate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub policy_version: String,
    pub cache_key: String,
    pub task_id: String,
    pub task_revision: String,
    /// Commit sha, or working-tree snapshot digest.
    pub source_digest: String,
    pub source: Provenance,
    /// Always true: contextctl estimates tokens from byte length.
    pub token_counts_are_estimates: bool,
    pub budget: BudgetReport,
    pub items: Vec<Item>,
    pub omitted: Vec<Omitted>,
}

impl Manifest {
    /// Canonical serialization: pretty JSON with a trailing newline. Field
    /// order is fixed by the struct definitions, so equal manifests produce
    /// byte-identical output.
    pub fn to_json_bytes(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("manifest serializes");
        out.push(b'\n');
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleItem {
    pub ordinal: u32,
    pub path: String,
    pub trust: Trust,
    pub content: String,
}

/// Ordered content matching `Manifest::items` one to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub items: Vec<BundleItem>,
}

impl Bundle {
    pub fn to_json_bytes(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("bundle serializes");
        out.push(b'\n');
        out
    }
}
