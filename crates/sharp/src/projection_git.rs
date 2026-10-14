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
//! 5. the projection commit (parent: the branch tip) is written and the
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
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let branch = matches.get_one::<String>("branch").expect("required");
    let target = target_or_default(repo, matches.get_one::<String>("target"))?;
    let p = compute(repo, branch, &target)?;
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
    let key = term_key(repo, term)?;
    let body = json!({ "term": term, "blob": blob, "mode": mode });
    gitlib::notes_set(repo, RESOLUTION_NOTES, key, &serde_json::to_vec(&body)?)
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
pub fn compute(repo: &Repo, branch: &str, target: &str) -> Result<Projection, SharpError> {
    let branch_ref = full_ref(branch);
    let target_ref = full_ref(target);
    let branch_tip = gitlib::ref_target(repo, &branch_ref)?
        .ok_or_else(|| SharpError::RefNotFound(branch_ref.clone()))?;
    let target_tip = gitlib::ref_target(repo, &target_ref)?
        .ok_or_else(|| SharpError::RefNotFound(target_ref.clone()))?;
    let ours_tree = gitlib::read_commit(repo, branch_tip)?.tree;
    let theirs_tree = gitlib::read_commit(repo, target_tip)?.tree;

    // 1. merge base
    let base = gitlib::merge_base(repo, branch_tip, target_tip)?;
    let base_tree = match base {
        Some(b) => Some(gitlib::read_commit(repo, b)?.tree),
        None => None,
    };

    // 2. tree merge, 3. + 4. the ladder, then memos, per conflicted path
    let (mut tree, mut terms) = merge_with_ladder(repo, base_tree, ours_tree, theirs_tree)?;

    // A changeset fission deferred (§12) is a conflicted commit: its note
    // holds the terms it could not settle. The branch inherits them until a
    // memo (a `resolve` on this branch) settles each one.
    // A later changeset on the branch that rewrote the path settles it too.
    let mut inherited: Vec<(String, String, ObjectId)> = Vec::new();
    let mut rewritten: std::collections::BTreeSet<String> = Default::default();
    for c in gitlib::rev_walk(repo, &[branch_tip], &[target_tip])? {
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

    // 5. commit, ref, note
    let status = if terms.is_empty() { "clean" } else { "dilemma" };
    let message = format!(
        "projection of {} over {}\n\nStatus: {status}\nTarget: {target_tip}\nBranch: {branch_tip}\nBase: {}\n",
        short_ref(&branch_ref),
        short_ref(&target_ref),
        base.map(|b| b.to_hex()).unwrap_or_else(|| "-".into())
    );
    let commit = gitlib::write_commit(repo, tree, &[branch_tip], &message)?;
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
        gated_at: None,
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

/// Steps 2 to 4 of §6 without a ref: the library's tree merge of `ours` and
/// `theirs` over `base`, the Tier-1 ladder on every conflicted path, then the
/// memoized resolutions. Returns the final tree and the terms still open.
/// `land --fission` (§12) runs it per changeset.
pub fn merge_with_ladder(
    repo: &Repo,
    base_tree: Option<ObjectId>,
    ours_tree: ObjectId,
    theirs_tree: ObjectId,
) -> Result<(ObjectId, Vec<Term>), SharpError> {
    let merged = gitlib::merge_trees(repo, base_tree, ours_tree, theirs_tree)?;
    let mut upserts: Vec<(String, String, ObjectId)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    let mut terms: Vec<Term> = Vec::new();
    for c in &merged.conflicts {
        match resolve_conflict(repo, c)? {
            Resolved::Blob { mode, id } => {
                upserts.push((c.path.clone(), mode, id));
                if c.theirs_path != c.path {
                    deletes.push(c.theirs_path.clone());
                }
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
    let tree = if upserts.is_empty() && deletes.is_empty() {
        merged.tree
    } else {
        gitlib::edit_tree(repo, Some(merged.tree), &upserts, &deletes)?
    };
    Ok((tree, terms))
}

/// Rewrite the conflict note of a projection commit with `gated_at` set:
/// the trunk commit the gate last ran against (§7).
pub fn set_gated_at(
    repo: &Repo,
    commit: ObjectId,
    gated_at: ObjectId,
) -> Result<ConflictNote, SharpError> {
    let mut note = load_note(repo, commit)?
        .ok_or_else(|| SharpError::Git(format!("projection commit {commit} has no conflict note")))?;
    note.gated_at = Some(gated_at);
    gitlib::notes_set(repo, CONFLICT_NOTES, commit, &serde_json::to_vec(&note)?)?;
    Ok(note)
}

/// The projection of `branch` over `target`, reused when the stored one was
/// computed from the current tips, recomputed otherwise.
pub fn ensure(repo: &Repo, branch: &str, target: &str) -> Result<Projection, SharpError> {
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
    compute(repo, branch, target)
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
    Blob { mode: String, id: ObjectId },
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
    }
}

/// Run the Tier-1 ladder of `tier1.rs` on one conflicted path. Symbol-rename
/// propagation needs a language server and is not run here; file renames were
/// already followed by the tree merge.
fn resolve_conflict(repo: &Repo, c: &Conflict) -> Result<Resolved, SharpError> {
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
    let (Some(ours), Some(theirs)) = (c.ours_id, c.theirs_id) else {
        // modify/delete: Tier-3 escalation (tier1.rs `ADeletedBEdited`).
        return Ok(Resolved::Term(Box::new(term_of(c, "modify-delete"))));
    };
    if ours == theirs {
        if c.ours_mode != c.theirs_mode && c.ours_mode.is_some() && c.theirs_mode.is_some() {
            return Ok(Resolved::Term(Box::new(term_of(c, "mode"))));
        }
        return Ok(Resolved::Blob {
            mode: entry_mode(c),
            id: ours,
        });
    }
    let Some(base) = c.base_id else {
        // add/add with different content: tier1.rs `AAddedBAddedDiff` is unhandled.
        return Ok(Resolved::Term(Box::new(term_of(c, "add-add"))));
    };
    let read = |id: ObjectId| -> Result<Option<String>, SharpError> {
        let bytes = gitlib::read_blob(repo, id)?;
        if gitlib::is_binary(&bytes) {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    };
    let (Some(base_c), Some(ours_c), Some(theirs_c)) = (read(base)?, read(ours)?, read(theirs)?)
    else {
        return Ok(Resolved::Term(Box::new(term_of(c, "binary"))));
    };
    let mode = entry_mode(c);
    // Whitespace equivalence: a pure reformat yields to the semantic side.
    if let Some(text) = tier1::try_whitespace_equivalent(&c.path, &base_c, &ours_c, &theirs_c)? {
        return Ok(Resolved::Blob {
            mode,
            id: gitlib::write_blob(repo, text.as_bytes())?,
        });
    }
    // Concat additions: both sides only added lines.
    if let Some(text) = tier1::try_concat_additions(&base_c, &ours_c, &theirs_c) {
        return Ok(Resolved::Blob {
            mode,
            id: gitlib::write_blob(repo, text.as_bytes())?,
        });
    }
    let classification = match c.kind.as_str() {
        "rename-related" => "rename-related",
        _ => "both-modified",
    };
    Ok(Resolved::Term(Box::new(term_of(c, classification))))
}

/// Decode a blob for display: UTF-8 text, or base64 when it is not.
pub fn side_json(repo: &Repo, id: Option<ObjectId>, mode: &Option<String>) -> Result<Value, SharpError> {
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
        let base = gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\n2\n3\n")]), &[], "base\n").unwrap();
        let main = gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\nM\n3\n")]), &[base], "main\n").unwrap();
        let feat = gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\nF\n3\n")]), &[base], "feat\n").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", main, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let p = compute(&repo, "feat", "main").unwrap();
        assert_eq!(p.note.status, "dilemma");
        assert_eq!(p.note.terms.len(), 1);
        assert_eq!(p.note.terms[0].classification, "both-modified");
        assert_eq!(gitlib::ref_target(&repo, &p.refname).unwrap(), Some(p.commit));
        assert_eq!(gitlib::read_commit(&repo, p.commit).unwrap().parents, vec![feat]);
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
