//! What a hosted forge asks of Sharp (`docs/git-backed-design.md` §2.4, §8 and §10).
//!
//! The merge verbs a forge needs are library functions of their own modules: [`crate::readverbs::read`] and
//! [`crate::readverbs::tree`], [`crate::logverb::log`], [`crate::diffverb::diff`], [`crate::admit::admit`],
//! [`crate::projection_git::compute_with`], [`crate::dilemma::dilemma`] and [`crate::dilemma::resolve`],
//! [`crate::land::land_report`] and [`crate::ops::undo`]. `tests/library_consumer.rs` calls each one. The gate
//! starts its own runtime, so an async server calls them from a blocking thread. This module holds what a hosted
//! forge asks for on top of them, and a named refusal ([`ForgeUnsupported`]) for each thing that is not built. No
//! verb of the command line reaches it.
//!
//! Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are in that
//! document only. They are not filed in the plan store. Sharp still links no Superfield crate: a consumer such
//! as Platform depends on Sharp, never the reverse.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cargo_check::CheckRunner;
use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, ObjectId, Repo};
use crate::land;
use crate::projection_git::{self, term_id, Sides};
use crate::symbol_graph::SymbolSelection;

/// Why Sharp cannot serve a forge request today.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeUnsupported {
    #[error("a push to this repository can write refs/sharp or refs/notes/sharp, which sharp trusts: prepare_plain_push was not run, or could not close it")]
    PushMayWriteSharpRefs,
    #[error("{0} was here before pushes to sharp's own refs were closed, so nobody can say who wrote it")]
    SharpRefsBeforeGuard(String),
    #[error("term {term} has another answer already, and the first answer stands")]
    AlreadyAnswered { term: String },
    #[error("a {0} question is about the whole merged tree: the branch must change, a file's text cannot answer it")]
    NotAnsweredByText(String),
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
    /// The gate runs a member's code, and no sandbox can hold it. Nothing ran on the host instead.
    #[error("no sandbox for the gate: {0}")]
    NoSandbox(String),
    /// The gate command could not be started, so no member was judged.
    #[error("the gate did not run: {0}")]
    GateDidNotRun(String),
}

impl From<SharpError> for ForgeError {
    fn from(e: SharpError) -> Self {
        match e {
            SharpError::SandboxUnavailable(why) => ForgeError::NoSandbox(why),
            e => ForgeError::Repository(e.to_string()),
        }
    }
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
// Intent: agents push with plain Git and never install Sharp, so every merge verb works on refs Sharp did not
//         move.
// Approach: the verbs read commits and trees. A missing trailer, note or operation is normal. What Sharp does
//           trust is its own refs, so a push must not write them: `prepare_plain_push` has git refuse it, and
//           `require_plain_push_merge` checks that before a consumer merges. The operation log names only what
//           Sharp moved. `ops::undo_landing` takes back one landing, and refuses once a push moved the ref.
// Status: implemented, compile only, untested.
/// The refs Sharp alone writes. It trusts what it finds there: a note can say that a tree passed the gate.
pub const SHARP_REFS: [&str; 2] = ["refs/sharp", "refs/notes/sharp"];

/// Whether `name` is under [`SHARP_REFS`]. A server that checks pushes in a hook of its own refuses these.
pub fn is_sharp_ref(name: &str) -> bool {
    SHARP_REFS.iter().any(|p| {
        name.strip_prefix(p)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Ready a bare repository for plain pushes: git refuses every push to [`SHARP_REFS`] from now on. Call it when
/// the repository is made, before the server takes its first push. A repository that already holds such a ref and
/// never had the guard is refused, because nobody can say who wrote the ref.
pub fn prepare_plain_push(repo: &Path) -> Result<(), ForgeError> {
    let repo = open_repo(repo)?;
    if gitlib::push_refuses(&repo, &SHARP_REFS)? {
        return Ok(());
    }
    for prefix in SHARP_REFS {
        if let Some((name, _)) = gitlib::list_refs(&repo, &format!("{prefix}/"))?.first() {
            return Err(ForgeUnsupported::SharpRefsBeforeGuard(name.clone()).into());
        }
    }
    gitlib::refuse_push(&repo, &SHARP_REFS)?;
    if !gitlib::push_refuses(&repo, &SHARP_REFS)? {
        return Err(ForgeUnsupported::PushMayWriteSharpRefs.into());
    }
    Ok(())
}

/// Whether the merge verbs may run on this bare repository, whose branches plain pushes move.
pub fn require_plain_push_merge(repo: &Path) -> Result<(), ForgeError> {
    if gitlib::push_refuses(&open_repo(repo)?, &SHARP_REFS)? {
        return Ok(());
    }
    Err(ForgeUnsupported::PushMayWriteSharpRefs.into())
}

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
    Ok(crate::changeset::changed_paths(
        &repo, fork_tree, head.tree,
    )?)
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

// Plan: sharp-forge-compose-candidate (forge plan section 5 Sharp, section 4.5)
// Intent: the queue hands Sharp trunk and an ordered list of branches. It gets one candidate commit, and for
//         each branch either "merged" or the terms Sharp could not settle.
// Approach: fold `projection_git::merge_tips` over the members in order, each on a two-parent merge commit the
//           earlier members made. A member with an open term is left out and reported, and the fold continues.
//           The gate runs once on the last tree. Only when it refuses does the fold run again with a gate for
//           each member, so the member that breaks the tree is the one that is named. Policy and hooks are
//           trunk's at every step, never a member's. The queue stays forgectl's (owner decision, 13 October
//           2026: Sharp is not a merge queue).
//           `preview_candidate` is the same fold with Git's own three-way tree merge as the only merge step. It
//           keeps its objects in memory and runs nothing.
// Status: implemented, compile only, untested. Landing the candidate is the queue's compare-and-swap, not here.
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

/// One term with no settled answer: the question a member's author gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTerm {
    /// The id `projection_git::term_id` gives the three sides.
    pub term: String,
    pub path: String,
    /// Why it is open: `both-modified`, `add-add`, `modify-delete`, `rename-related`, `mode`, `submodule`,
    /// `resource:<name>`, or `gate` when the merged tree failed the gate.
    pub classification: String,
    /// The gate's errors, or the other name of a renamed file.
    pub detail: Option<String>,
    /// The blob at the merge base, in the member (`ours`), and in trunk plus the members before it (`theirs`).
    /// `None` when the side has no such file.
    pub base_oid: Option<String>,
    pub ours_oid: Option<String>,
    pub theirs_oid: Option<String>,
}

impl OpenTerm {
    fn of(t: &crate::projection_git::Term) -> OpenTerm {
        let hex = |id: Option<ObjectId>| id.map(|i| i.to_hex());
        OpenTerm {
            term: t.term.clone(),
            path: t.path.clone(),
            classification: t.classification.clone(),
            detail: t.detail.clone(),
            base_oid: hex(t.base),
            ours_oid: hex(t.ours),
            theirs_oid: hex(t.theirs),
        }
    }
}

/// What happened to one member of a composed candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberOutcome {
    /// The candidate holds every commit of the member. It may have been in trunk already.
    Merged,
    /// The member is left out. The members behind it were composed without it.
    Question { terms: Vec<OpenTerm> },
    /// The member's ref no longer names `head_oid`. `None` when the ref is gone.
    Moved { observed_oid: Option<String> },
    /// The member shares no commit with trunk, so there is nothing to merge over.
    NoCommonAncestor,
}

/// The candidate and the fate of each member, in the order asked. A gate that passed proves the merged tree
/// compiles. It proves nothing about behavior (`docs/merge-conflict-taxonomy.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateReport {
    pub trunk_oid: String,
    /// The commit that holds trunk plus every merged member. `None` when no member added a commit to trunk. No
    /// ref names it, so the consumer lands it or names it before `git gc` drops it (two weeks by default).
    pub candidate_oid: Option<String>,
    pub members: Vec<(String, MemberOutcome)>,
    /// Whether a gate command ran on the candidate tree and passed. `false` when trunk names no gate.
    pub gated: bool,
}

/// Trunk plus the members merged so far.
struct Stack {
    tip: gitlib::Commit,
    gated: bool,
}

/// Compose one candidate from trunk and `members`, in order. It writes objects. It moves no ref and logs no
/// operation. The same request on the same repository gives the same commit.
///
/// The gate is trunk's and it runs members' code through `runner`. With no sandbox the whole call is refused
/// ([`ForgeError::NoSandbox`]). Blocking: it starts its own runtime for the gate.
pub fn compose_candidate(
    request: &CandidateRequest,
    runner: &dyn CheckRunner,
) -> Result<CandidateReport, ForgeError> {
    require_plain_push_merge(&request.repo)?;
    let repo = open_repo(&request.repo)?;
    let trunk = commit(&repo, &request.trunk_oid)?;
    if branch_target(&repo, &request.trunk_ref)? != Some(trunk.id) {
        return Err(ForgeError::Request(format!(
            "{} no longer names {}",
            request.trunk_ref, request.trunk_oid
        )));
    }
    // Every ref is read once, here. A push during the fold changes the next candidate, not this one.
    let mut heads = Vec::new();
    for member in &request.members {
        let wanted =
            ObjectId::from_hex(&member.head_oid).map_err(|e| ForgeError::Request(e.to_string()))?;
        let observed = branch_target(&repo, &member.branch_ref)?;
        heads.push(if observed == Some(wanted) {
            Ok(gitlib::read_commit(&repo, wanted)?)
        } else {
            Err(MemberOutcome::Moved {
                observed_oid: observed.map(|id| id.to_hex()),
            })
        });
    }
    let (mut stack, mut outcomes) = fold(&repo, &trunk, request, &heads, None)?;
    if stack.tip.id != trunk.id {
        let report = run_gate(&repo, stack.tip.tree, trunk.id, runner)?;
        if report.passed() {
            stack.gated = report.command.is_some();
        } else {
            (stack, outcomes) = fold(&repo, &trunk, request, &heads, Some(runner))?;
        }
    }
    Ok(CandidateReport {
        trunk_oid: request.trunk_oid.clone(),
        candidate_oid: (stack.tip.id != trunk.id).then(|| stack.tip.id.to_hex()),
        members: request
            .members
            .iter()
            .map(|m| m.ticket.clone())
            .zip(outcomes)
            .collect(),
        gated: stack.gated,
    })
}

/// One pass over the members. With `gate`, each step is gated before it joins the stack.
fn fold(
    repo: &Repo,
    trunk: &gitlib::Commit,
    request: &CandidateRequest,
    heads: &[Result<gitlib::Commit, MemberOutcome>],
    gate: Option<&dyn CheckRunner>,
) -> Result<(Stack, Vec<MemberOutcome>), ForgeError> {
    let mut stack = Stack {
        tip: trunk.clone(),
        gated: false,
    };
    let mut trunk_fails = None;
    let mut outcomes = Vec::new();
    for (member, head) in request.members.iter().zip(heads) {
        let head = match head {
            Ok(head) => head,
            Err(moved) => {
                outcomes.push(moved.clone());
                continue;
            }
        };
        let merged = projection_git::merge_tips(repo, head, &stack.tip)?;
        let (Some(base), Some(base_tree)) = (merged.base, merged.base_tree) else {
            outcomes.push(MemberOutcome::NoCommonAncestor);
            continue;
        };
        if base == head.id {
            outcomes.push(MemberOutcome::Merged);
            continue;
        }
        let mut terms = merged.terms;
        let mut gated = stack.gated && merged.tree == stack.tip.tree;
        if let (Some(runner), true, false) = (gate, terms.is_empty(), merged.tree == stack.tip.tree)
        {
            let report = run_gate(repo, merged.tree, trunk.id, runner)?;
            gated = report.passed() && report.command.is_some();
            if !report.passed() {
                // Trunk may be the one that is broken. The question says so.
                let broken = match trunk_fails {
                    Some(known) => known,
                    None => !run_gate(repo, trunk.tree, trunk.id, runner)?.passed(),
                };
                trunk_fails = Some(broken);
                let why = refusal(&report, broken);
                let sides = Sides::compute(repo, base_tree, head.tree, stack.tip.tree)?;
                terms = projection_git::gate_terms(
                    repo,
                    &report,
                    &why,
                    merged.tree,
                    head.tree,
                    stack.tip.tree,
                    &sides,
                )?;
                // A member that only deletes has no file left to name, and it still gets its question.
                if terms.is_empty() {
                    for c in &sides.ours {
                        let (path, theirs) = (&c.path, stack.tip.tree);
                        let mut t = projection_git::path_term(
                            repo, path, base_tree, head.tree, theirs, "gate",
                        )?;
                        t.detail = Some(why.clone());
                        terms.push(t);
                    }
                }
                if terms.is_empty() {
                    return Err(ForgeError::Repository(format!(
                        "the gate refused {} and it changes no path to name: {why}",
                        member.branch_ref
                    )));
                }
            }
        }
        if !terms.is_empty() {
            outcomes.push(MemberOutcome::Question {
                terms: terms.iter().map(OpenTerm::of).collect(),
            });
            continue;
        }
        let message = format!(
            "merge {} into {}\n\nMember: {}\n",
            projection_git::short_ref(&member.branch_ref),
            projection_git::short_ref(&request.trunk_ref),
            head.id
        );
        // Stamped with the later parent's time, not the clock, so a repeated request gives the same commit.
        let stamp = stack.tip.time.max(head.time);
        let parents = [stack.tip.id, head.id];
        let id = gitlib::write_commit_at(repo, merged.tree, &parents, &message, stamp)?;
        stack = Stack {
            tip: gitlib::read_commit(repo, id)?,
            gated,
        };
        outcomes.push(MemberOutcome::Merged);
    }
    Ok((stack, outcomes))
}

/// The gate on one tree. A gate that could not start says nothing about a member, so it is an error.
fn run_gate(
    repo: &Repo,
    tree: ObjectId,
    trunk: ObjectId,
    runner: &dyn CheckRunner,
) -> Result<land::GateReport, ForgeError> {
    let report = land::gate_with(repo, tree, trunk, runner)?;
    if report.status == "failed" && report.exit == Some(-1) {
        return Err(ForgeError::GateDidNotRun(report.stderr.unwrap_or_default()));
    }
    Ok(report)
}

/// How the gate refused a member, for the question's detail.
fn refusal(report: &land::GateReport, trunk_fails: bool) -> String {
    let mut why = match report.status.as_str() {
        "vetoed" => format!(
            "passed, and trunk's pre-merge hook {} vetoed the merged tree: {}",
            report
                .hook
                .as_deref()
                .and_then(|h| Path::new(h).file_name())
                .unwrap_or_default()
                .to_string_lossy(),
            report.hook_reason.as_deref().unwrap_or("")
        ),
        "timed out" => "ran past its time limit on the merged tree".to_string(),
        _ => "refused the merged tree".to_string(),
    };
    if trunk_fails {
        why.push_str(". Trunk alone fails too");
    }
    // `tsc` prints `src/a.ts(3,7): error TS2554: ...` on stdout.
    for line in report.stdout.iter().flat_map(|s| s.lines()) {
        if line.contains("): error TS") {
            why.push_str("\n");
            why.push_str(line.trim());
        }
    }
    why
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
                        classification: c.kind.clone(),
                        detail: None,
                        base_oid: c.base_id.map(|i| i.to_hex()),
                        ours_oid: c.ours_id.map(|i| i.to_hex()),
                        theirs_oid: c.theirs_id.map(|i| i.to_hex()),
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

// Plan: sharp-forge-server-resolutions (forge plan §5 Sharp, §4.5)
// Intent: a conflict answered once stays answered for every later ticket that meets the same term.
// Approach: the forge has one bare repository per project, and Sharp runs beside it. So the memo that
//           `projection_git` keeps in that repository is the server's store: every ticket of the repository
//           reads it, and no push can write it (`prepare_plain_push`). `answer` writes it and moves no branch,
//           unlike `resolve`, which also commits the answer on one branch.
// Status: implemented, compile only, untested. An answer is the text of a file. "Delete the file" has no form.
/// The answer to one question of a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The term as the question gave it. Its id is computed again from its three sides.
    pub term: OpenTerm,
    /// The whole resolved file.
    pub content: Vec<u8>,
    /// Who answered, for the audit record. Sharp does not interpret it.
    pub answered_by: String,
}

/// Keep `answer` for every later merge in this repository that meets the same term. Returns the id of the blob
/// it stands for. It moves no branch and no trunk ref. Compose again to use it.
///
/// The first answer stands. The same answer again is accepted, and another one is refused
/// ([`ForgeUnsupported::AlreadyAnswered`]), because tickets may have landed on the first. The consumer decides
/// who may answer: it hands on only a term that a candidate gave to that ticket.
pub fn answer(repo: &Path, answer: &Answer) -> Result<String, ForgeError> {
    require_plain_push_merge(repo)?;
    let repo = open_repo(repo)?;
    let term = &answer.term;
    // These two are about the whole merged tree. No text for one file is keyed to that.
    if term.classification == "gate" || term.classification.starts_with("resource:") {
        return Err(ForgeUnsupported::NotAnsweredByText(term.classification.clone()).into());
    }
    if answer.answered_by.trim().is_empty() {
        return Err(ForgeError::Request("an answer names who gave it".into()));
    }
    let side = |oid: &Option<String>| -> Result<Option<ObjectId>, ForgeError> {
        let Some(hex) = oid else { return Ok(None) };
        let id = ObjectId::from_hex(hex).map_err(|e| ForgeError::Request(e.to_string()))?;
        // A submodule side names a commit elsewhere, and a directory side is a tree. Neither is a file.
        if gitlib::object_kind(&repo, id).ok().as_deref() != Some("blob") {
            return Err(ForgeError::Request(format!(
                "{hex} is not a file of this repository"
            )));
        }
        Ok(Some(id))
    };
    let id = term_id(
        side(&term.base_oid)?,
        side(&term.ours_oid)?,
        side(&term.theirs_oid)?,
    );
    if id != term.term {
        return Err(ForgeError::Request(format!(
            "term {} does not name these three sides",
            term.term
        )));
    }
    let blob = gitlib::write_blob(&repo, &answer.content)?;
    let stands = projection_git::memo_answer(&repo, &id, blob, answer.answered_by.trim())?;
    if stands != blob {
        return Err(ForgeUnsupported::AlreadyAnswered { term: id }.into());
    }
    Ok(blob.to_hex())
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

// Plan: sharp-forge-equal-by-meaning (forge plan section 5 Sharp, section 4.6 step 1; taxonomy A7)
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

// Plan: sharp-forge-select-from-commit (forge plan section 5 Sharp, section 4.6 step 2)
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

// Plan: sharp-forge-typescript-gate (forge plan section 5 Sharp)
// Intent: a consumer knows which languages the merge gate proves compilation for.
// Approach: `land::detect_gate` already picks `tsc --noEmit` for a tree with a root `tsconfig.json` and no root
//           `Cargo.toml`. Two gaps are left. A tree with both runs `cargo check` only. The TypeScript path of the
//           semantic ladder (`semantic_merge_ts`) runs no compile gate of its own.
// Status: Rust answers yes. TypeScript and every other language are a refusal.
/// Whether the land gate can prove compilation for `language` in this build.
pub fn require_compile_gate(language: SourceLanguage) -> Result<(), ForgeUnsupported> {
    match language {
        SourceLanguage::Rust => Ok(()),
        SourceLanguage::TypeScript | SourceLanguage::Other => Err(ForgeUnsupported::NoCompileGate),
    }
}

// Plan: sharp-forge-load-test (forge plan section 5 Sharp)
// Intent: the forge is multi-repository, and Sharp's design claims no load test (`docs/scale-limits.md`).
// Approach: a measured cost statement recorded in Sharp's own documents. It is a measurement, not code.
// Status: refuses. No measurement exists. `preview_candidate` and `write_set` open the repository on every call
//         and have never been timed.
/// Whether Sharp states a measured cost for a multi-repository host. Always refused.
pub fn require_load_test() -> Result<(), ForgeUnsupported> {
    Err(ForgeUnsupported::NoLoadTest)
}
