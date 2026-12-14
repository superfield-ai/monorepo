    use super::*;
    use crate::model::FeatureKind;
    use crate::plan::test_support::scratch_name;

    fn make_feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            checklist: Vec::new(),
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            pending_merge: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            external_dependencies: Vec::new(),
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
            force_closes: Vec::new(),
        }
    }

    /// Lay `db` out as a plan store at `store`, so a persistence test can go
    /// on testing what it always tested: the round trip back through
    /// `Database::load`.
    ///
    /// Scaffolding, and only on the writing side — `save` renders the same
    /// projection, but it also bootstraps a git repository, diffs against the
    /// baseline and commits, none of which any of these tests is about. The
    /// reading side under test is the real thing.
    fn seed_store(db: &Database, store: &Path) {
        let files = crate::plan::schema::render(
            db,
            &crate::plan::schema::CompletedAt::default(),
            &crate::plan::Dormancy::default(),
        )
        .expect("the projection must render");
        for (relative, text) in files {
            let path = store.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        let mut baseline = crate::plan::sidecar::Baseline::default();
        crate::plan::sidecar::write(store, db, &mut baseline).expect("the sidecars must write");
    }

    fn make_group(id: &str) -> Group {
        Group {
            archived_at: None,
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: format!("goal {}", id),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            scout_feature_id: None,
            paths: Vec::new(),
        }
    }

    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.branch_behind = false;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f
    }

    // --- Status lifecycle ---

    #[test]
    fn is_done_only_for_merged_and_wontfix() {
        assert!(!FeatureStatus::Proposed.is_done());
        assert!(!FeatureStatus::Specced.is_done());
        assert!(!FeatureStatus::InProgress.is_done());
        assert!(!FeatureStatus::Coded.is_done());
        assert!(!FeatureStatus::Qa.is_done());
        assert!(FeatureStatus::Merged.is_done());
        assert!(FeatureStatus::Wontfix.is_done());
    }

    #[test]
    fn status_parse_roundtrip() {
        for s in &[
            "proposed",
            "specced",
            "wontfix",
            "in-progress",
            "coded",
            "qa",
            "merged",
        ] {
            let parsed: FeatureStatus = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn status_parse_invalid() {
        assert!("bogus".parse::<FeatureStatus>().is_err());
    }

    #[test]
    fn valid_forward_transitions() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Specced
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Specced,
            FeatureStatus::InProgress
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::InProgress,
            FeatureStatus::Coded
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Qa
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Merged
        ));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(
            FeatureStatus::Merged,
            FeatureStatus::Proposed
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Coded
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Specced
        ));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Wontfix
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Wontfix
        ));
    }

    // --- Feature dependencies ---

    #[test]
    fn feature_deps_closed_no_deps() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.feature_deps_closed("a"));
    }

    #[test]
    fn feature_deps_closed_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        let mut c = make_feature("c");
        c.dependencies = vec!["b".to_string()];
        db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b");
        b.dependencies = vec!["nonexistent".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        assert!(!db.has_cycle("a", "b"));
    }

    #[test]
    fn cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.has_cycle("a", "a"));
    }

    #[test]
    fn cycle_indirect() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.dependencies = vec!["b".to_string()];
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["c".to_string()];
        db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Group completion ---

    #[test]
    fn group_complete_empty() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_group("p1");
        p.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
        ];
        db.add_group(p);
        assert!(!db.group_complete("p1"));
    }

    #[test]
    fn group_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Wontfix;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.group_complete("nope"));
    }

    // --- Group blocking ---

    #[test]
    fn group_blocked_no_deps() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_blocked("p1").is_empty());
    }

    #[test]
    fn group_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert_eq!(db.group_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn group_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert!(db.group_blocked("p2").is_empty());
    }

    #[test]
    fn group_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p3 = make_group("p3");
        p3.depends_on = vec!["p1".to_string(), "p2".to_string()];
        db.add_group(p3);
        assert_eq!(db.group_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p1 = make_group("p1");
        p1.depends_on = vec!["p2".to_string()];
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(ready.contains(&"b".to_string()));
    }

    // --- Merge readiness ---

    #[test]
    fn merge_ready_not_found() {
        let db = Database::new();
        assert_eq!(db.check_merge_ready("nope"), vec!["feature-not-found"]);
    }

    #[test]
    fn merge_ready_clean() {
        let mut db = Database::new();
        db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.status = FeatureStatus::Merged;
        db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.mergeable = false;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"branch-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_branch_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.mergeable = false;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"no-branch"));
        assert!(!reasons.contains(&"branch-not-mergeable"));
    }

    /// Tests were collected but none ran — a real signal, and a bad one.
    #[test]
    fn merge_ready_tests_collected_but_none_executed_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 12;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    /// No counts at all means *unknown*, not failed. The CI command is an
    /// arbitrary shell command, so nothing populates the counts unless someone
    /// sets them explicitly; treating that as failure blocked every feature.
    #[test]
    fn merge_ready_absent_test_counts_do_not_block() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 0;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    /// `ci.require_test_evidence` reaches `check_merge_ready` through
    /// `Database::config`, not through a parameter every caller has to thread
    /// — this is the wiring test for that path, one layer above
    /// `dag::check_merge_ready`'s own unit tests.
    #[test]
    fn merge_ready_blocks_unknown_evidence_when_project_requires_it() {
        let mut db = Database::new();
        let mut config = crate::config::Config::default();
        config.ci_require_test_evidence = crate::config::Resolved {
            value: true,
            layer: crate::config::Layer::Project,
        };
        db.set_config(config);
        let f = make_mergeable_feature("a");
        assert_eq!(f.ci_tests_collected, 0);
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"ci-report-missing"));
    }

    /// A review is not a CI primitive: a feature with no review data of any
    /// kind carries no review reason, and a red CI still blocks it.
    #[test]
    fn merge_ready_has_no_review_reasons() {
        let mut db = Database::new();
        db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());

        db.features.get_mut("a").unwrap().ci_checks_green = false;
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.iter().any(|r| r.contains("review")));
        assert!(reasons.contains(&"checks-not-green"));
    }

    #[test]
    fn merge_ready_no_branch() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"no-branch"));
    }

    // --- Persistence ---

    #[test]
    fn persistence_roundtrip() {
        let dir = { sweep_dead_scratch_dirs_f559dd40(); std::env::temp_dir() }.join(scratch_name("forgectl-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");
        let mut db = Database::new();
        let mut f = make_feature("auth");
        // Status is no longer stored; it is folded back out of these facts on
        // every load. A pushed branch that is no longer a draft, with nothing
        // green against its head sha yet, is exactly `Coded` — so setting the
        // facts is how a test asks for a status now, and asserting the status
        // below is what checks the facts survived.
        f.draft = false;
        f.dependencies = vec!["scout".to_string()];
        f.branch_sha = Some("abc123".to_string());
        f.ci_checks_green = true;
        db.add_feature(f);
        let mut p = make_group("foundation");
        p.children = vec![GroupChild::Feature("auth".to_string())];
        p.depends_on = vec!["setup".to_string()];
        db.add_group(p);
        let mut r = make_group("0.1.0");
        r.children = vec![GroupChild::Group("foundation".to_string())];
        db.add_group(r);
        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.branch_sha, Some("abc123".to_string()));
        assert!(lf.ci_checks_green);
        assert_eq!(loaded.groups.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Executions started in the same millisecond must not share an id — a
    /// batch of features starting together did exactly that, and each insert
    /// silently overwrote the previous one.
    #[test]
    fn flow_start_gives_every_execution_a_distinct_id() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![crate::types::FlowStep {
                id: "only".to_string(),
                prompt: "go".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: None,
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
                ..Default::default()
            }],
        );
        let ids: Vec<String> = (0..25).map(|_| db.flow_start("f").unwrap()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ids collided: {:?}", ids);
        assert_eq!(db.flow_executions.len(), 25, "every execution must be kept");
    }

    #[test]
    fn declared_triggers_are_persisted_and_gate_flow_starts() {
        let mut db = Database::new();
        db.register_flow("triggered", "Triggered", None, "raw", vec![simple_step("run")]);
        db.flow_set_triggers("triggered", vec![crate::types::FlowTrigger::Push])
            .unwrap();
        assert_eq!(db.flow_get("triggered").unwrap().triggers, vec![crate::types::FlowTrigger::Push]);
        assert!(db
            .flow_start_for_observed_trigger("triggered", crate::types::FlowTrigger::Push, Some("abc"))
            .is_ok());
        assert!(db
            .flow_start_for_observed_trigger("triggered", crate::types::FlowTrigger::Push, Some("abc"))
            .unwrap_err()
            .contains("already observed"));
        assert!(db.flow_start_for_trigger("triggered", crate::types::FlowTrigger::WorkflowDispatch)
            .unwrap_err().contains("does not declare"));
    }

    /// `workctl-drives-scheduled-flows`: `flow_start` must accept a scheduled
    /// flow (a step declaring `needs:`) and set `current_step` to the first
    /// ready step, not refuse it. The execution must be able to advance
    /// through all steps in the DAG via sequential `flow_advance` calls.
    #[test]
    fn flow_start_accepts_a_scheduled_flow_and_advances_through_the_dag() {
        let mut db = Database::new();
        db.register_flow(
            "needs-flow",
            "needs-flow",
            None,
            "name: needs-flow\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "a".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
                crate::types::FlowStep {
                    id: "b".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: vec!["a".to_string()],
                    runs_on: Vec::new(),
                    ..Default::default()
                },
            ],
        );
        let exec_id = db.flow_start("needs-flow").unwrap();
        assert!(
            db.flow_executions.contains_key(&exec_id),
            "execution record must exist"
        );
        // First step is "a" (no dependencies)
        assert_eq!(
            db.flow_executions[&exec_id].state.current_step, "a",
            "first ready step must be a"
        );
        // Advance "a" → should move to "b"
        let next = db.flow_advance(&exec_id, "ok").unwrap();
        assert_eq!(next, Some("b".to_string()));
        // Advance "b" → should be done
        let next = db.flow_advance(&exec_id, "ok").unwrap();
        assert_eq!(next, None);
        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 2);
    }

    /// A diamond DAG (a,b independent, c needs both) must run all three
    /// steps through the sequential `flow_advance` path, with each step
    /// advancing to the next ready one.
    #[test]
    fn scheduled_diamond_dag_advances_through_all_steps() {
        let mut db = Database::new();
        db.register_flow(
            "diamond",
            "diamond",
            None,
            "name: diamond\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "a".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
                crate::types::FlowStep {
                    id: "b".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
                crate::types::FlowStep {
                    id: "c".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: vec!["a".to_string(), "b".to_string()],
                    runs_on: Vec::new(),
                    ..Default::default()
                },
            ],
        );
        let exec_id = db.flow_start("diamond").unwrap();
        // First ready step is "a" or "b" (sorted by ready_among)
        let first = &db.flow_executions[&exec_id].state.current_step;
        assert!(
            first == "a" || first == "b",
            "first ready step must be a or b, got: {first}"
        );
        let mut ran = vec![first.clone()];
        while let Some(next) = db.flow_advance(&exec_id, "ok").unwrap() {
            ran.push(next);
        }
        assert!(
            ran.contains(&"a".to_string())
                && ran.contains(&"b".to_string())
                && ran.contains(&"c".to_string()),
            "all three steps must have run: {ran:?}"
        );
        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 3);
    }

    #[test]
    fn persistence_roundtrip_after_json_flow_step() {
        let dir = { sweep_dead_scratch_dirs_f559dd40(); std::env::temp_dir() }.join(scratch_name("forgectl-test-json-flow"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow(
            "triage",
            "triage",
            None,
            "name: triage\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "classify".to_string(),
                    prompt: "Classify.".to_string(),
                    expect: crate::types::FlowExpect::Json,
                    branches: vec![crate::types::FlowBranch {
                        condition: ".novel == true".to_string(),
                        goto: "research".to_string(),
                    }],
                    default: None,
                    output: Some("verdict".to_string()),
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
                crate::types::FlowStep {
                    id: "research".to_string(),
                    prompt: "Research.".to_string(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
            ],
        );
        let exec_id = db.flow_start("triage").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("research".to_string()));

        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        let exec = &loaded.flow_executions[&exec_id];
        assert_eq!(exec.state.current_step, "research");
        assert_eq!(exec.state.executed.len(), 1);
        assert!(exec.state.executed[0]
            .parsed
            .as_ref()
            .unwrap()
            .contains("novel"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A two-step flow whose first step branches on `condition`, with a
    /// `default:` to fall through to. Routing, not the predicate, is what a
    /// flow author actually observes, so the truth table below asserts on the
    /// step `flow_advance` picks rather than on a bool.
    fn branching_flow(condition: &str) -> Vec<crate::types::FlowStep> {
        vec![
            crate::types::FlowStep {
                id: "classify".to_string(),
                prompt: "Classify.".to_string(),
                expect: crate::types::FlowExpect::Json,
                branches: vec![crate::types::FlowBranch {
                    condition: condition.to_string(),
                    goto: "matched".to_string(),
                }],
                default: Some("fell-through".to_string()),
                output: None,
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
                ..Default::default()
            },
            simple_step("matched"),
            simple_step("fell-through"),
        ]
    }

    /// The same truth table `conditions.rs` checks against the bare predicate,
    /// replayed through the path a real flow takes: `flow_advance` reading the
    /// step's branches out of a registered flow and moving the execution.
    ///
    /// Testing the predicate alone is what let the precedence bug live — the
    /// evaluator that `flow_advance` reaches was the one with no tests at all,
    /// while a second copy in `forge-flow` had some. This is the assertion
    /// that the fix landed where the routing happens.
    #[test]
    fn the_condition_truth_table_routes_the_same_way_through_flow_advance() {
        for (condition, response, expected) in crate::CONDITION_TRUTH_TABLE {
            let mut db = Database::new();
            db.register_flow("t", "T", None, "raw", branching_flow(condition));
            let exec_id = db.flow_start("t").unwrap();
            let next = db.flow_advance(&exec_id, response).unwrap_or_else(|e| {
                panic!("condition {:?} against {}: {}", condition, response, e)
            });
            let want = if *expected { "matched" } else { "fell-through" };
            assert_eq!(
                next.as_deref(),
                Some(want),
                "condition {:?} against {}",
                condition,
                response
            );
            assert_eq!(db.flow_executions[&exec_id].state.current_step, want);
        }
    }

    /// `docs/architecture.md`'s own flow YAML, end to end and across a save:
    /// a classifier says the request is novel and names no existing feature,
    /// and the flow has to reach `deep-research`. Before the precedence fix it
    /// reached `quick-triage` instead — the branch condition was read as one
    /// equality against the literal string `true && .existing_feature == null`,
    /// so it never matched and the `default:` always won.
    #[test]
    fn the_documented_compound_branch_reaches_the_step_it_names() {
        let dir = { sweep_dead_scratch_dirs_f559dd40(); std::env::temp_dir() }.join(scratch_name("forgectl-test-compound-branch"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow(
            "feature-intake",
            "feature-intake",
            None,
            "raw",
            vec![
                crate::types::FlowStep {
                    id: "classify".to_string(),
                    prompt: "Classify.".to_string(),
                    expect: crate::types::FlowExpect::Json,
                    branches: vec![crate::types::FlowBranch {
                        condition: ".novel == true && .existing_feature == null".to_string(),
                        goto: "deep-research".to_string(),
                    }],
                    default: Some("quick-triage".to_string()),
                    output: Some("classification".to_string()),
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                    ..Default::default()
                },
                simple_step("deep-research"),
                simple_step("quick-triage"),
            ],
        );

        let exec_id = db.flow_start("feature-intake").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"novel": true, "existing_feature": null}"#)
            .unwrap();
        assert_eq!(next, Some("deep-research".to_string()));

        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        assert_eq!(
            loaded.flow_executions[&exec_id].state.current_step,
            "deep-research"
        );

        // The other half of the branch: a classifier that does name an
        // existing feature must still fall through to the default, which is
        // the case the broken parse got right for the wrong reason.
        let exec_id = db.flow_start("feature-intake").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"novel": true, "existing_feature": "auth"}"#)
            .unwrap();
        assert_eq!(next, Some("quick-triage".to_string()));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A condition carrying non-ASCII text used to panic rather than answer:
    /// the splitter walked `chars()` and then sliced the `&str` at the scalar
    /// index, which is a byte offset. A flow branching on a human-written
    /// string is the ordinary case for that, and a panic here takes down the
    /// whole `flow advance`, not just the branch.
    #[test]
    fn a_non_ascii_condition_advances_instead_of_panicking() {
        let mut db = Database::new();
        db.register_flow(
            "u",
            "U",
            None,
            "raw",
            branching_flow(".naïve == café && .emoji == 🚀"),
        );
        let exec_id = db.flow_start("u").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"naïve": "café", "emoji": "🚀"}"#)
            .unwrap();
        assert_eq!(next, Some("matched".to_string()));
    }

    /// The whole point of persisting a truncated response instead of the
    /// full one: this repeats without the DB (and every future save of it)
    /// growing per step, since the untruncated value already went where it's
    /// actually needed (`exec.state.variables`) before this ever runs.
    #[test]
    fn flow_advance_truncates_the_persisted_response_but_not_the_captured_variable() {
        let mut db = Database::new();
        db.register_flow(
            "long",
            "Long",
            None,
            "raw",
            vec![crate::types::FlowStep {
                id: "a".to_string(),
                prompt: "Go.".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: Some("captured".to_string()),
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
                ..Default::default()
            }],
        );
        let exec_id = db.flow_start("long").unwrap();
        let huge = "x".repeat(MAX_PERSISTED_STEP_RESPONSE_CHARS * 3);
        db.flow_advance(&exec_id, &huge).unwrap();

        let exec = &db.flow_executions[&exec_id];
        let stored = &exec.state.executed[0].response;
        assert!(
            stored.chars().count() <= MAX_PERSISTED_STEP_RESPONSE_CHARS + 3,
            "stored response should be capped, got {} chars",
            stored.chars().count()
        );
        assert!(stored.ends_with("..."), "got: {}", stored);

        // The value actually used for prompt interpolation is untouched by
        // the cap above — this is the part that would silently corrupt a
        // running flow if truncation ever leaked into it.
        assert_eq!(
            exec.state
                .variables
                .get("captured")
                .map(|s| s.chars().count()),
            Some(huge.chars().count())
        );
    }

    // --- Flow versioning, feedback, and budget ---

    /// A step written with an `if:`, so the skip tests read as flows rather
    /// than as struct literals.
    fn guarded_step(id: &str, cond: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            if_condition: Some(cond.to_string()),
            ..simple_step(id)
        }
    }

    fn json_step(id: &str, default: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            expect: crate::types::FlowExpect::Json,
            default: Some(default.to_string()),
            ..simple_step(id)
        }
    }

    /// The outcome a prompt step yields is the object its branches always saw,
    /// unchanged: `expect: json` routes on the parsed reply itself. Asserted on
    /// the record rather than on the routing, because the routing is already
    /// covered by the truth table above and what is new here is that a
    /// *conclusion* is written beside it.
    #[test]
    fn a_prompt_step_records_a_completed_successful_outcome() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![json_step("classify", "second"), simple_step("second")],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(
                &exec_id,
                r#"{"novel": true}"#,
                Some("node-a"),
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(next, Some("second".to_string()));

        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].status, crate::types::StepStatus::Completed);
        assert_eq!(
            executed[0].conclusion,
            crate::types::StepConclusion::Success
        );
        assert_eq!(executed[0].finished_at, Some(1_700_000_000));
        assert_eq!(executed[0].node.as_deref(), Some("node-a"));
        // Nothing observed the first step of an execution starting, and
        // recording a zero there would be a claim about the epoch.
        assert_eq!(executed[0].started_at, None);
    }

    /// The second step's start is the first step's finish, which is what makes
    /// a duration derivable from the record without a clock in the engine.
    #[test]
    fn a_later_step_starts_when_the_one_before_it_finished() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![json_step("first", "second"), simple_step("second")],
        );
        let exec_id = db.flow_start("f").unwrap();
        db.flow_advance_on(&exec_id, r#"{"a": 1}"#, None, 1_700_000_000)
            .unwrap();
        db.flow_advance_on(&exec_id, "done", None, 1_700_000_090)
            .unwrap();
        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed[1].started_at, Some(1_700_000_000));
        assert_eq!(executed[1].finished_at, Some(1_700_000_090));
    }

    /// `if:` false means recorded-and-not-run, which is the whole distinction:
    /// the step appears in the record as `skipped`, with no response, and the
    /// execution lands on the step after it.
    #[test]
    fn a_step_whose_if_is_false_is_skipped_and_never_runs() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                // Routes to `triage`, which is guarded on a failure that did
                // not happen — so the skip is on the path, not off it.
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
                simple_step("cleanup"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 1_700_000_000)
            .unwrap();

        assert_eq!(
            next,
            Some("cleanup".to_string()),
            "a skipped step must not become the current step"
        );
        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed.len(), 2, "the skip is recorded, not omitted");
        assert_eq!(executed[1].step_id, "triage");
        assert_eq!(
            executed[1].conclusion,
            crate::types::StepConclusion::Skipped
        );
        assert!(
            executed[1].response.is_empty(),
            "a skipped step produced no response because it never ran"
        );
    }

    /// `if: always()` is the cleanup idiom, and it must survive whatever the
    /// upstream step concluded.
    #[test]
    fn a_step_guarded_by_always_still_runs() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "cleanup"),
                guarded_step("cleanup", "always()"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 1_700_000_000)
            .unwrap();
        assert_eq!(next, Some("cleanup".to_string()));
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 1);
    }

    /// Several guarded steps in a row: each is judged against the outcome of
    /// the last step that *ran*, so a skip does not become the upstream of the
    /// step after it.
    #[test]
    fn consecutive_skips_are_all_judged_against_the_last_step_that_ran() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
                guarded_step("notify", ".novel == false"),
                simple_step("cleanup"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 0)
            .unwrap();
        assert_eq!(next, Some("cleanup".to_string()));
        let skipped: Vec<&str> = db.flow_executions[&exec_id]
            .state
            .executed
            .iter()
            .filter(|e| e.conclusion == crate::types::StepConclusion::Skipped)
            .map(|e| e.step_id.as_str())
            .collect();
        assert_eq!(skipped, vec!["triage", "notify"]);
    }

    /// Every step skipping to the end finishes the execution rather than
    /// leaving it pointing at a step that will never run.
    #[test]
    fn skipping_past_the_last_step_ends_the_execution() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, None);
        assert!(db.flow_executions[&exec_id].state.done);
    }

    /// The condition functions read the conclusion, so they route a failing
    /// outcome differently from a successful one. Asserted through the branch
    /// picker, which is what a flow's behaviour is made of.
    #[test]
    fn always_and_failure_route_on_the_conclusion() {
        use crate::types::{StepConclusion, StepOutcome};
        let branches = vec![
            crate::types::FlowBranch {
                condition: "failure()".to_string(),
                goto: "triage".to_string(),
            },
            crate::types::FlowBranch {
                condition: "always()".to_string(),
                goto: "cleanup".to_string(),
            },
        ];
        let failed = StepOutcome {
            value: serde_json::json!({"exit_code": 1}),
            conclusion: StepConclusion::Failure,
        };
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&failed, &branches),
            Some("triage".to_string())
        );
        let ok = StepOutcome::success(serde_json::json!({"exit_code": 0}));
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&ok, &branches),
            Some("cleanup".to_string()),
            "success() upstream must fall past the failure() branch to always()"
        );
        let halted = StepOutcome {
            value: serde_json::json!({}),
            conclusion: StepConclusion::Halted {
                reason: crate::types::HaltReason::BudgetExhausted,
            },
        };
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&halted, &branches),
            Some("triage".to_string()),
            "halted is a failure for routing, and still names its reason in the record"
        );
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_f559dd40() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// --- `flow_advance_on` and `reduce` give the same record -------------------

/// Drive `steps` two ways with the same replies: through the ledger's
/// `flow_advance_on`, and through a direct `reduce` call fed the same events.
/// The stored `FlowState` must be identical after every reply.
fn assert_ledger_and_reduce_agree(steps: Vec<crate::types::FlowStep>, replies: &[&str]) {
    use forge_flow_model::reduce::{reduce, Event, ExecState, Verdict};

    let mut db = Database::new();
    db.register_flow("parity", "parity", None, "name: parity\nsteps: []", steps);
    let flow = flow_of(db.flows.get("parity").unwrap());
    let exec_id = db.flow_start("parity").unwrap();

    let (mut direct, _) = reduce(
        &flow,
        ExecState::new(),
        Event::Started {
            exec_id: exec_id.clone(),
            budget: None,
            strategies: Default::default(),
            now: 0,
        },
    );
    assert_eq!(direct.flow, db.flow_executions[&exec_id].state, "after start");

    for (n, reply) in replies.iter().enumerate() {
        if db.flow_executions[&exec_id].state.done {
            break;
        }
        let current = db.flow_executions[&exec_id].state.current_step.clone();
        let now = 100 + n as u64;
        let key = direct
            .in_flight
            .iter()
            .find(|k| k.step_id == current)
            .unwrap_or_else(|| panic!("{current} is not in flight in the direct run"))
            .clone();
        direct = reduce(
            &flow,
            direct,
            Event::StepFinished {
                key,
                verdict: Verdict::Finished,
                reply: reply.to_string(),
                spend: Default::default(),
                node: Some("n1".to_string()),
                now,
            },
        )
        .0;
        let next = db
            .flow_advance_on(&exec_id, reply, Some("n1"), now)
            .unwrap();
        let stored = &db.flow_executions[&exec_id].state;
        assert_eq!(&direct.flow, stored, "after reply {n}");
        assert_eq!(next.is_none(), stored.done);
    }
    assert!(db.flow_executions[&exec_id].state.done, "the script ends the flow");
}

fn parity_step(id: &str) -> crate::types::FlowStep {
    crate::types::FlowStep {
        id: id.to_string(),
        prompt: format!("do {id}"),
        ..Default::default()
    }
}

#[test]
fn the_ledger_and_a_direct_reduce_agree_on_a_routed_flow() {
    let mut a = parity_step("a");
    a.expect = crate::types::FlowExpect::Json;
    a.branches = vec![crate::types::FlowBranch {
        condition: ".ok == true".to_string(),
        goto: "c".to_string(),
    }];
    a.default = Some("b".to_string());
    let mut b = parity_step("b");
    b.default = Some("a".to_string());
    b.max_visits = Some(2);
    // a falls through to b by `default`, b loops to a, a takes its branch to c.
    assert_ledger_and_reduce_agree(
        vec![a, b, parity_step("c")],
        &[r#"{"ok": false}"#, "x", r#"{"ok": true}"#, "done"],
    );
}

#[test]
fn the_ledger_and_a_direct_reduce_agree_on_a_scheduled_flow() {
    let mut d = parity_step("d");
    d.needs = vec!["b".to_string(), "c".to_string()];
    let mut b = parity_step("b");
    b.needs = vec!["a".to_string()];
    let mut c = parity_step("c");
    c.needs = vec!["a".to_string()];
    assert_ledger_and_reduce_agree(vec![d, c, b, parity_step("a")], &["1", "2", "3", "4"]);
}

#[test]
fn the_ledger_and_a_direct_reduce_agree_on_a_skipped_step() {
    let mut b = parity_step("b");
    b.needs = vec!["a".to_string()];
    b.if_condition = Some("failure()".to_string());
    let mut c = parity_step("c");
    c.needs = vec!["a".to_string()];
    assert_ledger_and_reduce_agree(vec![parity_step("a"), b, c], &["ok", "ok"]);

    // The routed form: a false `if:` is recorded and passed over.
    let mut skipped = parity_step("skipped");
    skipped.if_condition = Some("failure()".to_string());
    assert_ledger_and_reduce_agree(
        vec![parity_step("first"), skipped, parity_step("last")],
        &["ok", "ok"],
    );
}

#[test]
fn a_run_step_reply_concludes_the_same_way_in_the_ledger_and_in_reduce() {
    let mut run = parity_step("gates");
    run.run = vec!["cargo test".to_string()];
    run.expect = crate::types::FlowExpect::Json;
    assert_ledger_and_reduce_agree(vec![run], &[r#"{"success": false}"#]);
}

/// A contested bound member refuses the whole save, again on a retry. With
/// only an unbound entity contested the rest is saved and the set is spent.
#[test]
fn a_contested_bound_member_refuses_the_whole_save() {
    let store = std::env::temp_dir().join(scratch_name("forgectl-bound-save"));
    let _ = std::fs::remove_dir_all(&store);
    let mut first = Database::new();
    for id in ["x", "y", "z"] {
        first.add_feature(make_feature(id));
    }
    first.save(&store).unwrap();
    let mut held = Database::load(&store).unwrap();
    let mut other = Database::load(&store).unwrap();
    other.features.get_mut("x").unwrap().agent_handoff = "theirs".to_string();
    other.save(&store).unwrap();

    held.store.borrow_mut().bound.push(
        ["x", "y"]
            .map(|id| ("features".to_string(), id.to_string()))
            .into(),
    );
    for id in ["x", "y", "z"] {
        held.features.get_mut(id).unwrap().agent_handoff = "ours".to_string();
    }
    for _ in 0..2 {
        let why = held.save(&store).unwrap_err();
        assert!(why.contains("Nothing was written"), "{why}");
        let disk = Database::load(&store).unwrap();
        assert_eq!(disk.features["x"].agent_handoff, "theirs");
        assert_eq!(disk.features["y"].agent_handoff, "do stuff");
        assert_eq!(disk.features["z"].agent_handoff, "do stuff");
    }

    // Bind only `y`: the contested `x` is now outside every bound set.
    held.store.borrow_mut().bound = vec![[("features".to_string(), "y".to_string())].into()];
    let why = held.save(&store).unwrap_err();
    assert!(why.contains("x.yaml changed on disk"), "{why}");
    let disk = Database::load(&store).unwrap();
    assert_eq!(disk.features["y"].agent_handoff, "ours");
    assert_eq!(disk.features["z"].agent_handoff, "ours");
    assert!(held.store.borrow().bound.is_empty());
    let _ = std::fs::remove_dir_all(&store);
}
