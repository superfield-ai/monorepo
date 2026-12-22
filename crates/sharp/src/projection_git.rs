//! `projection <branch> [--target <ref>]`: the speculative merge of a branch
//! over a target, kept as a commit under `refs/sharp/projections/<target>/<branch>`
//! (`docs/git-backed-design.md` §6, §6.1, §6.2).
//!
//! Steps, as §6 lists them:
//! 1. merge base of the two tips;
//! 2. the library's tree merge ([`gitlib::merge_trees`]), which already runs
//!    rename detection on both sides (§6.2 item 4);
//! 3. for each conflicted path only, the three blobs go through the Tier-1
//!    ladder of `tier1.rs` on that path: whitespace equivalence, then concat
//!    additions. Modify/delete and add/add escalate. Hooks are skipped (no
//!    workspace root here). A resolved blob replaces the conflicted entry;
//! 4. every path still unresolved becomes a term (§6.1): the three blob ids,
//!    the classification, and a term id that is the SHA-256 of the three ids.
//!    A memo under `refs/notes/sharp/resolutions` for that term id is applied
//!    without asking;
//! 5. the projection commit (parent: the branch tip; target tip and base in
//!    the message; time: the later tip's) is written and the
//!    projection ref moved by compare-and-swap; the conflict note is written on
//!    the commit under `refs/notes/sharp/conflict`;
//! 6. `{status, commit, tree, target, branch, base, terms}` is printed.
//!    Exit 0 on `clean`, 2 on `dilemma`.
//!
//! Sides: `ours` is the branch, `theirs` is the target, in the tree merge, in
//! every term, and in the term id. Notes keyed by a term id hang off a blob
//! whose content is the term id (§4).

use std::collections::BTreeMap;

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cargo_check::{CheckRunner, SandboxedCheck};
use crate::error::SharpError;
use crate::gitlib::{self, Conflict, ObjectId, Repo};
use crate::ops::{self, RefMove};
use crate::tier1;

/// Where projection refs live (§4).
pub const PROJECTION_PREFIX: &str = "refs/sharp/projections/";
/// Per projection commit: status and terms (§4, §6.1).
pub const CONFLICT_NOTES: &str = "refs/notes/sharp/conflict";
/// Per term id: the resolved blob (§4, §6.1).
pub const RESOLUTION_NOTES: &str = "refs/notes/sharp/resolutions";

/// Per resolved blob: the blob itself. A memo only names its blob in JSON, which git does not follow, so this
/// ref is what keeps the answer from `git gc`.
pub const RESOLVED_BLOBS: &str = "refs/notes/sharp/resolved";

const ABOUT: &str = "Speculative merge of a branch over a target: clean or dilemma with terms (§6)";

/// One unresolved path of a projection (§6.1 "term").
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Term {
    pub path: String,
    /// SHA-256 hex over the three blob ids.
    pub term: String,
    pub base: Option<ObjectId>,
    pub ours: Option<ObjectId>,
    pub theirs: Option<ObjectId>,
    #[serde(default)]
    pub base_mode: Option<String>,
    #[serde(default)]
    pub ours_mode: Option<String>,
    #[serde(default)]
    pub theirs_mode: Option<String>,
    /// The Tier-1 classification: `both-modified`, `add-add`, `modify-delete`,
    /// `rename-related`, `mode`, `binary`, `submodule`, or the library's kind.
    pub classification: String,
    /// The blob the library left at `path` in the merged tree (markers), if any.
    #[serde(default)]
    pub merged: Option<ObjectId>,
    /// Why the ladder stopped here, for the `gate`, `resource:<name>` and
    /// rename classifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The conflict note on a projection commit (§6.1).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConflictNote {
    pub status: String,
    /// The trunk commit the gate last ran against; `land` fills it (§7).
    pub gated_at: Option<ObjectId>,
    pub target: String,
    pub branch: String,
    pub target_tip: ObjectId,
    pub branch_tip: ObjectId,
    pub base: Option<ObjectId>,
    pub terms: Vec<Term>,
}

/// A computed projection.
#[derive(Debug, Clone)]
pub struct Projection {
    pub refname: String,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub note: ConflictNote,
}

impl Projection {
    pub fn is_clean(&self) -> bool {
        self.note.terms.is_empty()
    }

    /// The §6.2 output object.
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.note.status,
            "commit": self.commit,
            "tree": self.tree,
            "target": self.note.target,
            "branch": self.note.branch,
            "base": self.note.base,
            "ref": self.refname,
            "terms": self.note.terms,
        })
    }
}

pub fn command() -> Command {
    Command::new("projection")
        .about(ABOUT)
        .arg(Arg::new("branch").required(true).help("Branch name or ref"))
        .arg(
            Arg::new("target")
                .long("target")
                .value_name("REF")
                .help("Target branch; default: main, else master"),
        )
        .arg(crate::land::trusted_tree_arg())
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let branch = matches.get_one::<String>("branch").expect("required");
    let target = target_or_default(repo, matches.get_one::<String>("target"))?;
    let runner = crate::land::runner_of(matches);
    let p = compute_with(repo, branch, &target, runner.as_ref())?;
    finish(p)
}

/// Print the projection on stdout and map a dilemma to exit 2. The JSON goes
/// to stdout on both statuses (§6.2 item 1); on a dilemma the error object
/// follows on stderr, as the §10 contract asks.
pub fn finish(p: Projection) -> Result<Value, SharpError> {
    let out = p.to_json();
    if p.is_clean() {
        return Ok(out);
    }
    println!("{out}");
    Err(SharpError::Dilemma(format!(
        "{} unresolved term(s) in the projection of {} over {}",
        p.note.terms.len(),
        p.note.branch,
        p.note.target
    )))
}

// ── Naming ──────────────────────────────────────────────────────────────────

/// The default target: `--target`, else `main`, else `master`.
pub fn target_or_default(repo: &Repo, target: Option<&String>) -> Result<String, SharpError> {
    if let Some(t) = target {
        return Ok(t.clone());
    }
    for name in ["main", "master"] {
        if gitlib::ref_target(repo, &format!("refs/heads/{name}"))?.is_some() {
            return Ok(name.to_string());
        }
    }
    Err(SharpError::Usage(
        "no main or master branch; give --target".into(),
    ))
}

/// `refs/heads/<name>` unless `name` already starts with `refs/`.
pub fn full_ref(name: &str) -> String {
    if name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

/// The short name a projection ref encodes: `refs/heads/x` becomes `x`;
/// any other full ref keeps its full name.
pub fn short_ref(name: &str) -> String {
    name.strip_prefix("refs/heads/").unwrap_or(name).to_string()
}

fn encode_component(s: &str) -> String {
    s.replace('%', "%25").replace('/', "%2F")
}

/// `refs/sharp/projections/<target>/<branch>` with `/` in either name
/// encoded as `%2F` (§6.2 item 3).
pub fn projection_ref(target: &str, branch: &str) -> String {
    format!(
        "{PROJECTION_PREFIX}{}/{}",
        encode_component(&short_ref(target)),
        encode_component(&short_ref(branch))
    )
}

// ── Terms and memos ─────────────────────────────────────────────────────────

/// The term id: SHA-256 hex over the three blob ids, `-` for an absent side.
pub fn term_id(base: Option<ObjectId>, ours: Option<ObjectId>, theirs: Option<ObjectId>) -> String {
    let side = |id: Option<ObjectId>| id.map(|i| i.to_hex()).unwrap_or_else(|| "-".into());
    let mut h = Sha256::new();
    h.update(side(base).as_bytes());
    h.update(b"\n");
    h.update(side(ours).as_bytes());
    h.update(b"\n");
    h.update(side(theirs).as_bytes());
    h.update(b"\n");
    hex::encode(h.finalize())
}

/// The blob a term's notes hang off: its content is the term id (§4).
pub fn term_key(repo: &Repo, term: &str) -> Result<ObjectId, SharpError> {
    gitlib::write_blob(repo, term.as_bytes())
}

/// The memoized resolution for `term`, if any.
pub fn memo_get(repo: &Repo, term: &str) -> Result<Option<ObjectId>, SharpError> {
    let key = term_key(repo, term)?;
    match gitlib::notes_get(repo, RESOLUTION_NOTES, key)? {
        Some(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let v: Value = serde_json::from_str(text.trim())?;
            let hex = v
                .get("blob")
                .and_then(Value::as_str)
                .ok_or_else(|| SharpError::Git(format!("memo for {term} has no blob")))?;
            Ok(Some(ObjectId::from_hex(hex)?))
        }
        None => Ok(None),
    }
}

/// Record `blob` as the resolution of `term`.
pub fn memo_set(repo: &Repo, term: &str, blob: ObjectId, mode: &str) -> Result<(), SharpError> {
    let body = json!({ "term": term, "blob": blob, "mode": mode });
    memo_write(repo, term, blob, body, false)
}

/// Record `blob` as the answer to `term`, with who gave it. The answer that is there already is not written again.
pub fn memo_answer(
    repo: &Repo,
    term: &str,
    blob: ObjectId,
    answered_by: &str,
) -> Result<(), SharpError> {
    let bytes = gitlib::read_blob(repo, blob)?;
    gitlib::notes_update(repo, RESOLVED_BLOBS, blob, |there| {
        Ok(there.is_none().then(|| bytes.clone()))
    })?;
    let body = json!({ "term": term, "blob": blob, "answered_by": answered_by });
    memo_write(repo, term, blob, body, true)?;
    drop_projections(repo)
}

/// Write one resolution record. History only grows (`docs/git-backed-design.md` §2.4): a record with another blob
/// supersedes the one there and names it, and the older record stays in the history of [`RESOLUTION_NOTES`].
fn memo_write(
    repo: &Repo,
    term: &str,
    blob: ObjectId,
    body: Value,
    once: bool,
) -> Result<(), SharpError> {
    let key = term_key(repo, term)?;
    gitlib::notes_update(repo, RESOLUTION_NOTES, key, |there| {
        let mut body = body.clone();
        if let Some((record, bytes)) = there {
            let old: Value = serde_json::from_slice(bytes)?;
            if old["blob"] != json!(blob) {
                body["supersedes"] = json!({ "record": record, "blob": old["blob"] });
            } else if once {
                return Ok(None);
            } else if let Some(earlier) = old.get("supersedes") {
                body["supersedes"] = earlier.clone();
            }
        }
        Ok(Some(serde_json::to_vec(&body)?))
    })
    .map(|_| ())
}

/// Delete every stored projection. Each is a cache of a merge, and an answer is an input of that merge.
fn drop_projections(repo: &Repo) -> Result<(), SharpError> {
    for (name, commit) in gitlib::list_refs(repo, PROJECTION_PREFIX)? {
        match gitlib::delete_ref_cas(repo, &name, commit) {
            Ok(()) | Err(SharpError::RefCasFailed { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The conflict note of a projection commit.
pub fn load_note(repo: &Repo, commit: ObjectId) -> Result<Option<ConflictNote>, SharpError> {
    match gitlib::notes_get(repo, CONFLICT_NOTES, commit)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

// ── The computation ─────────────────────────────────────────────────────────

/// Compute the projection of `branch` over `target`, write the commit, move
/// the ref, write the note. Always recomputes.
///
/// A both-sides merge runs the gate command on the merged tree, which is candidate code, so
/// `compute` runs it through the default [`SandboxedCheck`] and refuses with
/// [`SharpError::SandboxUnavailable`] when none is configured. [`compute_with`] names the runner.
pub fn compute(repo: &Repo, branch: &str, target: &str) -> Result<Projection, SharpError> {
    compute_with(repo, branch, target, &SandboxedCheck::from_env())
}

/// [`compute`] with the gate command run through `runner` ([`crate::cargo_check::HostCheck`]
/// for a trusted tree).
pub fn compute_with(
    repo: &Repo,
    branch: &str,
    target: &str,
    runner: &dyn CheckRunner,
) -> Result<Projection, SharpError> {
    let branch_ref = full_ref(branch);
    let target_ref = full_ref(target);
    let branch_tip = gitlib::ref_target(repo, &branch_ref)?
        .ok_or_else(|| SharpError::RefNotFound(branch_ref.clone()))?;
    let target_tip = gitlib::ref_target(repo, &target_ref)?
        .ok_or_else(|| SharpError::RefNotFound(target_ref.clone()))?;
    let ours = gitlib::read_commit(repo, branch_tip)?;
    let theirs = gitlib::read_commit(repo, target_tip)?;
    let (ours_tree, theirs_tree) = (ours.tree, theirs.tree);

    // 1. to 4.: the merge base, the tree merge, the ladder and the memos
    let TipMerge {
        base,
        base_tree,
        tree,
        mut terms,
    } = merge_tips(repo, &ours, &theirs)?;

    // The honesty rule (§6.2 item 8): a tree the gate refuses is a dilemma.
    let mut gated_at = None;
    if terms.is_empty() {
        if let Some(bt) = base_tree {
            let sides = Sides::compute(repo, bt, ours_tree, theirs_tree)?;
            let (extra, gated) = honesty_terms(
                repo,
                tree,
                ours_tree,
                theirs_tree,
                &sides,
                target_tip,
                runner,
            )?;
            terms.extend(extra);
            gated_at = gated;
        }
    }

    // 5. commit, ref, note
    let status = if terms.is_empty() { "clean" } else { "dilemma" };
    let message = format!(
        "projection of {} over {}\n\nStatus: {status}\nTarget: {target_tip}\nBranch: {branch_tip}\nBase: {}\n",
        short_ref(&branch_ref),
        short_ref(&target_ref),
        base.map(|b| b.to_hex()).unwrap_or_else(|| "-".into())
    );
    // The commit is stamped with the later tip's time, not the clock, so its
    // id is a function of the tips, the base and the tree: a recompute of the
    // same inputs lands on the same commit, and a moved tip gives a new one.
    let stamp = ours.time.max(theirs.time);
    let commit = gitlib::write_commit_at(repo, tree, &[branch_tip], &message, stamp)?;
    let refname = projection_ref(&target_ref, &branch_ref);
    let mut before = gitlib::ref_target(repo, &refname)?;
    let mut last = None;
    for _ in 0..8 {
        match gitlib::update_ref_cas(repo, &refname, commit, before, "projection") {
            Ok(()) => {
                last = None;
                break;
            }
            Err(e @ SharpError::RefCasFailed { .. }) => {
                last = Some(e);
                before = gitlib::ref_target(repo, &refname)?;
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(e) = last {
        return Err(e);
    }
    let note = ConflictNote {
        status: status.to_string(),
        gated_at,
        target: short_ref(&target_ref),
        branch: short_ref(&branch_ref),
        target_tip,
        branch_tip,
        base,
        terms,
    };
    gitlib::notes_set(repo, CONFLICT_NOTES, commit, &serde_json::to_vec(&note)?)?;
    // A recompute that lands on the same commit moved nothing: log only
    // real moves, so `undo` never records a no-op.
    if before != Some(commit) {
        ops::record(
            repo,
            "projection",
            &[RefMove {
                name: refname.clone(),
                before,
                after: Some(commit),
            }],
            None,
        )?;
    }
    Ok(Projection {
        refname,
        commit,
        tree,
        note,
    })
}

/// Steps 1 to 4 of §6 over two commits.
pub(crate) struct TipMerge {
    pub base: Option<ObjectId>,
    pub base_tree: Option<ObjectId>,
    pub tree: ObjectId,
    pub terms: Vec<Term>,
}

/// Merge the branch commit `ours` over the target commit `theirs`, with no gate, no commit and no ref.
/// [`compute_with`] and [`crate::forge::compose_candidate`] both stand on it, so a queue candidate and a
/// projection give one conflict one term id.
pub(crate) fn merge_tips(
    repo: &Repo,
    ours: &gitlib::Commit,
    theirs: &gitlib::Commit,
) -> Result<TipMerge, SharpError> {
    // 1. merge base
    let base = gitlib::merge_base(repo, ours.id, theirs.id)?;
    let base_tree = match base {
        Some(b) => Some(gitlib::read_commit(repo, b)?.tree),
        None => None,
    };

    // 2. tree merge, 3. + 4. the ladder, then memos, per conflicted path
    let (mut tree, mut terms) = merge_with_ladder(repo, base_tree, ours.tree, theirs.tree)?;

    // A changeset fission deferred (§12) is a conflicted commit: its note
    // holds the terms it could not settle. The branch inherits them until a
    // memo (a `resolve` on this branch) settles each one.
    // A later changeset on the branch that rewrote the path settles it too.
    let mut inherited: Vec<(String, String, ObjectId)> = Vec::new();
    let mut rewritten: std::collections::BTreeSet<String> = Default::default();
    for c in gitlib::rev_walk(repo, &[ours.id], &[theirs.id])? {
        let Some(note) = load_note(repo, c)? else {
            rewritten.extend(crate::changeset::footprint_of(repo, c)?.writes);
            continue;
        };
        if note.status != "deferred" {
            rewritten.extend(crate::changeset::footprint_of(repo, c)?.writes);
            continue;
        }
        for t in note.terms {
            if terms.iter().any(|x| x.path == t.path) || rewritten.contains(&t.path) {
                continue;
            }
            match memo_get(repo, &t.term)? {
                Some(blob) => {
                    let mode = t.ours_mode.clone().unwrap_or_else(|| "100644".into());
                    inherited.push((t.path.clone(), mode, blob));
                }
                None => terms.push(t),
            }
        }
    }
    if !inherited.is_empty() {
        tree = gitlib::edit_tree(repo, Some(tree), &inherited, &[])?;
    }
    Ok(TipMerge {
        base,
        base_tree,
        tree,
        terms,
    })
}

/// What each side changed against the base, for the rungs that look past
/// the conflicted paths (§6.2 items 4, 7 and 8).
pub struct Sides {
    pub base: ObjectId,
    pub ours: Vec<gitlib::DiffChange>,
    pub theirs: Vec<gitlib::DiffChange>,
}

impl Sides {
    pub fn compute(
        repo: &Repo,
        base: ObjectId,
        ours: ObjectId,
        theirs: ObjectId,
    ) -> Result<Sides, SharpError> {
        Ok(Sides {
            base,
            ours: gitlib::diff_trees(repo, base, ours)?,
            theirs: gitlib::diff_trees(repo, base, theirs)?,
        })
    }
}

/// Steps 2 to 4 of §6 without a ref: the library's tree merge of `ours` and
/// `theirs` over `base`, the Tier-1 ladder on every conflicted path, then the
/// memoized resolutions, then the rungs that work on the whole tree:
/// symbol-rename propagation on both sides (§6.2 item 4) and resource
/// interference (§6.2 item 7). Returns the final tree and the terms still
/// open. `land --fission` (§12) runs it per changeset.
pub fn merge_with_ladder(
    repo: &Repo,
    base_tree: Option<ObjectId>,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
) -> Result<(ObjectId, Vec<Term>), SharpError> {
    let merged = gitlib::merge_trees(repo, base_tree, ours_tree, theirs_tree)?;
    let sides = match base_tree {
        Some(b) => Some(Sides::compute(repo, b, ours_tree, theirs_tree)?),
        None => None,
    };
    let mut upserts: Vec<(String, String, ObjectId)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    let mut terms: Vec<Term> = Vec::new();
    for c in &merged.conflicts {
        match resolve_conflict(repo, c, sides.as_ref())? {
            Resolved::Blob {
                path,
                mode,
                id,
                remove,
            } => {
                upserts.push((path, mode, id));
                deletes.extend(remove);
            }
            Resolved::Term(term) => {
                let mut term = *term;
                if let Some(blob) = memo_get(repo, &term.term)? {
                    let mode = entry_mode(c);
                    upserts.push((c.path.clone(), mode, blob));
                    if c.theirs_path != c.path {
                        deletes.push(c.theirs_path.clone());
                    }
                    continue;
                }
                term.merged = c.merged_id;
                terms.push(term);
            }
        }
    }
    let mut tree = if upserts.is_empty() && deletes.is_empty() {
        merged.tree
    } else {
        gitlib::edit_tree(repo, Some(merged.tree), &upserts, &deletes)?
    };
    if let Some(s) = &sides {
        // Symbol-rename propagation, both directions (§6.2 item 4): a symbol
        // one side renamed everywhere is renamed in the files the other side
        // touched, so a stale caller added beside the rename follows it.
        let mut ups: Vec<(String, String, ObjectId)> = Vec::new();
        let ren_ours = side_renames(repo, &s.ours)?;
        let ren_theirs = side_renames(repo, &s.theirs)?;
        propagate_renames(repo, tree, &ren_ours, &s.theirs, &terms, &mut ups)?;
        propagate_renames(repo, tree, &ren_theirs, &s.ours, &terms, &mut ups)?;
        if !ups.is_empty() {
            tree = gitlib::edit_tree(repo, Some(tree), &ups, &[])?;
        }
        // A `use` line both sides added to one Rust file (taxonomy B13): the
        // library merges it clean with the line twice, so the ladder never
        // saw it. Keep one.
        let mut ups: Vec<(String, String, ObjectId)> = Vec::new();
        let theirs_touched: std::collections::BTreeSet<&str> = touched_paths(&s.theirs)
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        for c in touched_paths(&s.ours) {
            if !is_rust(&c.path)
                || !theirs_touched.contains(c.path.as_str())
                || terms.iter().any(|t| t.path == c.path)
            {
                continue;
            }
            let Some(entry) = gitlib::tree_lookup(repo, tree, &c.path)? else {
                continue;
            };
            if entry.mode == "040000" || entry.mode == "160000" {
                continue;
            }
            let Some(text) = read_text(repo, entry.id)? else {
                continue;
            };
            if let Some(fixed) = crate::textmerge::dedup_use_lines(&text) {
                let id = gitlib::write_blob(repo, fixed.as_bytes())?;
                ups.push((c.path.clone(), entry.mode.clone(), id));
            }
        }
        if !ups.is_empty() {
            tree = gitlib::edit_tree(repo, Some(tree), &ups, &[])?;
        }
        // Resource interference (§6.2 item 7).
        let extra = resource_terms(repo, tree, ours_tree, theirs_tree, s, &terms)?;
        terms.extend(extra);
    }
    Ok((tree, terms))
}

/// The paths a side added, modified or renamed to.
fn touched_paths(changes: &[gitlib::DiffChange]) -> Vec<&gitlib::DiffChange> {
    changes
        .iter()
        .filter(|c| !matches!(c.kind, gitlib::ChangeKind::Deleted))
        .collect()
}

fn is_rust(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e == "rs")
}

/// The symbol renames a side made across the Rust files it modified.
fn side_renames(
    repo: &Repo,
    changes: &[gitlib::DiffChange],
) -> Result<Vec<(String, String)>, SharpError> {
    let mut pairs = Vec::new();
    for c in changes {
        let (Some(old), Some(new)) = (c.old_id, c.new_id) else {
            continue;
        };
        if !is_rust(&c.path) {
            continue;
        }
        let ob = gitlib::read_blob(repo, old)?;
        let nb = gitlib::read_blob(repo, new)?;
        if gitlib::is_binary(&ob) || gitlib::is_binary(&nb) {
            continue;
        }
        if let (Ok(o), Ok(n)) = (String::from_utf8(ob), String::from_utf8(nb)) {
            pairs.push((o, n));
        }
    }
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    Ok(crate::textmerge::detect_renames(&pairs))
}

/// Apply `renames` to every Rust file in `tree` that `other` touched and
/// that is not an open term.
fn propagate_renames(
    repo: &Repo,
    tree: ObjectId,
    renames: &[(String, String)],
    other: &[gitlib::DiffChange],
    terms: &[Term],
    ups: &mut Vec<(String, String, ObjectId)>,
) -> Result<(), SharpError> {
    if renames.is_empty() {
        return Ok(());
    }
    for c in touched_paths(other) {
        if !is_rust(&c.path) || terms.iter().any(|t| t.path == c.path) {
            continue;
        }
        let Some(entry) = gitlib::tree_lookup(repo, tree, &c.path)? else {
            continue;
        };
        if entry.mode == "040000" || entry.mode == "160000" {
            continue;
        }
        let bytes = gitlib::read_blob(repo, entry.id)?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if let Some(renamed) = crate::textmerge::rename_identifiers(&text, renames) {
            if renamed != text {
                let id = gitlib::write_blob(repo, renamed.as_bytes())?;
                ups.push((c.path.clone(), entry.mode.clone(), id));
            }
        }
    }
    Ok(())
}

/// The `[[resource]]` rules of `.sharp/resources.toml` in `tree`.
fn resource_rules(repo: &Repo, tree: ObjectId) -> Result<Vec<(String, Vec<String>)>, SharpError> {
    match gitlib::tree_lookup(repo, tree, ".sharp/resources.toml")? {
        Some(e) if e.mode != "040000" => Ok(crate::changeset::parse_resources_toml(
            &String::from_utf8_lossy(&gitlib::read_blob(repo, e.id)?),
        )),
        _ => Ok(Vec::new()),
    }
}

/// Two sides that add or modify different paths under one resource
/// interfere (§6.2 item 7): one term per path on our side, classified
/// `resource:<name>`.
fn resource_terms(
    repo: &Repo,
    tree: ObjectId,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
    s: &Sides,
    open: &[Term],
) -> Result<Vec<Term>, SharpError> {
    let rules = resource_rules(repo, tree)?;
    let mut out = Vec::new();
    for (name, globs) in rules {
        let hit = |c: &&gitlib::DiffChange| {
            globs
                .iter()
                .any(|g| crate::changeset::glob_match(g, &c.path))
        };
        let ours: Vec<&gitlib::DiffChange> =
            touched_paths(&s.ours).into_iter().filter(hit).collect();
        let theirs: Vec<&gitlib::DiffChange> =
            touched_paths(&s.theirs).into_iter().filter(hit).collect();
        if ours.is_empty() || theirs.is_empty() {
            continue;
        }
        let distinct: std::collections::BTreeSet<&str> = ours
            .iter()
            .chain(theirs.iter())
            .map(|c| c.path.as_str())
            .collect();
        if distinct.len() < 2 {
            continue;
        }
        let list = |v: &[&gitlib::DiffChange]| {
            v.iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let detail = format!(
            "resource {name}: branch touched [{}], target touched [{}]",
            list(&ours),
            list(&theirs)
        );
        for c in &ours {
            if open.iter().any(|t| t.path == c.path) || out.iter().any(|t: &Term| t.path == c.path)
            {
                continue;
            }
            let mut t = path_term(
                repo,
                &c.path,
                s.base,
                ours_tree,
                theirs_tree,
                &format!("resource:{name}"),
            )?;
            t.detail = Some(detail.clone());
            t.merged = gitlib::tree_lookup(repo, tree, &c.path)?.map(|e| e.id);
            out.push(t);
        }
    }
    Ok(out)
}

/// A term for `path` from the three trees.
pub(crate) fn path_term(
    repo: &Repo,
    path: &str,
    base_tree: ObjectId,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
    classification: &str,
) -> Result<Term, SharpError> {
    let look = |t: ObjectId| -> Result<Option<gitlib::TreeEntry>, SharpError> {
        Ok(gitlib::tree_lookup(repo, t, path)?.filter(|e| e.mode != "040000"))
    };
    let (b, o, t) = (look(base_tree)?, look(ours_tree)?, look(theirs_tree)?);
    let id = |e: &Option<gitlib::TreeEntry>| e.as_ref().map(|e| e.id);
    let mode = |e: &Option<gitlib::TreeEntry>| e.as_ref().map(|e| e.mode.clone());
    Ok(Term {
        path: path.to_string(),
        term: term_id(id(&b), id(&o), id(&t)),
        base: id(&b),
        ours: id(&o),
        theirs: id(&t),
        base_mode: mode(&b),
        ours_mode: mode(&o),
        theirs_mode: mode(&t),
        classification: classification.to_string(),
        merged: None,
        detail: None,
    })
}

/// The honesty rule (§6.2 item 8): a merged tree the gate refuses, when the
/// branch alone passes it, is a dilemma, never clean. Runs only when both
/// sides changed something and the tree declares a gate (§7). Returns the
/// terms and, when the gate passed, the trunk commit it stands for so `land`
/// does not run it again.
fn honesty_terms(
    repo: &Repo,
    tree: ObjectId,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
    s: &Sides,
    trunk: ObjectId,
    runner: &dyn CheckRunner,
) -> Result<(Vec<Term>, Option<ObjectId>), SharpError> {
    if s.ours.is_empty() || s.theirs.is_empty() {
        return Ok((Vec::new(), None));
    }
    // The policy comes from `trunk`, not the merged candidate `tree`, matching land::gate (SUITE-9).
    let policy = crate::land::load_trunk_policy(repo, trunk)?;
    if crate::land::detect_gate(repo, tree, &policy)?.is_none() {
        return Ok((Vec::new(), None));
    }
    let report = crate::land::gate_with(repo, tree, trunk, runner)?;
    if report.passed() {
        return Ok((Vec::new(), Some(trunk)));
    }
    if report.status != "failed" {
        // A timeout or a hook veto is not a merge dilemma; land reports it.
        return Ok((Vec::new(), None));
    }
    // The branch alone must pass, or the breakage is its own.
    let alone = crate::land::gate_alone(repo, ours_tree, trunk, runner)?;
    if !alone.passed() {
        return Ok((Vec::new(), None));
    }
    let why = "refused the merged tree; the branch alone passes";
    let terms = gate_terms(repo, &report, why, tree, ours_tree, theirs_tree, s)?;
    Ok((terms, None))
}

/// The terms of a merged `tree` the gate refused: one for each file its output names, else for each path both
/// sides changed, else for each path our side changed.
pub(crate) fn gate_terms(
    repo: &Repo,
    report: &crate::land::GateReport,
    why: &str,
    tree: ObjectId,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
    s: &Sides,
) -> Result<Vec<Term>, SharpError> {
    let output = format!(
        "{}\n{}",
        report.stdout.as_deref().unwrap_or(""),
        report.stderr.as_deref().unwrap_or("")
    );
    let mut paths: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for line in output.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("--> ") {
            let p = rest.split(':').next().unwrap_or("").trim();
            if !p.is_empty()
                && !paths.iter().any(|x| x == p)
                && gitlib::tree_lookup(repo, tree, p)?.is_some()
            {
                paths.push(p.to_string());
            }
        } else if t.starts_with("error") && errors.len() < 20 {
            errors.push(t.to_string());
        }
    }
    if paths.is_empty() {
        let ours: std::collections::BTreeSet<&str> = touched_paths(&s.ours)
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        let theirs: std::collections::BTreeSet<&str> = touched_paths(&s.theirs)
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        paths = ours.intersection(&theirs).map(|p| p.to_string()).collect();
        if paths.is_empty() {
            paths = ours.into_iter().map(str::to_string).collect();
        }
    }
    let detail = format!(
        "gate {} {why}\n{}",
        report
            .command
            .as_ref()
            .map(|c| c.join(" "))
            .unwrap_or_default(),
        errors.join("\n")
    );
    let mut out = Vec::new();
    for p in paths {
        let mut t = path_term(repo, &p, s.base, ours_tree, theirs_tree, "gate")?;
        t.detail = Some(detail.clone());
        t.merged = gitlib::tree_lookup(repo, tree, &p)?.map(|e| e.id);
        out.push(t);
    }
    Ok(out)
}

/// Rewrite the conflict note of a projection commit with `gated_at` set:
/// the trunk commit the gate last ran against (§7).
pub fn set_gated_at(
    repo: &Repo,
    commit: ObjectId,
    gated_at: ObjectId,
) -> Result<ConflictNote, SharpError> {
    let mut note = load_note(repo, commit)?.ok_or_else(|| {
        SharpError::Git(format!("projection commit {commit} has no conflict note"))
    })?;
    note.gated_at = Some(gated_at);
    gitlib::notes_set(repo, CONFLICT_NOTES, commit, &serde_json::to_vec(&note)?)?;
    Ok(note)
}

/// The projection of `branch` over `target`, reused when the stored one was
/// computed from the current tips, recomputed otherwise.
pub fn ensure(repo: &Repo, branch: &str, target: &str) -> Result<Projection, SharpError> {
    ensure_with(repo, branch, target, &SandboxedCheck::from_env())
}

/// [`ensure`] with the gate command of a recompute run through `runner`.
pub fn ensure_with(
    repo: &Repo,
    branch: &str,
    target: &str,
    runner: &dyn CheckRunner,
) -> Result<Projection, SharpError> {
    let branch_ref = full_ref(branch);
    let target_ref = full_ref(target);
    let refname = projection_ref(&target_ref, &branch_ref);
    if let Some(commit) = gitlib::ref_target(repo, &refname)? {
        if let Some(note) = load_note(repo, commit)? {
            let branch_tip = gitlib::ref_target(repo, &branch_ref)?;
            let target_tip = gitlib::ref_target(repo, &target_ref)?;
            if Some(note.branch_tip) == branch_tip && Some(note.target_tip) == target_tip {
                let tree = gitlib::read_commit(repo, commit)?.tree;
                return Ok(Projection {
                    refname,
                    commit,
                    tree,
                    note,
                });
            }
        }
    }
    compute_with(repo, branch, target, runner)
}

/// Delete every projection whose target or branch is `moved_ref` (a short
/// name or a full ref). Returns the refs deleted. `land` and `undo` call it.
pub fn invalidate(repo: &Repo, moved_ref: &str) -> Result<Vec<String>, SharpError> {
    let short = short_ref(moved_ref);
    let mut deleted = Vec::new();
    for (name, commit) in gitlib::list_refs(repo, PROJECTION_PREFIX)? {
        let depends = match load_note(repo, commit)? {
            Some(note) => note.target == short || note.branch == short,
            // No note: fall back to the encoded ref name.
            None => name
                .strip_prefix(PROJECTION_PREFIX)
                .map(|rest| rest.split('/').any(|c| c == encode_component(&short)))
                .unwrap_or(false),
        };
        if depends {
            match gitlib::delete_ref_cas(repo, &name, commit) {
                Ok(()) => deleted.push(name),
                Err(SharpError::RefCasFailed { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(deleted)
}

/// Every stored projection, as `(refname, commit, note)`.
pub fn list(repo: &Repo) -> Result<Vec<(String, ObjectId, ConflictNote)>, SharpError> {
    let mut out = Vec::new();
    for (name, commit) in gitlib::list_refs(repo, PROJECTION_PREFIX)? {
        if let Some(note) = load_note(repo, commit)? {
            out.push((name, commit, note));
        }
    }
    Ok(out)
}

// ── The per-path ladder ─────────────────────────────────────────────────────

enum Resolved {
    /// `id` goes to `path` with `mode`; `remove` names paths to drop (the
    /// source of a rename).
    Blob {
        path: String,
        mode: String,
        id: ObjectId,
        remove: Vec<String>,
    },
    Term(Box<Term>),
}

fn entry_mode(c: &Conflict) -> String {
    c.ours_mode
        .clone()
        .or_else(|| c.theirs_mode.clone())
        .or_else(|| c.base_mode.clone())
        .unwrap_or_else(|| "100644".into())
}

fn term_of(c: &Conflict, classification: &str) -> Term {
    Term {
        path: c.path.clone(),
        term: term_id(c.base_id, c.ours_id, c.theirs_id),
        base: c.base_id,
        ours: c.ours_id,
        theirs: c.theirs_id,
        base_mode: c.base_mode.clone(),
        ours_mode: c.ours_mode.clone(),
        theirs_mode: c.theirs_mode.clone(),
        classification: classification.to_string(),
        merged: None,
        detail: None,
    }
}

/// A blob as text, `None` when binary or not UTF-8.
fn read_text(repo: &Repo, id: ObjectId) -> Result<Option<String>, SharpError> {
    let bytes = gitlib::read_blob(repo, id)?;
    if gitlib::is_binary(&bytes) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// The content rungs of the ladder on one path: the structural merge
/// (lines, then Rust tokens), whitespace equivalence, concat additions.
fn merge_text(
    path: &str,
    base: &str,
    ours: &str,
    theirs: &str,
) -> Result<Option<String>, SharpError> {
    if let Some(text) = tier1::try_structural_merge(path, base, ours, theirs) {
        return Ok(Some(text));
    }
    if let Some(text) = tier1::try_whitespace_equivalent(path, base, ours, theirs)? {
        return Ok(Some(text));
    }
    Ok(tier1::try_concat_additions(base, ours, theirs))
}

/// Token-set (Rust) or line-set similarity of two blobs, 0 to 1.
fn similarity(path: &str, a: &str, b: &str) -> f64 {
    use crate::file_rename::{jaccard, line_set};
    use std::collections::HashSet;
    if is_rust(path) {
        if let (Some(ta), Some(tb)) = (
            crate::textmerge::rust_tokens(a),
            crate::textmerge::rust_tokens(b),
        ) {
            let sa: HashSet<String> = ta.into_iter().map(|t| t.key).collect();
            let sb: HashSet<String> = tb.into_iter().map(|t| t.key).collect();
            return jaccard(&sa, &sb);
        }
    }
    jaccard(&line_set(a), &line_set(b))
}

/// For a modify/delete, the path the deleting side moved the file to, if any:
/// a file it added whose content is at least half similar to the base blob.
/// This is the file-rename redirection rung the tree merge missed (a rename
/// plus a reformat drops below the library's similarity floor).
fn rename_destination(
    repo: &Repo,
    c: &Conflict,
    base_text: &str,
    deleter: &[gitlib::DiffChange],
    other_tree_paths: &[Term],
) -> Result<Option<(String, String, ObjectId)>, SharpError> {
    let ext = std::path::Path::new(&c.path)
        .extension()
        .map(|e| e.to_os_string());
    let mut best: Option<(f64, String, ObjectId)> = None;
    for d in deleter {
        let is_candidate = match &d.kind {
            gitlib::ChangeKind::Added => true,
            gitlib::ChangeKind::Renamed { from } => from == &c.path,
            _ => false,
        };
        if !is_candidate || d.path == c.path {
            continue;
        }
        if std::path::Path::new(&d.path)
            .extension()
            .map(|e| e.to_os_string())
            != ext
        {
            continue;
        }
        if other_tree_paths.iter().any(|t| t.path == d.path) {
            continue;
        }
        let Some(id) = d.new_id else { continue };
        let Some(text) = read_text(repo, id)? else {
            continue;
        };
        let score = similarity(&c.path, base_text, &text);
        if score >= 0.5 && best.as_ref().is_none_or(|b| score > b.0) {
            best = Some((score, d.path.clone(), id));
        }
    }
    Ok(best.map(|(_, p, id)| (p, "100644".to_string(), id)))
}

/// Run the Tier-1 ladder of `tier1.rs` on one conflicted path: file-rename
/// redirection (both sides), then the content rungs at the surviving path.
/// Symbol-rename propagation runs over the whole tree afterwards.
fn resolve_conflict(
    repo: &Repo,
    c: &Conflict,
    sides: Option<&Sides>,
) -> Result<Resolved, SharpError> {
    let is_blob = |m: &Option<String>| {
        m.as_deref()
            .map(|m| matches!(m.trim_start_matches('0'), "100644" | "100755"))
            .unwrap_or(true)
    };
    if c.kind == "submodule" || c.ours_mode.as_deref() == Some("160000") {
        return Ok(Resolved::Term(Box::new(term_of(c, "submodule"))));
    }
    if !(is_blob(&c.base_mode) && is_blob(&c.ours_mode) && is_blob(&c.theirs_mode)) {
        return Ok(Resolved::Term(Box::new(term_of(c, &c.kind))));
    }
    let mode = entry_mode(c);
    let (ours, theirs) = match (c.ours_id, c.theirs_id) {
        (Some(o), Some(t)) => (o, t),
        (o, t) => {
            // modify/delete. The deleting side may have moved the file: then
            // the modifying side's edit is merged at the new path (§6.2 item 5).
            let (Some(base), Some(s)) = (c.base_id, sides) else {
                return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete"))));
            };
            let Some(base_c) = read_text(repo, base)? else {
                return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete"))));
            };
            let (kept, deleter) = match (o, t) {
                (Some(o), None) => (o, &s.theirs),
                (None, Some(t)) => (t, &s.ours),
                _ => return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete")))),
            };
            let Some((dest, dest_mode, dest_id)) =
                rename_destination(repo, c, &base_c, deleter, &[])?
            else {
                return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete"))));
            };
            let (Some(kept_c), Some(dest_c)) = (read_text(repo, kept)?, read_text(repo, dest_id)?)
            else {
                return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete"))));
            };
            // Sides at the destination: ours stays ours.
            let (o_c, t_c) = if o.is_some() {
                (kept_c, dest_c)
            } else {
                (dest_c, kept_c)
            };
            let Some(text) = merge_text(&dest, &base_c, &o_c, &t_c)? else {
                let mut term = term_of(c, "rename-related");
                term.detail = Some(format!(
                    "{} was renamed to {dest} on the other side",
                    c.path
                ));
                return Ok(Resolved::Term(Box::new(term)));
            };
            return Ok(Resolved::Blob {
                path: dest,
                mode: dest_mode,
                id: gitlib::write_blob(repo, text.as_bytes())?,
                remove: vec![c.path.clone()],
            });
        }
    };
    // The sides disagree on the path: the one absent from the base is the
    // rename destination. Both absent is a rename/rename dilemma.
    let mut dest = c.path.clone();
    let mut remove = Vec::new();
    if c.theirs_path != c.path {
        let Some(s) = sides else {
            return Ok(Resolved::Term(Box::new(term_of(c, "rename-related"))));
        };
        let in_base = |p: &str| -> Result<bool, SharpError> {
            Ok(gitlib::tree_lookup(repo, s.base, p)?.is_some())
        };
        match (in_base(&c.path)?, in_base(&c.theirs_path)?) {
            (true, false) => {
                dest = c.theirs_path.clone();
                remove.push(c.path.clone());
            }
            (false, true) => remove.push(c.theirs_path.clone()),
            _ => {
                let mut term = term_of(c, "rename-related");
                term.detail = Some(format!(
                    "both sides renamed: {} and {}",
                    c.path, c.theirs_path
                ));
                return Ok(Resolved::Term(Box::new(term)));
            }
        }
    }
    if ours == theirs {
        if c.ours_mode != c.theirs_mode && c.ours_mode.is_some() && c.theirs_mode.is_some() {
            return Ok(Resolved::Term(Box::new(term_of(c, "mode"))));
        }
        return Ok(Resolved::Blob {
            path: dest,
            mode,
            id: ours,
            remove,
        });
    }
    let Some(base) = c.base_id else {
        // add/add with different content: tier1.rs `AAddedBAddedDiff` is unhandled.
        return Ok(Resolved::Term(Box::new(term_of(c, "add-add"))));
    };
    let (Some(base_c), Some(ours_c), Some(theirs_c)) = (
        read_text(repo, base)?,
        read_text(repo, ours)?,
        read_text(repo, theirs)?,
    ) else {
        return Ok(Resolved::Term(Box::new(term_of(c, "binary"))));
    };
    if let Some(text) = merge_text(&dest, &base_c, &ours_c, &theirs_c)? {
        return Ok(Resolved::Blob {
            path: dest,
            mode,
            id: gitlib::write_blob(repo, text.as_bytes())?,
            remove,
        });
    }
    let classification = match c.kind.as_str() {
        "rename-related" => "rename-related",
        _ => "both-modified",
    };
    Ok(Resolved::Term(Box::new(term_of(c, classification))))
}

/// Decode a blob for display: UTF-8 text, or base64 when it is not.
pub fn side_json(
    repo: &Repo,
    id: Option<ObjectId>,
    mode: &Option<String>,
) -> Result<Value, SharpError> {
    let Some(id) = id else {
        return Ok(Value::Null);
    };
    let bytes = gitlib::read_blob(repo, id)?;
    let (encoding, content) = match std::str::from_utf8(&bytes) {
        Ok(s) if !gitlib::is_binary(&bytes) => ("utf8", s.to_string()),
        _ => ("base64", crate::readverbs::base64_encode(&bytes)),
    };
    Ok(json!({
        "id": id,
        "mode": mode,
        "size": bytes.len(),
        "encoding": encoding,
        "content": content,
    }))
}

/// Group terms by path for callers that want a map.
pub fn terms_by_path(terms: &[Term]) -> BTreeMap<String, &Term> {
    terms.iter().map(|t| (t.path.clone(), t)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_encoding() {
        assert_eq!(
            projection_ref("refs/heads/main", "feat/x"),
            "refs/sharp/projections/main/feat%2Fx"
        );
        assert_eq!(
            projection_ref("release/1.0", "refs/heads/b"),
            "refs/sharp/projections/release%2F1.0/b"
        );
    }

    #[test]
    fn term_id_is_stable_and_side_ordered() {
        let a = ObjectId::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        let b = ObjectId::from_hex("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        let t1 = term_id(None, Some(a), Some(b));
        let t2 = term_id(None, Some(a), Some(b));
        let t3 = term_id(None, Some(b), Some(a));
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);
        assert_eq!(t1.len(), 64);
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;

    fn tree_of(repo: &Repo, files: &[(&str, &str)]) -> ObjectId {
        let ups: Vec<(String, String, ObjectId)> = files
            .iter()
            .map(|(p, c)| {
                (
                    p.to_string(),
                    "100644".to_string(),
                    gitlib::write_blob(repo, c.as_bytes()).unwrap(),
                )
            })
            .collect();
        gitlib::edit_tree(repo, None, &ups, &[]).unwrap()
    }

    #[test]
    fn dilemma_memo_and_invalidate() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base =
            gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\n2\n3\n")]), &[], "base\n")
                .unwrap();
        let main = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\nM\n3\n")]),
            &[base],
            "main\n",
        )
        .unwrap();
        let feat = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\nF\n3\n")]),
            &[base],
            "feat\n",
        )
        .unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", main, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let p = compute(&repo, "feat", "main").unwrap();
        assert_eq!(p.note.status, "dilemma");
        assert_eq!(p.note.terms.len(), 1);
        assert_eq!(p.note.terms[0].classification, "both-modified");
        assert_eq!(
            gitlib::ref_target(&repo, &p.refname).unwrap(),
            Some(p.commit)
        );
        assert_eq!(
            gitlib::read_commit(&repo, p.commit).unwrap().parents,
            vec![feat]
        );
        assert!(load_note(&repo, p.commit).unwrap().is_some());

        // A memo for the term makes the recompute clean without asking.
        let blob = gitlib::write_blob(&repo, b"1\nMF\n3\n").unwrap();
        memo_set(&repo, &p.note.terms[0].term, blob, "100644").unwrap();
        assert_eq!(memo_get(&repo, &p.note.terms[0].term).unwrap(), Some(blob));
        let p2 = compute(&repo, "feat", "main").unwrap();
        assert_eq!(p2.note.status, "clean");
        let entry = gitlib::tree_lookup(&repo, p2.tree, "a").unwrap().unwrap();
        assert_eq!(entry.id, blob);

        // ensure() reuses the stored projection while the tips stand still.
        let p3 = ensure(&repo, "feat", "main").unwrap();
        assert_eq!(p3.commit, p2.commit);

        // Moving the target invalidates it; an unrelated move does not.
        assert!(invalidate(&repo, "other").unwrap().is_empty());
        let gone = invalidate(&repo, "refs/heads/main").unwrap();
        assert_eq!(gone, vec![p2.refname.clone()]);
        assert_eq!(gitlib::ref_target(&repo, &p2.refname).unwrap(), None);
    }
}
