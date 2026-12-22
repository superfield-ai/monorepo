//! What a hosted forge asks of Sharp, as request and reply shapes with a named refusal behind each.
//!
//! Hero Pass scaffold (`docs/prototypes/forge-hero-pass/README.md`). Nothing here merges, gates, lands or
//! selects. No verb of the command line reaches this module, and no Sharp code calls it. Every entry point
//! returns a [`ForgeUnsupported`] that names what is missing. The module holds only plain data, so it is in the
//! default build and links nothing the `non-selection-verbs` feature gates.
//!
//! The rows are the Sharp table of `docs/prototypes/forge-prototype-plan.md` section 5. Sharp still links no
//! Superfield crate: a consumer such as Platform depends on Sharp, never the reverse.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::symbol_graph::SymbolSelection;

/// The plan feature that must land before any consumer turns the merge verbs on
/// (`docs/engineering-strategy.md`, section 8, the Sharp row of the orphan code table).
pub const LAND_GATE_BLOCKER: &str = "sharp-land-gate-policy-from-trunk-and-no-build-scripts";

/// Why Sharp cannot serve a forge request today. Each variant is one row of the plan's Sharp table.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeUnsupported {
    #[error("sharp {verb} is behind the non-selection-verbs feature, which waits on {blocker}")]
    VerbBehindFeature {
        verb: &'static str,
        blocker: &'static str,
    },
    #[error("sharp has no batch: it merges one branch over one target, and composes no queue candidate")]
    NoBatchCompose,
    #[error("sharp's operation log and undo assume sharp moved every ref, which a plain git push does not")]
    PlainPushWritesNoOperationLog,
    #[error("sharp resolutions are local notes: they do not travel over push or fetch, and no server keeps them")]
    ResolutionsAreLocal,
    #[error("equivalence by meaning is inside the merge ladder and is not a call a CI consumer can make")]
    EquivalenceNotACiCall,
    #[error("comment equivalence (taxonomy A7) is decided and not coded: a comment still counts as a change")]
    CommentEquivalenceNotCoded,
    #[error("equivalence by meaning covers rust only")]
    EquivalenceRustOnly,
    #[error("symbol selection needs a working tree, so it cannot run from a commit of a bare repository")]
    SelectionNeedsWorkingTree,
    #[error("sharp has no compile gate for typescript")]
    NoTypeScriptGate,
    #[error("sharp claims no load test and states no cost for a host with many repositories and agents")]
    NoLoadTest,
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 1 (every verb in a build a library consumer can
//       call, with the land-gate fix landed first); §4.0
// Intent: a consumer asks whether a verb is compiled in before it plans work on it.
// Approach: one table of the verbs the forge needs, answered from the build's own feature switch. The
//           feature stays off by default, and this pass does not turn it on.
// Status: proposed scaffold; not yet implemented. The answer is a build fact only. It says nothing about
//         whether the verb is safe for a consumer, which the land-gate fix decides.
/// The verbs section 4.0 of the forge plan names.
pub const FORGE_VERBS: [&str; 12] = [
    "read",
    "tree",
    "log",
    "diff",
    "admit",
    "projection",
    "dilemma",
    "resolve",
    "land",
    "undo",
    "write-changeset",
    "symbol-selection",
];

/// Whether `verb` is in this build. A verb outside [`FORGE_VERBS`] is refused as behind the feature too.
pub fn verb_in_this_build(verb: &'static str) -> Result<(), ForgeUnsupported> {
    if verb == "symbol-selection" {
        return Ok(());
    }
    if cfg!(feature = "non-selection-verbs") && FORGE_VERBS.contains(&verb) {
        return Ok(());
    }
    Err(ForgeUnsupported::VerbBehindFeature {
        verb,
        blocker: LAND_GATE_BLOCKER,
    })
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 2 (compose a queue candidate from several
//       branches, and report each conflict per branch); §4.5
// Intent: the queue hands Sharp trunk and an ordered list of branches, and gets one candidate commit plus,
//         for each branch, either "merged" or the terms Sharp could not settle.
// Approach: fold `projection_git::compute_with` over the members in order, each on the tree the earlier
//           members made. A member with an open term is left out and reported, and the fold continues.
//           The queue stays forgectl's (owner decision, 13 October 2026: Sharp is not a merge queue).
// Status: proposed scaffold; not yet implemented. Sharp has no batch. `compose_candidate` always refuses.
/// One branch the queue wants in a candidate, in queue order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMember {
    /// The consumer's own name for the unit of work. Sharp does not interpret it.
    pub ticket: String,
    /// A full ref name, such as `refs/heads/feature`.
    pub branch_ref: String,
    /// The commit the consumer saw at that ref. A moved ref is a refusal, never a silent re-read.
    pub head_oid: String,
}

/// What the queue asks for: trunk at one commit, and the members to stack on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRequest {
    /// The bare repository on the consumer's disk.
    pub repo: PathBuf,
    pub trunk_ref: String,
    pub trunk_oid: String,
    pub members: Vec<CandidateMember>,
}

/// One term Sharp could not settle behind its gate: a named question for the member's agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTerm {
    /// `projection_git::term_id` of the three sides.
    pub term: String,
    pub path: String,
}

/// What happened to one member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemberOutcome {
    /// The member is in the candidate tree.
    Merged,
    /// The member is left out. The members behind it were composed without it.
    Question { terms: Vec<OpenTerm> },
    /// The member's ref no longer names `head_oid`.
    Moved { observed_oid: String },
}

/// The candidate and the fate of each member. `candidate_oid` proves the merged tree compiles when the gate
/// ran. It proves nothing about behavior (`docs/merge-conflict-taxonomy.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateReport {
    pub trunk_oid: String,
    /// The commit that holds trunk plus every merged member. `None` when no member merged.
    pub candidate_oid: Option<String>,
    pub members: Vec<(String, MemberOutcome)>,
    /// Whether the compile gate ran on the candidate tree.
    pub gated: bool,
}

/// Compose a queue candidate. Always refused: Sharp has no batch.
pub fn compose_candidate(_request: &CandidateRequest) -> Result<CandidateReport, ForgeUnsupported> {
    verb_in_this_build("projection")?;
    Err(ForgeUnsupported::NoBatchCompose)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 3 (run every merge verb on a bare repository
//       fed by plain Git pushes); decision 9
// Intent: agents push with plain Git and never install Sharp, so every merge verb must work on refs Sharp
//         did not move.
// Approach: the operation log gains an entry kind for "a ref another writer moved", or `undo` is scoped to
//           the landings Sharp itself made and refuses the rest by name.
// Status: proposed scaffold; not yet implemented. `require_plain_push_merge` always refuses.
/// Whether the merge verbs may run on a bare repository whose refs plain Git pushes moved. Always refused.
pub fn require_plain_push_merge() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::PlainPushWritesNoOperationLog)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 4 (resolutions that the server keeps for every
//       ticket of a repository); §4.5
// Intent: a conflict answered once stays answered for every later ticket that meets the same term.
// Approach: the memo `projection_git::memo_get` and `memo_set` read moves behind this trait, so a server can
//           keep one store per repository. The local notes stay the default implementation.
// Status: proposed scaffold; not yet implemented. Nothing implements the trait, and the ladder does not read it.
/// A store of resolutions, keyed by term, that outlives one checkout.
pub trait ResolutionStore {
    type Error;
    /// The blob a term was resolved to, when one was recorded.
    fn resolution(&self, repo: &str, term: &str) -> Result<Option<String>, Self::Error>;
    /// Record that `term` resolves to `blob_oid`. `answered_by` names who answered, for the audit record.
    fn record(
        &self,
        repo: &str,
        term: &str,
        blob_oid: &str,
        answered_by: &str,
    ) -> Result<(), Self::Error>;
}

/// Whether a resolution store that travels exists. Always refused.
pub fn require_server_resolutions() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::ResolutionsAreLocal)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 5 (equivalence by meaning as a call CI can make,
//       with comments equal, taxonomy A7); §4.6 step 1
// Intent: CI memory asks whether two versions of one source file differ by meaning at all.
// Approach: expose `ast_equivalence::ast_equal` as a library call that takes a language, and make a
//           comment-only edit equal (owner decision, 14 October 2026).
// Status: proposed scaffold; not yet implemented. `equal_by_meaning` never answers `Equal`. A consumer must
//         treat every refusal as "rerun the check".
/// The languages a consumer may ask about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceLanguage {
    Rust,
    TypeScript,
    /// Any other file: byte equality is the only question, and the consumer answers it itself.
    Other,
}

/// The answer to "do these two sources differ by meaning". There is no `Unknown`: an unknown is a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Equivalence {
    Equal,
    Different,
}

/// Compare two sources by meaning. Always refused, with the first missing piece named.
pub fn equal_by_meaning(
    language: SourceLanguage,
    _old: &str,
    _new: &str,
) -> Result<Equivalence, ForgeUnsupported> {
    if language != SourceLanguage::Rust {
        return Err(ForgeUnsupported::EquivalenceRustOnly);
    }
    Err(ForgeUnsupported::EquivalenceNotACiCall)
}

/// Whether a comment-only edit is equal by meaning in this build. Always refused: A7 is not coded.
pub fn require_comment_equivalence() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::CommentEquivalenceNotCoded)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 6 (symbol selection from a commit, with no
//       working tree kept by the caller); §4.6 step 2
// Intent: the forge holds bare repositories, and asks which tests a commit range reaches.
// Approach: Sharp materialises the head tree in a scratch directory it owns, runs `symbol_graph::select`
//           there, and removes it. The caller names two commits and never a path.
// Status: proposed scaffold; not yet implemented. `select_from_commit` always refuses. `symbol-selection`
//         itself stays in shadow mode and decides nothing.
/// A selection asked by commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionFromCommit {
    pub repo: PathBuf,
    pub base_oid: String,
    pub head_oid: String,
}

/// Select the tests a commit range reaches, from a bare repository. Always refused.
pub fn select_from_commit(
    _request: &SelectionFromCommit,
) -> Result<SymbolSelection, ForgeUnsupported> {
    Err(ForgeUnsupported::SelectionNeedsWorkingTree)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 8 (a compile gate for TypeScript, or a named
//       refusal)
// Intent: a consumer knows which languages the merge gate proves compilation for.
// Approach: the named refusal is the scaffold. A TypeScript gate would run beside `cargo_check` in `land`.
// Status: proposed scaffold; not yet implemented. Rust answers from the build's feature switch.
/// Whether the merge gate proves compilation for `language` in this build.
pub fn require_compile_gate(language: SourceLanguage) -> Result<(), ForgeUnsupported> {
    match language {
        SourceLanguage::Rust => verb_in_this_build("land"),
        SourceLanguage::TypeScript | SourceLanguage::Other => {
            Err(ForgeUnsupported::NoTypeScriptGate)
        }
    }
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 Sharp row 7 (a stated cost and a load test for a host with
//       many repositories and agents)
// Intent: the forge is multi-repository, and Sharp's design claims no load test (`docs/scale-limits.md`).
// Approach: a measured cost statement recorded in Sharp's own documents. It is a measurement, not code.
// Status: proposed scaffold; not yet implemented. No measurement exists, so the call always refuses.
/// Whether Sharp states a measured cost for a multi-repository host. Always refused.
pub fn require_load_test() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::NoLoadTest)
}
