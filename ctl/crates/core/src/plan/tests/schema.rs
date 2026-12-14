    use super::*;

    /// A feature with every one of the authored fields populated, and
    /// every derived field populated too — with values that are *not* the zero
    /// value, so a derived field leaking into the file, or surviving a
    /// round trip, shows up as a difference rather than as a coincidence.
    ///
    /// The prose is deliberately awkward: a multi-line problem statement, a
    /// criterion whose first character is a space (a shape a bare YAML scalar
    /// cannot carry at all), and a one-liner that must stay a one-liner.
    fn populated_feature() -> Feature {
        Feature {
            archived_at: None,
            id: "plan-file-format".to_string(),
            problem: "The plan is one opaque binary blob.\nA diff shows `Binary \
                      files differ`, so nothing about the ledger is reviewable."
                .to_string(),
            branch_name: "feature/plan-file-format".to_string(),
            status: FeatureStatus::Coded,
            acceptance_criteria: vec![
                "The store is a directory of YAML files under its own git repo".to_string(),
                "  indented so the leading space is part of the value".to_string(),
                "Completed features live under archive/<YYYY>/<MM>/,\nand the month \
                 comes from completed_at rather than from the clock"
                    .to_string(),
            ],
            checklist: vec![
                ChecklistGroup {
                    id: "ordered-group".to_string(),
                    title: "Ship checklist".to_string(),
                    ordering: ChecklistOrdering::Ordered,
                    items: vec![
                        ChecklistItem {
                            id: "write-tests".to_string(),
                            text: "Write the round-trip tests\nboth directions".to_string(),
                            state: ChecklistItemState::Completed,
                            completed_by: Some("checklist-agent-a".to_string()),
                            completed_at: Some(1_755_820_800),
                            evidence: Some("crates/core/src/plan/tests/schema.rs".to_string()),
                        },
                        ChecklistItem {
                            id: "update-docs".to_string(),
                            text: "Update docs/architecture.md".to_string(),
                            state: ChecklistItemState::Pending,
                            completed_by: None,
                            completed_at: None,
                            evidence: None,
                        },
                    ],
                },
                ChecklistGroup {
                    id: "legacy-acceptance-criteria".to_string(),
                    title: "Acceptance Criteria (legacy)".to_string(),
                    ordering: ChecklistOrdering::Unordered,
                    items: vec![ChecklistItem {
                        id: "legacy-1".to_string(),
                        text: "  indented so the leading space is part of the value".to_string(),
                        state: ChecklistItemState::Completed,
                        completed_by: Some("checklist-agent-b".to_string()),
                        completed_at: Some(1_755_900_000),
                        evidence: Some("See PR #42\nand the linked test run.".to_string()),
                    }],
                },
            ],
            test_plan: vec![
                "cargo test -p forge-core plan::".to_string(),
                "A round trip over a fully populated feature\nis byte-stable both ways".to_string(),
            ],
            agent_handoff: "Start at crates/core/src/plan/yaml.rs.\nThe writer is proven \
                            before the schema is."
                .to_string(),
            dependencies: vec!["derive-merged-from-trunk".to_string()],
            kind: FeatureKind::DevScout,
            risk: 8,
            priority_rank: -2,
            barriers: vec!["after-storage".to_string()],
            external_dependencies: vec![
                crate::types::ExternalDependency {
                    reference: "web:login-page".to_string(),
                    evidence: None,
                },
                crate::types::ExternalDependency {
                    reference: "melt:deploy-api".to_string(),
                    evidence: Some("melt merged deploy-api at 1f2e3d".to_string()),
                },
            ],
            expected_touchpoints: vec![
                "crates/core/src/db.rs".to_string(),
                "crates/core/src/plan/".to_string(),
            ],
            test_surfaces: vec!["forge-core".to_string(), "forgectl".to_string()],
            adhoc: true,
            bumped_now: true,
            spec_quality: Some("good".to_string()),
            // Derived. None of these may reach a file, and none may come back
            // out of one.
            branch_sha: Some("cafebabe".to_string()),
            merge_commit: Some("deadbeef".to_string()),
            pending_merge: None,
            draft: true,
            mergeable: true,
            branch_behind: true,
            claimed_by: Some("session-7".to_string()),
            claim_override: None,
            claimed_at: Some(1_755_820_800),
            claim_holder: None,
            ci_checks_green: true,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 149,
            ci_tests_executed: 149,
            ci_tests_skipped: 0,
            ci_head_sha: Some("cafebabe".to_string()),
            ci_run_id: Some("20260823T141530Z-plan-file-format".to_string()),
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            ci_output: Some("test result: ok. 149 passed".to_string()),
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
            force_closes: Vec::new(),
        }
    }

    /// A group with all ten fields populated: both `GroupChild` variants, a
    /// nested parallel group, and the four fields §1's layout sketch forgets.
    fn populated_group() -> Group {
        Group {
            archived_at: None,
            id: "e2-storage".to_string(),
            name: "E2 · Storage".to_string(),
            goal: "Make the ledger a reviewable, mergeable git repository.\nEverything \
                   else in E4 is blocked on it."
                .to_string(),
            children: vec![
                GroupChild::Feature("plan-file-format".to_string()),
                GroupChild::Group("e2-storage-followups".to_string()),
                GroupChild::Feature("plan-write-lock".to_string()),
            ],
            depends_on: vec!["e1-model".to_string()],
            completion: CompletionRule::NOfM(2),
            scout_feature_id: Some("plan-file-format".to_string()),
            paths: Vec::new(),
        }
    }

    /// Round trip in both directions: the file renders, parses back to the
    /// same file, re-renders to the same bytes, and converts to a `Feature`
    /// that projects back to the same file again.
    #[test]
    fn a_fully_populated_feature_round_trips() {
        let feature = populated_feature();
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();

        let text = yaml::emit(&file).unwrap();
        let parsed = match read_feature_file(&text).unwrap() {
            FileRead::Current(f) => f,
            other => panic!("a file we just wrote must read as current: {:?}", other),
        };
        assert_eq!(parsed, file, "value-equal after a parse");
        assert_eq!(
            yaml::emit(&parsed).unwrap(),
            text,
            "byte-stable after a parse"
        );

        // And back through the model. Every authored field survives; the
        // derived ones are gone, which is the point.
        let back = parsed.into_feature("plan-file-format").unwrap();
        assert_eq!(back.problem, feature.problem);
        assert_eq!(back.acceptance_criteria, feature.acceptance_criteria);
        assert_eq!(back.checklist, feature.checklist);
        assert_eq!(back.test_plan, feature.test_plan);
        assert_eq!(back.agent_handoff, feature.agent_handoff);
        assert_eq!(back.kind, feature.kind);
        assert_eq!(back.risk, feature.risk);
        assert_eq!(back.priority_rank, feature.priority_rank);
        assert_eq!(back.spec_quality, feature.spec_quality);
        assert_eq!(back.adhoc, feature.adhoc);
        assert_eq!(back.bumped_now, feature.bumped_now);
        assert_eq!(back.dependencies, feature.dependencies);
        assert_eq!(back.expected_touchpoints, feature.expected_touchpoints);
        assert_eq!(back.test_surfaces, feature.test_surfaces);
        assert_eq!(back.branch_name, feature.branch_name);
        assert_eq!(
            FeatureFileV1::from_feature(&back, None).unwrap(),
            file,
            "the model round trip is lossless for everything a file carries"
        );

        // The prose rules reached the file rather than stopping at the helper.
        assert!(text.contains("problem: |-"), "{}", text);
        assert!(
            text.contains("- '  indented so the leading space is part of the value'"),
            "a leading space must survive, quoted:\n{}",
            text
        );
        assert!(
            text.contains("- 'cargo test -p forge-core plan::'"),
            "a one-line criterion must stay one line:\n{}",
            text
        );
    }

    #[test]
    fn a_fully_populated_group_round_trips() {
        let group = populated_group();
        let file = GroupFileV1::from_group(&group, None);

        let text = yaml::emit(&file).unwrap();
        let parsed = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g,
            other => panic!("a file we just wrote must read as current: {:?}", other),
        };
        assert_eq!(parsed, file, "value-equal after a parse");
        assert_eq!(
            yaml::emit(&parsed).unwrap(),
            text,
            "byte-stable after a parse"
        );

        let back = parsed.into_group("e2-storage").unwrap();
        assert_eq!(back.name, group.name);
        assert_eq!(back.goal, group.goal);
        assert_eq!(back.children, group.children, "both child variants");
        assert_eq!(back.depends_on, group.depends_on);
        assert_eq!(back.completion, group.completion);
        assert_eq!(back.scout_feature_id, group.scout_feature_id);
        assert_eq!(GroupFileV1::from_group(&back, None), file);

        // The shape of the two nested structures, pinned: a child is a
        // two-key row rather than a Rust variant name, the completion rule is
        // the CLI's own vocabulary, and an empty list is `[]` rather than a
        // bare key that reads back as null.
        assert!(
            text.contains("children:\n- kind: 'feature'\n  id: 'plan-file-format'\n"),
            "{}",
            text
        );
        assert!(
            text.contains("- kind: 'group'\n  id: 'e2-storage-followups'\n"),
            "{}",
            text
        );
        assert!(
            text.contains("completion:\n  rule: 'n-of-m'\n  count: 2\n"),
            "{}",
            text
        );
        let mut no_deps = group.clone();
        no_deps.depends_on.clear();
        let bare = yaml::emit(&GroupFileV1::from_group(&no_deps, None)).unwrap();
        assert!(bare.contains("depends_on: []\n"), "{}", bare);
    }

    /// An absent optional is written as `null` and read back as `None`.
    ///
    /// Worth its own test because the alternative — skipping the key — would
    /// make a plan file's key set depend on its values, so two features would
    /// stop being comparable in a diff and a hand-editor would have to know
    /// which keys are legal. Only the two archive keys are ever skipped.
    #[test]
    fn an_absent_optional_renders_as_null_and_reads_back() {
        let mut feature = populated_feature();
        feature.spec_quality = None;
        let text = yaml::emit(&FeatureFileV1::from_feature(&feature, None).unwrap()).unwrap();
        assert!(text.contains("\nspec_quality: null\n"), "{}", text);
        assert!(
            !text.contains("\noutcome:"),
            "an active file has no outcome: {}",
            text
        );
        assert!(!text.contains("\ncompleted_at:"), "{}", text);
        let back = match read_feature_file(&text).unwrap() {
            FileRead::Current(f) => f.into_feature("plan-file-format").unwrap(),
            other => panic!("{:?}", other),
        };
        assert_eq!(back.spec_quality, None);

        let mut group = populated_group();
        group.scout_feature_id = None;
        let text = yaml::emit(&GroupFileV1::from_group(&group, None)).unwrap();
        assert!(text.contains("\nscout_feature_id: null\n"), "{}", text);
        let back = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g.into_group("e2-storage").unwrap(),
            other => panic!("{:?}", other),
        };
        assert_eq!(back.scout_feature_id, None);
    }

    /// `paths` is optional both ways: an empty list is not written, a file
    /// without the key loads as owning nothing, and a populated list survives.
    #[test]
    fn group_paths_are_optional_and_round_trip() {
        let mut group = populated_group();
        group.paths = Vec::new();
        let text = yaml::emit(&GroupFileV1::from_group(&group, None)).unwrap();
        assert!(!text.contains("paths:"), "{}", text);
        let back = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g.into_group("e2-storage").unwrap(),
            other => panic!("{:?}", other),
        };
        assert!(back.paths.is_empty());

        group.paths = vec!["crates/core/**".to_string(), "docs".to_string()];
        let text = yaml::emit(&GroupFileV1::from_group(&group, None)).unwrap();
        assert!(text.contains("paths:"), "{}", text);
        let back = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g.into_group("e2-storage").unwrap(),
            other => panic!("{:?}", other),
        };
        assert_eq!(back.paths, group.paths);
    }

    /// The rendered file, pinned byte for byte.
    ///
    /// This is the test that notices a reordered key, a changed quoting rule
    /// or an upstream emitter default moving — none of which any round-trip
    /// test can see, because a round trip is happy with any format that is
    /// self-consistent. The fixture is checked in and is meant to be read: if
    /// this fails and the new output is genuinely better, update the fixture
    /// in the same commit and the diff shows exactly what changed about the
    /// ledger's shape.
    #[test]
    fn a_rendered_feature_matches_the_golden_file() {
        let file = FeatureFileV1::from_feature(&populated_feature(), None).unwrap();
        let golden = include_str!("../fixtures/golden-feature.yaml");
        assert_eq!(
            yaml::emit(&file).unwrap(),
            golden,
            "the rendered feature file no longer matches \
             crates/core/src/plan/fixtures/golden-feature.yaml"
        );
        assert_eq!(file.path(), PathBuf::from("features/plan-file-format.yaml"));
    }

    /// Determinism, which is load-bearing rather than tidy: `save()` diffs the
    /// render against the bytes on disk, so a `HashMap` iteration order
    /// leaking into the output would make every invocation find differences
    /// and commit churn over files someone may be mid-edit.
    #[test]
    fn rendering_the_same_database_twice_is_byte_identical() {
        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = "main".to_string();
        // Enough entities that a HashMap's iteration order is genuinely
        // unspecified, and ids whose insertion order is not their sort order.
        for n in 0..24 {
            let mut f = populated_feature();
            f.id = format!("feature-{:02}", (n * 7) % 24);
            f.branch_name = format!("feature/{}", f.id);
            db.add_feature(f);
        }
        for n in 0..8 {
            let mut g = populated_group();
            g.id = format!("group-{:02}", (n * 3) % 8);
            db.add_group(g);
        }
        let completed = CompletedAt::default();

        let dormant = Dormancy::default();
        let first = render(&db, &completed, &dormant).unwrap();
        let second = render(&db, &completed, &dormant).unwrap();
        assert_eq!(
            first, second,
            "the same database must render the same bytes"
        );
        assert_eq!(
            first.len(),
            24 + 8 + 2,
            "plan.yaml, .gitattributes, 24 features, 8 groups"
        );
        assert!(first.contains_key(&PathBuf::from("plan.yaml")));
        assert!(first.contains_key(&PathBuf::from(".gitattributes")));
        assert!(first.contains_key(&PathBuf::from("features/feature-07.yaml")));
        assert!(first.contains_key(&PathBuf::from("groups/group-03.yaml")));
    }

    /// An archived file is the active file plus exactly two keys, and it sits
    /// in the month its `completed_at` names — the two can never disagree
    /// because the path is computed from the key.
    #[test]
    fn an_archived_file_adds_exactly_two_keys() {
        let mut feature = populated_feature();
        feature.status = FeatureStatus::Merged;

        let active = yaml::emit(&FeatureFileV1::from_feature(&feature, None).unwrap()).unwrap();
        let file = FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap();
        let archived = yaml::emit(&file).unwrap();

        assert_eq!(
            file.path(),
            PathBuf::from("archive/2025/08/features/plan-file-format.yaml")
        );
        assert_eq!(
            archived,
            format!("{}outcome: 'merged'\ncompleted_at: 1755820800\n", active),
            "an archive move must add exactly `outcome` and `completed_at`"
        );

        // And the outcome is what carries merged-ness back, since nothing else
        // in the file does.
        let back = file.into_feature("plan-file-format").unwrap();
        assert_eq!(back.status, FeatureStatus::Merged);

        let mut wontfix = populated_feature();
        wontfix.status = FeatureStatus::Wontfix;
        let file = FeatureFileV1::from_feature(&wontfix, Some(1_767_225_600)).unwrap();
        assert_eq!(file.outcome.as_deref(), Some("wontfix"));
        assert_eq!(
            file.path(),
            PathBuf::from("archive/2026/01/features/plan-file-format.yaml")
        );
        assert_eq!(
            file.into_feature("plan-file-format").unwrap().status,
            FeatureStatus::Wontfix
        );

        // A group has no status of its own; being archived is its outcome.
        let group = GroupFileV1::from_group(&populated_group(), Some(1_755_820_800));
        assert_eq!(group.outcome.as_deref(), Some("merged"));
        assert_eq!(
            group.path(),
            PathBuf::from("archive/2025/08/groups/e2-storage.yaml")
        );
    }

    #[test]
    fn a_guessed_completion_is_persisted_and_old_files_default_to_established() {
        let mut feature = populated_feature();
        feature.status = FeatureStatus::Merged;
        let file = FeatureFileV1::from_feature_with_completion(
            &feature,
            Some(1_755_820_800),
            true,
        )
        .unwrap();
        let text = yaml::emit(&file).unwrap();
        assert!(text.contains("completion_guessed: true\n"), "{text}");
        let parsed = match read_feature_file(&text).unwrap() {
            FileRead::Current(file) => file,
            other => panic!("a current file must remain current: {other:?}"),
        };
        assert!(parsed.completion_guessed);

        let old = text
            .replace("format_version: 6", "format_version: 1")
            .replace("completion_guessed: true\n", "");
        let upgraded = match read_feature_file(&old).unwrap() {
            FileRead::Upgraded(file) => file,
            other => panic!("a v1 file must upgrade: {other:?}"),
        };
        assert!(!upgraded.completion_guessed);
    }

    /// Archiving a feature that is not done is refused rather than written:
    /// a file in the archive with no outcome comes back from the next load as
    /// `Proposed`, which is the exact shape of the three wipes.
    #[test]
    fn a_feature_that_is_not_done_cannot_be_archived() {
        let feature = populated_feature(); // Coded
        let err = FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap_err();
        assert!(err.contains("cannot be archived"), "{}", err);
        assert!(err.contains("coded"), "{}", err);
    }

    #[test]
    fn utc_year_month_is_exact_at_the_awkward_days() {
        assert_eq!(utc_year_month(0), (1970, 1));
        // 2024-02-29T23:59:59Z — a leap day, and the last second of it.
        assert_eq!(utc_year_month(1_709_251_199), (2024, 2));
        // 2024-03-01T00:00:00Z — the following second.
        assert_eq!(utc_year_month(1_709_251_200), (2024, 3));
        // 2025-12-31T23:59:59Z and the new year one second later.
        assert_eq!(utc_year_month(1_767_225_599), (2025, 12));
        assert_eq!(utc_year_month(1_767_225_600), (2026, 1));
    }

    #[test]
    fn exact_instants_include_the_second_in_utc() {
        assert_eq!(instant_label(0), "1970-01-01T00:00:00Z");
        assert_eq!(instant_label(1_709_251_199), "2024-02-29T23:59:59Z");
    }

    /// The day component the CI log layout partitions on, at the same days the
    /// month test picks — plus the round trip, because a partition directory
    /// name is turned back into a timestamp every time retention decides
    /// whether that day is past the horizon.
    #[test]
    fn utc_year_month_day_is_exact_at_the_awkward_days() {
        assert_eq!(utc_year_month_day(0), (1970, 1, 1));
        // 2024-02-29T23:59:59Z — a leap day, and the last second of it.
        assert_eq!(utc_year_month_day(1_709_251_199), (2024, 2, 29));
        // 2024-03-01T00:00:00Z — the following second.
        assert_eq!(utc_year_month_day(1_709_251_200), (2024, 3, 1));
        // 2025-12-31T23:59:59Z and the new year one second later.
        assert_eq!(utc_year_month_day(1_767_225_599), (2025, 12, 31));
        assert_eq!(utc_year_month_day(1_767_225_600), (2026, 1, 1));
    }

    /// A year out of any calendar's reach comes from a *directory name*, not
    /// from a date: `logs/ci/<YYYY>/<MM>/<DD>` is a path anybody can create,
    /// and the era multiplication used to overflow on it — a panic in a debug
    /// build, and in release a wrap to a timestamp near zero, which reads as
    /// "older than every horizon" to the code deciding what to delete.
    #[test]
    fn day_start_saturates_rather_than_overflowing_on_an_impossible_year() {
        assert_eq!(day_start(i64::MAX, 1, 1), u64::MAX);
        assert_eq!(day_start(i64::MIN, 12, 31), 0);
        // A year before the epoch has no place in an archive or a log root, so
        // it clamps rather than going negative.
        assert_eq!(day_start(-5, 1, 1), 0);
        assert_eq!(day_start(1969, 12, 31), 0);
        assert_eq!(day_start(1970, 1, 1), 0);
    }

    /// `day_start` is the inverse of `utc_year_month_day`, and the two meet on
    /// every day of a leap year and of the year after it — a partition whose
    /// name did not survive the round trip would be pruned as some other day.
    #[test]
    fn day_start_round_trips_through_every_day_of_two_years() {
        // 2024-01-01T00:00:00Z, chosen so the walk crosses a leap day, a
        // month end and a year end without a calendar to consult.
        let mut at = 1_704_067_200;
        let end = at + 731 * 86_400;
        while at < end {
            let (year, month, day) = utc_year_month_day(at);
            assert_eq!(
                day_start(year, month, day),
                at,
                "{:04}-{:02}-{:02} did not round trip",
                year,
                month,
                day
            );
            at += 86_400;
        }
    }

    /// `month_start` is `day_start` on the first of the month, and the month
    /// helpers still answer what they answered before the day was extracted
    /// out of them.
    #[test]
    fn month_start_is_the_first_day_of_its_month() {
        assert_eq!(month_start(2024, 2), day_start(2024, 2, 1));
        assert_eq!(utc_year_month(month_start(2024, 2)), (2024, 2));
        assert_eq!(utc_year_month_day(month_start(2026, 1)), (2026, 1, 1));
        // Before the epoch there is nothing to name, and both clamp alike.
        assert_eq!(day_start(1969, 12, 31), 0);
    }

    /// No derived field appears in a plan file, in either direction. Grepping
    /// the rendered bytes is a blunt instrument and that is why it is used:
    /// it fails if someone adds a key to the struct, and it fails for a key
    /// nobody thought to write an assertion about.
    #[test]
    fn no_derived_field_reaches_a_plan_file() {
        let mut feature = populated_feature();
        feature.status = FeatureStatus::Merged;
        let text = yaml::emit(&FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap())
            .unwrap();
        for derived in [
            "status:",
            "branch_sha",
            "merge_commit",
            "draft",
            "mergeable",
            "branch_behind",
            "claimed_by",
            "claimed_at",
            "ci_",
            "review_",
            "cafebabe",
            "deadbeef",
            "session-7",
        ] {
            assert!(
                !text.contains(derived),
                "derived state '{}' reached a plan file:\n{}",
                derived,
                text
            );
        }

        // The other direction: a file cannot put derived state back.
        let back = FeatureFileV1::from_feature(&feature, None)
            .unwrap()
            .into_feature("plan-file-format")
            .unwrap();
        assert_eq!(back.branch_sha, None);
        assert_eq!(back.merge_commit, None);
        assert!(!back.draft);
        assert!(!back.mergeable);
        assert!(!back.branch_behind);
        assert_eq!(back.claimed_by, None);
        assert_eq!(back.claimed_at, None);
        assert!(!back.ci_checks_green);
        assert_eq!(back.ci_tests_collected, 0);
        assert_eq!(back.ci_tests_executed, 0);
        assert_eq!(back.ci_head_sha, None);
        assert_eq!(back.ci_run_id, None);
        assert_eq!(back.ci_output, None);
        assert_eq!(
            back.status,
            FeatureStatus::Proposed,
            "an active file says nothing about status; recompute_status does"
        );
    }

    /// A body `id` that disagrees with the file name is a hard error, not a
    /// silent rename: the feature would come back under a new id and every
    /// `dependencies` entry naming the old one would dangle.
    #[test]
    fn a_body_id_that_disagrees_with_the_file_name_is_refused() {
        let file = FeatureFileV1::from_feature(&populated_feature(), None).unwrap();
        let err = file.into_feature("plan-file-formatt").unwrap_err();
        assert!(err.contains("plan-file-formatt"), "{}", err);
        assert!(err.contains("plan-file-format'"), "{}", err);
        assert!(err.contains("must agree"), "{}", err);

        let group = GroupFileV1::from_group(&populated_group(), None);
        let err = group.into_group("e2-store").unwrap_err();
        assert!(err.contains("e2-store"), "{}", err);
        assert!(err.contains("must agree"), "{}", err);
    }

    /// A hand-written file with no `format_version` is the v0 ancestor: it
    /// loads, every absent key defaults, and what comes out is stamped at the
    /// current version so the next save writes it forward.
    #[test]
    fn a_v0_feature_file_upgrades_forward() {
        let text = "id: 'old-feature'\n\
                    problem: 'written before format_version existed'\n\
                    branch_name: 'feature/old-feature'\n\
                    risk: 3\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Upgraded(f) => f,
            other => panic!("a file with no format_version is v0: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        assert_eq!(file.kind, "feature", "a missing kind defaults, not errors");
        assert!(file.acceptance_criteria.is_empty());
        assert_eq!(file.spec_quality, None);
        assert!(!file.adhoc);
        let feature = file.into_feature("old-feature").unwrap();
        assert_eq!(feature.kind, FeatureKind::Feature);
        assert_eq!(feature.risk, 3);

        // Same for a group, whose missing completion rule takes the default
        // every group created by `add_group_simple` already has.
        let text = "format_version: 0\nid: 'old-group'\nname: 'Old'\n";
        let file = match read_group_file(text).unwrap() {
            FileRead::Upgraded(g) => g,
            other => panic!("format_version 0 is v0: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        let group = file.into_group("old-group").unwrap();
        assert_eq!(group.completion, CompletionRule::AllChildrenDone);
        assert!(group.children.is_empty());
    }

    /// Criterion 4: a plan file that predates the checklist model — the v0
    /// ancestor here, carrying `acceptance_criteria` and no `checklist` key
    /// at all — still loads, and its prose criteria read as a checklist
    /// (one default `Unordered` group, one pending item per criterion,
    /// verbatim text) the moment something asks
    /// [`Feature::effective_checklist`] for it. `checklist` on the loaded
    /// `Feature` itself stays empty: see [`FeatureFileV1::into_feature`]'s
    /// doc comment for why the synthesis is on-demand rather than written
    /// back at load.
    #[test]
    fn a_v0_feature_files_prose_criteria_read_as_a_default_checklist() {
        let text = "id: 'old-feature'\n\
                    problem: 'written before the checklist model existed'\n\
                    branch_name: 'feature/old-feature'\n\
                    risk: 3\n\
                    acceptance_criteria:\n\
                    - 'first criterion'\n\
                    - 'second criterion'\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Upgraded(f) => f,
            other => panic!("a file with no format_version is v0: {:?}", other),
        };
        assert!(
            file.checklist.is_empty(),
            "a v0 file has no checklist key to read"
        );
        let feature = file.into_feature("old-feature").unwrap();
        assert!(
            feature.checklist.is_empty(),
            "the raw field stays empty until a checklist command actually acts on it"
        );

        let effective = feature.effective_checklist();
        assert_eq!(effective.len(), 1);
        let group = &effective[0];
        assert_eq!(group.id, crate::types::LEGACY_CHECKLIST_GROUP_ID);
        assert_eq!(group.ordering, ChecklistOrdering::Unordered);
        assert_eq!(
            group
                .items
                .iter()
                .map(|i| i.text.as_str())
                .collect::<Vec<_>>(),
            vec!["first criterion", "second criterion"],
            "no criterion text is lost or reworded"
        );
        assert!(
            group.items.iter().all(|i| !i.is_complete()),
            "nothing is fabricated as already done"
        );
    }

    /// The same guarantee for a file already at the *current* format
    /// version, which is the ordinary case right after upgrading to this
    /// feature: every existing feature file has the current `format_version` already
    /// and simply has never had a `checklist:` key written. `#[serde(default)]`
    /// on [`FeatureFileV1::checklist`] is what makes this parse as
    /// `FileRead::Current` rather than falling back to the v0 ancestor.
    #[test]
    fn a_current_version_file_with_no_checklist_key_still_reads_its_criteria() {
        let text = "format_version: 6\n\
                    id: 'old-feature'\n\
                    problem: 'a feature that predates the checklist key'\n\
                    branch_name: 'feature/old-feature'\n\
                    kind: 'feature'\n\
                    risk: 3\n\
                    spec_quality: null\n\
                    adhoc: false\n\
                    bumped_now: false\n\
                    dependencies: []\n\
                    acceptance_criteria:\n\
                    - 'only criterion'\n\
                    test_plan: []\n\
                    agent_handoff: ''\n\
                    expected_touchpoints: []\n\
                    test_surfaces: []\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Current(f) => f,
            other => panic!("a format_version 2 file is current: {:?}", other),
        };
        assert!(file.checklist.is_empty());
        let feature = file.into_feature("old-feature").unwrap();
        let effective = feature.effective_checklist();
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].items[0].text, "only criterion");
    }

    /// A newer file loads. That is criterion 7 in one test: a version bump
    /// never refuses to load again — unknown keys are ignored and missing ones
    /// default. What a newer file loses is only the right to be rewritten,
    /// which the store enforces elsewhere by refusing to save.
    #[test]
    fn a_newer_feature_file_still_loads() {
        let mut text =
            yaml::emit(&FeatureFileV1::from_feature(&populated_feature(), None).unwrap())
                .unwrap()
                .replace("format_version: 6", "format_version: 99");
        text.push_str("owner: 'someone'\nblast_radius: 4\n");

        match read_feature_file(&text).unwrap() {
            FileRead::Newer {
                file,
                format_version,
            } => {
                assert_eq!(format_version, 99);
                assert_eq!(file.id, "plan-file-format");
                assert_eq!(file.risk, 8);
            }
            other => panic!("a newer file must load: {:?}", other),
        }
    }

    /// A newer file the current reader cannot make sense of is skipped with
    /// its diagnostic, not refused — one unreadable future file must not take
    /// the whole plan down with it.
    #[test]
    fn a_newer_file_that_cannot_be_read_is_skipped_with_its_diagnostic() {
        let text = "format_version: 99\nid: 'x'\nrisk: 'not a number'\n";
        match read_feature_file(text).unwrap() {
            FileRead::Unreadable {
                format_version,
                diagnostic,
            } => {
                assert_eq!(format_version, 99);
                assert!(
                    diagnostic.contains("-->") && diagnostic.contains('^'),
                    "the caret diagnostic must survive verbatim:\n{}",
                    diagnostic
                );
            }
            other => panic!("an unreadable future file is skipped: {:?}", other),
        }
    }

    /// A newer file whose *syntax* this reader refuses is skipped, not refused.
    ///
    /// The reader options are deliberately stricter than YAML itself — merge
    /// keys are an error, duplicate keys are an error, aliases are bounded,
    /// `yes` is not a boolean — and a v2 writer is under no obligation to
    /// avoid any of that. Probing the version with those same strict options
    /// meant a newer file using one of them never got as far as being
    /// recognised as newer: the probe returned `Err`, the load refused, and
    /// the whole plan — every untouched feature in it — became unreadable
    /// until somebody hand-edited the store. That is criterion 7 broken by
    /// exactly the case it was written for, so the version has to be
    /// established before the file is judged.
    #[test]
    fn a_newer_file_this_reader_calls_bad_syntax_is_still_recognised_as_newer() {
        let text = "format_version: 99\nid: 'x'\ndefaults: &d\n  a: 'x'\nextra:\n  <<: *d\n";
        // The strict reader must genuinely refuse this, or the test proves
        // nothing about the probe.
        assert!(
            yaml::parse::<FeatureFileV1>(text).is_err(),
            "the pinned reader is supposed to reject a merge key"
        );

        match read_feature_file(text).unwrap() {
            FileRead::Unreadable {
                format_version,
                diagnostic,
            } => {
                assert_eq!(format_version, 99);
                assert!(!diagnostic.is_empty());
            }
            other => panic!("a newer file must never take the plan down: {:?}", other),
        }

        // The same file at a version this build owns is corruption, and still
        // refuses. "Skip it" is a licence a newer version earns, not one that
        // bad syntax earns.
        let ours = text.replace("format_version: 99", "format_version: 6");
        assert!(
            read_feature_file(&ours).is_err(),
            "a merge key at our own version is corruption, not a skip"
        );
    }

    /// Corruption at a version we own is the one case that returns `Err`, so
    /// the whole load refuses rather than handing back a partial plan that the
    /// next save would write out as the truth.
    #[test]
    fn a_corrupt_file_at_our_own_version_is_an_error() {
        let err = read_feature_file("format_version: 6\nid: 'x'\nrisk: [1, 2\n").unwrap_err();
        assert!(
            err.contains("-->") && err.contains('^'),
            "the caret diagnostic must survive verbatim:\n{}",
            err
        );
    }

    #[test]
    fn plan_yaml_round_trips_and_tolerates_an_ancestor() {
        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = "trunk".to_string();
        let text = yaml::emit(&PlanFile::from_database(&db)).unwrap();
        assert_eq!(
            text,
            "format_version: 6\nci_command: 'cargo test --workspace'\ndefault_branch: 'trunk'\n"
        );

        let mut back = Database::new();
        match read_plan_file(&text).unwrap() {
            FileRead::Current(p) => p.apply(&mut back),
            other => panic!("{:?}", other),
        }
        assert_eq!(back.ci_command, db.ci_command);
        assert_eq!(back.default_branch, db.default_branch);

        // An ancestor with neither key set means "unset", which is what an
        // absent plan.yaml means too — so `effective_default_branch` still
        // answers "main".
        let mut empty = Database::new();
        match read_plan_file("ci_command: 'make'\n").unwrap() {
            FileRead::Upgraded(p) => p.apply(&mut empty),
            other => panic!("{:?}", other),
        }
        assert_eq!(empty.ci_command, "make");
        assert_eq!(empty.effective_default_branch(), "main");
    }

    /// The completion rule survives all three shapes, and `n-of-m` without an
    /// `n` is refused rather than silently becoming "all".
    #[test]
    fn completion_rules_round_trip() {
        for rule in [
            CompletionRule::AllChildrenDone,
            CompletionRule::AnyChildDone,
            CompletionRule::NOfM(3),
        ] {
            let spec = CompletionSpec::from_rule(rule);
            assert_eq!(spec.clone().into_rule().unwrap(), rule);
            assert_eq!(
                spec.count.is_some(),
                matches!(rule, CompletionRule::NOfM(_))
            );
        }
        let err = CompletionSpec {
            rule: "n-of-m".to_string(),
            count: None,
        }
        .into_rule()
        .unwrap_err();
        assert!(err.contains("needs a `count`"), "{}", err);
        let err = CompletionSpec {
            rule: "most".to_string(),
            count: None,
        }
        .into_rule()
        .unwrap_err();
        assert!(err.contains("unknown completion rule"), "{}", err);
    }

    #[test]
    fn an_unknown_child_kind_is_refused() {
        let file = GroupFileV1 {
            children: vec![ChildRef {
                kind: "release".to_string(),
                id: "x".to_string(),
            }],
            ..GroupFileV1::from_group(&populated_group(), None)
        };
        let err = file.into_group("e2-storage").unwrap_err();
        assert!(err.contains("unknown child kind: release"), "{}", err);
    }

    /// The id charset, pinned from both directions.
    ///
    /// The accepting half matters as much as the rejecting half: every id in
    /// the live 77-entity ledger is kebab-case, and a rule tightened past that
    /// would refuse to save the real plan.
    #[test]
    fn an_entity_id_must_be_one_ordinary_file_name() {
        for good in [
            "plan-file-format",
            "e2-storage",
            "a",
            "v1.2",
            "under_score",
            "9lives",
        ] {
            validate_entity_id("feature", good)
                .unwrap_or_else(|e| panic!("'{good}' should be a usable id: {e}"));
        }
        for bad in [
            "",
            ".",
            "..",
            "../../pwned",
            "sub/nested",
            "back\\slash",
            ".hidden",
            "-flag",
            "with space",
            "quote'd",
            "new\nline",
        ] {
            assert!(
                validate_entity_id("feature", bad).is_err(),
                "'{bad}' must not be a usable id"
            );
        }
    }

    // --- priority_rank and the format version 2 -> 3 bump ---

    /// Old -> new: a file written at format version 2 has no `priority_rank`
    /// key. It reads through the ancestor, upgrades forward, and the feature
    /// comes back at rank 0 — the rank every feature had before the key.
    #[test]
    fn a_v2_feature_file_upgrades_forward_at_rank_zero() {
        let text = "format_version: 2\n\
                    id: 'pre-rank'\n\
                    problem: 'written before priority_rank existed'\n\
                    branch_name: 'feature/pre-rank'\n\
                    kind: 'feature'\n\
                    risk: 4\n\
                    spec_quality: null\n\
                    adhoc: false\n\
                    bumped_now: true\n\
                    parallel_safe: false\n\
                    parallel_group: null\n\
                    dependencies: []\n\
                    acceptance_criteria: []\n\
                    test_plan: []\n\
                    agent_handoff: ''\n\
                    expected_touchpoints: []\n\
                    test_surfaces: []\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Upgraded(f) => f,
            other => panic!("a v2 file must upgrade forward: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        assert_eq!(file.priority_rank, 0);
        let feature = file.into_feature("pre-rank").unwrap();
        assert_eq!(feature.priority_rank, 0);
        assert_eq!(feature.risk, 4, "the keys that were there still read");
        assert!(feature.bumped_now);
    }

    /// New -> old: a file from a *later* format version that carries a rank
    /// still loads on this build, rank included, and a file at this build's
    /// version written without the key loads as current at rank 0.
    #[test]
    fn a_newer_file_with_a_rank_loads_here_and_keeps_its_rank() {
        let feature = Feature {
            priority_rank: 7,
            ..populated_feature()
        };
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = yaml::emit(&file).unwrap();
        assert!(text.contains("priority_rank: 7\n"), "{text}");

        let newer = text
            .replace("format_version: 6", "format_version: 99")
            .replace("priority_rank: 7\n", "priority_rank: 7\nblast_radius: 2\n");
        match read_feature_file(&newer).unwrap() {
            FileRead::Newer {
                file,
                format_version,
            } => {
                assert_eq!(format_version, 99);
                assert_eq!(file.priority_rank, 7);
                assert_eq!(file.into_feature("plan-file-format").unwrap().priority_rank, 7);
            }
            other => panic!("a newer file must load: {:?}", other),
        }

        let without_key = text.replace("priority_rank: 7\n", "");
        match read_feature_file(&without_key).unwrap() {
            FileRead::Current(file) => assert_eq!(file.priority_rank, 0),
            other => panic!("a current file without the key is current: {:?}", other),
        }
    }

    /// A negative rank is a legal rank, and it round-trips byte-stably.
    #[test]
    fn a_negative_rank_round_trips_through_the_file() {
        let feature = Feature {
            priority_rank: -12,
            ..populated_feature()
        };
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = yaml::emit(&file).unwrap();
        assert!(text.contains("priority_rank: -12\n"), "{text}");
        let parsed = match read_feature_file(&text).unwrap() {
            FileRead::Current(f) => f,
            other => panic!("{other:?}"),
        };
        assert_eq!(parsed, file);
        assert_eq!(yaml::emit(&parsed).unwrap(), text);
        assert_eq!(parsed.into_feature("plan-file-format").unwrap().priority_rank, -12);
    }

    // --- Milestone barriers ---

    /// A barrier file round-trips, with the prerequisite set rendered sorted
    /// and distinct, and reads back byte-stably.
    #[test]
    fn a_barrier_file_round_trips() {
        let barrier = Barrier::new(
            "after-storage",
            "after the storage phase",
            ["zeta", "alpha", "alpha"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        );
        let file = BarrierFile::from_barrier(&barrier);
        assert_eq!(file.path(), PathBuf::from("barriers/after-storage.yaml"));
        let text = yaml::emit(&file).unwrap();
        assert_eq!(
            text,
            "format_version: 6\nid: 'after-storage'\nname: 'after the storage phase'\n\
             prerequisites:\n- 'alpha'\n- 'zeta'\ncondition: 'all-complete'\n"
        );
        let read = match read_barrier_file(&text).unwrap() {
            FileRead::Current(f) => f,
            other => panic!("a current file is current: {:?}", other),
        };
        assert_eq!(read.into_barrier("after-storage").unwrap(), barrier);

        // New -> old: a later version with keys this build has no name for
        // still loads here, and the store will not rewrite it.
        let newer = text
            .replace("format_version: 6", "format_version: 99")
            .replace("condition: 'all-complete'\n", "condition: 'all-complete'\nphase: 2\n");
        match read_barrier_file(&newer).unwrap() {
            FileRead::Newer {
                file,
                format_version,
            } => {
                assert_eq!(format_version, 99);
                assert_eq!(file.into_barrier("after-storage").unwrap(), barrier);
            }
            other => panic!("a newer file must load: {:?}", other),
        }
        // A body id that disagrees with the file name is refused, like a
        // feature's or a group's.
        match read_barrier_file(&text).unwrap() {
            FileRead::Current(f) => assert!(f.into_barrier("elsewhere").is_err()),
            other => panic!("{:?}", other),
        }
        // A condition this build does not know is a plan-file error.
        let odd = text.replace("'all-complete'", "'some'");
        match read_barrier_file(&odd).unwrap() {
            FileRead::Current(f) => assert!(f.into_barrier("after-storage").is_err()),
            other => panic!("{:?}", other),
        }
    }

    /// Old -> new: a v3 feature file has no `barriers` key and upgrades
    /// forward waiting on nothing, with every key that was there still read.
    #[test]
    fn a_v3_feature_file_upgrades_forward_waiting_on_no_barrier() {
        let text = "format_version: 3\n\
                    id: 'pre-barrier'\n\
                    problem: 'written before barriers existed'\n\
                    branch_name: 'feature/pre-barrier'\n\
                    kind: 'feature'\n\
                    risk: 4\n\
                    priority_rank: -3\n\
                    spec_quality: null\n\
                    adhoc: false\n\
                    bumped_now: false\n\
                    parallel_safe: false\n\
                    parallel_group: null\n\
                    dependencies: []\n\
                    acceptance_criteria: []\n\
                    test_plan: []\n\
                    agent_handoff: ''\n\
                    expected_touchpoints: []\n\
                    test_surfaces: []\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Upgraded(f) => f,
            other => panic!("a v3 file must upgrade forward: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        assert!(file.barriers.is_empty());
        let feature = file.into_feature("pre-barrier").unwrap();
        assert!(feature.barriers.is_empty());
        assert_eq!(feature.priority_rank, -3, "the keys that were there still read");
    }

    /// New -> old for the feature file: a later version carrying `barriers`
    /// loads here with them, and a current file without the key is current
    /// and waits on nothing.
    #[test]
    fn a_newer_feature_file_with_barriers_keeps_them() {
        let feature = Feature {
            barriers: vec!["m1".to_string(), "m2".to_string()],
            ..populated_feature()
        };
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = yaml::emit(&file).unwrap();
        assert!(text.contains("barriers:\n- 'm1'\n- 'm2'\n"), "{text}");
        let newer = text.replace("format_version: 6", "format_version: 99");
        match read_feature_file(&newer).unwrap() {
            FileRead::Newer { file, .. } => {
                assert_eq!(
                    file.into_feature("plan-file-format").unwrap().barriers,
                    vec!["m1".to_string(), "m2".to_string()]
                );
            }
            other => panic!("a newer file must load: {:?}", other),
        }
        let without_key = text.replace("barriers:\n- 'm1'\n- 'm2'\n", "");
        match read_feature_file(&without_key).unwrap() {
            FileRead::Current(file) => assert!(file.barriers.is_empty()),
            other => panic!("a current file without the key is current: {:?}", other),
        }
    }

    /// `render` writes every barrier into its own file family, beside the
    /// features and groups, and never into the archive.
    #[test]
    fn render_writes_barriers_in_their_own_family() {
        let mut db = Database::new();
        let feature = populated_feature();
        db.features.insert(feature.id.clone(), feature);
        db.barriers.insert(
            "after-storage".to_string(),
            Barrier::new(
                "after-storage",
                "after storage",
                ["plan-file-format".to_string()].into_iter().collect(),
            ),
        );
        let out = render(&db, &CompletedAt::default(), &Dormancy::default()).unwrap();
        let text = &out[&PathBuf::from("barriers/after-storage.yaml")];
        assert!(text.contains("- 'plan-file-format'\n"), "{text}");
        assert!(!out.keys().any(|p| p.starts_with("archive") && p.to_string_lossy().contains("barriers")));
        let mut bad = Database::new();
        bad.barriers.insert(
            "../x".to_string(),
            Barrier::new("../x", "x", BTreeSet::new()),
        );
        assert!(render(&bad, &CompletedAt::default(), &Dormancy::default()).is_err());
    }

    // --- format version 5 -> 6: the retired parallel keys -------------------

    /// A v5 feature file as 0.20.0 wrote it, holding both retired keys.
    const V5_FEATURE: &str = "format_version: 5\n\
                              id: 'old'\n\
                              problem: 'written by forgectl 0.20.0'\n\
                              branch_name: 'feature/old'\n\
                              kind: 'feature'\n\
                              risk: 3\n\
                              spec_quality: null\n\
                              adhoc: false\n\
                              bumped_now: false\n\
                              parallel_safe: false\n\
                              parallel_group: 'x'\n\
                              dependencies: []\n\
                              acceptance_criteria:\n\
                              - 'it still loads'\n\
                              test_plan: []\n\
                              agent_handoff: ''\n\
                              expected_touchpoints:\n\
                              - 'src/old.rs'\n\
                              test_surfaces: []\n";

    /// A v5 group file holding all three retired group keys.
    const V5_GROUP: &str = "format_version: 5\n\
                            id: 'g'\n\
                            name: 'G'\n\
                            goal: 'one at a time'\n\
                            children:\n\
                            - kind: 'feature'\n\
                            \x20 id: 'old'\n\
                            depends_on: []\n\
                            completion:\n\
                            \x20 rule: 'all'\n\
                            parallelizable: false\n\
                            serialization_reason: 'every feature here rewrites db.rs'\n\
                            parallel_groups:\n\
                            - name: 'wave-1'\n\
                            \x20 feature_ids:\n\
                            \x20 - 'old'\n\
                            \x20 depends_on: []\n\
                            scout_feature_id: null\n";

    /// The five keys format version 6 removed (owner decisions of 12
    /// November 2026, `ctl/docs/decisions.md`).
    const RETIRED_KEYS: [&str; 5] = [
        "parallel_safe",
        "parallel_group",
        "parallelizable",
        "serialization_reason",
        "parallel_groups",
    ];

    fn assert_no_retired_key(text: &str) {
        for key in RETIRED_KEYS {
            assert!(
                !text.contains(&format!("\n{key}:")),
                "a v6 file carries no {key} key:\n{text}"
            );
        }
    }

    /// The migration, in the plan store's own convention: a v5 feature file
    /// holding `parallel_safe` and `parallel_group`, and a v5 group file
    /// holding `parallelizable`, `serialization_reason` and `parallel_groups`,
    /// read through the ancestors as `Upgraded` with every retired key
    /// dropped and every other key kept. What they render to is
    /// `format_version: 6` with none of the five keys, and a v6 file round
    /// trips byte-stable. The second feature file is the same v5 file with
    /// `parallel_safe` already deleted by hand: the ancestor must not need
    /// the key, so an operator who removes it early is not locked out.
    /// Defeat target: make `parallel_safe` a required key of `FeatureFileV0`
    /// and the second half of this test fails.
    #[test]
    fn a_v5_file_upgrades_to_v6_with_the_retired_parallel_keys_dropped() {
        for text in [
            V5_FEATURE.to_string(),
            V5_FEATURE.replace("parallel_safe: false\n", ""),
        ] {
            let file = match read_feature_file(&text).unwrap() {
                FileRead::Upgraded(f) => f,
                other => panic!("a v5 file must upgrade forward: {:?}", other),
            };
            assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
            assert_eq!(PLAN_FORMAT_VERSION, 6);
            let written = yaml::emit(&file).unwrap();
            assert!(written.starts_with("format_version: 6\n"), "{written}");
            assert_no_retired_key(&written);
            match read_feature_file(&written).unwrap() {
                FileRead::Current(again) => {
                    assert_eq!(again, file);
                    assert_eq!(yaml::emit(&again).unwrap(), written, "byte-stable at v6");
                }
                other => panic!("a v6 file reads as current: {:?}", other),
            }
            let feature = file.into_feature("old").unwrap();
            assert_eq!(feature.acceptance_criteria, vec!["it still loads".to_string()]);
            assert_eq!(feature.expected_touchpoints, vec!["src/old.rs".to_string()]);
        }

        let group = match read_group_file(V5_GROUP).unwrap() {
            FileRead::Upgraded(g) => g,
            other => panic!("a v5 group file must upgrade forward: {:?}", other),
        };
        let written = yaml::emit(&group).unwrap();
        assert!(written.starts_with("format_version: 6\n"), "{written}");
        assert_no_retired_key(&written);
        match read_group_file(&written).unwrap() {
            FileRead::Current(again) => {
                assert_eq!(again, group);
                assert_eq!(yaml::emit(&again).unwrap(), written, "byte-stable at v6");
            }
            other => panic!("a v6 group file reads as current: {:?}", other),
        }
        let group = group.into_group("g").unwrap();
        assert_eq!(group.goal, "one at a time");
        assert_eq!(group.children, vec![GroupChild::Feature("old".to_string())]);
    }

    /// The save that follows a load of a v5 store writes v6 files without the
    /// retired keys: the upgrade is not only in memory.
    #[test]
    fn the_save_after_loading_a_v5_store_writes_v6_files_without_the_retired_keys() {
        let _guard = crate::plan::test_support::lock_process_env();
        let root = std::env::temp_dir().join(crate::plan::test_support::scratch_name(
            "forgectl-plan-v5-to-v6",
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("proj.plan");

        // A real store first, so the files below sit in a git checkout.
        let mut db = Database::new();
        db.default_branch = "no-such-trunk-in-a-test".to_string();
        let mut seed = crate::types::Feature::archived_stub("seed", 0);
        seed.archived_at = None;
        seed.status = FeatureStatus::Specced;
        seed.problem = "seed".to_string();
        seed.branch_name = "feature/seed".to_string();
        db.add_feature(seed);
        db.save(&store).expect("the first save creates the store");

        std::fs::create_dir_all(store.join("groups")).unwrap();
        std::fs::write(store.join("features/old.yaml"), V5_FEATURE).unwrap();
        std::fs::write(store.join("groups/g.yaml"), V5_GROUP).unwrap();
        for args in [
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "a v5 feature and group, as 0.20.0 wrote them"],
        ] {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&store)
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }

        let mut db = Database::load(&store).expect("a v5 store loads");
        db.default_branch = "no-such-trunk-in-a-test".to_string();
        assert!(db.features.contains_key("old") && db.groups.contains_key("g"));
        db.save(&store).expect("the save after the load lands");

        for path in ["features/old.yaml", "groups/g.yaml"] {
            let text = std::fs::read_to_string(store.join(path)).unwrap();
            assert!(text.starts_with("format_version: 6\n"), "{path}:\n{text}");
            assert_no_retired_key(&text);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The feature-file version dispatch of forgectl 0.23.0 (c67338048),
    /// frozen: the probe, the two readings of it, and the rule that a file at
    /// its own version that does not parse is corruption, which refuses the
    /// whole load and every save with it.
    mod forgectl_0_23_0 {
        use crate::plan::yaml;

        const ITS_VERSION: u32 = 6;

        #[derive(Default, serde::Deserialize)]
        struct VersionProbe {
            #[serde(default)]
            format_version: u32,
        }

        /// The one key of its strict reader that this test is about.
        #[derive(serde::Deserialize)]
        struct FeatureFile {
            #[allow(dead_code)]
            format_version: u32,
        }

        #[derive(Debug, PartialEq)]
        pub enum Reading {
            Current,
            /// Loaded, or skipped, and the load goes on.
            NotRefused,
        }

        /// `Err` is the corruption that refuses the load.
        pub fn read(text: &str) -> Result<Reading, String> {
            let declared = yaml::parse::<VersionProbe>(text)
                .or_else(|_| yaml::parse_leniently::<VersionProbe>(text))
                .map_or(ITS_VERSION, |probe| probe.format_version);
            if declared != ITS_VERSION {
                return Ok(Reading::NotRefused);
            }
            yaml::parse::<FeatureFile>(text).map(|_| Reading::Current)
        }
    }

    /// A file as forgectl 0.23.0 wrote it.
    const OLDER_FEATURE: &str = include_str!("../fixtures/feature-forgectl-0.23.0.yaml");

    /// `forgectl-waiting-state-followups`: the file of a waiting feature is
    /// one an older build refuses the load over, quoting why. The same feature
    /// not waiting is written as the older build can read it.
    #[test]
    fn an_older_build_refuses_the_load_over_a_waiting_features_file() {
        assert_eq!(
            forgectl_0_23_0::read(OLDER_FEATURE),
            Ok(forgectl_0_23_0::Reading::Current)
        );
        let read = |text: &str| match read_feature_file(text).unwrap() {
            FileRead::Current(file) => file,
            other => panic!("this build reads it as current, not {other:?}"),
        };
        let mut feature = read(OLDER_FEATURE).into_feature("other").unwrap();
        feature.pending_merge = Some("c28b560c28b560c28b560c28b560c28b560c28b5".to_string());
        feature.status = FeatureStatus::MergedPendingCriteria;
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = crate::plan::yaml::emit(&file).unwrap();

        let first = text.lines().next().unwrap();
        assert_eq!(
            first,
            format!("format_version: '{PENDING_MERGE_FORMAT_MARKER}'")
        );
        assert!(first.len() <= 80, "the older diagnostic cuts it: {first}");
        let refusal = forgectl_0_23_0::read(&text).expect_err(&text);
        assert!(
            refusal.contains("upgrade forgectl past 0.23.0: open criteria, not damaged"),
            "{refusal}"
        );
        let back = read(&text);
        assert_eq!(back.format_version, PENDING_MERGE_FORMAT_VERSION);
        assert_eq!(back.pending_merge, feature.pending_merge);

        feature.pending_merge = None;
        feature.status = FeatureStatus::Proposed;
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = crate::plan::yaml::emit(&file).unwrap();
        assert_eq!(
            forgectl_0_23_0::read(&text),
            Ok(forgectl_0_23_0::Reading::Current),
            "{text}"
        );
    }

    /// `forgectl-force-close-unattested`: a feature file that carries a
    /// force-close is written at version 8 as a marker a 0.23.0 build refuses,
    /// so no older build loads it and saves it again without the fact. This
    /// build reads it back as current, the fact included.
    #[test]
    fn a_force_closed_feature_file_is_written_as_the_version_8_marker() {
        let read = |text: &str| match read_feature_file(text).unwrap() {
            FileRead::Current(file) => file,
            other => panic!("this build reads it as current, not {other:?}"),
        };
        let mut feature = read(OLDER_FEATURE).into_feature("other").unwrap();
        feature.force_closes.push(crate::types::ForceClose {
            kind: crate::types::ForceCloseKind::Wontfix,
            by: "owner".to_string(),
            at: 1_765_000_000,
            reason: "plan cleanup".to_string(),
            commit: None,
            reopened_at: None,
        });
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();
        let text = crate::plan::yaml::emit(&file).unwrap();
        let first = text.lines().next().unwrap();
        assert_eq!(first, format!("format_version: '{FORCE_CLOSE_FORMAT_MARKER}'"));
        assert!(first.len() <= 80, "the older diagnostic cuts it: {first}");
        let refusal = forgectl_0_23_0::read(&text).expect_err(&text);
        assert!(refusal.contains("force-closed, not damaged"), "{refusal}");
        let back = read(&text);
        assert_eq!(back.format_version, FORCE_CLOSE_FORMAT_VERSION);
        assert_eq!(back.force_closes, feature.force_closes);
        assert_eq!(back.into_feature("other").unwrap().force_closes, feature.force_closes);
    }

    /// A later build's marker reads as a newer file. Any other text in the
    /// version key is damage, as it was.
    #[test]
    fn a_textual_version_is_a_marker_or_damage() {
        let with = |version: &str| {
            OLDER_FEATURE.replacen("format_version: 6", &format!("format_version: {version}"), 1)
        };
        let later = with("'9 upgrade forgectl for something later'");
        assert!(matches!(
            read_feature_file(&later),
            Ok(FileRead::Newer {
                format_version: 9,
                ..
            })
        ));
        for damaged in ["'six'", "'6'", "'7 seven'"] {
            assert!(read_feature_file(&with(damaged)).is_err(), "{damaged}");
        }
    }
