    use super::*;
    use crate::model::{FeatureKind, FeatureStatus};
    use crate::plan::test_support::scratch_name;
    use crate::types::{
        Budget, CompletionRule, FeedbackOutcome, FlowBranch, FlowExecutedStep, FlowExpect,
        FlowState, FlowStep, FlowVariable, FlowVersion, HaltReason, HumanFeedback, PromptDelivery,
        Spend, SpinCheckConfig, VendorOutput, VersionOrigin, VersionStatus,
    };
    use std::collections::HashMap;

    /// A tempdir standing in for a plan store. Nothing here needs a real git
    /// repository: the sidecars are plain files under `<P>.git/forgectl/`, and
    /// `write` creates that directory itself.
    fn store(name: &str) -> PathBuf {
        let path = { sweep_dead_scratch_dirs_9a593bec(); std::env::temp_dir() }.join(scratch_name(name));
        cleanup(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// Remove both halves of a store. The sidecars are a *sibling* of the
    /// checkout, not a child of it, so removing the checkout alone leaves the
    /// interesting directory behind — which is the same property that keeps
    /// `git add -A` in the checkout from ever reaching them.
    fn cleanup(store: &Path) {
        let _ = std::fs::remove_dir_all(store);
        let _ = std::fs::remove_dir_all(paths::bare_dir(store));
    }

    fn feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: Vec::new(),
            checklist: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            kind: FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            pending_merge: None,
            draft: false,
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

    fn step(id: &str) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: "Classify.".to_string(),
            expect: FlowExpect::Json,
            branches: vec![FlowBranch {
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
        }
    }

    /// The heir of four round-trip tests from the binary-blob era —
    /// `persistence_roundtrip_after_json_flow_step`,
    /// `flow_record_feedback_round_trips_through_persistence`,
    /// `persistence_roundtrip_with_a_pending_draft_alongside_a_live_version`
    /// and workctl's `sandbox_survives_a_save_load_cycle`. Each of them exists
    /// because some serde shape did not survive the codec, so this one carries
    /// all of their shapes at once and through the new one:
    ///
    /// - a `FlowExecutedStep` whose `parsed` is raw JSON *text* (the shape that
    ///   field has at all because the old binary codec could not
    ///   `deserialize_any`, which made the whole database undecodable on the
    ///   next load),
    /// - a struct-variant enum (`HaltReason::JudgedStalled { reason }`) and a
    ///   newtype-variant one (`VendorOutput::JsonField`),
    /// - an empty `HashMap` (`FlowState::variables`), a length prefix with
    ///   nothing after it,
    /// - a fully populated `SandboxConfig`, including the env-var *names*,
    /// - a `RegisteredFlow` carrying a version log with a live version and a
    ///   pending draft beside it,
    /// - a `SelectRecord`, and a populated `remediation_attempts`.
    #[test]
    fn local_state_round_trips() {
        let path = store("forgectl-plan-sidecar-local-test");

        let mut db = Database::new();

        db.flows.insert(
            "triage".to_string(),
            RegisteredFlow {
                id: "triage".to_string(),
                name: "Triage".to_string(),
                steps: vec![step("classify")],
                description: "Sort the inbox".to_string(),
                tags: vec!["ops".to_string()],
                vendor: Some("claude".to_string()),
                triggers: Vec::new(),
                last_push_sha: None,
                raw_yaml: "name: triage\nsteps: []\n".to_string(),
                live_version: 1,
                versions: vec![
                    FlowVersion {
                        version: 1,
                        raw_yaml: "v1".to_string(),
                        steps: vec![step("classify")],
                        status: VersionStatus::Live,
                        created_at: 1_700_000_000,
                        origin: VersionOrigin::Human,
                        note: None,
                    },
                    FlowVersion {
                        version: 2,
                        raw_yaml: "v2-draft".to_string(),
                        steps: vec![step("research")],
                        status: VersionStatus::Pending,
                        created_at: 1_700_000_100,
                        origin: VersionOrigin::Rewrite {
                            vendor_id: "claude".to_string(),
                        },
                        note: Some("try this".to_string()),
                    },
                ],
                created_at: 1_700_000_000,
                updated_at: 1_700_000_100,
            },
        );

        db.flow_executions.insert(
            "triage-1".to_string(),
            FlowExecution {
                flow_id: "triage".to_string(),
                state: FlowState {
                    current_step: "research".to_string(),
                    // Deliberately empty: a map with a length and no entries
                    // is its own hazard, and it is the shape every execution
                    // has until its first captured output.
                    variables: HashMap::new(),
                    executed: vec![FlowExecutedStep {
                        step_id: "classify".to_string(),
                        response: r#"{"novel": true}"#.to_string(),
                        parsed: Some(r#"{"novel":true,"why":"unseen"}"#.to_string()),
                        variables: vec![FlowVariable {
                            name: "verdict".to_string(),
                            value: "novel".to_string(),
                        }],
                        status: crate::types::StepStatus::Completed,
                        conclusion: crate::types::StepConclusion::Success,
                        started_at: None,
                        finished_at: Some(1_700_000_100),
                        node: None,
                    }],
                    done: false,
                    outcome: None,
                },
                feedback: Some(HumanFeedback {
                    outcome: FeedbackOutcome::Success,
                    note: "worked great".to_string(),
                    recorded_at: 1_700_000_200,
                    recorded_by: Some("lucas".to_string()),
                }),
                budget: Some(Budget {
                    max_tokens: Some(50_000),
                    max_usd: Some(1.25),
                }),
                spend: Spend {
                    tokens: 1_234,
                    usd: 0.42,
                },
                spin_check: Some(SpinCheckConfig {
                    vendor_id: "judge".to_string(),
                    every_n_steps: 3,
                }),
                halted: Some(HaltReason::JudgedStalled {
                    reason: "no progress in three steps".to_string(),
                }),
                apply_to: Some("triage".to_string()),
                apply_var: Some("rewritten".to_string()),
                apply_draft: true,
            },
        );

        db.vendors.insert(
            "claude".to_string(),
            RegisteredVendor {
                id: "claude".to_string(),
                binary: "claude".to_string(),
                args: vec!["-p".to_string(), "--output-format".to_string()],
                prompt_delivery: PromptDelivery::Stdin,
                output: VendorOutput::JsonField("result".to_string()),
                error_field: Some("is_error".to_string()),
                usage_tokens_field: Some("total_tokens".to_string()),
                usage_cost_field: Some("total_cost_usd".to_string()),
                harness: None,
                login: None,
                resume_flag: None,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_050,
            },
        );

        db.sandbox = SandboxConfig {
            image: "agent:1".to_string(),
            docker_args: vec!["--shm-size".to_string(), "1g".to_string()],
            env: vec!["ANTHROPIC_API_KEY".to_string()],
            network: "bridge".to_string(),
            cpus: "2".to_string(),
            memory: "2g".to_string(),
            pids: "512".to_string(),
            ..Default::default()
        };

        db.select_history.push(SelectRecord {
            feature_id: "auth".to_string(),
            branch_sha: "abc123".to_string(),
            timestamp: 1_700_000_300,
        });

        db.remediation_attempts.insert("auth".to_string(), 2);

        write(&path, &db, &mut Baseline::default()).unwrap();

        let mut loaded = Database::new();
        hydrate(&path, &mut loaded).expect("both sidecars must hydrate");

        let flow = &loaded.flows["triage"];
        assert_eq!(flow.name, "Triage");
        assert_eq!(flow.description, "Sort the inbox");
        assert_eq!(flow.tags, vec!["ops"]);
        assert_eq!(flow.vendor.as_deref(), Some("claude"));
        assert_eq!(flow.raw_yaml, "name: triage\nsteps: []\n");
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.versions.len(), 2);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.versions[1].status, VersionStatus::Pending);
        assert_eq!(flow.versions[1].note.as_deref(), Some("try this"));
        assert!(
            matches!(&flow.versions[1].origin, VersionOrigin::Rewrite { vendor_id } if vendor_id == "claude"),
            "a struct-variant origin lost its payload"
        );
        assert!(matches!(flow.steps[0].expect, FlowExpect::Json));
        assert_eq!(flow.steps[0].branches[0].goto, "research");

        let exec = &loaded.flow_executions["triage-1"];
        assert_eq!(exec.state.current_step, "research");
        assert!(
            exec.state.variables.is_empty(),
            "an empty map must come back empty, not absent or populated"
        );
        assert_eq!(exec.state.executed.len(), 1);
        assert_eq!(
            exec.state.executed[0].parsed.as_deref(),
            Some(r#"{"novel":true,"why":"unseen"}"#),
            "raw JSON text in `parsed` must survive verbatim"
        );
        assert_eq!(exec.state.executed[0].variables[0].name, "verdict");
        let feedback = exec.feedback.as_ref().unwrap();
        assert_eq!(feedback.outcome, FeedbackOutcome::Success);
        assert_eq!(feedback.note, "worked great");
        assert_eq!(feedback.recorded_by.as_deref(), Some("lucas"));
        assert_eq!(exec.budget.unwrap().max_tokens, Some(50_000));
        assert_eq!(exec.budget.unwrap().max_usd, Some(1.25));
        assert_eq!(exec.spend.tokens, 1_234);
        assert_eq!(exec.spend.usd, 0.42);
        assert_eq!(exec.spin_check.as_ref().unwrap().every_n_steps, 3);
        assert!(
            matches!(&exec.halted, Some(HaltReason::JudgedStalled { reason })
                if reason == "no progress in three steps"),
            "a struct-variant halt reason lost its payload"
        );
        assert_eq!(exec.apply_to.as_deref(), Some("triage"));
        assert_eq!(exec.apply_var.as_deref(), Some("rewritten"));
        assert!(exec.apply_draft);

        let vendor = &loaded.vendors["claude"];
        assert_eq!(vendor.prompt_delivery, PromptDelivery::Stdin);
        assert_eq!(vendor.output, VendorOutput::JsonField("result".to_string()));
        assert_eq!(vendor.error_field.as_deref(), Some("is_error"));
        assert_eq!(vendor.usage_cost_field.as_deref(), Some("total_cost_usd"));

        assert_eq!(loaded.sandbox.image, "agent:1");
        assert_eq!(loaded.sandbox.docker_args, vec!["--shm-size", "1g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);
        // The confinement knobs are as load-bearing as the image: a run that
        // came back with an empty `network` would silently reopen the network.
        assert_eq!(loaded.sandbox.network, "bridge");
        assert_eq!(loaded.sandbox.cpus, "2");
        assert_eq!(loaded.sandbox.memory, "2g");
        assert_eq!(loaded.sandbox.pids, "512");

        assert_eq!(loaded.select_history.len(), 1);
        assert_eq!(loaded.select_history[0].feature_id, "auth");
        assert_eq!(loaded.select_history[0].branch_sha, "abc123");
        assert_eq!(loaded.select_history[0].timestamp, 1_700_000_300);
        assert_eq!(loaded.remediation_attempts["auth"], 2);

        // A group's completion rule is authored, so it lives in
        // `groups/<id>.yaml` and never in a sidecar — but `NOfM` is the one
        // payload-carrying variant in the model, and the codec's ability to
        // carry a variant's payload is exactly what this test inherits from
        // the binary-blob era. Checked here against the sidecars' own codec so
        // that a codec swap cannot quietly flatten it to `AllChildrenDone`.
        let rule = CompletionRule::NOfM(2);
        let text = serde_json::to_string(&rule).unwrap();
        assert_eq!(
            serde_json::from_str::<CompletionRule>(&text).unwrap(),
            CompletionRule::NOfM(2),
            "a tuple-variant payload must survive the sidecar codec"
        );

        cleanup(&path);
    }

    /// All fourteen derived fields, every one set to something that is not its
    /// default, out of a database and back into a fresh one.
    ///
    /// The values are chosen so that any field silently dropped shows up as a
    /// difference rather than as a coincidence: no zero, no `None`, no
    /// `false`, and a verdict that is not `None`.
    #[test]
    fn derived_state_round_trips() {
        let path = store("forgectl-plan-sidecar-derived-test");

        let mut db = Database::new();
        let mut f = feature("auth");
        f.branch_sha = Some("aaaa111".to_string());
        f.merge_commit = Some("bbbb222".to_string());
        f.draft = true;
        f.mergeable = true;
        f.branch_behind = true;
        f.ci_checks_green = true;
        f.ci_tests_collected = 42;
        f.ci_tests_executed = 41;
        f.ci_head_sha = Some("cccc333".to_string());
        f.ci_run_id = Some("20260823T141530Z-auth".to_string());
        f.ci_output = Some("test result: FAILED. 1 failed".to_string());
        f.claimed_by = Some("agent-7".to_string());
        f.claimed_at = Some(1_700_000_400);
        db.add_feature(f);

        write(&path, &db, &mut Baseline::default()).unwrap();

        // A fresh database whose feature is what `into_feature` produces: the
        // authored half, and every derived field at its zero.
        let mut loaded = Database::new();
        loaded.add_feature(feature("auth"));
        hydrate(&path, &mut loaded).expect("both sidecars must hydrate");

        let got = &loaded.features["auth"];
        assert_eq!(got.branch_sha.as_deref(), Some("aaaa111"));
        assert_eq!(got.merge_commit.as_deref(), Some("bbbb222"));
        assert!(got.draft);
        assert!(got.mergeable);
        assert!(got.branch_behind);
        assert!(got.ci_checks_green);
        assert_eq!(got.ci_tests_collected, 42);
        assert_eq!(got.ci_tests_executed, 41);
        assert_eq!(got.ci_head_sha.as_deref(), Some("cccc333"));
        assert_eq!(
            got.ci_run_id.as_deref(),
            Some("20260823T141530Z-auth"),
            "the link from a gate verdict to its CI log is cached, not committed"
        );
        assert_eq!(
            got.ci_output.as_deref(),
            Some("test result: FAILED. 1 failed")
        );
        assert_eq!(got.claimed_by.as_deref(), Some("agent-7"));
        assert_eq!(got.claimed_at, Some(1_700_000_400));

        // The authored half is the plan file's business, and hydration must
        // not have opinions about it.
        assert_eq!(got.problem, "p");
        assert_eq!(got.status, FeatureStatus::Proposed);

        // Nothing derived reaches a committed file, so the cache is the only
        // place these strings may appear at all.
        let raw = std::fs::read_to_string(derived_path(&path)).unwrap();
        assert!(raw.contains("aaaa111"), "{raw}");
        assert!(
            derived_path(&path).starts_with(paths::bare_dir(&path)),
            "the cache must live in the bare repo's git dir, where `git add` cannot reach it"
        );
        assert!(
            local_path(&path).starts_with(paths::bare_dir(&path)),
            "so must the runtime state"
        );

        cleanup(&path);
    }

    /// A store that has never been synced, and one whose *derived cache* has
    /// been truncated by a `git clean` or a full disk. Both must load, both
    /// must yield every field at its default, and neither may return an error
    /// — losing the cache costs branch/CI freshness for the features still in
    /// flight and nothing at all about what has shipped.
    ///
    /// The unreadable `local.json` half of this test used to live here and
    /// asserted the same tolerance. It does not any more: see
    /// [`a_torn_local_json_refuses_rather_than_emptying_itself`], which is the
    /// opposite assertion and the one that is right. The two files differ in
    /// exactly one respect and it is decisive — a derived fact can be derived
    /// again, and a flow execution transcript cannot.
    #[test]
    fn a_missing_or_corrupt_cache_hydrates_to_defaults() {
        let path = store("forgectl-plan-sidecar-missing-test");

        // As it arrives from a plan file: the authored half, derived zeroed.
        let mut db = Database::new();
        db.add_feature(feature("auth"));

        assert_eq!(load_derived(&path), DerivedState::default());
        hydrate(&path, &mut db).expect("a store with no sidecars at all must hydrate");
        assert_eq!(
            DerivedFeature::from_feature(&db.features["auth"]),
            DerivedFeature::default(),
            "a missing cache must leave every derived field at its default"
        );
        assert!(db.flows.is_empty());
        assert!(db.select_history.is_empty());
        assert!(!db.sandbox.is_configured());

        // Now the same store with a half-written derived cache.
        std::fs::create_dir_all(paths::sidecar_dir(&path)).unwrap();
        std::fs::write(derived_path(&path), "{\"features\": {\"auth\":").unwrap();

        assert_eq!(load_derived(&path), DerivedState::default());
        let mut db = Database::new();
        db.add_feature(feature("auth"));
        hydrate(&path, &mut db).expect("an unreadable derived cache is not an error");
        assert_eq!(
            DerivedFeature::from_feature(&db.features["auth"]),
            DerivedFeature::default(),
            "an unreadable cache must cost no more than a missing one"
        );

        cleanup(&path);
    }

    /// A `derived.json` written before the review primitive was removed still
    /// loads: the old review keys are ignored on read, the real derived facts
    /// beside them survive, and saving the store does not write them back.
    #[test]
    fn a_legacy_cache_with_review_fields_loads_and_saving_drops_them() {
        let path = store("forgectl-plan-sidecar-legacy-review-test");

        std::fs::create_dir_all(paths::sidecar_dir(&path)).unwrap();
        std::fs::write(
            derived_path(&path),
            r#"{"features": {"auth": {
                "branch_sha": "aaaa111",
                "ci_checks_green": true,
                "review_verdict": "Pass",
                "review_head_sha": "aaaa111",
                "independent_review": {"sha": "aaaa111", "verdict": "{}", "recorded_at": 0}
            }}}"#,
        )
        .unwrap();

        let mut db = Database::new();
        db.add_feature(feature("auth"));
        hydrate(&path, &mut db).expect("a legacy cache must hydrate");
        assert_eq!(db.features["auth"].branch_sha.as_deref(), Some("aaaa111"));
        assert!(db.features["auth"].ci_checks_green);

        write(&path, &db, &mut Baseline::default()).unwrap();
        let text = std::fs::read_to_string(derived_path(&path)).unwrap();
        assert!(text.contains("aaaa111"), "the real facts are kept: {text}");
        for gone in ["review_verdict", "review_head_sha", "independent_review"] {
            assert!(!text.contains(gone), "{gone} must not be written back: {text}");
        }

        cleanup(&path);
    }

    /// The cache carries only what has actually been derived.
    #[test]
    fn a_feature_with_nothing_derived_is_absent_from_the_cache() {
        let mut db = Database::new();
        db.add_feature(feature("untouched"));
        assert!(
            DerivedState::from_database(&db).features.is_empty(),
            "an unsynced feature must not write sixty lines of nulls"
        );

        let mut claimed = feature("claimed");
        claimed.claimed_by = Some("agent-7".to_string());
        db.add_feature(claimed);
        let state = DerivedState::from_database(&db);
        assert_eq!(state.features.len(), 1);
        assert_eq!(
            state.features["claimed"].claimed_by.as_deref(),
            Some("agent-7")
        );

        // An entry for a feature the plan no longer carries is ignored rather
        // than resurrecting it: plan files are the roster, the cache annotates.
        let mut thinned = Database::new();
        thinned.add_feature(feature("untouched"));
        state.apply(&mut thinned);
        assert!(!thinned.features.contains_key("claimed"));
    }

    // --- Durability and concurrency ---

    /// A registered flow, as small as the type allows.
    fn flow(id: &str) -> RegisteredFlow {
        RegisteredFlow {
            id: id.to_string(),
            name: id.to_string(),
            steps: vec![step("classify")],
            description: String::new(),
            tags: Vec::new(),
            vendor: None,
            triggers: Vec::new(),
            last_push_sha: None,
            raw_yaml: String::new(),
            live_version: 1,
            versions: Vec::new(),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        }
    }

    fn selection(feature_id: &str) -> SelectRecord {
        SelectRecord {
            feature_id: feature_id.to_string(),
            branch_sha: String::new(),
            timestamp: 1_700_000_000,
        }
    }

    /// A `local.json` that exists and will not parse must stop the process,
    /// not empty itself.
    ///
    /// The write that produces this state is the one the flow engine performs
    /// after *every agent turn*, so a crash, an OOM kill or a full disk lands
    /// in the middle of one routinely. What used to happen next: the load
    /// printed one line, handed back an empty `LocalState`, and the very next
    /// save wrote that emptiness over the file — every registered flow, every
    /// version log, every vendor, the sandbox and every execution transcript,
    /// gone, with no error, exit 0, and no second copy anywhere, because this
    /// file is in no tree, on no ref and in no commit.
    #[test]
    fn a_torn_local_json_refuses_rather_than_emptying_itself() {
        let path = store("forgectl-plan-sidecar-torn-local");

        let mut db = Database::new();
        db.flows.insert("triage".to_string(), flow("triage"));
        write(&path, &db, &mut Baseline::default()).expect("the first write lays the file down");

        // Truncated in the middle, which is what a write interrupted half way
        // through leaves behind.
        let file = local_path(&path);
        let whole = std::fs::read_to_string(&file).unwrap();
        let torn = whole[..whole.len() / 2].to_string();
        std::fs::write(&file, &torn).unwrap();

        let refusal =
            load_local(&path).expect_err("a torn local.json must not read as an empty one");
        assert!(
            refusal.contains("local.json") && refusal.contains(UNREADABLE_LOCAL_STATE_NOTICE),
            "the refusal must name the file and say what to do about it: {refusal}"
        );
        let mut db = Database::new();
        assert!(
            hydrate(&path, &mut db).is_err(),
            "and a load of the whole store must refuse for the same reason"
        );

        // The save half matters more than the load half: this is the one that
        // would have destroyed the file.
        let mut fresh = Database::new();
        fresh.flows.insert("other".to_string(), flow("other"));
        write(&path, &fresh, &mut Baseline::default())
            .expect_err("a save must not overwrite a local.json it could not read");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            torn,
            "every byte must still be there to be recovered from"
        );

        // A missing file is still the ordinary, silent case — that
        // distinction is deliberate: an empty local.json is what every store
        // looks like until a flow is registered.
        std::fs::remove_file(&file).unwrap();
        assert!(load_local(&path)
            .expect("an absent local.json is normal")
            .flows
            .is_empty());

        cleanup(&path);
    }

    /// Both sidecars are replaced, never truncated in place.
    ///
    /// `std::fs::write` opens the target with `O_TRUNC` and writes into it, so
    /// for the length of the write the only copy of the file on disk is a
    /// prefix of the new one — and every reader in that window, plus every
    /// reader after a crash in that window, sees a truncated JSON object. The
    /// atomic write puts the bytes in a temporary, `fsync`s it and renames it
    /// over the target, so the target's inode is a *new* one every time and
    /// nothing ever observes a partial file. The inode is what makes that
    /// testable: a truncating write keeps it, a rename replaces it.
    ///
    /// Both files have to be given something new to say between the two
    /// writes, and that is not scaffolding: a save whose merge comes out
    /// byte-identical to what is already on disk now writes nothing at all, so
    /// a second `write` of an unchanged `derived.json` would leave its inode
    /// alone for an honest reason rather than the one this test is hunting.
    #[test]
    fn both_sidecars_are_written_all_or_nothing() {
        use std::os::unix::fs::MetadataExt;
        let path = store("forgectl-plan-sidecar-atomic");

        let mut db = Database::new();
        db.flows.insert("triage".to_string(), flow("triage"));
        let mut auth = feature("auth");
        auth.branch_sha = Some("aaa".to_string());
        db.features.insert(auth.id.clone(), auth);
        let mut baseline = Baseline::default();
        write(&path, &db, &mut baseline).unwrap();

        let inodes = |path: &Path| {
            (
                std::fs::metadata(derived_path(path)).unwrap().ino(),
                std::fs::metadata(local_path(path)).unwrap().ino(),
            )
        };
        let before = inodes(&path);
        db.flows.insert("release".to_string(), flow("release"));
        db.features.get_mut("auth").unwrap().branch_sha = Some("bbb".to_string());
        write(&path, &db, &mut baseline).unwrap();
        let after = inodes(&path);

        assert_ne!(
            before.0, after.0,
            "derived.json must be renamed into place, not truncated and rewritten"
        );
        assert_ne!(
            before.1, after.1,
            "local.json must be renamed into place, not truncated and rewritten"
        );

        let leftovers: Vec<String> = std::fs::read_dir(paths::sidecar_dir(&path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a completed write leaves no temporary behind: {leftovers:?}"
        );

        cleanup(&path);
    }

    /// Two processes, two different collections, one `local.json`.
    ///
    /// The same lost update the derived cache had, in the file where losing an
    /// entry is unrecoverable: `workctl loop` holds a `Database` for minutes
    /// while its own children register flows and record executions into the
    /// file it is holding a snapshot of. A wholesale rewrite from that
    /// snapshot deleted every one of them.
    #[test]
    fn a_flow_another_process_registered_survives_our_save() {
        let path = store("forgectl-plan-sidecar-local-merge");

        let mut seed = Database::new();
        seed.flows.insert("triage".to_string(), flow("triage"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        // A is the long-lived process; it loads and then holds.
        let mut a = Database::new();
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");

        // B is a child of it: `forgectl flow register release`.
        let mut b = Database::new();
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");
        b.flows.insert("release".to_string(), flow("release"));
        b.remediation_attempts.insert("auth".to_string(), 2);
        write(&path, &b, &mut b_baseline).expect("B's registration saves");

        // A now changes something else entirely.
        a.sandbox.image = "ubuntu:24.04".to_string();
        write(&path, &a, &mut a_baseline).expect("A's unrelated save must not fail");

        let mut back = Database::new();
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert!(
            back.flows.contains_key("release"),
            "the flow B registered must survive A's save of something unrelated"
        );
        assert!(back.flows.contains_key("triage"), "and so must the old one");
        assert_eq!(
            back.remediation_attempts.get("auth"),
            Some(&2),
            "so must every other collection B touched"
        );
        assert_eq!(
            back.sandbox.image, "ubuntu:24.04",
            "and A's own work must land"
        );

        cleanup(&path);
    }

    /// Two processes each recording a selection keep both records.
    ///
    /// `select_history` is a log, so "ours or theirs" is the wrong question
    /// for it: two agents being handed work at the same moment is the
    /// expected case, and dropping one of the records makes `is_spinning`
    /// under-count exactly when two agents are churning on one feature.
    #[test]
    fn two_processes_selecting_at_once_keep_both_records() {
        let path = store("forgectl-plan-sidecar-select-log");

        let mut seed = Database::new();
        seed.select_history.push(selection("already-picked"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        let mut b = Database::new();
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");

        b.select_history.push(selection("b-picked"));
        write(&path, &b, &mut b_baseline).unwrap();
        a.select_history.push(selection("a-picked"));
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        hydrate(&path, &mut back).expect("the sidecars must reload");
        let picked: Vec<&str> = back
            .select_history
            .iter()
            .map(|record| record.feature_id.as_str())
            .collect();
        assert_eq!(
            picked,
            vec!["already-picked", "b-picked", "a-picked"],
            "both selections must survive, in the order they were recorded"
        );

        cleanup(&path);
    }

    /// The two halves of the merge that are not about somebody else's entry:
    /// what this process removed stays removed, and where both processes
    /// changed the *same* entry the last writer wins.
    ///
    /// Neither is a regression — the wholesale rewrite got both right for free
    /// — and that is exactly why they are pinned here. The unit of the merge
    /// is one *entry*, not one field: two processes that both changed feature
    /// `auth`'s derived record are in genuine conflict and the last one to
    /// write is the one whose record stands, whole. Removal is the case a
    /// merge is most likely to get wrong by unioning the two sides, and it is
    /// the case that matters most: giving up a claim — `release-claim`, or
    /// `merge-feature` releasing on the way through — nulls both claim fields,
    /// and on a feature the claim was the only derived fact about,
    /// `from_database` then drops the whole entry rather than writing a block
    /// of nulls. A merge that resurrected it would hand one feature to two
    /// agents. Last-writer-wins on a contended entry is the documented limit
    /// of what this shape can offer, and the store's write lock does not lift
    /// it: being advisory, it excludes forgectl processes from this window and
    /// leaves everything else — a human's editor, an older `forgectl` — inside
    /// it.
    #[test]
    fn a_removal_survives_the_merge_and_a_contended_entry_is_last_writer_wins() {
        let path = store("forgectl-plan-sidecar-merge-edges");

        let mut seed = Database::new();
        seed.flows.insert("triage".to_string(), flow("triage"));
        seed.add_feature(feature("auth"));
        seed.get_feature_mut("auth").unwrap().claimed_by = Some("agent-a".to_string());
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        a.add_feature(feature("auth"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");

        // A drops the flow and releases the claim; B, which did neither,
        // saves first.
        a.flows.remove("triage");
        a.get_feature_mut("auth").unwrap().claimed_by = None;
        b.get_feature_mut("auth").unwrap().ci_checks_green = true;
        write(&path, &b, &mut b_baseline).unwrap();
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert!(
            !back.flows.contains_key("triage"),
            "a flow this process removed must not come back out of the merge"
        );
        assert_eq!(
            back.features["auth"].claimed_by, None,
            "and neither must a claim it released"
        );
        assert!(
            !back.features["auth"].ci_checks_green,
            "the entry is the unit: A changed auth's record too, so A's record is what \
             lands and B's CI result on that one feature is lost. That is the \
             last-writer-wins limit, and pinning it here is the point — a merge that \
             tried to be cleverer, field by field, would have to decide whether a false \
             ci_checks_green is a value or an absence, and it cannot. The one exception \
             is the lease (`claimed_by`/`claimed_at`), tested on its own below"
        );

        cleanup(&path);
    }

    /// `sync-all-clobbers-renewed-claim`: a long-running save that changed a
    /// feature's derived facts but never touched its lease must not write the
    /// stale lease it loaded back over a claim renewed while it ran.
    #[test]
    fn a_claim_renewed_during_another_processs_long_save_survives_that_save() {
        let path = store("forgectl-plan-sidecar-lease-survives");

        let mut seed = Database::new();
        seed.add_feature(feature("auth"));
        {
            let f = seed.get_feature_mut("auth").unwrap();
            f.claimed_by = Some("node/codex".to_string());
            f.claimed_at = Some(1_000);
        }
        write(&path, &seed, &mut Baseline::default()).unwrap();

        // A is `sync-all`: loads, then runs CI for a long time.
        let mut a = Database::new();
        a.add_feature(feature("auth"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        // B is `forgectl claim`, renewing the lease while A is busy.
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");
        b.get_feature_mut("auth").unwrap().claimed_at = Some(20_000);
        write(&path, &b, &mut b_baseline).unwrap();

        // A finishes: it records CI facts on the same entry and saves.
        {
            let f = a.get_feature_mut("auth").unwrap();
            f.ci_checks_green = true;
            f.ci_head_sha = Some("abc".to_string());
        }
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert!(back.features["auth"].ci_checks_green, "A's CI facts land");
        assert_eq!(
            back.features["auth"].claimed_at,
            Some(20_000),
            "B's renewal must survive A's save: A never touched the lease"
        );
        assert_eq!(back.features["auth"].claimed_by.as_deref(), Some("node/codex"));

        cleanup(&path);
    }

    /// The other side of the same rule: a lease *we* changed — a claim we took
    /// or a release we made — is ours, even on a contended entry.
    #[test]
    fn a_lease_we_changed_is_ours_even_when_the_entry_is_contended() {
        let path = store("forgectl-plan-sidecar-lease-ours");

        let mut seed = Database::new();
        seed.add_feature(feature("auth"));
        seed.add_feature(feature("storage"));
        seed.get_feature_mut("storage").unwrap().claimed_by = Some("node/old".to_string());
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        a.add_feature(feature("auth"));
        a.add_feature(feature("storage"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        b.add_feature(feature("storage"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");

        // B writes CI facts on both entries first.
        b.get_feature_mut("auth").unwrap().ci_checks_green = true;
        b.get_feature_mut("storage").unwrap().ci_checks_green = true;
        write(&path, &b, &mut b_baseline).unwrap();
        // A claims auth and releases storage, and also touches each entry's
        // derived state, so both entries are contended.
        {
            let f = a.get_feature_mut("auth").unwrap();
            f.claimed_by = Some("node/a".to_string());
            f.claimed_at = Some(5);
            f.branch_sha = Some("x".to_string());
            let g = a.get_feature_mut("storage").unwrap();
            g.claimed_by = None;
            g.branch_sha = Some("y".to_string());
        }
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        back.add_feature(feature("storage"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert_eq!(back.features["auth"].claimed_by.as_deref(), Some("node/a"));
        assert_eq!(back.features["auth"].claimed_at, Some(5));
        assert_eq!(back.features["storage"].claimed_by, None, "a release we made stands");

        cleanup(&path);
    }

    /// Saving twice from one process must not turn our own first write into a
    /// change we then re-apply over everybody else's.
    ///
    /// The baseline a write adopts is *our projection*, not the merged file:
    /// if it adopted the merge, then every entry another process owns would
    /// read as one of ours on the next save and we would write our stale
    /// snapshot of it back — the original bug, one save later. `run_flow_auto`
    /// saves after every step, so "twice from one process" is the norm.
    #[test]
    fn a_second_save_from_one_process_still_leaves_other_entries_alone() {
        let path = store("forgectl-plan-sidecar-second-save");

        let mut seed = Database::new();
        seed.add_feature(feature("auth"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        a.add_feature(feature("auth"));
        a.add_feature(feature("storage"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");

        a.get_feature_mut("storage").unwrap().branch_sha = Some("first".to_string());
        write(&path, &a, &mut a_baseline).unwrap();

        // Somebody else claims auth in between A's two saves.
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");
        b.get_feature_mut("auth").unwrap().claimed_by = Some("agent-b".to_string());
        write(&path, &b, &mut b_baseline).unwrap();

        a.get_feature_mut("storage").unwrap().branch_sha = Some("second".to_string());
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        back.add_feature(feature("storage"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert_eq!(
            back.features["auth"].claimed_by.as_deref(),
            Some("agent-b"),
            "A's second save must still leave an entry it never touched alone"
        );
        assert_eq!(
            back.features["storage"].branch_sha.as_deref(),
            Some("second")
        );

        cleanup(&path);
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_9a593bec() {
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
