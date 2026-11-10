    /// A text step is routable at all now: its outcome is `{text}`, so a
    /// branch can read `.text`, where before only `default` could move it.
    #[test]
    fn a_text_steps_outcome_is_the_text_object() {
        use crate::types::StepOutcome;
        let outcome = StepOutcome::text("all clear");
        assert!(crate::conditions::evaluate_condition_on_outcome(
            ".text == all clear",
            &outcome
        ));
        assert!(crate::conditions::evaluate_condition_on_outcome(
            "success()",
            &outcome
        ));
    }

    /// A run step's conclusion is its exit status, and a prompt step's is not.
    ///
    /// Both executions below record the identical reply `{"success": false}`.
    /// The prompt step concludes `Success` — a reply arrived, which is all a
    /// prompt step's conclusion has ever meant — and the run step concludes
    /// `Failure`, because for a deterministic step the object *is* the verdict.
    /// Recording the same string against both is the point: if the kind were
    /// not consulted, the two conclusions could not differ.
    #[test]
    fn a_run_step_concludes_on_its_exit_status_and_a_prompt_step_does_not() {
        fn conclusion_of(step: crate::types::FlowStep) -> crate::types::StepConclusion {
            let mut db = Database::new();
            db.register_flow("f", "F", None, "name: F\nsteps: []", vec![step]);
            let exec_id = db.flow_start("f").unwrap();
            db.flow_advance(&exec_id, r#"{"success": false}"#).unwrap();
            db.flow_executions[&exec_id].state.executed[0]
                .conclusion
                .clone()
        }

        let mut run = simple_step("gates");
        run.run = vec!["cargo test".to_string()];
        run.expect = crate::types::FlowExpect::Json;
        assert_eq!(run.kind(), crate::types::StepKind::Run);
        assert_eq!(
            conclusion_of(run),
            crate::types::StepConclusion::Failure,
            "a run step that reported success=false failed"
        );

        let mut prompt = simple_step("ask");
        prompt.expect = crate::types::FlowExpect::Json;
        assert_eq!(prompt.kind(), crate::types::StepKind::Prompt);
        assert_eq!(
            conclusion_of(prompt),
            crate::types::StepConclusion::Success,
            "a prompt step concludes on having answered, not on what it said"
        );
    }

    fn simple_step(id: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            id: id.to_string(),
            prompt: format!("step {}", id),
            expect: crate::types::FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn flow_register_creates_version_one_live() {
        let mut db = Database::new();
        let v = db.register_flow("f", "F", None, "name: F\nsteps: []", vec![simple_step("a")]);
        assert_eq!(v, 1);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.versions.len(), 1);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.raw_yaml, "name: F\nsteps: []");
    }

    #[test]
    fn flow_register_again_supersedes_previous_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_apply_version_pending_does_not_change_live_fields() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let pending = db
            .flow_apply_version(
                "f",
                "F",
                "v2-draft",
                vec![simple_step("b")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap();
        assert_eq!(pending, 2);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1, "a pending draft must not become live");
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(
            db.flow_current_prompt(&exec_id).unwrap(),
            "step a",
            "flow_start/current_prompt must still serve the live version, not the draft"
        );
    }

    #[test]
    fn flow_apply_version_pending_for_unknown_flow_is_rejected() {
        let mut db = Database::new();
        let err = db
            .flow_apply_version(
                "ghost",
                "F",
                "v1",
                vec![simple_step("a")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_promote_moves_pending_to_live_and_supersedes_old_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        db.flow_promote("f", 2).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2-draft");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_promote_rejects_non_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let err = db.flow_promote("f", 1).unwrap_err();
        assert!(err.contains("not pending"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_reactivates_a_superseded_version() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        db.flow_rollback("f", 1).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(db.flow_current_prompt(&exec_id).unwrap(), "step a");
    }

    #[test]
    fn flow_rollback_rejects_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        let err = db.flow_rollback("f", 2).unwrap_err();
        assert!(err.contains("approve"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_to_live_is_a_noop() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let msg = db.flow_rollback("f", 1).unwrap();
        assert!(msg.contains("already live"), "got: {}", msg);
    }

    #[test]
    fn flow_record_feedback_round_trips_through_persistence() {
        let dir = { sweep_dead_scratch_dirs_ba158a38(); std::env::temp_dir() }.join(scratch_name("forgectl-test-feedback-roundtrip"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(
            &exec_id,
            FeedbackOutcome::Success,
            "worked great",
            Some("lucas"),
        )
        .unwrap();
        seed_store(&db, &store);

        let loaded = Database::load(&store).unwrap();
        let fb = loaded.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Success);
        assert_eq!(fb.note, "worked great");
        assert_eq!(fb.recorded_by.as_deref(), Some("lucas"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flow_record_feedback_overwrites_prior_feedback() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Success, "first", None)
            .unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "actually no", None)
            .unwrap();
        let fb = db.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Failure);
        assert_eq!(fb.note, "actually no");
    }

    #[test]
    fn flow_record_feedback_unknown_execution_errors() {
        let mut db = Database::new();
        let err = db
            .flow_record_feedback("ghost", FeedbackOutcome::Success, "", None)
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_record_feedback_does_not_require_done() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "F",
            None,
            "v1",
            vec![simple_step("a"), simple_step("b")],
        );
        let exec_id = db.flow_start("f").unwrap();
        assert!(!db.flow_executions[&exec_id].state.done);
        assert!(db
            .flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "stalled", None)
            .is_ok());
    }

    #[test]
    fn flow_feedback_for_filters_and_sorts_ascending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("g", "G", None, "v1", vec![simple_step("a")]);
        let e1 = db.flow_start("f").unwrap();
        let e2 = db.flow_start("f").unwrap();
        let e3 = db.flow_start("g").unwrap();
        // Recorded out of order; flow_feedback_for must sort by recorded_at.
        db.flow_executions.get_mut(&e2).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "second".into(),
            recorded_at: 200,
            recorded_by: None,
        });
        db.flow_executions.get_mut(&e1).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "first".into(),
            recorded_at: 100,
            recorded_by: None,
        });
        db.flow_record_feedback(&e3, FeedbackOutcome::Success, "other flow", None)
            .unwrap();

        let fb = db.flow_feedback_for("f");
        assert_eq!(fb.len(), 2);
        assert_eq!(fb[0].1.feedback.as_ref().unwrap().note, "first");
        assert_eq!(fb[1].1.feedback.as_ref().unwrap().note, "second");
    }

    #[test]
    fn flow_check_budget_rejects_once_spend_exceeds_max() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db
            .flow_start_with_options(
                "f",
                StartOptions {
                    budget: Some(Budget {
                        max_tokens: Some(100),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(db.flow_check_budget(&exec_id).is_ok());
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 100,
                usd: 0.0,
            },
        );
        let err = db.flow_check_budget(&exec_id).unwrap_err();
        assert!(err.contains("budget exhausted"), "got: {}", err);
    }

    #[test]
    fn flow_record_spend_accumulates() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 10,
                usd: 0.5,
            },
        );
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 5,
                usd: 0.25,
            },
        );
        let exec = &db.flow_executions[&exec_id];
        assert_eq!(exec.spend.tokens, 15);
        assert_eq!(exec.spend.usd, 0.75);
    }

    #[test]
    fn flow_advance_rejects_a_halted_execution() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_set_halted(&exec_id, HaltReason::BudgetExhausted);
        let err = db.flow_advance(&exec_id, "reply").unwrap_err();
        assert!(err.contains("halted"), "got: {}", err);
    }

    #[test]
    fn referenced_flow_ids_does_not_prefix_match_a_shorter_id() {
        let mut db = Database::new();
        db.register_flow("review", "Review", None, "v1", vec![simple_step("a")]);
        db.register_flow("review-v2", "Review v2", None, "v1", vec![simple_step("a")]);

        // Only "review-v2" appears in the prompt; "review" must not be
        // detected too just because "@skill:review" is a substring of
        // "@skill:review-v2".
        let ids = db.referenced_flow_ids("use @skill:review-v2 here");
        assert_eq!(ids, vec!["review-v2".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use @skill:review here");
        assert_eq!(ids, vec!["review".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use both: @skill:review and @skill:review-v2");
        assert_eq!(ids.len(), 2, "got: {:?}", ids);
        assert!(ids.contains(&"review".to_string()));
        assert!(ids.contains(&"review-v2".to_string()));
    }

    #[test]
    fn persistence_roundtrip_with_a_pending_draft_alongside_a_live_version() {
        let dir = { sweep_dead_scratch_dirs_ba158a38(); std::env::temp_dir() }.join(scratch_name("forgectl-test-draft-roundtrip"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Rewrite {
                    vendor_id: "claude".into(),
                },
                note: Some("try this".into()),
            },
        )
        .unwrap();
        seed_store(&db, &store);

        let loaded = Database::load(&store).unwrap();
        let flow = loaded.flow_get("f").unwrap();
        assert_eq!(flow.versions.len(), 2);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.versions[1].status, VersionStatus::Pending);
        assert_eq!(flow.live_version, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Default branch ---

    #[test]
    fn default_branch_falls_back_to_main_when_unset() {
        let db = Database::new();
        assert_eq!(db.default_branch, "");
        assert_eq!(db.effective_default_branch(), "main");
    }

    #[test]
    fn default_branch_override_takes_effect() {
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        assert_eq!(db.effective_default_branch(), "trunk");
    }

    #[test]
    fn default_branch_override_survives_persistence() {
        let dir = { sweep_dead_scratch_dirs_ba158a38(); std::env::temp_dir() }.join(scratch_name("forgectl-default-branch-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        seed_store(&db, &store);
        // `load_with_config` rather than `load`, and with the empty
        // configuration: what survives the round trip is the question here, and
        // a plain `load` would answer it with forgectl's own `.forgectl.yaml`,
        // which the test binary is standing inside of.
        let loaded = Database::load_with_config(&store, crate::config::Config::default()).unwrap();
        assert_eq!(loaded.effective_default_branch(), "trunk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A configured trunk out-votes the copy left in the plan store, which is
    /// the whole of criterion 5 seen from below: two hosts reading the same
    /// committed file get the same answer even when one of them has a stale
    /// `default_branch` sitting in its ledger.
    #[test]
    fn effective_default_branch_prefers_the_config_over_the_legacy_store_field() {
        let mut db = Database::new();
        db.default_branch = "legacy".to_string();
        db.set_config(config_with_trunk("filed"));
        assert_eq!(db.effective_default_branch(), "filed");
        assert_eq!(db.trunk_source(), crate::config::Layer::Project);
    }

    /// And the migration's other half: a store written before the split, in a
    /// repository with no project file, still answers what it always did — and
    /// says where the answer came from, so `show-default-branch` can offer the
    /// one command that moves it.
    #[test]
    fn the_legacy_store_field_still_answers_when_no_layer_does() {
        let mut db = Database::new();
        db.default_branch = "legacy".to_string();
        assert_eq!(db.effective_default_branch(), "legacy");
        assert_eq!(db.trunk_source(), crate::config::Layer::PlanStore);

        let empty = Database::new();
        assert_eq!(empty.effective_default_branch(), "main");
        assert_eq!(empty.trunk_source(), crate::config::Layer::Default);
    }

    /// The same pair for the CI command. This is what keeps the workflow
    /// crate's `run_ci` tests honest without a filesystem: whichever layer they
    /// set, `effective_ci_command` is the one thing that reads it.
    #[test]
    fn effective_ci_command_prefers_the_config_over_the_legacy_store_field() {
        let mut db = Database::new();
        db.ci_command = "make legacy".to_string();
        assert_eq!(db.effective_ci_command(), "make legacy");
        assert_eq!(db.ci_command_source(), crate::config::Layer::PlanStore);

        db.set_config(crate::config::Config {
            ci_command: crate::config::Resolved {
                value: "cargo test --workspace".to_string(),
                layer: crate::config::Layer::Project,
            },
            ..Default::default()
        });
        assert_eq!(db.effective_ci_command(), "cargo test --workspace");
        assert_eq!(db.ci_command_source(), crate::config::Layer::Project);

        assert_eq!(Database::new().effective_ci_command(), "");
        assert_eq!(
            Database::new().ci_command_source(),
            crate::config::Layer::Default
        );
    }

    /// A configuration whose only setting is the trunk, at the layer a
    /// committed `.forgectl.yaml` answers from.
    fn config_with_trunk(trunk: &str) -> crate::config::Config {
        crate::config::Config {
            trunk: crate::config::Resolved {
                value: trunk.to_string(),
                layer: crate::config::Layer::Project,
            },
            ..Default::default()
        }
    }

    #[test]
    fn persistence_load_missing_file() {
        let db = Database::load(Path::new("/tmp/nonexistent-forgectl-test.db")).unwrap();
        assert!(db.features.is_empty());
    }

    // --- Feature kind ---

    #[test]
    fn kind_parse_roundtrip() {
        // Driven off `ALL` rather than a literal list: a kind added to the
        // enum but left out of `ALL` would stop being parseable, and this
        // test would keep passing against a hand-written list that no longer
        // matched the type.
        for kind in FeatureKind::ALL {
            let parsed: FeatureKind = kind.as_str().parse().unwrap();
            assert_eq!(parsed, kind);
            assert_eq!(parsed.to_string(), kind.as_str());
        }
    }

    /// The three spellings themselves, pinned as literals once.
    ///
    /// Everything else about a kind — `Display`, `FromStr`, clap's possible
    /// values, the rejection message, the roundtrip above — now derives from
    /// `as_str`, so a renamed arm would agree with itself everywhere and stay
    /// green. These strings are not UI text: `plan::schema` writes them into
    /// `features/<id>.yaml` and parses them back out, so renaming one makes
    /// every store already on disk unreadable by the new binary. That is a
    /// deliberate migration, and this assertion is where it has to be admitted.
    #[test]
    fn kind_spellings_are_the_on_disk_format() {
        assert_eq!(FeatureKind::value_list(", "), "feature, dev-scout, chore");
    }

    /// An operator who mistypes a kind should learn what to type instead from
    /// the rejection, without having to go looking for the list.
    #[test]
    fn kind_rejection_names_every_valid_value() {
        let err = "bug".parse::<FeatureKind>().unwrap_err();
        assert!(err.contains("bug"), "{}", err);
        for kind in FeatureKind::ALL {
            assert!(err.contains(kind.as_str()), "{} omits {}", err, kind);
        }
    }

    // --- Full scenario ---

    #[test]
    fn full_scenario_waterfall_ordering() {
        let mut db = Database::new();
        let mut scout = make_feature("scout");
        scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged;
        db.add_feature(scout);
        let mut auth = make_feature("auth");
        auth.dependencies = vec!["scout".to_string()];
        db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api");
        api.dependencies = vec!["auth".to_string(), "db".to_string()];
        db.add_feature(api);
        let mut p_foundation = make_group("foundation");
        p_foundation.children = vec![GroupChild::Feature("scout".to_string())];
        db.add_group(p_foundation);
        let mut p_core = make_group("core");
        p_core.depends_on = vec!["foundation".to_string()];
        p_core.children = vec![
            GroupChild::Feature("auth".to_string()),
            GroupChild::Feature("db".to_string()),
        ];
        db.add_group(p_core);
        let mut p_api = make_group("api");
        p_api.depends_on = vec!["core".to_string()];
        p_api.children = vec![GroupChild::Feature("api".to_string())];
        db.add_group(p_api);
        assert!(db.group_complete("foundation"));
        assert!(db.group_blocked("core").is_empty());
        assert_eq!(db.group_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.group_complete("core"));
        assert!(db.group_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string());
        b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness (now just group_complete, recursively, on a group of groups) ---

    #[test]
    fn group_complete_release_ready_when_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        // No separate "release readiness" check needed: the same group_complete
        // that answers "is this phase done" recurses into "is this release done".
        assert!(db.group_complete("r1"));
    }

    #[test]
    fn group_complete_release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        assert!(!db.group_complete("r1"));
    }

    #[test]
    fn group_add_child_then_group_parents_derives_link() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        db.add_group(make_group("r1"));
        db.add_child_group("r1", "p1").unwrap();
        assert!(db.groups["r1"]
            .children
            .contains(&GroupChild::Group("p1".to_string())));
        // No stored back-pointer: the parent link is derived by scanning for it.
        assert_eq!(db.group_parents("p1"), vec!["r1".to_string()]);
        assert!(db.group_parents("r1").is_empty());
    }

    #[test]
    fn group_parents_returns_every_parent_when_shared() {
        let mut db = Database::new();
        db.add_group(make_group("child"));
        db.add_group(make_group("parent-a"));
        db.add_group(make_group("parent-b"));
        db.add_child_group("parent-a", "child").unwrap();
        db.add_child_group("parent-b", "child").unwrap();
        let mut parents = db.group_parents("child");
        parents.sort();
        assert_eq!(
            parents,
            vec!["parent-a".to_string(), "parent-b".to_string()]
        );
    }

    #[test]
    fn add_child_group_rejects_self_containment() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        assert!(db.add_child_group("a", "a").is_err());
    }

    #[test]
    fn validate_group_catches_depends_and_containment_cycles() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        let mut b = make_group("b");
        b.depends_on = vec!["a".to_string()];
        db.add_group(b);
        db.get_group_mut("a").unwrap().depends_on = vec!["b".to_string()];
        let errs = db.validate_group("a");
        assert!(
            errs.iter().any(|e| e.contains("creates a cycle")),
            "errs: {:?}",
            errs
        );
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        db.features
            .get_mut("b")
            .unwrap()
            .dependencies
            .retain(|d| d != "a");
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn parallel_safe_default_is_false() {
        assert!(!make_feature("a").parallel_safe);
    }

    // --- Select next (pure DB query) ---

    #[test]
    fn select_next_returns_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let next = db.select_next(None, 0);
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.select_next(None, 0).is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("b".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p2);
        let next = db.select_next(None, 0).unwrap();
        assert_eq!(next, "b");
    }

    /// A feature claimed by someone else within the lease window is excluded
    /// from selection; the same caller can still reclaim it; once the lease
    /// expires it becomes selectable by anyone again.
    #[test]
    fn select_next_respects_claim_lease() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        db.add_feature(a);

        assert_eq!(
            db.select_next(Some("agent-2"), 1_000),
            None,
            "another caller must not be handed a freshly claimed feature"
        );
        assert_eq!(
            db.select_next(Some("agent-1"), 1_000),
            Some("a".to_string()),
            "the same caller must still be able to reclaim its own feature"
        );
        assert_eq!(
            db.select_next(None, 1_000 + 4 * 3600),
            Some("a".to_string()),
            "an expired lease must stop blocking other callers"
        );
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    /// A specced feature with no touchpoints is a feature whose conflict
    /// surface is unknowable, and the audit has to say so. Filed against a
    /// feature that also has criteria and a test plan, so the finding cannot
    /// be the old spec-gap complaints under a new name.
    #[test]
    fn audit_features_flags_a_specced_feature_with_no_touchpoints() {
        let mut db = Database::new();
        let mut f = make_feature("blind");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        assert!(
            db.audit_features_pure()
                .iter()
                .any(|i| i == "blind: missing expected_touchpoints"),
            "issues were {:?}",
            db.audit_features_pure()
        );

        // The other half of the pair: fill the list and the finding goes away,
        // so what fired was the empty list and not the feature's mere presence.
        db.features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .push("src/lib.rs".to_string());
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.contains("expected_touchpoints")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// Done records are exempt, and that one exemption is the whole of the
    /// archived one: `Database::feature_archived` defines archived as
    /// `archived_at.is_some() && status.is_done()`, so an archived record is
    /// a done record with a date on it.
    ///
    /// Driven through `validate_feature`, which is the only caller that can
    /// test the exemption at all. `audit_features` `continue`s on
    /// `is_done()` before the shared body is reached, so an audit-side
    /// assertion here would stay green with the exemption deleted and would
    /// be evidence of nothing; `validate_feature` has no done-skip of its
    /// own, so the shared body's is the one that has to fire.
    #[test]
    fn validate_feature_exempts_done_and_archived_records_from_the_touchpoint_check() {
        let mut db = Database::new();
        let mut f = make_feature("filed");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        db.add_group({
            let mut g = make_group("p1");
            g.children = vec![GroupChild::Feature("filed".to_string())];
            g
        });
        assert!(
            db.validate_feature("filed")
                .iter()
                .any(|e| e == "missing expected_touchpoints"),
            "the same record must be flagged while it is live: {:?}",
            db.validate_feature("filed")
        );

        // Wontfix: dropped work nobody is going to declare touchpoints for.
        db.features.get_mut("filed").unwrap().status = FeatureStatus::Wontfix;
        assert!(
            !db.validate_feature("filed")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("filed")
        );

        // Archived, built the way the store means it — done, with the month
        // it is filed under. This is also the shape `Feature::archived_stub`
        // hands back for a record the load did not open.
        {
            let f = db.features.get_mut("filed").unwrap();
            f.status = FeatureStatus::Merged;
            f.archived_at = Some(1);
        }
        assert!(
            !db.validate_feature("filed")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("filed")
        );

        // The date alone is not the exemption, and must not become one: a
        // record whose status says it is live is flagged whatever
        // `archived_at` holds. That is the half `feature_archived` spells out
        // — clearing the date is not what brings a record back out.
        db.features.get_mut("filed").unwrap().status = FeatureStatus::Specced;
        assert!(
            db.validate_feature("filed")
                .iter()
                .any(|e| e == "missing expected_touchpoints"),
            "errs were {:?}",
            db.validate_feature("filed")
        );
    }

    /// The audit side of the same rule: a merged record is not reported.
    ///
    /// Stated for the record, not as evidence about the shared body —
    /// `audit_features`' own `is_done()` skip is what covers this half, and
    /// this assertion holds with the shared body's exemption deleted. What it
    /// does bite is the check itself: with `touchpoint_findings` gone or
    /// never called, the first assertion fails.
    #[test]
    fn audit_features_does_not_report_touchpoints_for_a_merged_feature() {
        let mut db = Database::new();
        let mut f = make_feature("shipped");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        assert!(
            db.audit_features_pure()
                .iter()
                .any(|i| i == "shipped: missing expected_touchpoints"),
            "issues were {:?}",
            db.audit_features_pure()
        );

        {
            let f = db.features.get_mut("shipped").unwrap();
            f.status = FeatureStatus::Merged;
            f.archived_at = Some(1);
        }
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.starts_with("shipped:")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// `parallel_safe` with nothing to check it against is its own finding,
    /// and it names the flag — an assertion of disjointness nothing can
    /// verify is a different problem from missing data.
    #[test]
    fn audit_features_names_parallel_safe_when_the_touchpoints_are_empty() {
        let mut db = Database::new();
        let mut f = make_feature("claims-safe");
        f.status = FeatureStatus::Specced;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "claims-safe: parallel_safe=true with empty expected_touchpoints"),
            "issues were {:?}",
            issues
        );
        assert!(
            issues
                .iter()
                .any(|i| i == "claims-safe: missing expected_touchpoints"),
            "the plain finding stays too, so the two are distinct lines: {:?}",
            issues
        );

        // Clear the flag and only the plain finding is left, so the second
        // line is the flag's and not a duplicate of the first.
        db.features.get_mut("claims-safe").unwrap().parallel_safe = false;
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.contains("parallel_safe")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// A proposed feature is not flagged for touchpoints, because the audit
    /// is already calling that record incomplete for a reason that subsumes
    /// it.
    ///
    /// The record is built the way a load builds one: `recompute_status`
    /// derives `Proposed` from empty `acceptance_criteria` and no branch sha,
    /// and `plan::load` re-derives every status, so a `Proposed` record with
    /// criteria filled is a shape no store can hand out. The first assertion
    /// is the one that makes the exemption honest — the audit *does* speak
    /// about this record, so the suppressed touchpoint line is a duplicate
    /// rather than a silence.
    #[test]
    fn audit_features_does_not_flag_a_proposed_feature_for_touchpoints() {
        let mut db = Database::new();
        let mut f = make_feature("idea");
        f.status = FeatureStatus::Proposed;
        f.acceptance_criteria = Vec::new();
        f.branch_sha = None;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        let mut probe = f.clone();
        db.add_feature(f);

        // The status this test hand-sets is the status the derivation would
        // reach for this record, so the exemption is being tested against a
        // record the plan can actually contain.
        probe.status = FeatureStatus::Specced;
        assert!(
            crate::dag::recompute_status(&mut probe, 0) && probe.status == FeatureStatus::Proposed,
            "recompute_status derived {:?}, so this record is not really proposed",
            probe.status
        );

        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "idea: missing acceptance_criteria"),
            "the exemption's premise: the audit already reports this record \
             incomplete, so a touchpoint line would repeat it. issues were {:?}",
            issues
        );
        assert!(
            !issues.iter().any(|i| i.contains("touchpoints")),
            "issues were {:?}",
            issues
        );

        // Spec it — criteria and all, the way `forgectl set-criteria` would — and
        // the same record is flagged, so the exemption is the status and not
        // some other reason the check never ran.
        {
            let f = db.features.get_mut("idea").unwrap();
            f.status = FeatureStatus::Specced;
            f.acceptance_criteria = vec!["crit 1".to_string()];
        }
        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "idea: missing expected_touchpoints")
                && issues
                    .iter()
                    .any(|i| i == "idea: parallel_safe=true with empty expected_touchpoints"),
            "issues were {:?}",
            issues
        );
    }

    /// `validate-feature` and `audit-features` answer the same question about
    /// one record, which is the whole reason the check lives in one function.
    #[test]
    fn validate_feature_reports_the_same_touchpoint_gap_as_the_audit() {
        let mut db = Database::new();
        let mut f = make_feature("blind");
        f.status = FeatureStatus::Specced;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        db.add_group({
            let mut g = make_group("p1");
            g.children = vec![GroupChild::Feature("blind".to_string())];
            g
        });
        let errs = db.validate_feature("blind");
        assert!(
            errs.iter().any(|e| e == "missing expected_touchpoints")
                && errs
                    .iter()
                    .any(|e| e == "parallel_safe=true with empty expected_touchpoints"),
            "errs were {:?}",
            errs
        );

        db.features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .push("crates/core/src/dag.rs".to_string());
        assert!(
            !db.validate_feature("blind")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("blind")
        );
    }

    #[test]
    fn audit_groups_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_group("p1");
        p.goal = String::new();
        db.add_group(p);
        let issues = db.audit_groups();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    /// The two references only a group can hold, neither of which is a
    /// `GroupChild`: the scout feature, and a named parallel group's member
    /// list. Both are feature ids stored on a `Group`, so both are places a
    /// delete can leave a dangling id, and neither is reachable through
    /// `group-remove-feature`.
    ///
    /// Two-phase in both halves: the removal is refused while the reference
    /// stands and accepted once it is cleared, so a guard that refused
    /// everything would fail the second half.
    #[test]
    fn a_scout_feature_and_a_parallel_group_membership_each_hold_the_id() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));
        let mut group = make_group("e1-core");
        group.scout_feature_id = Some("aa".to_string());
        db.add_group(group);

        let refused = db
            .remove_feature("aa")
            .expect_err("a scout feature is a reference");
        assert!(
            refused.contains("'e1-core'") && refused.contains("scout"),
            "the refusal must say which group holds it and how: {}",
            refused
        );
        assert!(db.features.contains_key("aa"), "and must change nothing");

        db.groups.get_mut("e1-core").unwrap().scout_feature_id = None;
        db.groups
            .get_mut("e1-core")
            .unwrap()
            .parallel_groups
            .push(crate::types::ParallelGroup {
                name: "wave-1".to_string(),
                feature_ids: vec!["aa".to_string()],
                depends_on: Vec::new(),
            });

        let refused = db
            .remove_feature("aa")
            .expect_err("a parallel group membership is a reference too");
        assert!(
            refused.contains("'e1-core'") && refused.contains("'wave-1'"),
            "the refusal must name the group and the parallel group: {}",
            refused
        );
        assert!(db.features.contains_key("aa"));

        db.groups
            .get_mut("e1-core")
            .unwrap()
            .parallel_groups
            .clear();
        db.remove_feature("aa")
            .expect("with every reference cleared the same call must go through");
        assert!(!db.features.contains_key("aa"));
    }

    /// Every holder is listed, not merely the first one found, and the list
    /// reads the same whatever order the records went in.
    ///
    /// `features` and `groups` are `HashMap`s, so the natural implementation of
    /// "who points at this" reports holders in whatever order the hasher chose,
    /// and two `HashMap`s built from the same records do not have to agree. A
    /// refusal whose wording moves between runs cannot be asserted on, diffed,
    /// or pasted into a bug report, which is why `references_to` sorts.
    ///
    /// Sixteen independently built databases rather than sixteen calls against
    /// one, and the whole holder list compared rather than a `contains` per
    /// name: repeating the call on a single `HashMap` re-reads one fixed
    /// iteration order and would pass with the sort deleted, and a `contains`
    /// sweep never looks at order at all.
    #[test]
    fn the_refusal_lists_every_holder_in_a_stable_order() {
        let expected = concat!(
            "feature 'bb' depends on it; ",
            "feature 'mm' depends on it; ",
            "feature 'zz' depends on it; ",
            "group 'e1-core' lists it as a child",
        );

        for attempt in 0..16 {
            let mut db = Database::new();
            db.add_feature(make_feature("aa"));
            // Rotated, so no attempt inserts the dependents in the order the
            // refusal is supposed to print them.
            let mut dependents = ["mm", "zz", "bb"];
            dependents.rotate_left(attempt % 3);
            for dependent in dependents {
                let mut feature = make_feature(dependent);
                feature.dependencies = vec!["aa".to_string()];
                db.add_feature(feature);
            }
            let mut group = make_group("e1-core");
            group.children = vec![GroupChild::Feature("aa".to_string())];
            db.add_group(group);

            let refused = db.remove_feature("aa").expect_err("four things hold it");
            let listed = refused
                .split_once(": ")
                .expect("the refusal names the id, then its holders")
                .1
                .split(". Unwire")
                .next()
                .expect("a split always yields one piece");
            assert_eq!(
                listed, expected,
                "attempt {} listed its holders differently",
                attempt
            );
            assert!(db.features.contains_key("aa"), "and removed nothing");
        }
    }

    /// A feature that depends on *other* work is removable: the guard is about
    /// what points at the id, not about what the id points at.
    ///
    /// The edges pointing out of a deleted record go with it, so they cannot
    /// dangle. Getting this backwards would make the command refuse exactly
    /// the throwaway it exists for — a record created by a mis-run
    /// `add-feature` and immediately wired to something.
    #[test]
    fn a_feature_with_dependencies_of_its_own_is_still_removable() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));
        let mut junk = make_feature("x");
        junk.dependencies = vec!["aa".to_string()];
        db.add_feature(junk);

        db.remove_feature("x")
            .expect("nothing points at x, so x may go");
        assert!(!db.features.contains_key("x"));
        assert!(
            db.features.contains_key("aa"),
            "and what it pointed at must stay"
        );
    }

    /// An id the plan never held is refused by name, and nothing about the
    /// database changes.
    #[test]
    fn removing_an_unknown_id_is_refused_by_name() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));

        let refused = db
            .remove_feature("typoo")
            .expect_err("an unknown id is not a silent success");
        assert!(
            refused.contains("typoo"),
            "the refusal must name the id: {}",
            refused
        );
        assert_eq!(db.features.len(), 1, "and must remove nothing");
        assert!(db.features.contains_key("aa"));
    }

    /// Makes the crate's own near-zero-*process*-I/O boundary (see
    /// architecture.md's Overview table) an executable check rather than a
    /// claim nobody verifies. This is exactly the class of drift that let a
    /// second, dead, hardcoded-"main" copy of sync_branch/run_ci/sync_review
    /// sit undetected in this file — spawning `git`/`cargo`/CI commands
    /// belongs in forge-git/forge-ci/forge-workflow, never in forge-core.
    ///
    /// Not zero, though: `node::ssh_keygen` and `pairing::sign_over` both
    /// legitimately shell out to `ssh-keygen` for key generation and
    /// signature verification — there is no pure-Rust story for either in
    /// this codebase, and neither is `git`/`cargo`/CI, the thing this check
    /// actually guards against (see `access.rs`'s module doc, which cites
    /// this test). So this is an allowlist, not a blanket ban: exactly the
    /// two call sites below may spawn, anything else spawning is the
    /// violation.
    ///
    /// Deliberately crude (source-text substring count, not an AST walk): a
    /// false positive here just means writing `Command::new(` in a comment
    /// or string literal, which is rare and easy to reword. Matching on
    /// `Command::new(` rather than the fully-qualified `std::process::Command`
    /// is deliberate too — an earlier version of this check matched only the
    /// qualified spelling, which let `pairing::sign_over`'s spawn (added via
    /// `use std::process::{Command, Stdio}`, the same unqualified import
    /// `node.rs` already used) go uncounted; matching the shorter form
    /// catches both import styles, which is the actual risk, since a false
    /// negative (an uncounted violation) is worse than a false positive here.
    #[test]
    fn forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist() {
        const ALLOWED_SPAWNS: &[(&str, &str)] = &[
            ("node.rs", "Command::new(\"ssh-keygen\")"),
            ("pairing.rs", "Command::new(\"ssh-keygen\")"),
        ];

        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
            let contents = std::fs::read_to_string(&path).unwrap();
            // Everything from `#[cfg(test)]` onward is exempt: test helpers
            // spawning `sh`/`git` to build a fixture repo are fine, and every
            // file in this crate puts its test module last, by convention.
            let production_code = contents
                .split_once("#[cfg(test)]")
                .map(|(before, _)| before)
                .unwrap_or(&contents);

            let spawn_count = production_code.matches("Command::new(").count();
            let allowed: Vec<&(&str, &str)> = ALLOWED_SPAWNS
                .iter()
                .filter(|(f, _)| *f == file_name)
                .collect();
            assert_eq!(
                spawn_count,
                allowed.len(),
                "{} has {} process spawn(s) in production code but only {} \
                 are allowlisted in this test — spawning belongs in \
                 forge-git, forge-ci, or forge-workflow, not forge-core, \
                 unless it is `ssh-keygen` key management added to \
                 ALLOWED_SPAWNS above with the same justification as the \
                 existing two",
                path.display(),
                spawn_count,
                allowed.len()
            );
            for (_, snippet) in allowed {
                assert!(
                    production_code.contains(snippet),
                    "{} was expected to contain the allowlisted spawn `{}` \
                     but does not — the call site moved or changed; update \
                     this test's allowlist to match",
                    path.display(),
                    snippet
                );
            }
        }
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_ba158a38() {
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

#[test]
fn forge_core_and_the_model_share_one_spend_and_one_budget() {
    fn wants_model_spend(s: forge_flow_model::spend::Spend) -> u64 {
        s.tokens
    }
    fn wants_core_spend(s: crate::types::Spend) -> u64 {
        s.tokens
    }
    fn wants_model_budget(b: forge_flow_model::spend::Budget) -> Option<u64> {
        b.max_tokens
    }
    // Each is passed where the other is expected: they are one type.
    assert_eq!(wants_model_spend(crate::types::Spend { tokens: 3, usd: 0.0 }), 3);
    assert_eq!(
        wants_core_spend(forge_flow_model::spend::Spend { tokens: 4, usd: 0.0 }),
        4
    );
    assert_eq!(
        wants_model_budget(crate::types::Budget {
            max_tokens: Some(9),
            max_usd: None
        }),
        Some(9)
    );
}

/// A `flow_executions` record as an earlier build wrote it: no `spend`, no
/// `budget`, and steps without `status`, `conclusion` or timestamps.
#[test]
fn a_flow_execution_stored_before_the_event_log_still_loads() {
    let stored = r#"{
        "flow_id": "old",
        "state": {
            "current_step": "b",
            "variables": {"k": "v"},
            "executed": [
                {"step_id": "a", "response": "hi", "parsed": null, "variables": []}
            ],
            "done": false
        },
        "budget": {"max_tokens": 10, "max_usd": null}
    }"#;
    let exec: crate::types::FlowExecution = serde_json::from_str(stored).unwrap();
    assert_eq!(exec.state.executed[0].conclusion, crate::types::StepConclusion::Success);
    assert_eq!(exec.spend, crate::types::Spend::default());
    assert_eq!(exec.budget.unwrap().max_tokens, Some(10));
    // And a record carrying the new conclusion round-trips.
    let refused = serde_json::to_string(&crate::types::StepConclusion::Refused).unwrap();
    assert_eq!(refused, r#""refused""#);
}
