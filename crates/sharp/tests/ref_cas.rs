//! Compare-and-swap ref updates under concurrency (`gitlib::update_ref_cas`).
//!
//! Each test opens its own repository handle per thread, the way separate
//! `sharp` processes do, so the git lock file is the only thing serializing
//! the writers. A lost swap must surface as `SharpError::RefCasFailed`, and
//! no successful swap may be overwritten.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use sharp::error::SharpError;
use sharp::gitlib::{self, ObjectId, RefChange};

const MAIN: &str = "refs/heads/main";

/// Create a bare repository with one root commit on `main`.
fn seeded_repo(dir: &Path) -> ObjectId {
    let repo = gitlib::init_bare(dir).unwrap();
    let tree = gitlib::write_empty_tree(&repo).unwrap();
    let root = gitlib::write_commit(&repo, tree, &[], "root\n").unwrap();
    gitlib::update_ref_cas(&repo, MAIN, root, None, "root").unwrap();
    root
}

/// Commit `message` on top of `parent` and return the new commit id.
fn child_of(dir: &Path, parent: ObjectId, message: &str) -> ObjectId {
    let repo = gitlib::open(Some(dir)).unwrap();
    let tree = gitlib::write_empty_tree(&repo).unwrap();
    gitlib::write_commit(&repo, tree, &[parent], message).unwrap()
}

fn tip(dir: &Path) -> ObjectId {
    let repo = gitlib::open(Some(dir)).unwrap();
    gitlib::ref_target_direct(&repo, MAIN).unwrap().unwrap()
}

/// Walk first parents from `from` back to `to`, newest first, and return the
/// commit ids seen, excluding `to`.
fn first_parent_chain(dir: &Path, from: ObjectId, to: ObjectId) -> Vec<ObjectId> {
    let repo = gitlib::open(Some(dir)).unwrap();
    let mut chain = Vec::new();
    let mut cur = from;
    while cur != to {
        chain.push(cur);
        cur = gitlib::read_commit(&repo, cur).unwrap().parents[0];
    }
    chain
}

#[test]
fn concurrent_cas_one_winner_per_round_and_losers_get_ref_cas_failed() {
    const WRITERS: usize = 16;
    const ROUNDS: usize = 20;

    let dir = tempfile::tempdir().unwrap();
    let root = seeded_repo(dir.path());

    let mut winners = Vec::new();
    let mut expected_tip = root;

    for round in 0..ROUNDS {
        // Every writer reads the same tip, builds its own child, then races.
        let candidates: Vec<ObjectId> = (0..WRITERS)
            .map(|w| {
                child_of(
                    dir.path(),
                    expected_tip,
                    &format!("round {round} writer {w}\n"),
                )
            })
            .collect();

        let barrier = Arc::new(Barrier::new(WRITERS));
        let handles: Vec<_> = candidates
            .iter()
            .map(|&new| {
                let barrier = Arc::clone(&barrier);
                let path = dir.path().to_path_buf();
                thread::spawn(move || {
                    let repo = gitlib::open(Some(&path)).unwrap();
                    barrier.wait();
                    (
                        new,
                        gitlib::update_ref_cas(&repo, MAIN, new, Some(expected_tip), "race"),
                    )
                })
            })
            .collect();

        let mut round_winners = Vec::new();
        for h in handles {
            let (new, result) = h.join().unwrap();
            match result {
                Ok(()) => round_winners.push(new),
                Err(SharpError::RefCasFailed { ref_name, .. }) => {
                    assert_eq!(ref_name, MAIN, "a loser names the ref it lost");
                }
                Err(other) => panic!("round {round}: a loser must get RefCasFailed, got {other:?}"),
            }
        }

        assert_eq!(
            round_winners.len(),
            1,
            "round {round}: exactly one writer must win the swap"
        );
        let winner = round_winners[0];
        assert_eq!(
            tip(dir.path()),
            winner,
            "round {round}: the ref holds the winner"
        );
        winners.push(winner);
        expected_tip = winner;
    }

    // No write is lost: the history from the final tip back to the root holds
    // every winner, in order, and nothing else.
    let chain = first_parent_chain(dir.path(), expected_tip, root);
    let chain_set: HashSet<ObjectId> = chain.iter().copied().collect();
    assert_eq!(
        chain.len(),
        ROUNDS,
        "every round's winner is in the history"
    );
    for w in &winners {
        assert!(chain_set.contains(w), "winner {w} was overwritten");
    }
}

#[test]
fn stale_expected_value_is_refused_and_leaves_the_ref_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = seeded_repo(dir.path());
    let first = child_of(dir.path(), root, "first\n");
    let second = child_of(dir.path(), root, "second\n");
    let repo = gitlib::open(Some(dir.path())).unwrap();

    gitlib::update_ref_cas(&repo, MAIN, first, Some(root), "first").unwrap();

    // The writer still believes the tip is `root`: the swap must fail.
    let err = gitlib::update_ref_cas(&repo, MAIN, second, Some(root), "stale").unwrap_err();
    match err {
        SharpError::RefCasFailed {
            ref_name, observed, ..
        } => {
            assert_eq!(ref_name, MAIN);
            assert_eq!(observed, first.to_string(), "the loser sees the real tip");
        }
        other => panic!("expected RefCasFailed, got {other:?}"),
    }
    assert_eq!(tip(dir.path()), first, "a lost swap moves nothing");
}

#[test]
fn create_when_ref_exists_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = seeded_repo(dir.path());
    let other = child_of(dir.path(), root, "other\n");
    let repo = gitlib::open(Some(dir.path())).unwrap();

    // `expected: None` means "must not exist". The ref exists, so it must fail.
    let err = gitlib::update_ref_cas(&repo, MAIN, other, None, "create").unwrap_err();
    assert!(
        matches!(err, SharpError::RefCasFailed { .. }),
        "expected RefCasFailed, got {err:?}"
    );
    assert_eq!(tip(dir.path()), root);
}

#[test]
fn update_of_missing_ref_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = seeded_repo(dir.path());
    let repo = gitlib::open(Some(dir.path())).unwrap();

    // The writer expects a value, but the ref does not exist at all.
    let err =
        gitlib::update_ref_cas(&repo, "refs/heads/absent", root, Some(root), "ghost").unwrap_err();
    assert!(
        matches!(err, SharpError::RefCasFailed { .. }),
        "expected RefCasFailed, got {err:?}"
    );
    assert!(gitlib::ref_target_direct(&repo, "refs/heads/absent")
        .unwrap()
        .is_none());
}

#[test]
fn multi_ref_transaction_moves_nothing_when_one_expectation_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = seeded_repo(dir.path());
    let a = child_of(dir.path(), root, "a\n");
    let b = child_of(dir.path(), root, "b\n");
    let repo = gitlib::open(Some(dir.path())).unwrap();
    gitlib::update_ref_cas(&repo, "refs/heads/feat", root, None, "feat").unwrap();

    // `main` matches its expectation, `feat` does not: all-or-nothing.
    let changes = [
        RefChange {
            name: MAIN.into(),
            expected: Some(root),
            new: Some(a),
        },
        RefChange {
            name: "refs/heads/feat".into(),
            expected: Some(b),
            new: Some(a),
        },
    ];
    let err = gitlib::update_refs_cas(&repo, &changes, "both").unwrap_err();
    assert!(
        matches!(err, SharpError::RefCasFailed { .. }),
        "expected RefCasFailed, got {err:?}"
    );
    assert_eq!(tip(dir.path()), root, "main must not move when feat lost");
    assert_eq!(
        gitlib::ref_target_direct(&repo, "refs/heads/feat")
            .unwrap()
            .unwrap(),
        root
    );
}
