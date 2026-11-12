use crate::support;
use clap::Parser;
use support::lib_helpers::*;

#[test]
fn the_shell_help_lists_every_command_the_parser_accepts() {
    let mut cli = <Cli as clap::CommandFactory>::command();
    cli.build();
    let help = shell_help();
    let listed: std::collections::HashSet<&str> = help
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter_map(|entry| entry.split_whitespace().next())
        .collect();
    for sub in cli.get_subcommands() {
        if sub.get_name() == "help" || sub.is_hide_set() {
            continue;
        }
        assert!(
            listed.contains(sub.get_name()),
            "`{}` parses at the prompt but the help does not name it:\n{}",
            sub.get_name(),
            help
        );
    }
}

#[test]
fn the_shell_help_spells_out_the_arguments_a_command_cannot_run_without() {
    let lines = shell_command_lines();
    let listed = |name: &str| -> String {
        lines
            .iter()
            .find(|line| line.split_whitespace().next() == Some(name))
            .unwrap_or_else(|| panic!("{} is not listed at all:\n{:#?}", name, lines))
            .clone()
    };
    assert_eq!(listed("adhoc-start"), "adhoc-start <ID> <BRANCH>");
    assert_eq!(
        listed("add-dependency"),
        "add-dependency <FEATURE> --depends-on <DEPENDS_ON>"
    );
    assert_eq!(
        listed("add-feature"),
        "add-feature <ID> <PROBLEM> <BRANCH_NAME> [opts]"
    );
    assert_eq!(listed("list-features"), "list-features");
}

#[test]
fn a_shell_inside_a_shell_is_refused_rather_than_entered() {
    let mut db = Database::new();
    let outcome = execute_command(&mut db, Commands::Shell, None, 0);
    assert_eq!(outcome.exit_code(), EXIT_REFUSED);
    assert!(!outcome.is_dirty(), "refusing changes nothing");
}

#[test]
fn cmd_set_criteria_updates_a_blocking_gate() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let dirty = execute_command(
        &mut db,
        Commands::SetCriteria {
            id: "a".to_string(),
            criteria: vec![
                "returns Hello, <name>!".to_string(),
                "handles an empty name".to_string(),
            ],
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert_eq!(db.features["a"].acceptance_criteria.len(), 2);
    assert_eq!(
        db.features["a"].acceptance_criteria[0], "returns Hello, <name>!",
        "a comma inside a criterion must survive"
    );
}

#[test]
fn cmd_set_criteria_reports_a_missing_feature() {
    let mut db = Database::new();
    let dirty = execute_command(
        &mut db,
        Commands::SetCriteria {
            id: "nope".to_string(),
            criteria: vec!["x".to_string()],
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
}

#[test]
fn cmd_set_test_plan_updates_the_feature() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let dirty = execute_command(
        &mut db,
        Commands::SetTestPlan {
            id: "a".to_string(),
            steps: vec!["unit, then integration".to_string()],
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert_eq!(db.features["a"].test_plan, vec!["unit, then integration"]);
}

#[test]
fn cmd_add_dependency_rejects_cycle() {
    let mut db = Database::new();
    let mut a = make_feature("a");
    a.dependencies = vec!["b".to_string()];
    db.add_feature(a);
    db.add_feature(make_feature("b"));
    let dirty = execute_command(
        &mut db,
        Commands::AddDependency {
            feature: "b".to_string(),
            depends_on: "a".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
    assert!(db.features["b"].dependencies.is_empty());
}

#[test]
fn cmd_set_status_backward_rejected() {
    let mut db = Database::new();
    let mut a = make_feature("a");
    a.status = FeatureStatus::Qa;
    db.add_feature(a);
    let dirty = execute_command(
        &mut db,
        Commands::SetStatus {
            id: "a".to_string(),
            status: FeatureStatus::Coded,
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
    assert_eq!(db.features["a"].status, FeatureStatus::Qa);
}

#[test]
fn cmd_set_status_rejects_everything_but_wontfix() {
    for status in [
        FeatureStatus::Proposed,
        FeatureStatus::Specced,
        FeatureStatus::InProgress,
        FeatureStatus::Coded,
        FeatureStatus::Qa,
        FeatureStatus::Merged,
    ] {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Proposed;
        db.add_feature(a);
        let dirty = execute_command(
            &mut db,
            Commands::SetStatus {
                id: "a".to_string(),
                status,
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty, "{:?} must be rejected", status);
        assert_eq!(db.features["a"].status, FeatureStatus::Proposed);
    }
}

#[test]
fn cmd_set_status_wontfix_still_works_from_any_non_terminal_status() {
    for status in [
        FeatureStatus::Proposed,
        FeatureStatus::Specced,
        FeatureStatus::InProgress,
        FeatureStatus::Coded,
        FeatureStatus::Qa,
    ] {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = status;
        db.add_feature(a);
        let dirty = execute_command(
            &mut db,
            Commands::SetStatus {
                id: "a".to_string(),
                status: FeatureStatus::Wontfix,
            },
            None,
            0,
        )
        .is_dirty();
        assert!(dirty, "wontfix from {:?} should be accepted", status);
        assert_eq!(db.features["a"].status, FeatureStatus::Wontfix);
    }
}

/// `set-branch-validates-sha`: a branch name (or any non-40-hex string) is
/// refused and leaves the feature's recorded sha untouched.
#[test]
fn cmd_set_branch_refuses_a_branch_name() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    for bad in ["blueprint-import-ci-lane", "abc123", ""] {
        let _ = execute_command(
            &mut db,
            Commands::SetBranch {
                id: "a".to_string(),
                sha: bad.to_string(),
            },
            None,
            0,
        );
        assert_eq!(db.features["a"].branch_sha, None, "{bad:?} was recorded");
    }
}

#[test]
fn cmd_set_branch_resets_draft() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let _ = execute_command(
        &mut db,
        Commands::SetBranch {
            id: "a".to_string(),
            sha: "abc1230000000000000000000000000000000000".to_string(),
        },
        None,
        0,
    );
    assert!(!db.features["a"].draft);
}

/// CTL-N-11. A hand-edited derived.json sidecar can hold a sha shorter than
/// the eight bytes list-features and show-feature print. It prints as is.
#[test]
fn a_four_character_branch_sha_lists_and_shows_without_a_panic() {
    let mut db = Database::new();
    let mut a = make_feature("a");
    a.branch_sha = Some("abcd".to_string());
    db.add_feature(a);
    let _ = execute_command(&mut db, Commands::ListFeatures, None, 0);
    let _ = execute_command(
        &mut db,
        Commands::ShowFeature {
            id: "a".to_string(),
        },
        None,
        0,
    );
}

#[test]
fn cmd_set_ci_partial_update() {
    let mut db = Database::new();
    let mut a = make_feature("a");
    a.ci_checks_green = true;
    a.ci_tests_executed = 5;
    db.add_feature(a);
    let _ = execute_command(
        &mut db,
        Commands::SetCi {
            id: "a".to_string(),
            green: None,
            collected: Some(10),
            executed: None,
        },
        None,
        0,
    );
    assert!(db.features["a"].ci_checks_green);
    assert_eq!(db.features["a"].ci_tests_collected, 10);
    assert_eq!(db.features["a"].ci_tests_executed, 5);
}

#[test]
fn cmd_add_feature_invalid_risk() {
    let mut db = Database::new();
    let dirty = execute_command(
        &mut db,
        Commands::AddFeature {
            id: "a".to_string(),
            problem: "p".to_string(),
            branch_name: "b".to_string(),
            status: FeatureStatus::Proposed,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            kind: FeatureKind::Feature,
            risk: 0,
            touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
    assert!(!db.features.contains_key("a"));
}

#[test]
fn cmd_group_remove_feature() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let mut g = make_group("p1");
    g.children = vec![GroupChild::Feature("a".to_string())];
    db.add_group(g);
    let dirty = execute_command(
        &mut db,
        Commands::GroupRemoveFeature {
            group_id: "p1".to_string(),
            feature_id: "a".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert!(db.groups["p1"].children.is_empty());
}

#[test]
fn cmd_group_add_child_then_show_group_lists_parent() {
    let mut db = Database::new();
    db.add_group(make_group("p1"));
    db.add_group(make_group("r1"));
    let dirty = execute_command(
        &mut db,
        Commands::GroupAddChild {
            parent_id: "r1".to_string(),
            child_id: "p1".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert!(db.groups["r1"]
        .children
        .contains(&GroupChild::Group("p1".to_string())));
    assert_eq!(db.group_parents("p1"), vec!["r1".to_string()]);
}

#[test]
fn cmd_group_remove_child() {
    let mut db = Database::new();
    db.add_group(make_group("p1"));
    let mut r = make_group("r1");
    r.children = vec![GroupChild::Group("p1".to_string())];
    db.add_group(r);
    let dirty = execute_command(
        &mut db,
        Commands::GroupRemoveChild {
            parent_id: "r1".to_string(),
            child_id: "p1".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert!(!db.groups["r1"]
        .children
        .contains(&GroupChild::Group("p1".to_string())));
    assert!(db.group_parents("p1").is_empty());
}

/// `set-parallel-safe` is a refusing stub (owner decision, 12 November
/// 2026): it changes nothing, so the outcome is not dirty.
#[test]
fn cmd_set_serial_flag_is_refused() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let outcome = execute_command(
        &mut db,
        Commands::RemovedSerialFlag {
            args: vec!["a".to_string(), "--safe".to_string(), "true".to_string()],
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty());
    assert!(!outcome.succeeded());
}

#[test]
fn cmd_set_kind() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let _ = execute_command(
        &mut db,
        Commands::SetKind {
            id: "a".to_string(),
            kind: FeatureKind::DevScout,
        },
        None,
        0,
    );
    assert_eq!(db.features["a"].kind, FeatureKind::DevScout);
}

#[test]
fn cmd_set_problem_replaces_the_text_and_leaves_every_other_field_alone() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let corrected = "the branch is gone, not merely stale";
    let mut expected = serde_json::to_value(&db.features["a"]).unwrap();
    expected["problem"] = serde_json::Value::String(corrected.to_string());

    let dirty = execute_command(
        &mut db,
        Commands::SetProblem {
            id: "a".to_string(),
            problem: corrected.to_string(),
        },
        None,
        0,
    )
    .is_dirty();

    assert!(dirty);
    assert_eq!(db.features["a"].problem, corrected);
    assert_eq!(
        serde_json::to_value(&db.features["a"]).unwrap(),
        expected,
        "set-problem changed a field other than the problem"
    );
}

#[test]
fn cmd_set_problem_reports_a_missing_feature() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let dirty = execute_command(
        &mut db,
        Commands::SetProblem {
            id: "nope".to_string(),
            problem: "something true".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
    assert_eq!(
        db.features["a"].problem, "problem a",
        "an unknown id must not touch some other feature"
    );
}

#[test]
fn cmd_set_problem_rejects_an_empty_statement() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    for blank in ["", "   ", "\n\t "] {
        let dirty = execute_command(
            &mut db,
            Commands::SetProblem {
                id: "a".to_string(),
                problem: blank.to_string(),
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty, "a blank problem {:?} was accepted", blank);
        assert_eq!(
            db.features["a"].problem, "problem a",
            "a blank problem {:?} overwrote the real one",
            blank
        );
    }
}

#[test]
fn cmd_set_problem_stores_the_statement_trimmed() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let dirty = execute_command(
        &mut db,
        Commands::SetProblem {
            id: "a".to_string(),
            problem: "  the branch is gone, not merely stale\n".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(dirty);
    assert_eq!(
        db.features["a"].problem,
        "the branch is gone, not merely stale"
    );
}

#[test]
fn cmd_add_feature_rejects_a_blank_problem() {
    let mut db = Database::new();
    for blank in ["", "   ", "\n\t "] {
        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: "a".to_string(),
                problem: blank.to_string(),
                branch_name: "feature/a".to_string(),
                status: FeatureStatus::Proposed,
                acceptance_criteria: Vec::new(),
                test_plan: Vec::new(),
                agent_handoff: String::new(),
                kind: FeatureKind::Feature,
                risk: 5,
                touchpoints: Vec::new(),
                test_surfaces: Vec::new(),
                removed_safety_flag: None,
            },
            None,
            0,
        )
        .is_dirty();
        assert!(!dirty, "a blank problem {:?} was accepted", blank);
        assert!(
            !db.features.contains_key("a"),
            "a blank problem {:?} still created the feature",
            blank
        );
    }
}

#[test]
fn cmd_capture_rejects_a_blank_message() {
    let mut db = Database::new();
    let dirty = execute_command(
        &mut db,
        Commands::Capture {
            id: "a".to_string(),
            message: Some("   ".to_string()),
            push: false,
            dry_run: false,
            pathspecs: Vec::new(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty, "a blank capture message was accepted");
    assert!(
        db.features.is_empty(),
        "a refused capture must not file a feature"
    );
}

#[test]
fn a_multi_line_problem_is_flattened_for_one_line_listings() {
    assert_eq!(
        one_line("line one is here\nline two breaks the row"),
        "line one is here line two breaks the row"
    );
    assert_eq!(
        truncate_problem("first\nsecond", 72),
        "first second",
        "a listing must not be handed a newline"
    );
    assert_eq!(
        truncate_problem("abcdef\nghi", 8),
        "abcdef g\u{2026}",
        "flattening must not change where the text is cut"
    );
}

#[test]
fn kind_arguments_offer_every_kind_as_a_possible_value() {
    use clap::CommandFactory;
    let cli = Cli::command();
    let expected: Vec<String> = FeatureKind::ALL
        .iter()
        .map(|kind| kind.as_str().to_string())
        .collect();

    for (subcommand, argument) in [("set-kind", "kind"), ("add-feature", "kind")] {
        let sub = cli
            .get_subcommands()
            .find(|c| c.get_name() == subcommand)
            .unwrap_or_else(|| panic!("{} is missing", subcommand));
        let arg = sub
            .get_arguments()
            .find(|a| a.get_id() == argument)
            .unwrap_or_else(|| panic!("{} has no {} argument", subcommand, argument));
        let offered: Vec<String> = arg
            .get_possible_values()
            .iter()
            .map(|v| v.get_name().to_string())
            .collect();
        assert_eq!(
            offered, expected,
            "{} {} does not offer every kind",
            subcommand, argument
        );
    }

    for kind in FeatureKind::ALL {
        match Cli::try_parse_from(["forgectl", "set-kind", "a", kind.as_str()]).map(|c| c.command) {
            Ok(Commands::SetKind { kind: parsed, .. }) => assert_eq!(parsed, kind),
            other => panic!(
                "set-kind rejected {}: {:?}",
                kind,
                other.map(|c| command_name(&c))
            ),
        }
    }
}

#[test]
fn cmd_set_spec_quality() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    let _ = execute_command(
        &mut db,
        Commands::SetSpecQuality {
            id: "a".to_string(),
            quality: Some("complete".to_string()),
        },
        None,
        0,
    );
    assert_eq!(db.features["a"].spec_quality.as_deref(), Some("complete"));
    let _ = execute_command(
        &mut db,
        Commands::SetSpecQuality {
            id: "a".to_string(),
            quality: None,
        },
        None,
        0,
    );
    assert!(db.features["a"].spec_quality.is_none());
}

#[test]
fn cmd_add_feature_rejects_duplicate() {
    let mut db = Database::new();
    let _ = execute_command(
        &mut db,
        Commands::AddFeature {
            id: "a".to_string(),
            problem: "p".to_string(),
            branch_name: "b".to_string(),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["c".to_string()],
            test_plan: vec!["t".to_string()],
            agent_handoff: String::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    );
    let dirty = execute_command(
        &mut db,
        Commands::AddFeature {
            id: "a".to_string(),
            problem: "p2".to_string(),
            branch_name: "b2".to_string(),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["c".to_string()],
            test_plan: vec!["t".to_string()],
            agent_handoff: String::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
}

#[test]
fn cmd_validate_feature_catches_missing_deps() {
    let mut db = Database::new();
    let mut a = make_feature("a");
    a.dependencies = vec!["missing".to_string()];
    db.add_feature(a);
    let dirty = execute_command(
        &mut db,
        Commands::ValidateFeature {
            id: "a".to_string(),
        },
        None,
        0,
    )
    .is_dirty();
    assert!(!dirty);
}

#[test]
fn cmd_adhoc_start_and_integrate() {
    let mut db = Database::new();
    let result = db.adhoc_start("adhoc1", "feature/adhoc-test");
    assert!(result.is_ok());
    assert!(db.features["adhoc1"].adhoc);
    assert_eq!(db.features["adhoc1"].branch_name, "feature/adhoc-test");
    db.add_group_simple("phase1", "P1");
    let result = db.adhoc_integrate("adhoc1", "phase1");
    assert!(result.is_ok());
    assert!(!db.features["adhoc1"].adhoc);
    assert!(db.groups["phase1"]
        .children
        .contains(&GroupChild::Feature("adhoc1".to_string())));
}

#[test]
fn cmd_adhoc_integrate_rejects_non_adhoc() {
    let mut db = Database::new();
    let f = make_feature("feat1");
    db.add_feature(f);
    db.add_group_simple("phase1", "P1");
    let result = db.adhoc_integrate("feat1", "phase1");
    assert!(result.is_err());
}

#[test]
fn cmd_adhoc_start_rejects_duplicate() {
    let mut db = Database::new();
    db.adhoc_start("feat1", "feature/test").unwrap();
    let result = db.adhoc_start("feat1", "feature/test");
    assert!(result.is_err());
}

#[test]
fn free_text_args_accept_values_beginning_with_a_dash() {
    let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|c| c.command);

    match parse(&[
        "forgectl",
        "set-criteria",
        "f",
        "--criterion",
        "--push mirrors the branch",
    ]) {
        Ok(Commands::SetCriteria { criteria, .. }) => {
            assert_eq!(criteria, vec!["--push mirrors the branch".to_string()])
        }
        other => panic!(
            "set-criteria rejected a dash-leading criterion: {:?}",
            other.map(|c| command_name(&c))
        ),
    }

    match parse(&[
        "forgectl",
        "set-test-plan",
        "f",
        "--step",
        "-v output is checked",
    ]) {
        Ok(Commands::SetTestPlan { steps, .. }) => {
            assert_eq!(steps, vec!["-v output is checked".to_string()])
        }
        other => panic!(
            "set-test-plan rejected a dash-leading step: {:?}",
            other.map(|c| command_name(&c))
        ),
    }

    match parse(&[
        "forgectl",
        "set-handoff",
        "f",
        "--dry-run prints and mutates nothing",
    ]) {
        Ok(Commands::SetHandoff { handoff, .. }) => {
            assert_eq!(handoff, "--dry-run prints and mutates nothing")
        }
        other => panic!(
            "set-handoff rejected a dash-leading handoff: {:?}",
            other.map(|c| command_name(&c))
        ),
    }

    match parse(&["forgectl", "set-problem", "f", "--force is never used here"]) {
        Ok(Commands::SetProblem { problem, .. }) => {
            assert_eq!(problem, "--force is never used here")
        }
        other => panic!(
            "set-problem rejected a dash-leading problem: {:?}",
            other.map(|c| command_name(&c))
        ),
    }

    match parse(&[
        "forgectl",
        "add-feature",
        "f",
        "--push is unsupported today",
        "feature/f",
    ]) {
        Ok(Commands::AddFeature { problem, .. }) => {
            assert_eq!(problem, "--push is unsupported today")
        }
        other => panic!(
            "add-feature rejected a dash-leading problem: {:?}",
            other.map(|c| command_name(&c))
        ),
    }

    match parse(&[
        "forgectl",
        "add-group",
        "g",
        "--name",
        "-- the group",
        "--goal",
        "--all children",
    ]) {
        Ok(Commands::AddGroup { name, goal, .. }) => {
            assert_eq!(name, "-- the group");
            assert_eq!(goal, "--all children");
        }
        other => panic!(
            "add-group rejected dash-leading text: {:?}",
            other.map(|c| command_name(&c))
        ),
    }
}

#[test]
fn hyphen_values_do_not_swallow_following_options() {
    let cli = Cli::try_parse_from([
        "forgectl",
        "--db",
        "/tmp/x.db",
        "set-criteria",
        "f",
        "--criterion",
        "--push mirrors it",
        "--criterion",
        "plain one",
    ])
    .expect("parse");
    assert_eq!(cli.db, Some(std::path::PathBuf::from("/tmp/x.db")));
    match cli.command {
        Commands::SetCriteria { id, criteria } => {
            assert_eq!(id, "f");
            assert_eq!(
                criteria,
                vec!["--push mirrors it".to_string(), "plain one".to_string()]
            );
        }
        other => panic!("wrong command: {}", command_name(&other)),
    }
}

#[test]
fn command_name_matches_the_clap_spelling() {
    assert_eq!(command_name(&Commands::ShowReady), "show-ready");
    assert_eq!(
        command_name(&Commands::AddDependency {
            feature: "a".into(),
            depends_on: "b".into()
        }),
        "add-dependency"
    );
    assert_eq!(
        command_name(&Commands::SetGroupScoutFeature {
            group_id: "g".into(),
            feature_id: None
        }),
        "set-group-scout-feature"
    );
}

// --- `forgectl-external-plan-dependency` ---

fn add_external(db: &mut Database, feature: &str, on: &str) -> CommandOutcome {
    execute_command(
        db,
        Commands::AddExternalDependency {
            feature: feature.to_string(),
            on: on.to_string(),
        },
        None,
        0,
    )
}

fn resolve_external(db: &mut Database, feature: &str, on: &str, evidence: &str) -> CommandOutcome {
    execute_command(
        db,
        Commands::ResolveExternalDependency {
            feature: feature.to_string(),
            on: on.to_string(),
            evidence: evidence.to_string(),
        },
        None,
        0,
    )
}

/// Add, resolve and remove round trip: each step lands, exits 0, and the
/// feature's readiness follows the ref.
#[test]
fn external_dependency_add_resolve_remove_round_trip() {
    let mut db = Database::new();
    db.add_feature(make_feature("ui"));

    let added = add_external(&mut db, "ui", "web:login-page");
    assert_eq!(added.exit_code(), 0);
    assert!(added.is_dirty());
    let deps = &db.features["ui"].external_dependencies;
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0].reference, "web:login-page");
    assert_eq!(deps[0].evidence, None);
    assert!(!db.ready_features().contains(&"ui".to_string()));

    // Adding the same ref twice is a no-op, not a duplicate.
    let again = add_external(&mut db, "ui", "web:login-page");
    assert_eq!(again.exit_code(), 0);
    assert!(!again.is_dirty());
    assert_eq!(db.features["ui"].external_dependencies.len(), 1);

    let resolved = resolve_external(&mut db, "ui", "web:login-page", "web merged it at abc123");
    assert_eq!(resolved.exit_code(), 0);
    assert!(resolved.is_dirty());
    assert_eq!(
        db.features["ui"].external_dependencies[0]
            .evidence
            .as_deref(),
        Some("web merged it at abc123")
    );
    assert!(db.ready_features().contains(&"ui".to_string()));

    let removed = execute_command(
        &mut db,
        Commands::RemoveExternalDependency {
            feature: "ui".to_string(),
            on: "web:login-page".to_string(),
        },
        None,
        0,
    );
    assert_eq!(removed.exit_code(), 0);
    assert!(removed.is_dirty());
    assert!(db.features["ui"].external_dependencies.is_empty());
}

/// A ref without a colon, or with an empty part, is refused with a nonzero
/// exit and leaves the feature unchanged. So is an unknown feature.
#[test]
fn external_dependency_malformed_ref_is_refused() {
    let mut db = Database::new();
    db.add_feature(make_feature("ui"));
    for bad in ["login-page", ":login-page", "web:", ":", "", "  "] {
        let out = add_external(&mut db, "ui", bad);
        assert_eq!(out.exit_code(), EXIT_REFUSED, "{bad:?} must be refused");
        assert!(!out.is_dirty(), "{bad:?}");
    }
    assert!(db.features["ui"].external_dependencies.is_empty());
    assert_eq!(
        add_external(&mut db, "nope", "web:x").exit_code(),
        EXIT_REFUSED
    );
}

/// Empty evidence is refused, so an unresolvable dependency never passes
/// silently; resolving a ref the feature does not carry is refused too.
#[test]
fn external_dependency_resolve_with_empty_evidence_is_refused() {
    let mut db = Database::new();
    db.add_feature(make_feature("ui"));
    assert_eq!(add_external(&mut db, "ui", "web:login-page").exit_code(), 0);
    for empty in ["", "   ", "\n"] {
        let out = resolve_external(&mut db, "ui", "web:login-page", empty);
        assert_eq!(out.exit_code(), EXIT_REFUSED, "{empty:?}");
        assert!(!out.is_dirty());
    }
    assert_eq!(db.features["ui"].external_dependencies[0].evidence, None);
    assert!(!db.ready_features().contains(&"ui".to_string()));
    assert_eq!(
        resolve_external(&mut db, "ui", "web:other", "e").exit_code(),
        EXIT_REFUSED
    );
}

/// Same-plan `add-dependency` still refuses an id the plan does not hold,
/// which is why a cross-plan dependency needs its own command.
#[test]
fn external_dependency_same_plan_add_dependency_is_unchanged() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    db.add_feature(make_feature("b"));
    let out = execute_command(
        &mut db,
        Commands::AddDependency {
            feature: "a".to_string(),
            depends_on: "web:login-page".to_string(),
        },
        None,
        0,
    );
    assert_eq!(out.exit_code(), EXIT_REFUSED);
    assert!(db.features["a"].external_dependencies.is_empty());
    let out = execute_command(
        &mut db,
        Commands::AddDependency {
            feature: "a".to_string(),
            depends_on: "b".to_string(),
        },
        None,
        0,
    );
    assert_eq!(out.exit_code(), 0);
    assert_eq!(db.features["a"].dependencies, vec!["b".to_string()]);
}

/// The binary parses the commands: `--on` is the ref, `--evidence` the proof.
#[test]
fn external_dependency_commands_parse_at_the_cli() {
    let cli = Cli::try_parse_from([
        "forgectl",
        "resolve-external-dependency",
        "ui",
        "--on",
        "web:login-page",
        "--evidence",
        "abc",
    ])
    .expect("the command must parse");
    match cli.command {
        Commands::ResolveExternalDependency {
            feature,
            on,
            evidence,
        } => {
            assert_eq!(feature, "ui");
            assert_eq!(on, "web:login-page");
            assert_eq!(evidence, "abc");
        }
        other => panic!("{other:?}"),
    }
}
