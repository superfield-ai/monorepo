//! The projection lifecycle (`docs/projections.md`, `docs/git-backed-design.md`
//! §6 and §6.2): a projection merges over the true merge base, so a clean
//! status means both sides' edits landed and an incompatible pair is a
//! dilemma; a ref move deletes the projections that depend on it; `ensure`
//! reuses a projection whose tips did not move and recomputes one whose tips
//! did; a ref that does not resolve is an error.
//! Review findings 044 and 060 of `docs/code-reviews/20261013-review-docs-claude.md`.

use std::path::Path;

use sharp::error::SharpError;
use sharp::gitlib::{self, ObjectId, Repo};
use sharp::projection_git;

const MAIN: &str = "refs/heads/main";
const FEAT: &str = "refs/heads/feat";

const BASE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

/// A commit of `files` over `parent`'s tree.
fn commit(repo: &Repo, parent: Option<ObjectId>, files: &[(&str, &str)], msg: &str) -> ObjectId {
    let base = parent.map(|p| gitlib::read_commit(repo, p).unwrap().tree);
    let edits: Vec<(String, String, ObjectId)> = files
        .iter()
        .map(|(p, c)| {
            let blob = gitlib::write_blob(repo, c.as_bytes()).unwrap();
            (p.to_string(), "100644".to_string(), blob)
        })
        .collect();
    let tree = gitlib::edit_tree(repo, base, &edits, &[]).unwrap();
    let parents: Vec<ObjectId> = parent.into_iter().collect();
    gitlib::write_commit(repo, tree, &parents, msg).unwrap()
}

/// A bare repository where `main` and `feat` each rewrite `f.txt` from one
/// root, to `on_main` and `on_feat`.
fn forked(dir: &Path, on_main: &str, on_feat: &str) -> Repo {
    let repo = gitlib::init_bare(dir).unwrap();
    let root = commit(&repo, None, &[("f.txt", BASE)], "root\n");
    let main = commit(&repo, Some(root), &[("f.txt", on_main)], "main\n");
    let feat = commit(&repo, Some(root), &[("f.txt", on_feat)], "feat\n");
    gitlib::update_ref_cas(&repo, MAIN, main, None, "t").unwrap();
    gitlib::update_ref_cas(&repo, FEAT, feat, None, "t").unwrap();
    repo
}

fn advance(repo: &Repo, refname: &str, files: &[(&str, &str)]) -> ObjectId {
    let tip = gitlib::ref_target(repo, refname).unwrap().unwrap();
    let next = commit(repo, Some(tip), files, "advance\n");
    gitlib::update_ref_cas(repo, refname, next, Some(tip), "t").unwrap();
    next
}

fn read(repo: &Repo, tree: ObjectId, path: &str) -> String {
    let entry = gitlib::tree_lookup(repo, tree, path).unwrap().unwrap();
    String::from_utf8(gitlib::read_blob(repo, entry.id).unwrap()).unwrap()
}

#[test]
fn compatible_edits_to_one_file_both_land() {
    let dir = tempfile::tempdir().unwrap();
    let repo = forked(
        dir.path(),
        "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n",
        "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n",
    );
    let p = projection_git::compute(&repo, "feat", "main").unwrap();

    assert!(p.is_clean(), "terms: {:?}", p.note.terms);
    assert_eq!(p.note.status, "clean");
    assert_eq!(
        read(&repo, p.tree, "f.txt"),
        "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n",
        "a clean projection holds the target's edit and the branch's edit"
    );
    let root = gitlib::read_commit(&repo, p.note.branch_tip)
        .unwrap()
        .parents[0];
    assert_eq!(p.note.base, Some(root), "the base is the fork point");
}

#[test]
fn incompatible_edits_to_one_file_are_a_dilemma() {
    let dir = tempfile::tempdir().unwrap();
    let repo = forked(
        dir.path(),
        "one\ntwo\nthree\nTARGET\nfive\nsix\nseven\n",
        "one\ntwo\nthree\nBRANCH\nfive\nsix\nseven\n",
    );
    let p = projection_git::compute(&repo, "feat", "main").unwrap();

    assert!(!p.is_clean(), "both sides rewrote line four");
    assert_eq!(p.note.status, "dilemma");
    let paths: Vec<&str> = p.note.terms.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["f.txt"]);
    let term = &p.note.terms[0];
    assert!(term.base.is_some() && term.ours.is_some() && term.theirs.is_some());
    assert_ne!(term.ours, term.theirs);

    // The dilemma is stored and maps to exit 2 (`docs/git-backed-design.md`
    // §6.2 items 1 and 2).
    let stored = gitlib::ref_target(&repo, &p.refname).unwrap();
    assert_eq!(stored, Some(p.commit));
    let note = projection_git::load_note(&repo, p.commit).unwrap().unwrap();
    assert_eq!(note.status, "dilemma");
    assert!(matches!(
        projection_git::finish(p),
        Err(SharpError::Dilemma(_))
    ));
}

#[test]
fn a_target_edit_after_the_fork_is_kept() {
    // The branch edits line seven; the target edits line one after the fork.
    // A merge that took the target as its base would see no target change
    // and keep the branch's copy, dropping line one.
    let dir = tempfile::tempdir().unwrap();
    let repo = forked(
        dir.path(),
        BASE,
        "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n",
    );
    advance(
        &repo,
        MAIN,
        &[("f.txt", "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n")],
    );
    let p = projection_git::compute(&repo, "feat", "main").unwrap();
    assert!(p.is_clean(), "terms: {:?}", p.note.terms);
    assert_eq!(
        read(&repo, p.tree, "f.txt"),
        "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n"
    );
}

#[test]
fn a_ref_move_makes_the_projection_stale_and_the_next_read_recomputes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = forked(
        dir.path(),
        "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n",
        "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n",
    );
    let first = projection_git::ensure(&repo, "feat", "main").unwrap();
    assert!(first.is_clean());

    // Tips unchanged: the stored projection is reused as is.
    let again = projection_git::ensure(&repo, "feat", "main").unwrap();
    assert_eq!(again.commit, first.commit);

    // The target moves into a clash with the branch. The verb that moved it
    // drops every projection naming it; an unrelated ref drops none.
    let tip = advance(
        &repo,
        MAIN,
        &[("f.txt", "ONE\ntwo\nthree\nfour\nfive\nsix\nTARGET\n")],
    );
    assert!(projection_git::invalidate(&repo, "refs/heads/other")
        .unwrap()
        .is_empty());
    assert_eq!(
        projection_git::invalidate(&repo, MAIN).unwrap(),
        std::slice::from_ref(&first.refname)
    );
    assert_eq!(gitlib::ref_target(&repo, &first.refname).unwrap(), None);
    assert!(projection_git::list(&repo).unwrap().is_empty());

    // The next read recomputes against the new tip, and reports the clash.
    let second = projection_git::ensure(&repo, "feat", "main").unwrap();
    assert_eq!(second.note.target_tip, tip);
    assert_ne!(second.commit, first.commit);
    assert_eq!(second.note.status, "dilemma");

    // A moved tip with no invalidation is recomputed on read too.
    let tip = advance(
        &repo,
        MAIN,
        &[("f.txt", "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n")],
    );
    let third = projection_git::ensure(&repo, "feat", "main").unwrap();
    assert_eq!(third.note.target_tip, tip);
    assert!(third.is_clean(), "terms: {:?}", third.note.terms);
}

#[test]
fn a_missing_ref_is_an_error_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = forked(dir.path(), BASE, BASE);
    for (branch, target) in [("nope", "main"), ("feat", "nope")] {
        match projection_git::compute(&repo, branch, target) {
            Err(SharpError::RefNotFound(r)) => assert_eq!(r, "refs/heads/nope"),
            other => panic!("expected RefNotFound, got {other:?}"),
        }
    }
    assert!(projection_git::list(&repo).unwrap().is_empty());
}
