//! A projection commit id names one set of inputs (`docs/git-backed-design.md`
//! §6 step 5).
//!
//! The id is a function of the branch tip (its parent), the target tip and
//! merge base (its message), and the merged tree. When the target advances,
//! the id changes. When nothing moved, a recompute lands on the same id, so
//! concurrent duplicate recomputes write one commit and log one ref move.
//! Review finding 045 of `docs/code-reviews/20261013-review-docs-claude.md`.

use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use sharp::gitlib::{self, ObjectId, Repo};
use sharp::ops;
use sharp::projection_git;

const MAIN: &str = "refs/heads/main";
const FEAT: &str = "refs/heads/feat";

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

/// A bare repository where `main` and `feat` each add one file over a root.
fn seeded(dir: &Path) -> Repo {
    let repo = gitlib::init_bare(dir).unwrap();
    let root = commit(&repo, None, &[("a.txt", "a\n")], "root\n");
    let main = commit(&repo, Some(root), &[("b.txt", "b\n")], "main\n");
    let feat = commit(&repo, Some(root), &[("c.txt", "c\n")], "feat\n");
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

fn projection_ops(repo: &Repo) -> usize {
    ops::history(repo, None)
        .unwrap()
        .iter()
        .filter(|l| l.op.verb == "projection")
        .count()
}

#[test]
fn target_advance_with_new_content_gives_a_new_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path());
    let first = projection_git::compute(&repo, "feat", "main").unwrap();
    assert!(first.is_clean());

    advance(&repo, MAIN, &[("d.txt", "d\n")]);
    let second = projection_git::compute(&repo, "feat", "main").unwrap();

    assert_eq!(first.note.branch_tip, second.note.branch_tip);
    assert_ne!(first.tree, second.tree);
    assert_ne!(first.commit, second.commit, "a new tree must get a new id");
    let tree = gitlib::read_commit(&repo, second.commit).unwrap().tree;
    assert_eq!(tree, second.tree);
}

#[test]
fn target_advance_with_the_same_tree_still_gives_a_new_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path());
    let first = projection_git::compute(&repo, "feat", "main").unwrap();

    // An empty commit: the target tip moves, its tree does not.
    advance(&repo, MAIN, &[]);
    let second = projection_git::compute(&repo, "feat", "main").unwrap();

    assert_eq!(first.tree, second.tree);
    assert_ne!(first.note.target_tip, second.note.target_tip);
    assert_ne!(
        first.commit, second.commit,
        "a new target tip must get a new id"
    );
}

#[test]
fn branch_advance_gives_a_new_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path());
    let first = projection_git::compute(&repo, "feat", "main").unwrap();
    advance(&repo, FEAT, &[("e.txt", "e\n")]);
    let second = projection_git::compute(&repo, "feat", "main").unwrap();
    assert_ne!(first.commit, second.commit);
}

#[test]
fn a_duplicate_recompute_later_lands_on_the_same_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path());
    let first = projection_git::compute(&repo, "feat", "main").unwrap();
    // Cross a wall-clock second: the id must not depend on when it ran.
    thread::sleep(Duration::from_millis(1100));
    let second = projection_git::compute(&repo, "feat", "main").unwrap();
    assert_eq!(first.commit, second.commit);
    assert_eq!(projection_ops(&repo), 1, "a no-op recompute logs no move");
}

#[test]
fn concurrent_duplicate_recomputes_write_one_commit() {
    const WORKERS: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path());
    let barrier = Arc::new(Barrier::new(WORKERS));
    let handles: Vec<_> = (0..WORKERS)
        .map(|i| {
            let path = dir.path().to_path_buf();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                // One handle per worker, the way separate processes run.
                let repo = gitlib::open(Some(&path)).unwrap();
                barrier.wait();
                // Half the workers start in the next wall-clock second.
                if i % 2 == 1 {
                    thread::sleep(Duration::from_millis(1100));
                }
                projection_git::compute(&repo, "feat", "main")
                    .unwrap()
                    .commit
            })
        })
        .collect();
    let ids: Vec<ObjectId> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    assert!(ids.iter().all(|id| *id == ids[0]), "ids differ: {ids:?}");
    let refname = projection_git::projection_ref(MAIN, FEAT);
    assert_eq!(gitlib::ref_target(&repo, &refname).unwrap(), Some(ids[0]));
    assert_eq!(projection_ops(&repo), 1, "one ref move, logged once");
    assert_eq!(projection_git::list(&repo).unwrap().len(), 1);
}
