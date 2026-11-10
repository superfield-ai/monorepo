//! `contextctl`: deterministic context assembly for agent workers.
//!
//! The assembler takes an explicit source (a committed revision or a
//! working-tree snapshot), a task, instruction roots, allowed source roots and
//! a token budget. It returns a [`Manifest`] describing every selected and
//! omitted item plus an ordered [`Bundle`] of content.
//!
//! Boundaries: this crate owns no scheduling, grants, model calls or secret
//! retrieval. Secrets are excluded at source by path pattern. Trust
//! classification is derived only from the caller's declared role for each
//! item, never from file content, so repository text cannot elevate its own
//! authority.
//!
//! Same inputs produce a byte-identical manifest. The cache key covers the
//! source digest, the task id and spec revision, the selection-policy version
//! and the budget.
//!
//! [`schema`] is the durable domain model (`ctx-domain-model`): versioned,
//! namespace-scoped identities and envelopes with canonical serialization and
//! validation, and no store, network or execution state. The assembler above
//! is unchanged by it.

mod assemble;
pub mod capture;
pub mod changes;
pub mod channel;
#[cfg(feature = "harness")]
pub mod coding;
pub mod compaction;
pub mod company;
pub mod continuation;
mod digest;
pub mod freshness;
pub mod maintained;
mod manifest;
mod policy;
pub mod propagation;
pub mod purge;
mod request;
pub mod retrieval;
pub mod schema;
mod source;
#[cfg(feature = "harness")]
mod source_harness;
pub mod store;
pub mod support;
pub mod template;
#[cfg(feature = "harness")]
pub mod workctl;

pub use assemble::{assemble, assemble_from, cache_key, Assembled, Error};
pub use digest::sha256_hex;
pub use manifest::{
    Bundle, BundleItem, Item, Manifest, OmitReason, Omitted, Provenance, SelectionReason,
    Truncation, Trust,
};
pub use policy::{default_secret_globs, glob_matches, PathDenied};
pub use request::{AssembleRequest, Budget, InstructionRoot, Source, TaskSpec, TokenizerProfile};
pub use source::{ContentSource, ReadOutcome};

/// Version of the deterministic selection policy. Bump on any change to how
/// items are chosen, ordered, truncated or classified.
pub const POLICY_VERSION: &str = "contextctl-policy/1";
