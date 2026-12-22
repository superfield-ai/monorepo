//! What a hosted forge asks of Sharp.
//!
//! Hero Pass candidate (`docs/prototypes/forge-hero-pass/README.md`). No verb of the command line reaches this
//! module, and no Sharp code calls it. It is in the default build, so a library consumer reaches it with no
//! cargo feature. It uses [`crate::gitlib`] and the tree-sitter grammar only, and nothing the
//! `non-selection-verbs` feature gates.
//!
//! Two kinds of code live here, and each block says which it is.
//!
//! - **Reads and computations**, implemented and untested: [`write_set`], [`changed_sources`],
//!   [`path_fallbacks`], [`preview_candidate`] and [`equal_by_meaning`]. They open a repository, read objects
//!   and answer. None of them writes an object to disk, moves a ref, starts a process or checks out a tree.
//! - **Named refusals** ([`ForgeUnsupported`]) for everything that gates, lands, composes a real candidate,
//!   keeps a resolution or runs a language server.
//!
//! Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are in that
//! document only. They are not filed in the plan store. Sharp still links no Superfield crate: a consumer such
//! as Platform depends on Sharp, never the reverse.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, ObjectId, Repo};
use crate::symbol_graph::SymbolSelection;

/// The feature a consumer waits on before it can call a merge verb. The land-gate fix the strategy names
/// (`sharp-land-gate-policy-from-trunk-and-no-build-scripts`) is in this source: `land.rs` reads the policy and
/// the hooks from trunk, and `rust_analyzer_client.rs` turns build scripts off. What is left is the flag.
pub const VERBS_FEATURE: &str = "sharp-forge-verbs-for-library-consumers";

/// Why Sharp cannot serve a forge request today.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeUnsupported {
    #[error(
        "sharp {verb} is behind the non-selection-verbs feature until {VERBS_FEATURE} lifts it"
    )]
    VerbBehindFeature { verb: String },
    #[error("sharp composes no queue candidate: it merges one branch over one target")]
    NoBatchCompose,
    #[error("sharp's operation log and undo assume sharp moved every ref, which a plain git push does not")]
    PlainPushWritesNoOperationLog,
    #[error("sharp resolutions are local notes: they do not travel over push or fetch, and no server keeps them")]
    ResolutionsAreLocal,
    #[error("equivalence by meaning covers rust only")]
    EquivalenceRustOnly,
    #[error("equivalence is unknown: {0}")]
    EquivalenceUnknown(&'static str),
    #[error("symbol selection cannot place this change: {reasons:?}")]
    SelectionFallsBack { reasons: Vec<String> },
    #[error("symbol selection needs a working tree, cargo metadata and rust-analyzer, so it cannot run from a commit of a bare repository")]
    SelectionNeedsWorkingTree,
    #[error("no compile gate is known for this language")]
    NoCompileGate,
    #[error(
        "sharp claims no load test and states no cost for a host with many repositories and agents"
    )]
    NoLoadTest,
}

/// Why a read or a computation of this module gave no answer. A consumer never reads it as "nothing changed".
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeError {
    #[error(transparent)]
    Unsupported(#[from] ForgeUnsupported),
    /// The caller named something that is not in the repository, or named it badly.
    #[error("bad request: {0}")]
    Request(String),
    /// The repository could not be read.
    #[error("repository: {0}")]
    Repository(String),
}

impl From<SharpError> for ForgeError {
    fn from(e: SharpError) -> Self {
        ForgeError::Repository(e.to_string())
    }
}

// Plan: sharp-forge-verbs-for-library-consumers (forge plan §5 Sharp, §4.0)
// Intent: a consumer asks whether a verb is compiled in before it plans work on it.
// Approach: one table of the verbs the forge needs, answered from the build's own feature switch. The feature
//           that removes the switch deletes this table.
// Status: refuses by name for every verb but symbol-selection. The switch stays off by default, and this pass
//         neither turns it on nor compiles with it.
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
pub fn verb_in_this_build(verb: &str) -> Result<(), ForgeUnsupported> {
    if verb == "symbol-selection"
        || (cfg!(feature = "non-selection-verbs") && FORGE_VERBS.contains(&verb))
    {
        return Ok(());
    }
    Err(ForgeUnsupported::VerbBehindFeature {
        verb: verb.to_string(),
    })
}

// ── Reads of a commit range ─────────────────────────────────────────────────

/// The largest source file this module reads into memory or parses.
pub const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;

fn open_repo(path: &Path) -> Result<Repo, ForgeError> {
    Ok(gitlib::open(Some(path))?)
}

/// A commit named by its full id. A ref name or a revision expression is refused, so a caller pins what it saw.
fn commit(repo: &Repo, oid: &str) -> Result<gitlib::Commit, ForgeError> {
    let id = ObjectId::from_hex(oid).map_err(|e| ForgeError::Request(e.to_string()))?;
    Ok(gitlib::read_commit(repo, id)?)
}

// Plan: sharp-forge-plain-push-merge (forge plan §5 Sharp; decision 9; §4.9 step 3)
// Intent: agents push with plain Git and never install Sharp, so every merge verb must work on refs Sharp did
//         not move. The write set of a pushed branch is the first such read.
// Approach: `write_set` diffs the merge base against the head, so work trunk gained since is not counted, and
//           names both paths of a rename. It repeats `changeset::changed_paths` over `gitlib`, because
//           `changeset` is behind the feature. The operation log then gains an entry kind for "a ref another
//           writer moved", or `undo` is scoped to the landings Sharp made.
// Status: `write_set` is implemented, untested, and called only by Platform's isolated library.
//         `require_plain_push_merge` refuses: `land`, `undo` and the operation log are unchanged.
/// Every path `head_oid` changes since it left `base_oid`, sorted. Path level only. Both are full commit ids.
/// Two commits with no common ancestor are a refusal, never a whole-tree write set.
pub fn write_set(repo: &Path, base_oid: &str, head_oid: &str) -> Result<Vec<String>, ForgeError> {
    let repo = open_repo(repo)?;
    let base = commit(&repo, base_oid)?;
    let head = commit(&repo, head_oid)?;
    let fork = gitlib::merge_base(&repo, base.id, head.id)?.ok_or_else(|| {
        ForgeError::Request(format!("{base_oid} and {head_oid} share no ancestor"))
    })?;
    let fork_tree = gitlib::read_commit(&repo, fork)?.tree;
    let mut paths = Vec::new();
    for change in gitlib::diff_trees(&repo, fork_tree, head.tree)? {
        if let ChangeKind::Renamed { from } = change.kind {
            paths.push(from);
        }
        paths.push(change.path);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Whether the merge verbs may run on a bare repository whose refs plain Git pushes moved. Always refused.
pub fn require_plain_push_merge() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::PlainPushWritesNoOperationLog)
}

/// One file that differs between two commits, with both texts where they can be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedSource {
    pub path: String,
    pub kind: ChangedKind,
    /// `None` when the side does not exist, is not UTF-8, or is over [`MAX_SOURCE_BYTES`].
    pub old: Option<String>,
    pub new: Option<String>,
}

/// How a file differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangedKind {
    Added,
    Modified,
    Deleted,
    Renamed { from: String },
}

/// Every file that differs between the trees of two commits, base first. Unlike [`write_set`] it compares the
/// two commits themselves, because a check result holds for one tree and is asked about another.
pub fn changed_sources(
    repo: &Path,
    base_oid: &str,
    head_oid: &str,
) -> Result<Vec<ChangedSource>, ForgeError> {
    let repo = open_repo(repo)?;
    let (base, head) = (commit(&repo, base_oid)?, commit(&repo, head_oid)?);
    let mut out = Vec::new();
    for change in gitlib::diff_trees(&repo, base.tree, head.tree)? {
        let text = |id: Option<ObjectId>| -> Result<Option<String>, ForgeError> {
            let Some(id) = id else { return Ok(None) };
            // A submodule entry names a commit of another repository, which is not here to read.
            let Ok(bytes) = gitlib::read_blob(&repo, id) else {
                return Ok(None);
            };
            if bytes.len() > MAX_SOURCE_BYTES {
                return Ok(None);
            }
            Ok(String::from_utf8(bytes).ok())
        };
        out.push(ChangedSource {
            old: text(change.old_id)?,
            new: text(change.new_id)?,
            path: change.path,
            kind: match change.kind {
                ChangeKind::Added => ChangedKind::Added,
                ChangeKind::Modified => ChangedKind::Modified,
                ChangeKind::Deleted => ChangedKind::Deleted,
                ChangeKind::Renamed { from } => ChangedKind::Renamed { from },
            },
        });
    }
    Ok(out)
}

// ── Candidates ──────────────────────────────────────────────────────────────

// Plan: sharp-forge-compose-candidate (forge plan §5 Sharp, §4.5)
// Intent: the queue hands Sharp trunk and an ordered list of branches. It gets one candidate commit, and for
//         each branch either "merged" or the terms Sharp could not settle.
// Approach: fold `projection_git::compute_with` over the members in order, each on the tree the earlier members
//           made. A member with an open term is left out and reported, and the fold continues. The queue stays
//           forgectl's (owner decision, 13 October 2026: Sharp is not a merge queue).
//           `preview_candidate` is the same fold with Git's own three-way tree merge as the only merge step. It
//           keeps its objects in memory, so it can answer before the ladder is in the default build.
// Status: `preview_candidate` is implemented and untested. It returns no commit id, because it made none that
//         exists on disk. `compose_candidate` refuses: the ladder and the gate are behind the feature.
/// One branch the queue wants in a candidate, in queue order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMember {
    /// The consumer's own name for the unit of work. Sharp does not interpret it.
    pub ticket: String,
    /// A full ref name, such as `refs/heads/feature`.
    pub branch_ref: String,
    /// The commit the consumer saw at that ref. A moved ref is reported, never silently read again.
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

/// One term with no settled answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTerm {
    /// The id `projection_git::term_id` gives the three sides.
    pub term: String,
    pub path: String,
}

/// What happened to one member of a composed candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberOutcome {
    /// The member is in the candidate tree.
    Merged,
    /// The member is left out. The members behind it were composed without it.
    Question { terms: Vec<OpenTerm> },
    /// The member's ref no longer names `head_oid`. `None` when the ref is gone.
    Moved { observed_oid: Option<String> },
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

/// What a text-only merge says about one member. It is a forecast for a reader, never a merge result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreviewOutcome {
    /// Git's three-way merge meets no conflict. The merged tree was not compiled.
    MergesByText,
    /// Paths a text merge cannot settle. Sharp's ladder may still settle some of them.
    TextConflicts { terms: Vec<OpenTerm> },
    /// The member's ref no longer names `head_oid`. `None` when the ref is gone.
    Moved { observed_oid: Option<String> },
    /// The member shares no commit with trunk.
    NoCommonAncestor,
}

/// The forecast for a whole line of members, in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePreview {
    pub trunk_oid: String,
    pub members: Vec<(String, PreviewOutcome)>,
}

/// Forecast a candidate by text alone. Each member is merged over trunk plus the members before it that merged.
/// Nothing is written: the merged objects live in memory and are dropped. No ref moves, and no gate runs.
pub fn preview_candidate(request: &CandidateRequest) -> Result<CandidatePreview, ForgeError> {
    let repo = open_repo(&request.repo)?.with_objects_in_memory();
    let trunk = commit(&repo, &request.trunk_oid)?;
    if branch_target(&repo, &request.trunk_ref)? != Some(trunk.id) {
        return Err(ForgeError::Request(format!(
            "{} no longer names {}",
            request.trunk_ref, request.trunk_oid
        )));
    }
    let (mut stack, mut stack_tree) = (trunk.id, trunk.tree);
    let mut members = Vec::new();
    for member in &request.members {
        let head = commit(&repo, &member.head_oid)?;
        let observed = branch_target(&repo, &member.branch_ref)?;
        if observed != Some(head.id) {
            members.push((
                member.ticket.clone(),
                PreviewOutcome::Moved {
                    observed_oid: observed.map(|id| id.to_hex()),
                },
            ));
            continue;
        }
        let Some(fork) = gitlib::merge_base(&repo, stack, head.id)? else {
            members.push((member.ticket.clone(), PreviewOutcome::NoCommonAncestor));
            continue;
        };
        let fork_tree = gitlib::read_commit(&repo, fork)?.tree;
        // Ours is the branch and theirs is the target, as in `projection_git`, so the term ids agree.
        let merged = gitlib::merge_trees(&repo, Some(fork_tree), head.tree, stack_tree)?;
        let outcome = if merged.conflicts.is_empty() {
            stack = gitlib::write_commit_at(
                &repo,
                merged.tree,
                &[stack, head.id],
                "sharp: in-memory candidate preview",
                0,
            )?;
            stack_tree = merged.tree;
            PreviewOutcome::MergesByText
        } else {
            PreviewOutcome::TextConflicts {
                terms: merged
                    .conflicts
                    .iter()
                    .map(|c| OpenTerm {
                        term: term_id(c.base_id, c.ours_id, c.theirs_id),
                        path: c.path.clone(),
                    })
                    .collect(),
            }
        };
        members.push((member.ticket.clone(), outcome));
    }
    Ok(CandidatePreview {
        trunk_oid: request.trunk_oid.clone(),
        members,
    })
}

fn branch_target(repo: &Repo, name: &str) -> Result<Option<ObjectId>, ForgeError> {
    if !name.starts_with("refs/heads/") {
        return Err(ForgeError::Request(format!(
            "{name:?} is not a full branch ref"
        )));
    }
    Ok(gitlib::ref_target(repo, name)?)
}

/// `projection_git::term_id`, which is behind the feature. The two must stay the same formula, so the feature
/// that lifts the flag deletes this copy.
fn term_id(base: Option<ObjectId>, ours: Option<ObjectId>, theirs: Option<ObjectId>) -> String {
    let mut h = Sha256::new();
    for side in [base, ours, theirs] {
        h.update(side.map_or_else(|| "-".to_string(), |id| id.to_hex()));
        h.update(b"\n");
    }
    hex::encode(h.finalize())
}

// Plan: sharp-forge-server-resolutions (forge plan §5 Sharp, §4.5)
// Intent: a conflict answered once stays answered for every later ticket that meets the same term.
// Approach: the memo `projection_git::memo_get` and `memo_set` read moves behind this trait, so a server can
//           keep one store per repository. The local notes stay the default implementation.
// Status: refuses. Nothing implements the trait, and the ladder does not read it.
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

// ── CI memory ───────────────────────────────────────────────────────────────

/// The languages a consumer may ask about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceLanguage {
    Rust,
    TypeScript,
    /// Any other file: byte equality is the only question, and the consumer answers it itself.
    Other,
}

impl SourceLanguage {
    /// The language a path's extension names.
    pub fn of(path: &str) -> SourceLanguage {
        match Path::new(path).extension().and_then(|e| e.to_str()) {
            Some("rs") => SourceLanguage::Rust,
            Some("ts" | "tsx") => SourceLanguage::TypeScript,
            _ => SourceLanguage::Other,
        }
    }
}

/// The answer to "do these two sources differ by meaning". There is no `Unknown`: an unknown is a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Equivalence {
    Equal,
    Different,
}

// Plan: sharp-forge-equal-by-meaning (forge plan §5 Sharp, §4.6 step 1; taxonomy A7)
// Intent: CI memory asks whether two versions of one source file differ by meaning at all.
// Approach: parse both with the Rust grammar, drop whitespace and plain comments, and compare what is left.
//           Literals are compared whole. Inside a macro's input the glue between tokens is compared too, because
//           a macro can see it. The rule is stricter than `ast_equivalence::ast_equal` on purpose: that one
//           serves a merge the compile gate checks, and this one would let a check be skipped. So a trailing
//           comma counts as a change here (`(1,)` is not `(1)`), and every doubt is a refusal.
// Status: implemented in the library and untested. Only Platform's isolated library calls it. The merge
//         ladder is unchanged, so A7 is not converged there. Known limits, each a reason to rerun and not
//         detected here: a macro or a panic message that reads its caller's position, an attribute macro that
//         reads the spacing of its item, and another file that embeds this one.
/// Compare two sources by meaning. Whitespace and plain comments do not count. A caller must treat every
/// refusal as "rerun the check".
pub fn equal_by_meaning(
    language: SourceLanguage,
    old: &str,
    new: &str,
) -> Result<Equivalence, ForgeUnsupported> {
    if old == new {
        return Ok(Equivalence::Equal);
    }
    if language != SourceLanguage::Rust {
        return Err(ForgeUnsupported::EquivalenceRustOnly);
    }
    let (old, new) = (rust_meaning(old)?, rust_meaning(new)?);
    if old.tokens != new.tokens {
        return Ok(Equivalence::Different);
    }
    if old.docs != new.docs {
        return Err(ForgeUnsupported::EquivalenceUnknown(
            "a doc comment changed, and it can hold a doc test or a macro's input",
        ));
    }
    if old.reads_position {
        return Err(ForgeUnsupported::EquivalenceUnknown(
            "the file reads its own line, column or source text, which a comment can move",
        ));
    }
    Ok(Equivalence::Equal)
}

/// A Rust source without the parts that carry no meaning.
struct RustMeaning {
    /// Each token's text, and whether it touches the token before it inside a macro's input.
    tokens: Vec<(String, bool)>,
    docs: Vec<String>,
    reads_position: bool,
}

/// Nodes compared as one text: their inner whitespace is content.
const WHOLE_NODES: [&str; 6] = [
    "string_literal",
    "raw_string_literal",
    "char_literal",
    "integer_literal",
    "float_literal",
    "shebang",
];

/// Nodes whose tokens a macro receives.
const MACRO_INPUTS: [&str; 2] = ["token_tree", "token_tree_pattern"];

/// Names that let a file see where its own text sits.
const POSITION_READERS: [&str; 6] = [
    "line",
    "column",
    "stringify",
    "include_str",
    "Location",
    "track_caller",
];

fn is_doc_comment(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || text.starts_with("//!")
        || text.starts_with("/*!")
        || (text.starts_with("/**") && !text.starts_with("/***") && text != "/**/")
}

fn rust_meaning(src: &str) -> Result<RustMeaning, ForgeUnsupported> {
    const NO_PARSE: ForgeUnsupported =
        ForgeUnsupported::EquivalenceUnknown("the source did not parse");
    if src.len() > MAX_SOURCE_BYTES {
        return Err(ForgeUnsupported::EquivalenceUnknown(
            "the source is too large",
        ));
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| NO_PARSE)?;
    let tree = parser.parse(src, None).ok_or(NO_PARSE)?;
    if tree.root_node().has_error() {
        return Err(NO_PARSE);
    }

    let mut out = RustMeaning {
        tokens: Vec::new(),
        docs: Vec::new(),
        reads_position: false,
    };
    // The end of the last token or comment, and how many macro inputs enclose the cursor.
    let (mut end, mut macro_depth) = (0usize, 0usize);
    let mut glued = false;
    let mut cursor = tree.walk();
    // A cursor and not recursion: a pushed file may nest deeper than the stack.
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let comment = matches!(kind, "line_comment" | "block_comment");
        let whole = comment || WHOLE_NODES.contains(&kind);
        if !whole && node.child_count() > 0 {
            if MACRO_INPUTS.contains(&kind) {
                macro_depth += 1;
            }
            cursor.goto_first_child();
            continue;
        }
        let (from, to) = (node.start_byte(), node.end_byte());
        // Text the grammar gives no node, such as some punctuation of a macro's input. It counts.
        let gap = src.get(end..from).ok_or(NO_PARSE)?;
        for piece in split_keeping_glue(gap, &mut glued) {
            out.tokens.push((piece.0, piece.1 && macro_depth > 0));
        }
        let text = src.get(from..to).ok_or(NO_PARSE)?;
        if comment {
            if is_doc_comment(text) {
                out.docs.push(text.trim_end().to_string());
            }
            glued = false;
        } else if !text.is_empty() {
            out.reads_position |= POSITION_READERS.contains(&text);
            out.tokens
                .push((text.to_string(), glued && macro_depth > 0));
            glued = true;
        }
        end = end.max(to);
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            if MACRO_INPUTS.contains(&cursor.node().kind()) {
                macro_depth = macro_depth.saturating_sub(1);
            }
        }
    }
    let tail = src.get(end..).ok_or(NO_PARSE)?;
    for piece in split_keeping_glue(tail, &mut glued) {
        out.tokens.push((piece.0, false));
    }
    Ok(out)
}

/// The non-blank runs of `gap`, each with whether it touches what came before. `glued` is carried across calls.
fn split_keeping_glue(gap: &str, glued: &mut bool) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut run = String::new();
    let mut run_glued = *glued;
    for c in gap.chars() {
        if c.is_whitespace() {
            if !run.is_empty() {
                out.push((std::mem::take(&mut run), run_glued));
            }
            run_glued = false;
        } else {
            run.push(c);
        }
    }
    *glued = if run.is_empty() {
        run_glued
    } else {
        out.push((run, run_glued));
        true
    };
    out
}

// Plan: sharp-forge-select-from-commit (forge plan §5 Sharp, §4.6 step 2)
// Intent: the forge holds bare repositories, and asks which tests a commit range reaches.
// Approach: Sharp materialises the head tree in a scratch directory it owns, runs `symbol_graph::select` there,
//           and removes it. The caller names two commits and never a path. Running cargo and rust-analyzer over
//           pushed code needs the sandbox the land gate uses, so that part is not here.
// Status: `path_fallbacks` is implemented and untested. It repeats the path rules of
//         `symbol_graph::changed_files`, which needs a working tree. `select_from_commit` always refuses: with
//         those reasons when there are any, and else because the walk cannot run. `symbol-selection` itself
//         stays in shadow mode and decides nothing.
/// A selection asked by commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionFromCommit {
    pub repo: PathBuf,
    pub base_oid: String,
    pub head_oid: String,
}

/// Every reason the changed paths alone put this range outside symbol selection. An empty answer places
/// nothing: the item rules (macros, `cfg`, signatures, types) still need the walk.
pub fn path_fallbacks(sources: &[ChangedSource]) -> Vec<String> {
    let mut reasons = Vec::new();
    for source in sources {
        let path = &source.path;
        if source.kind != ChangedKind::Modified {
            reasons.push(format!("file added, removed or renamed: {path}"));
        } else if path.ends_with(".md") {
            reasons.push(format!(
                "document changed, and only a working tree shows who embeds it: {path}"
            ));
        } else if SourceLanguage::of(path) != SourceLanguage::Rust {
            reasons.push(format!("non-Rust file changed: {path}"));
        } else if path.rsplit('/').next() == Some("build.rs") {
            reasons.push(format!("build.rs changed: {path}"));
        } else if source.old.is_none() || source.new.is_none() {
            reasons.push(format!("not readable as text: {path}"));
        }
    }
    reasons
}

/// Select the tests a commit range reaches, from a bare repository. Always refused.
pub fn select_from_commit(request: &SelectionFromCommit) -> Result<SymbolSelection, ForgeError> {
    let sources = changed_sources(&request.repo, &request.base_oid, &request.head_oid)?;
    let reasons = path_fallbacks(&sources);
    if !reasons.is_empty() {
        return Err(ForgeUnsupported::SelectionFallsBack { reasons }.into());
    }
    Err(ForgeUnsupported::SelectionNeedsWorkingTree.into())
}

// ── The gate and its cost ───────────────────────────────────────────────────

// Plan: sharp-forge-typescript-gate (forge plan §5 Sharp)
// Intent: a consumer knows which languages the merge gate proves compilation for.
// Approach: `land::detect_gate` already picks `tsc --noEmit` for a tree with a root `tsconfig.json` and no root
//           `Cargo.toml`. Two gaps are left. A tree with both runs `cargo check` only. The TypeScript path of the
//           semantic ladder (`semantic_merge_ts`) runs no compile gate of its own.
// Status: refuses. Rust and TypeScript both answer "behind the feature", because `land` is. Any other language
//         has no known gate here.
/// Whether the land gate can prove compilation for `language` in this build.
pub fn require_compile_gate(language: SourceLanguage) -> Result<(), ForgeUnsupported> {
    match language {
        SourceLanguage::Rust | SourceLanguage::TypeScript => verb_in_this_build("land"),
        SourceLanguage::Other => Err(ForgeUnsupported::NoCompileGate),
    }
}

// Plan: sharp-forge-load-test (forge plan §5 Sharp)
// Intent: the forge is multi-repository, and Sharp's design claims no load test (`docs/scale-limits.md`).
// Approach: a measured cost statement recorded in Sharp's own documents. It is a measurement, not code.
// Status: refuses. No measurement exists. `preview_candidate` and `write_set` open the repository on every call
//         and have never been timed.
/// Whether Sharp states a measured cost for a multi-repository host. Always refused.
pub fn require_load_test() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::NoLoadTest)
}
