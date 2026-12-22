//! Sharp: agent version control on git's formats.
//!
//! One binary that embeds git's object model through gitoxide and never runs
//! the `git` program. The design of record is `docs/git-backed-design.md`;
//! the section numbers below refer to it. `README.md` is the user's guide.
//!
//! # Cargo feature
//!
//! The default build holds only `symbol-selection` and what it reaches: [`gitlib`], [`cli`], [`error`],
//! [`symbol_graph`] and [`rust_analyzer_client`]. Every other module and verb sits behind the non-default
//! `non-selection-verbs` feature (`README.md`, "The `non-selection-verbs` feature"). [`forge`] is the one
//! addition: a Hero Pass candidate of reads and named refusals that no verb reaches.
//!
//! # Module layout
//!
//! The git-backed binary:
//!
//! - [`gitlib`]          — the one module that talks to gitoxide (§3); every other module goes through it
//! - [`cli`]             — the verb table, dispatch and exit codes (§10)
//! - [`changeset`]       — `write-changeset`: a commit from a parent and files, with a footprint note (§5)
//! - [`readverbs`]       — `read` and `tree`, recording reads in the open task (§5, §9)
//! - [`show`], [`logverb`], [`diffverb`], [`blameverb`] — thin JSON wrappers (§3, §10)
//! - [`projection_git`]  — `projection`: the speculative merge of a branch over a target (§6, §6.2)
//! - [`dilemma`]         — `dilemma` and `resolve`: terms, materialised sides, memoized resolutions (§6.1)
//! - [`land`]            — `land`: gate in a scratch directory, compare-and-swap, push, fission (§7, §8, §12)
//! - [`ops`]             — the operation log and `undo` (§8.1)
//! - [`task`]            — `task start|touch|finish|drift|redact` and the open-task file (§9)
//! - [`episode`]         — the episode library: provenance, artifacts, links, finish, redaction and read-back on `refs/sharp/episodes/<id>` (§9)
//! - [`admit`]           — `admit`: declared paths against in-flight footprints (§12)
//! - [`transport`]       — `clone`, `fetch`, `push` through the library and Sharp's send-pack (§3)
//! - [`mono`]            — `mono members|ref|build`: the monorepo projection (§11)
//! - [`watch`]           — reserved: exits 64 (§6)
//! - [`textmerge`]       — three-way sequence merge at line and Rust-token level (§6.2)
//!
//! The semantic-merge ladder, which operates on blobs (§14):
//!
//! - [`tier1`]                  — unified Tier-1 driver (classification + file-rename + ast-equivalence + oracle + hooks)
//! - [`semantic_merge`]         — rename-aware Rust merge with a compile gate in a scratch directory
//! - [`semantic_merge_ts`]      — TypeScript merge path (tsserver-bridge rename propagation)
//! - [`cargo_check`]            — run `cargo check --message-format=json` and parse diagnostics
//! - [`rust_analyzer_client`]   — subprocess orchestration of `rust-analyzer` over LSP
//! - [`tsserver_bridge_client`] — subprocess orchestration of `tsserver-bridge` via JSON-RPC
//! - [`file_rename`]            — Jaccard file-rename detection
//! - [`ast_equivalence`]        — tree-sitter AST whitespace-equivalence (Rust)
//! - [`oracle`]                 — Tier-2 oracle conflict scoring scaffold
//! - [`hooks`]                  — pre-merge hooks discovery + execution (HookVeto on nonzero)
//! - [`error`]                  — shared error type and the exit-code mapping
//!
//! Sharp has no database. The legacy Postgres modules of §14 are deleted:
//! episodes are the refs [`episode`] writes, runtime signals belong to whatever deploys the app
//! (`docs/agent-harness-integration.md` §8), and a caller gates proposals with
//! [`semantic_merge`] directly. [`SharpError`] is listed in §10.1.
//!
//! # Subprocesses
//!
//! Sharp starts only the gate command and the hooks (§7), plus the language
//! servers the ladder detects at run time (§2.2). It never starts `git`.

// Without the feature, most of gitlib.rs has no caller: only symbol-selection reaches it.
#![cfg_attr(not(feature = "non-selection-verbs"), allow(dead_code))]

// Hero Pass candidate (docs/prototypes/forge-hero-pass/README.md). What a hosted forge asks of Sharp: untested
// reads of a bare repository, and a named refusal for the rest. No verb reaches it, and it uses nothing the
// feature gates.
pub mod forge;

// ── Git-backed Sharp (docs/git-backed-design.md) ─────────────────────────────
#[cfg(feature = "non-selection-verbs")]
pub mod admit;
#[cfg(feature = "non-selection-verbs")]
pub mod blameverb;
#[cfg(feature = "non-selection-verbs")]
pub mod changeset;
pub mod cli;
#[cfg(feature = "non-selection-verbs")]
pub mod diffverb;
#[cfg(feature = "non-selection-verbs")]
pub mod dilemma;
#[cfg(feature = "non-selection-verbs")]
pub mod episode;
pub mod gitlib;
#[cfg(feature = "non-selection-verbs")]
pub mod land;
#[cfg(feature = "non-selection-verbs")]
pub mod logverb;
#[cfg(feature = "non-selection-verbs")]
pub mod mono;
#[cfg(feature = "non-selection-verbs")]
pub mod ops;
#[cfg(feature = "non-selection-verbs")]
pub mod projection_git;
#[cfg(feature = "non-selection-verbs")]
pub mod readverbs;
#[cfg(feature = "non-selection-verbs")]
pub mod show;
#[cfg(feature = "non-selection-verbs")]
pub mod task;
#[cfg(feature = "non-selection-verbs")]
pub mod textmerge;
#[cfg(feature = "non-selection-verbs")]
pub mod transport;
#[cfg(feature = "non-selection-verbs")]
pub mod watch;

// ── The semantic-merge ladder (operates on blobs) ───────────────────────────
#[cfg(feature = "non-selection-verbs")]
pub mod ast_equivalence;
#[cfg(feature = "non-selection-verbs")]
pub mod cargo_check;
pub mod error;
#[cfg(feature = "non-selection-verbs")]
pub mod file_rename;
#[cfg(feature = "non-selection-verbs")]
pub mod hooks;
#[cfg(feature = "non-selection-verbs")]
pub mod oracle;
pub mod rust_analyzer_client;
#[cfg(feature = "non-selection-verbs")]
pub mod semantic_merge;
#[cfg(feature = "non-selection-verbs")]
pub mod semantic_merge_ts;
pub mod symbol_graph;
#[cfg(feature = "non-selection-verbs")]
pub mod tier1;
#[cfg(feature = "non-selection-verbs")]
pub mod tsserver_bridge_client;

pub use error::SharpError;
