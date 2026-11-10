use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Where content is read from. Exactly one of the two: a committed revision
/// (read through `git`, never from the checkout) or a working tree whose
/// files are hashed into a snapshot digest and labelled mutable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// Content at `commit` inside the git repository at `repo`.
    Revision { repo: PathBuf, commit: String },
    /// Content as it currently sits on disk under `root`.
    WorkingTree { root: PathBuf },
}

/// One instruction file in precedence order (first entry wins conflicts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionRoot {
    /// Path relative to the source root, `/`-separated.
    pub path: String,
    /// A required root that is missing, denied or over budget is an error.
    #[serde(default = "default_true")]
    pub required: bool,
}

fn default_true() -> bool {
    true
}

/// The task the context is assembled for. Supplied by the caller (workctl
/// reads it from the forgectl ledger); contextctl never looks it up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    /// Revision of the spec text, part of the cache key.
    pub revision: String,
    /// Spec text delivered to the worker as an instruction-trust item.
    pub text: String,
    /// Declared touchpoints, relative paths, selected as retrieved data.
    #[serde(default)]
    pub touchpoints: Vec<String>,
    /// Relevant test files, relative paths, selected as retrieved data.
    #[serde(default)]
    pub tests: Vec<String>,
}

/// Caller-chosen tokenizer profile. contextctl has no exact tokenizer, so
/// every token count it reports is an estimate derived from byte length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenizerProfile {
    pub name: String,
    /// Average bytes per token used for the estimate. Must be at least 1.
    pub bytes_per_token: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub max_tokens: u64,
    pub tokenizer: TokenizerProfile,
}

impl Budget {
    /// Ceiling estimate of tokens for `bytes` under this profile.
    pub fn estimate_tokens(&self, bytes: u64) -> u64 {
        let per = u64::from(self.tokenizer.bytes_per_token.max(1));
        bytes.div_ceil(per)
    }

    /// Largest byte count whose estimate still fits in `tokens`.
    pub fn bytes_for_tokens(&self, tokens: u64) -> u64 {
        tokens.saturating_mul(u64::from(self.tokenizer.bytes_per_token.max(1)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssembleRequest {
    pub source: Source,
    pub task: TaskSpec,
    /// Instruction files in precedence order.
    #[serde(default)]
    pub instruction_roots: Vec<InstructionRoot>,
    /// Relative directories (or files) retrieved data may come from. An
    /// empty string or `.` allows the whole source. Instruction roots are
    /// their own roots and are exempt from this list.
    #[serde(default)]
    pub source_roots: Vec<String>,
    /// Extra secret globs on top of [`crate::default_secret_globs`].
    #[serde(default)]
    pub deny_globs: Vec<String>,
    pub budget: Budget,
}
