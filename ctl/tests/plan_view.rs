use crate::support;
use support::lib_helpers::*;

#[test]

fn show_plan_covers_every_group_and_feature() {
    let db = plan_fixture();

    let roots = ordered_root_groups(&db).unwrap();

    assert_eq!(roots, vec!["g1".to_string()]);

    let listed: Vec<String> = db.groups["g1"]
        .children
        .iter()
        .filter_map(|c| match c {
            GroupChild::Feature(f) => Some(f.clone()),

            GroupChild::Group(_) => None,
        })
        .collect();

    assert_eq!(listed, vec!["base".to_string(), "dependent".to_string()]);
}

#[test]

fn ready_list_is_the_forges_ordering_not_a_local_one() {
    let db = plan_fixture();

    let ordered = db.ready_ordered(None, 0);

    assert_eq!(
        ordered.first().cloned(),
        db.select_next(None, 0),
        "the list an agent picks from must lead with what select-next returns"
    );
}

#[test]

fn show_plan_is_ungated_and_read_only() {
    let cmd = Commands::ShowPlan { json: false };

    assert_eq!(required_capability(&cmd), None);

    assert!(check_capability(&cmd, &[], None).is_ok());
}

#[test]

fn ordered_root_groups_reports_a_cycle_rather_than_hanging() {
    let mut db = Database::new();

    let mut a = make_group("a");

    a.depends_on = vec!["b".to_string()];

    let mut b = make_group("b");

    b.depends_on = vec!["a".to_string()];

    db.add_group(a);

    db.add_group(b);

    assert!(ordered_root_groups(&db).is_err());
}

#[test]

fn tree_report_exit_codes_match_the_documented_contract() {
    let base = TreeReport {
        trunk: "main".to_string(),

        branch: Some("main".to_string()),

        dirty: Vec::new(),

        not_applicable: None,
    };

    assert_eq!(base.exit_code(), 0, "clean");

    assert_eq!(base.state(), "clean");

    let dirty = TreeReport {
        dirty: vec![("src/lib.rs".to_string(), vec!["tree-status".to_string()])],

        ..base.clone()
    };

    assert_eq!(dirty.exit_code(), 1, "dirty");

    assert_eq!(dirty.state(), "dirty");

    for reason in [
        NotApplicable::NotARepo,
        NotApplicable::NoDatabase,
        NotApplicable::LinkedWorktree,
        NotApplicable::OffTrunk,
    ] {
        let na = TreeReport {
            not_applicable: Some(reason.clone()),

            ..base.clone()
        };

        assert_eq!(na.exit_code(), 128, "{:?}", reason);

        assert_eq!(na.state(), "not-applicable");
    }
}

#[test]

fn not_applicable_outranks_dirty_paths() {
    let r = TreeReport {
        trunk: "main".to_string(),

        branch: None,

        dirty: vec![("x".to_string(), vec![])],

        not_applicable: Some(NotApplicable::NotARepo),
    };

    assert_eq!(r.exit_code(), 128);
}

#[test]

fn not_applicable_tokens_are_stable() {
    assert_eq!(NotApplicable::NotARepo.token(), "not-a-repo");

    assert_eq!(NotApplicable::NoDatabase.token(), "no-database");

    assert_eq!(NotApplicable::LinkedWorktree.token(), "linked-worktree");

    assert_eq!(NotApplicable::OffTrunk.token(), "off-trunk");

    for r in [
        NotApplicable::NotARepo,
        NotApplicable::NoDatabase,
        NotApplicable::LinkedWorktree,
        NotApplicable::OffTrunk,
    ] {
        assert!(!r.explain().is_empty(), "{:?} has no explanation", r);
    }
}

#[test]

fn tree_status_is_ungated_and_read_only() {
    for cmd in [
        Commands::TreeStatus {
            porcelain: false,

            json: false,
        },
        Commands::TreeStatus {
            porcelain: true,

            json: false,
        },
    ] {
        assert_eq!(required_capability(&cmd), None);

        assert!(check_capability(&cmd, &[], None).is_ok());
    }
}

#[test]

fn porcelain_and_json_conflict() {
    use clap::Parser;

    let err = Cli::try_parse_from(["forgectl", "tree-status", "--porcelain", "--json"]);

    assert!(err.is_err(), "clap accepted both flags");
}

#[test]

fn tree_status_flags_parse_individually() {
    use clap::Parser;

    for args in [
        vec!["forgectl", "tree-status"],
        vec!["forgectl", "tree-status", "--porcelain"],
        vec!["forgectl", "tree-status", "--json"],
    ] {
        assert!(Cli::try_parse_from(&args).is_ok(), "{:?} rejected", args);
    }
}

#[test]

fn an_ungrouped_features_plan_line_carries_its_claim() {
    let mut db = Database::new();

    let mut f = make_feature("loose");

    f.claimed_by = Some("agent-1".to_string());

    f.claimed_at = Some(1_000);

    db.add_feature(f);

    assert_eq!(
        ungrouped_features(&db),
        vec!["loose"],
        "a feature no group contains is what this section is for"
    );

    let line = plan_feature_line(&db, "loose", &db.features["loose"], true, 1_000 + 600);

    assert!(
        line.contains("claimed by agent-1"),
        "an ungrouped feature's holder is invisible in the plan view: {}",
        line
    );
}

#[test]

fn ungrouped_features_excludes_what_a_group_contains() {
    let mut db = Database::new();

    db.add_feature(make_feature("inside"));

    db.add_feature(make_feature("loose"));

    let mut g = make_group("g1");

    g.children.push(GroupChild::Feature("inside".to_string()));

    db.add_group(g);

    assert_eq!(ungrouped_features(&db), vec!["loose"]);
}
