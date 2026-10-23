use crate::support;
use support::lib_helpers::*;

#[test]

fn worktree_status_names_an_unclaimed_features_state_out_loud() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    let note = worktree_claim_note(&db, "a", 1_000);

    assert!(
        note.to_lowercase().contains("unclaimed"),
        "a worktree on unclaimed work says so: {}",
        note
    );

    db.get_feature_mut("a").unwrap().claimed_by = Some("agent-1".to_string());

    db.get_feature_mut("a").unwrap().claimed_at = Some(1_000);

    let note = worktree_claim_note(&db, "a", 1_000 + 600);

    assert!(
        note.contains("claimed by agent-1"),
        "a worktree on claimed work names the holder: {}",
        note
    );

    assert!(
        !note.to_lowercase().contains("unclaimed"),
        "the two states must not read alike: {}",
        note
    );
}

#[test]

fn worktree_status_calls_a_finished_features_worktree_finished() {
    for status in [FeatureStatus::Merged, FeatureStatus::Wontfix] {
        let mut db = Database::new();

        let mut f = make_feature("a");

        f.status = status;

        db.add_feature(f);

        let note = worktree_claim_note(&db, "a", 1_000);

        assert!(
            !note.to_uppercase().contains("UNCLAIMED"),
            "{} work is not work nobody has taken: {}",
            status,
            note
        );

        assert!(
            !note.contains("forgectl claim"),
            "the row advises a command that refuses {}: {}",
            status,
            note
        );

        assert!(
            note.contains("cleanup-worktrees"),
            "nothing tells the operator what the leftover worktree is for: {}",
            note
        );
    }
}

#[test]

fn worktree_status_says_so_when_no_feature_owns_the_branch() {
    let db = Database::new();

    let note = worktree_claim_note(&db, "?", 1_000);

    assert!(note.contains("no feature"), "{}", note);

    assert!(!note.to_lowercase().contains("unclaimed"), "{}", note);
}

#[test]

fn a_live_claim_reports_the_lease_it_has_left() {
    let held = ClaimState::Held {
        by: "agent-1".to_string(),

        secs_held: 3_600,
    };

    assert_eq!(held.secs_remaining(), Some(3 * 3_600));

    assert_eq!(
        ClaimState::Expired {
            by: "agent-1".to_string(),

            secs_ago: 60,
        }
        .secs_remaining(),
        None,
        "a claim nobody has to wait for has no time left to report"
    );

    assert_eq!(ClaimState::Unclaimed.secs_remaining(), None);
}

#[test]

fn human_duration_picks_the_unit_that_says_something() {
    assert_eq!(human_duration(45), "45s");

    assert_eq!(human_duration(600), "10m");

    assert_eq!(human_duration(6 * 3600), "6.0h");

    assert_eq!(human_duration(3 * 86_400), "3.0d");
}

#[test]

fn claim_line_distinguishes_held_from_expired_from_released() {
    let held = claim_line(&ClaimState::Held {
        by: "agent-1".to_string(),

        secs_held: 600,
    })
    .unwrap();

    assert!(held.contains("claimed by agent-1"), "{}", held);

    assert!(!held.contains("expired"), "{}", held);

    let expired = claim_line(&ClaimState::Expired {
        by: "worker-race".to_string(),

        secs_ago: 6 * 3600,
    })
    .unwrap();

    assert!(expired.contains("expired"), "{}", expired);

    assert!(expired.contains("worker-race"), "{}", expired);

    assert!(
        expired.contains("free to take"),
        "an expired claim must say it is available: {}",
        expired
    );

    let released = claim_line(&ClaimState::Released {
        by: "agent-1".to_string(),
    })
    .unwrap();

    assert!(released.contains("released"), "{}", released);

    assert!(claim_line(&ClaimState::Unclaimed).is_none());
}

#[test]

fn claim_state_labels_are_stable_tokens_for_json_callers() {
    assert_eq!(claim_state_label(&ClaimState::Unclaimed), "unclaimed");

    assert_eq!(
        claim_state_label(&ClaimState::Held {
            by: "a".to_string(),

            secs_held: 0
        }),
        "held"
    );

    assert_eq!(
        claim_state_label(&ClaimState::Expired {
            by: "a".to_string(),

            secs_ago: 0
        }),
        "expired"
    );

    assert_eq!(
        claim_state_label(&ClaimState::Released {
            by: "a".to_string()
        }),
        "released"
    );
}

#[test]

fn select_next_refuses_on_a_dirty_trunk() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-dirty-trunk-test");

    std::fs::write(repo.join("stray.txt"), "untracked\n").unwrap();

    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    let refused = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::SelectNext {
                allow_dirty: false,

                claim: true,

                allow_stale_release: false,
            },
            Some("agent-1"),
            1_000,
        )
    });

    assert_eq!(
        refused.exit_code(),
        EXIT_REFUSED,
        "an untracked file on trunk must stop select-next handing out work"
    );

    assert!(
        db.features["a"].claimed_by.is_none(),
        "a refused select must not have claimed anything"
    );

    // And `--allow-dirty` is the documented override, on the same tree.

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::SelectNext {
                allow_dirty: true,

                claim: true,

                allow_stale_release: false,
            },
            Some("agent-1"),
            1_000,
        )
        .is_dirty()
    });

    assert!(dirty, "--allow-dirty must get past the same tree");

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));

    let _ = std::fs::remove_dir_all(&repo);
}
