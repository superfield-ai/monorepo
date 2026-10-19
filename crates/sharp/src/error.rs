//! Error types for the Sharp crate: the git-backed verbs, the semantic merge,
//! and the legacy Postgres modules behind the `postgres` feature.
//!
//! The exit-code mapping is `docs/git-backed-design.md` §10.

use thiserror::Error;

/// Errors that can be returned by Sharp operations.
#[derive(Debug, Error)]
pub enum SharpError {
    // ── VCS core errors ───────────────────────────────────────────────────────
    /// A database error from sqlx (legacy Postgres modules, `postgres` feature).
    #[cfg(feature = "postgres")]
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),

    /// A repo with the given name was not found.
    #[error("repo not found: {0}")]
    RepoNotFound(String),

    /// A ref with the given name was not found.
    #[error("ref not found: {0}")]
    RefNotFound(String),

    /// A compare-and-swap update of a ref failed because the observed value did
    /// not match the expected value. Exit code 3 (`docs/git-backed-design.md` §10).
    #[error("ref CAS failed for {ref_name}: expected {expected}, observed {observed}")]
    RefCasFailed {
        ref_name: String,
        expected: String,
        observed: String,
    },

    // ── Git-backed verbs (docs/git-backed-design.md §10) ─────────────────────
    /// A verb in the §10 table that is not built yet. Exit code 64.
    #[error("not implemented: {0}")]
    NotImplemented(String),

    /// A verb refused to act (policy, non-fast-forward, size limit). Exit code 2.
    #[error("refused: {0}")]
    Refused(String),

    /// A projection or landing met a dilemma. Exit code 2.
    #[error("dilemma: {0}")]
    Dilemma(String),

    /// Bad command-line input. Exit code 1.
    #[error("usage: {0}")]
    Usage(String),

    /// An error reported by the embedded git library.
    #[error("git: {0}")]
    Git(String),

    /// An object with the given sha256 was not found.
    #[error("object not found: {0}")]
    ObjectNotFound(String),

    /// An episode with the given id was not found.
    #[error("episode not found: {0}")]
    EpisodeNotFound(uuid::Uuid),

    /// An episode is in the wrong state for the requested operation.
    #[error("episode {0} is not open (state: {1})")]
    EpisodeNotOpen(uuid::Uuid, String),

    /// A typed artifact failed validation (e.g. unknown kind, missing content
    /// reference, or malformed provenance).
    #[error("invalid artifact: {0}")]
    InvalidArtifact(String),

    /// An episode redaction request failed validation (e.g. unknown target or
    /// an empty reason).
    #[error("invalid redaction: {0}")]
    InvalidRedaction(String),

    // ── Git interop errors ───────────────────────────────────────────────────
    /// A Git interoperability error (import or export).
    #[error("git interop error: {0}")]
    GitInterop(String),

    // ── Semantic merge errors ─────────────────────────────────────────────────
    /// The rust-analyzer subprocess could not be spawned or communicated with.
    #[error("rust-analyzer subprocess error: {0}")]
    RustAnalyzerProcess(String),

    /// The tsserver-bridge subprocess could not be spawned or communicated with.
    #[error("tsserver-bridge subprocess error: {0}")]
    TsserverBridgeProcess(String),

    /// A JSON-RPC message could not be serialized or deserialized.
    #[error("JSON-RPC protocol error: {0}")]
    Protocol(String),

    /// The LSP request timed out waiting for a response.
    #[error("LSP request timed out after {timeout_ms}ms for method '{method}'")]
    Timeout { method: String, timeout_ms: u64 },

    /// The cargo check command failed, indicating the merge would not compile.
    #[error("cargo check failed: {0}")]
    CargoCheckFailed(String),

    /// The cargo check subprocess could not be spawned or communicated with.
    #[error("cargo check process error: {0}")]
    CargoCheckProcess(String),

    /// A merge was refused because it would produce non-compiling output.
    #[error("merge refused: non-compiling result detected\n{diagnostics}")]
    MergeRefused { diagnostics: String },

    /// A merge was vetoed by a registered pre-merge hook.
    #[error("merge vetoed by hook '{hook}': {reason}")]
    HookVeto { hook: String, reason: String },

    /// I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl SharpError {
    /// The process exit code for this error (`docs/git-backed-design.md` §10).
    pub fn exit_code(&self) -> i32 {
        match self {
            SharpError::RefCasFailed { .. } => 3,
            SharpError::NotImplemented(_) => 64,
            SharpError::Refused(_)
            | SharpError::Dilemma(_)
            | SharpError::MergeRefused { .. }
            | SharpError::HookVeto { .. } => 2,
            _ => 1,
        }
    }

    /// A short stable name for the error class, for the JSON error object.
    pub fn kind(&self) -> &'static str {
        match self {
            #[cfg(feature = "postgres")]
            SharpError::Db(_) => "db",
            SharpError::RepoNotFound(_) => "repo_not_found",
            SharpError::RefNotFound(_) => "ref_not_found",
            SharpError::RefCasFailed { .. } => "ref_cas_failed",
            SharpError::ObjectNotFound(_) => "object_not_found",
            SharpError::EpisodeNotFound(_) => "episode_not_found",
            SharpError::EpisodeNotOpen(_, _) => "episode_not_open",
            SharpError::InvalidArtifact(_) => "invalid_artifact",
            SharpError::InvalidRedaction(_) => "invalid_redaction",
            SharpError::NotImplemented(_) => "not_implemented",
            SharpError::Refused(_) => "refused",
            SharpError::Dilemma(_) => "dilemma",
            SharpError::Usage(_) => "usage",
            SharpError::Git(_) => "gitlib",
            SharpError::GitInterop(_) => "git_interop",
            SharpError::RustAnalyzerProcess(_) => "rust_analyzer_process",
            SharpError::TsserverBridgeProcess(_) => "tsserver_bridge_process",
            SharpError::Protocol(_) => "protocol",
            SharpError::Timeout { .. } => "timeout",
            SharpError::CargoCheckFailed(_) => "cargo_check_failed",
            SharpError::CargoCheckProcess(_) => "cargo_check_process",
            SharpError::MergeRefused { .. } => "merge_refused",
            SharpError::HookVeto { .. } => "hook_veto",
            SharpError::Io(_) => "io",
            SharpError::Json(_) => "json",
        }
    }
}
