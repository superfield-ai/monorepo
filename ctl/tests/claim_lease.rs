use crate::support;
use clap::Parser;
use support::lib_helpers::*;

#[test]

fn cmd_bump_to_soonest() {
    let mut db = Database::new();

    db.add_group_simple("phase1", "P1");

    db.add_group_simple("phase2", "P2");

    db.add_group_simple("phase3", "P3");

    let mut f = make_feature("feat1");

    f.parallel_safe = true;

    f.risk = 3;

    db.add_feature(f);

    db.assign_feature("feat1", "phase3").unwrap();

    let result = db.bump_to_soonest("feat1");

    assert!(result.is_ok());

    assert!(result.unwrap().contains("phase1"));
}

#[test]

fn cmd_bump_now() {
    let mut db = Database::new();

    let f = make_feature("feat1");

    db.add_feature(f);

    let result = db.bump_now("feat1");

    assert!(result.is_ok());

    assert!(db.features["feat1"].bumped_now);
}

#[test]

fn cmd_select_batch_picks_bumped_now() {
    let mut db = Database::new();

    db.add_group_simple("phase1", "P1");

    let mut f = make_feature("feat1");

    f.parallel_safe = true;

    db.add_feature(f);

    db.assign_feature("feat1", "phase1").unwrap();

    db.bump_now("feat1").unwrap();

    let batch = db.select_batch(None, 0, 2);

    assert_eq!(batch.len(), 1);

    assert_eq!(batch[0], "feat1");
}

#[test]

fn cmd_select_next_claim_advances_proposed_to_in_progress() {
    let mut db = Database::new();

    db.add_feature(make_feature("a")); // starts proposed, no branch

    let dirty = in_clean_trunk("forgectl-lib-select-next-claim-test", || {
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
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));

    assert_eq!(db.features["a"].claimed_at, Some(1_000));

    assert_eq!(db.features["a"].status, FeatureStatus::InProgress);
}

#[test]

fn cmd_select_next_claim_does_not_regress_a_coded_feature() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.status = FeatureStatus::Coded;

    f.branch_sha = Some("abc".to_string());

    f.draft = false;

    db.add_feature(f);

    let dirty = in_clean_trunk("forgectl-lib-select-next-coded-test", || {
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
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(
        db.features["a"].claimed_by.as_deref(),
        Some("agent-1"),
        "claiming still records who resumed it"
    );

    assert_eq!(
        db.features["a"].status,
        FeatureStatus::Coded,
        "resuming a feature already past in-progress must not regress its status"
    );
}

#[test]

fn claim_feature_reports_the_expired_claim_it_displaced() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("worker-race".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    // Far enough past the 4h lease that the claim is unambiguously dead.

    let displaced = claim_feature(&mut db, "a", "agent-2", 1_000 + 6 * 3600);

    assert!(
        matches!(displaced, Some(ClaimState::Expired { ref by, .. }) if by == "worker-race"),
        "taking over a dead claim must name who held it, got {:?}",
        displaced
    );

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-2"));
}

#[test]

fn claim_feature_reports_nothing_when_the_caller_already_held_it() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    assert!(
        claim_feature(&mut db, "a", "agent-1", 1_000 + 6 * 3600).is_none(),
        "refreshing your own lease is not a takeover and must not read as one"
    );
}

#[test]

fn claim_feature_reports_nothing_when_the_feature_was_free() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    assert!(claim_feature(&mut db, "a", "agent-1", 1_000).is_none());
}

#[test]

fn cmd_claim_takes_the_feature_named_rather_than_the_one_next_in_line() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    db.add_feature(make_feature("b"));

    assert_eq!(
        db.select_next(Some("agent-1"), 1_000).as_deref(),
        Some("a"),
        "fixture assumption: the selectors would have handed out `a`"
    );

    let outcome = execute_command(
        &mut db,
        Commands::Claim {
            id: "b".to_string(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert!(outcome.is_dirty(), "the claim has to reach the store");

    assert_eq!(db.features["b"].claimed_by.as_deref(), Some("agent-1"));

    assert_eq!(db.features["b"].claimed_at, Some(1_000));

    assert_eq!(db.features["b"].status, FeatureStatus::InProgress);

    assert_eq!(
        db.features["a"].claimed_by, None,
        "claiming by id must not disturb the feature the selectors prefer"
    );
}

#[test]

fn cmd_claim_refuses_a_feature_another_session_still_holds() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::Claim {
            id: "a".to_string(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some("agent-2"),
        1_000 + 600,
    );

    assert_eq!(outcome.exit_code(), EXIT_REFUSED);

    assert!(!outcome.is_dirty(), "a refusal must write nothing");

    assert_eq!(
        db.features["a"].claimed_by.as_deref(),
        Some("agent-1"),
        "the holder was overwritten by the caller that should have been refused"
    );

    assert_eq!(db.features["a"].claimed_at, Some(1_000));
}

#[test]

fn cmd_claim_refreshes_the_callers_own_lease() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::Claim {
            id: "a".to_string(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some("agent-1"),
        1_000 + 3_600,
    );

    assert!(outcome.succeeded());

    assert_eq!(db.features["a"].claimed_at, Some(1_000 + 3_600));
}

#[test]

fn cmd_claim_refuses_finished_work() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.status = FeatureStatus::Merged;

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::Claim {
            id: "a".to_string(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert_eq!(outcome.exit_code(), EXIT_REFUSED);

    assert_eq!(db.features["a"].claimed_by, None);
}

#[test]

fn cmd_release_claim_clears_both_fields_and_leaves_status_untouched() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.status = FeatureStatus::Coded;

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::ReleaseClaim {
            id: "a".to_string(),

            force: false,
        },
        Some("agent-1"),
        1_000 + 600,
    );

    assert!(outcome.is_dirty(), "the release has to reach the store");

    assert_eq!(db.features["a"].claimed_by, None);

    assert_eq!(db.features["a"].claimed_at, None);

    assert_eq!(
        db.features["a"].status,
        FeatureStatus::Coded,
        "releasing a claim must not rewind the work behind it"
    );

    assert!(
        claim_state(&db.features["a"], 1_000 + 600).is_reclaimable(),
        "the feature has to be free for the next caller"
    );
}

#[test]

fn cmd_release_claim_refuses_another_sessions_live_claim() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::ReleaseClaim {
            id: "a".to_string(),

            force: false,
        },
        Some("agent-2"),
        1_000 + 600,
    );

    assert_eq!(outcome.exit_code(), EXIT_REFUSED);

    assert!(!outcome.is_dirty());

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));
}

#[test]

fn cmd_release_claim_force_takes_a_live_claim_away() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::ReleaseClaim {
            id: "a".to_string(),

            force: true,
        },
        Some("operator"),
        1_000 + 600,
    );

    assert!(outcome.is_dirty());

    assert_eq!(db.features["a"].claimed_by, None);
}

#[test]

fn cmd_release_claim_needs_no_force_for_a_dead_claim() {
    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::ReleaseClaim {
            id: "a".to_string(),

            force: false,
        },
        Some("agent-2"),
        1_000 + 6 * 3_600,
    );

    assert!(outcome.succeeded() && outcome.is_dirty());

    assert_eq!(db.features["a"].claimed_by, None);
}

#[test]

fn cmd_release_claim_on_an_unclaimed_feature_is_not_a_failure() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    let outcome = execute_command(
        &mut db,
        Commands::ReleaseClaim {
            id: "a".to_string(),

            force: false,
        },
        Some("agent-1"),
        1_000,
    );

    assert!(outcome.succeeded());

    assert!(!outcome.is_dirty(), "there was nothing to write");
}

#[test]

fn cmd_select_next_without_claim_never_mutates() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    let dirty = in_clean_trunk("forgectl-lib-select-next-pure-read-test", || {
        execute_command(
            &mut db,
            Commands::SelectNext {
                allow_dirty: false,

                claim: false,

                allow_stale_release: false,
            },
            Some("agent-1"),
            1_000,
        )
        .is_dirty()
    });

    assert!(!dirty, "a plain select must stay a pure read");

    assert!(db.features["a"].claimed_by.is_none());

    assert_eq!(db.features["a"].status, FeatureStatus::Proposed);
}

#[test]

fn cmd_select_batch_claim_claims_only_the_primary() {
    let mut db = Database::new();

    db.add_group_simple("p1", "P1");

    // Both declare files, and different ones: `select_batch` refuses a

    // speculative slot to a candidate with no `expected_touchpoints`, so

    // without these the assertion below would hold on a `b` that was

    // never offered.

    let mut a = make_feature("a");

    a.expected_touchpoints = vec!["src/a.rs".into()];

    let mut b = make_feature("b");

    b.parallel_safe = true;

    b.expected_touchpoints = vec!["src/b.rs".into()];

    db.add_feature(a);

    db.add_feature(b);

    db.assign_feature("a", "p1").unwrap();

    assert!(
        db.select_batch(Some("agent-1"), 1_000, 2)
            .contains(&"b".to_string()),
        "b has to actually be a speculative pick for the claim assertion to mean anything"
    );

    let dirty = in_clean_trunk("forgectl-lib-select-batch-claim-test", || {
        execute_command(
            &mut db,
            Commands::SelectBatch {
                max_speculative: 2,

                allow_dirty: false,

                claim: true,

                explain: false,

                allow_stale_release: false,
            },
            Some("agent-1"),
            1_000,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));

    assert!(
        db.features["b"].claimed_by.is_none(),
        "speculative picks must stay unclaimed so another caller can take them"
    );
}

#[test]

fn select_next_claim_flag_end_to_end() {
    let mut db = Database::new();

    db.add_feature(make_feature("a"));

    let cli = Cli::try_parse_from(["forgectl", "select-next", "--claim"]).expect("parse");

    match &cli.command {
        Commands::SelectNext { claim, .. } => assert!(*claim),

        other => panic!("wrong command: {}", command_name(other)),
    }

    // `select-next` with no `--allow-dirty` parses to `allow_dirty: false`,

    // so this reaches the same working-tree probe the handler tests do.

    let dirty = in_clean_trunk("forgectl-lib-select-next-e2e-test", || {
        execute_command(&mut db, cli.command, Some("agent-1"), 1_000).is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some("agent-1"));

    assert_eq!(db.features["a"].status, FeatureStatus::InProgress);
}

#[test]

fn tick_agrees_with_select_next_about_an_anonymous_caller() {
    // `tick` syncs against whatever git repository the process is standing

    // in, and the tests that chdir into a fixture repo move it out from

    // under this one. When that race was lost, sync found the fixture's

    // `merge: a` commit, marked feature `a` merged, and left nothing

    // selectable — a failure that looked like the claim bug this test

    // guards rather than the borrowed working directory it actually was.

    let _guard = lock_cwd();

    let mut db = Database::new();

    let mut f = make_feature("a");

    f.claimed_by = Some(caller_of(None).to_string());

    f.claimed_at = Some(1_000);

    // Ungrouped, non-parallel-safe features are only ever selected via

    // `bumped_now` — irrelevant to what's under test, just what makes

    // this feature reach the claim check at all without a group fixture.

    f.bumped_now = true;

    db.add_feature(f);

    let _ = execute_command(&mut db, Commands::Tick { allow_dirty: true }, None, 1_000);

    assert!(
        db.select_history.iter().any(|r| r.feature_id == "a"),
        "tick must resolve an absent identity the same way the selectors do"
    );
}

#[test]

fn two_anonymous_callers_on_one_node_do_not_inherit_each_others_claim() {
    let node = "b8b7cb0f2f8a4a1e9c5d3f7a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4";

    let w1 =
        forge_core::node::agent_id(Some(node), Some(&forge_core::node::fresh_generated_name()));

    let w2 =
        forge_core::node::agent_id(Some(node), Some(&forge_core::node::fresh_generated_name()));

    let mut db = Database::new();

    let mut f = make_feature("a");

    f.bumped_now = true;

    db.add_feature(f);

    let cli = Cli::try_parse_from(["forgectl", "claim", "a"]).expect("parse");

    let taken = execute_command(&mut db, cli.command, Some(w1.as_str()), 1_000);

    assert!(
        taken.is_dirty(),
        "the first caller must be able to take a free feature"
    );

    assert_eq!(db.features["a"].claimed_by.as_deref(), Some(w1.as_str()));

    // The recorded holder is the whole agent id, node half included — a

    // claim that recorded only the name half would namespace nothing.

    let recorded = db.features["a"].claimed_by.clone().unwrap();

    let (recorded_node, recorded_name) = recorded
        .split_once(forge_core::node::AGENT_ID_SEPARATOR)
        .expect("a claim has to record <node-id>/<agent-name>");

    assert_eq!(
        recorded_node, node,
        "a claim has to record this node's id: {recorded}"
    );

    assert!(
        recorded_name.starts_with(forge_core::node::GENERATED_NAME_PREFIX),
        "and the name half has to be the one the caller was minted with: {recorded}"
    );

    // Phase 1: blocked. The lease is live and the holder is a different

    // agent id, so the selectors must not offer it and `claim` must refuse.

    assert_eq!(db.select_next(Some(w2.as_str()), 1_100), None);

    assert!(db.ready_features_for(Some(w2.as_str()), 1_100).is_empty());

    let refused = execute_command(
        &mut db,
        Commands::Claim {
            id: "a".into(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some(w2.as_str()),
        1_100,
    );

    assert!(
        !refused.is_dirty(),
        "a second agent id must not silently inherit a live claim"
    );

    assert_eq!(
        db.features["a"].claimed_by.as_deref(),
        Some(w1.as_str()),
        "the claim must still name the agent that took it"
    );

    // Phase 2: allowed. The same full agent id resumes its own work, so a

    // pass above cannot have come from the feature being unselectable.

    assert_eq!(
        db.select_next(Some(w1.as_str()), 1_100).as_deref(),
        Some("a")
    );

    let resumed = execute_command(
        &mut db,
        Commands::Claim {
            id: "a".into(),
            peers: Vec::new(),
            allow_stale_release: false,
        },
        Some(w1.as_str()),
        1_100,
    );

    assert!(
        resumed.is_dirty(),
        "the holder must be able to refresh its own lease"
    );
}

#[test]

fn two_unnamed_callers_are_two_callers() {
    let one = forge_core::node::fresh_generated_name();

    let two = forge_core::node::fresh_generated_name();

    assert_ne!(one, two);

    // And what `caller_of` hands an anonymous command is one of those, not

    // a literal every anonymous command shares.

    let anonymous = caller_of(None);

    assert!(
        anonymous.starts_with(forge_core::node::GENERATED_NAME_PREFIX),
        "{anonymous}"
    );

    assert_ne!(anonymous, "unidentified");
}
