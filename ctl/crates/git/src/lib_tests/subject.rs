/// The backfill path for a branch `merge-feature` already deleted: trunk
/// still carries the commit it wrote, and its subject is the marker.
#[test]
fn git_commit_with_subject_finds_the_merge_commit_by_exact_subject() {
    let _guard = lock_cwd();
    let root = {
        sweep_dead_scratch_dirs_1e26de7f();
        std::env::temp_dir()
    }
    .join(scratch_name("fg-subject-find"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    sh(
        &root,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(&root, "git commit -q --allow-empty -m init");
    sh(&root, "git commit -q --allow-empty -m 'merge: show-plan'");
    sh(&root, "git commit -q --allow-empty -m 'later work'");
    in_repo(&root, || {
        let found = git_commit_with_subject("main", "merge: show-plan");
        assert!(found.is_some(), "did not find the merge commit");

        // A prefix must not match: 'merge: show' is not 'merge: show-plan',
        // and treating it as one would attribute another feature's merge.
        assert!(git_commit_with_subject("main", "merge: show").is_none());
        assert!(git_commit_with_subject("main", "merge: never-merged").is_none());
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// `merge-marker-accepts-batch-subject`: the subject
/// `scripts/integration-batch.sh` writes for each member is that
/// member's merge.
#[test]
fn subject_matches_accepts_a_batch_landing_subject() {
    assert!(subject_matches(
        "merge: x in batch 2026-12-14b (x)",
        "merge: x"
    ));
    assert!(subject_matches(
        "merge: ccsd-secret-sync-between-stores in batch 2026-12-14b (ccsd-secret-sync-between-stores)",
        "merge: ccsd-secret-sync-between-stores"
    ));
}

/// A longer id in a batch subject is another feature's merge.
#[test]
fn subject_matches_refuses_a_longer_id_in_a_batch_subject() {
    assert!(!subject_matches("merge: x-2 in batch b (x-2)", "merge: x"));
}

/// A batch subject with no parenthesised note is not the marker.
#[test]
fn subject_matches_refuses_a_batch_subject_with_no_note() {
    assert!(!subject_matches("merge: x in batch b", "merge: x"));
    assert!(!subject_matches("merge: x in batch  (x)", "merge: x"));
    assert!(!subject_matches("merge: x in batch b c (x)", "merge: x"));
}

/// Words other than `in batch <name>` before the note are not the marker.
#[test]
fn subject_matches_refuses_extra_words_before_a_note() {
    assert!(!subject_matches("merge: x extra (x)", "merge: x"));
}

/// The operator-note form still matches beside the batch form.
#[test]
fn subject_matches_still_accepts_an_operator_note() {
    assert!(subject_matches(
        "merge: x (operator override: y)",
        "merge: x"
    ));
}

/// `merge-marker-accepts-operator-note`: an operator's annotated marker
/// is the feature's merge; a longer id or trailing words are not.
#[test]
fn git_commit_with_subject_accepts_a_parenthesised_operator_note_and_nothing_else() {
    assert!(subject_matches("merge: cf", "merge: cf"));
    assert!(subject_matches(
        "merge: cf (operator override: CI red from stale-path cache bug, see x)",
        "merge: cf"
    ));
    assert!(!subject_matches("merge: cf-2", "merge: cf"));
    assert!(!subject_matches("merge: cf extra words", "merge: cf"));
    assert!(!subject_matches("merge: cf (unterminated", "merge: cf"));
    assert!(!subject_matches("merge: cf(note)", "merge: cf"));
    assert!(!subject_matches("merge: c", "merge: cf"));

    let _guard = lock_cwd();
    let root = {
        sweep_dead_scratch_dirs_1e26de7f();
        std::env::temp_dir()
    }
    .join(scratch_name("fg-subject-note"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    sh(
        &root,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(&root, "git commit -q --allow-empty -m init");
    sh(
        &root,
        "git commit -q --allow-empty -m 'merge: cf-2' && git commit -q --allow-empty -m 'merge: cf (operator override: by hand)'",
    );
    in_repo(&root, || {
        let found = git_commit_with_subject("main", "merge: cf").expect("the annotated marker");
        let subject = run("git", &["log", "-1", "--format=%s", &found]).stdout;
        assert!(
            subject.trim().ends_with("(operator override: by hand)"),
            "{subject}"
        );
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// Feature ids are not sanitised, so a subject must be compared literally
/// rather than handed to `--grep`, where metacharacters would change the
/// match.
#[test]
fn git_commit_with_subject_treats_regex_metacharacters_literally() {
    let _guard = lock_cwd();
    let root = {
        sweep_dead_scratch_dirs_1e26de7f();
        std::env::temp_dir()
    }
    .join(scratch_name("fg-subject-regex"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    sh(
        &root,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(&root, "git commit -q --allow-empty -m init");
    sh(&root, "git commit -q --allow-empty -m 'merge: a.b'");
    in_repo(&root, || {
        assert!(git_commit_with_subject("main", "merge: a.b").is_some());
        // '.' as a regex would match 'a.b'; as a literal it must not.
        assert!(git_commit_with_subject("main", "merge: axb").is_none());
    });
    let _ = std::fs::remove_dir_all(&root);
}
