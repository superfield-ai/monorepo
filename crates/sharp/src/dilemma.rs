//! `dilemma <branch> [--target]` and `resolve <term> <file>`: materialise the
//! conflict terms of a projection and record a memoized resolution
//! (`docs/git-backed-design.md` §6.1).
//!
//! `dilemma` reuses the stored projection when it was computed from the
//! current tips and recomputes it otherwise, then prints every term with its
//! three sides decoded (UTF-8, or base64 when the blob is not text).
//!
//! `resolve` writes the resolved file as a blob, appends a resolution
//! changeset (`resolve <term>`) to the branch through `changeset.rs`, moves
//! the branch by compare-and-swap, logs the move, then records the blob under
//! `refs/notes/sharp/resolutions` for the term id, recomputes the projection
//! and prints the new status. The memo follows the branch move so a lost
//! compare-and-swap (exit 3) leaves no memo that no changeset backs. The term is found by scanning the stored
//! projections; `--branch` picks one when several hold the same term.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::cargo_check::{CheckRunner, SandboxedCheck};
use crate::changeset::{self, FileInput, Provenance};
use crate::error::SharpError;
use crate::gitlib::{self, Repo};
use crate::ops::{self, RefMove};
use crate::projection_git::{self as projection, Term};
use crate::task;

pub fn command() -> Command {
    Command::new("dilemma")
        .about("Print the conflict terms of a branch's projection with all three sides (§6.1)")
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
    let target = projection::target_or_default(repo, matches.get_one::<String>("target"))?;
    dilemma(repo, branch, &target, &SandboxedCheck::from_env())
}

/// The library entry behind `dilemma`: the open terms of `branch` over `target`, each with its three sides.
/// `runner` runs the gate command when the projection has to be recomputed.
pub fn dilemma(
    repo: &Repo,
    branch: &str,
    target: &str,
    runner: &dyn CheckRunner,
) -> Result<Value, SharpError> {
    let p = projection::ensure_with(repo, branch, target, runner)?;
    let mut terms = Vec::with_capacity(p.note.terms.len());
    for t in &p.note.terms {
        terms.push(term_json(repo, t)?);
    }
    Ok(json!({
        "status": p.note.status,
        "commit": p.commit,
        "tree": p.tree,
        "target": p.note.target,
        "branch": p.note.branch,
        "base": p.note.base,
        "ref": p.refname,
        "terms": terms,
    }))
}

fn term_json(repo: &Repo, t: &Term) -> Result<Value, SharpError> {
    Ok(json!({
        "path": t.path,
        "term": t.term,
        "classification": t.classification,
        "base": projection::side_json(repo, t.base, &t.base_mode)?,
        "ours": projection::side_json(repo, t.ours, &t.ours_mode)?,
        "theirs": projection::side_json(repo, t.theirs, &t.theirs_mode)?,
        "merged": projection::side_json(repo, t.merged, &None)?,
    }))
}

pub fn resolve_command() -> Command {
    Command::new("resolve")
        .about("Record a resolved file for a term id and recompute the projection (§6.1)")
        .arg(
            Arg::new("term")
                .required(true)
                .help("Term id from `sharp dilemma`"),
        )
        .arg(
            Arg::new("file")
                .required(true)
                .help("Local file holding the resolved content"),
        )
        .arg(
            Arg::new("branch")
                .long("branch")
                .value_name("NAME")
                .help("The branch whose projection holds the term; found by scanning when absent"),
        )
        .arg(
            Arg::new("target")
                .long("target")
                .value_name("REF")
                .help("Target of that projection; default: main, else master"),
        )
}

pub fn resolve_run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let term_id = matches.get_one::<String>("term").expect("required");
    let file = matches.get_one::<String>("file").expect("required");
    let bytes = std::fs::read(file)?;
    resolve(
        repo,
        term_id,
        bytes,
        matches.get_one::<String>("branch").map(String::as_str),
        matches.get_one::<String>("target"),
        &SandboxedCheck::from_env(),
    )
}

/// The library entry behind `resolve`: record `bytes` as the answer to `term_id` on the branch that holds it.
/// It appends a resolution changeset, so it moves that branch.
pub fn resolve(
    repo: &Repo,
    term_id: &str,
    bytes: Vec<u8>,
    branch: Option<&str>,
    target: Option<&String>,
    runner: &dyn CheckRunner,
) -> Result<Value, SharpError> {
    // Find the term in a stored projection.
    let (branch, target, term) = match branch {
        Some(b) => {
            let target = projection::target_or_default(repo, target)?;
            let p = projection::ensure_with(repo, b, &target, runner)?;
            let term = p
                .note
                .terms
                .iter()
                .find(|t| t.term == term_id)
                .cloned()
                .ok_or_else(|| {
                    SharpError::Usage(format!(
                        "term {term_id} is not in the projection of {b} over {target}"
                    ))
                })?;
            (p.note.branch, p.note.target, term)
        }
        None => {
            let mut found = None;
            for (_, _, note) in projection::list(repo)? {
                if let Some(t) = note.terms.iter().find(|t| t.term == term_id) {
                    found = Some((note.branch.clone(), note.target.clone(), t.clone()));
                    break;
                }
            }
            found.ok_or_else(|| {
                SharpError::Usage(format!(
                    "term {term_id} is in no stored projection; run `sharp projection` or give --branch"
                ))
            })?
        }
    };
    let mode = term
        .ours_mode
        .clone()
        .or_else(|| term.theirs_mode.clone())
        .unwrap_or_else(|| "100644".into());

    // 1. the resolved blob. Its memo is written only after the resolution
    //    changeset is on the branch (step 3): a memo must be rebuildable from
    //    the resolution changesets (§6.1), so a `resolve` that loses the
    //    branch compare-and-swap leaves no memo behind.
    let blob = gitlib::write_blob(repo, &bytes)?;

    // 2. the resolution changeset on the branch
    let branch_ref = projection::full_ref(&branch);
    let before = gitlib::ref_target(repo, &branch_ref)?
        .ok_or_else(|| SharpError::RefNotFound(branch_ref.clone()))?;
    let open_task = task::load_current(repo)?;
    let prov = Provenance {
        change: open_task.as_ref().and_then(|t| t.change.clone()),
        agent: open_task.as_ref().and_then(|t| t.agent.clone()),
        model: open_task.as_ref().and_then(|t| t.model.clone()),
        harness: open_task.as_ref().and_then(|t| t.harness.clone()),
        episode: open_task.as_ref().map(|t| t.episode.clone()),
    };
    let reads = open_task.map(|t| t.reads).unwrap_or_default();
    let files = [FileInput {
        path: term.path.clone(),
        mode: mode.clone(),
        bytes,
    }];
    let message = format!("resolve {}", term.term);
    let changeset_json = match changeset::write_changeset(
        repo,
        before,
        &files,
        &[],
        &message,
        &prov,
        reads,
    ) {
        Ok(w) => {
            gitlib::update_ref_cas(repo, &branch_ref, w.commit, Some(before), &message)?;
            ops::record(
                repo,
                "resolve",
                &[RefMove {
                    name: branch_ref.clone(),
                    before: Some(before),
                    after: Some(w.commit),
                }],
                prov.episode.as_deref(),
            )?;
            json!({ "commit": w.commit, "tree": w.tree, "parent": w.parent, "change": w.change })
        }
        // The branch already holds the resolved content: nothing to append.
        Err(SharpError::Refused(_)) => Value::Null,
        Err(e) => return Err(e),
    };

    // 3. the branch carries the resolution: memo the term, so every later
    //    projection meeting the same three blobs applies it (§6.1). The branch
    //    now holds the resolved blob on its side: memo that term too, so the
    //    recompute meets it as resolved rather than as a new dilemma.
    projection::memo_set(repo, &term.term, blob, &mode)?;
    let own_term = projection::term_id(term.base, Some(blob), term.theirs);
    if own_term != term.term {
        projection::memo_set(repo, &own_term, blob, &mode)?;
    }

    // 4. recompute
    let p = projection::compute_with(repo, &branch, &target, runner)?;
    Ok(json!({
        "term": term.term,
        "path": term.path,
        "blob": blob,
        "mode": mode,
        "memo": projection::RESOLUTION_NOTES,
        "changeset": changeset_json,
        "branch": { "name": branch_ref, "before": before, "after": gitlib::ref_target(repo, &branch_ref)? },
        "projection": p.to_json(),
        "status": p.note.status,
    }))
}
