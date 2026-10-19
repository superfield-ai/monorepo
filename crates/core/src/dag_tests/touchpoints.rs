    /// A touchpoint is a path prefix, so the directory and a file under it are
    /// the same territory whichever side declared the broader one. The third
    /// feature is the guard against a bare `starts_with`: `commands-extra` is
    /// not inside `commands`.
    #[test]
    fn select_batch_treats_a_directory_touchpoint_as_covering_files_under_it() {
        let (features, groups) = wave(&[
            ("primary", &["plugins/forgectl/skills"]),
            ("under", &["plugins/forgectl/skills/next/SKILL.md"]),
            ("sibling", &["plugins/forgectl/skills-extra/x.md"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "sibling".to_string()]
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "under".to_string(),
                reason: SkipReason::Overlap {
                    with: "primary".to_string(),
                    paths: vec!["plugins/forgectl/skills/next/SKILL.md".to_string()],
                },
            }],
            "the narrower path is the shared one, and it is what gets reported"
        );

        // The other way round: the candidate holds the directory.
        let (features, groups) = wave(&[
            ("primary", &["plugins/forgectl/skills/next/SKILL.md"]),
            ("over", &["plugins/forgectl/skills/"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.picks, vec!["primary".to_string()]);
        assert_eq!(
            batch.skipped[0].reason,
            SkipReason::Overlap {
                with: "primary".to_string(),
                paths: vec!["plugins/forgectl/skills/next/SKILL.md".to_string()],
            },
            "containment counts in both directions, trailing slash and all"
        );
    }

    /// Empty is not disjoint. `add-feature` writes an empty
    /// `expected_touchpoints` whenever nobody passes `--touchpoints`, so
    /// reading that as "conflicts with nothing" would hand out the widest
    /// parallelism on the least evidence.
    #[test]
    fn select_batch_never_offers_a_candidate_that_declares_no_files() {
        let (mut features, groups) =
            wave(&[("primary", &["src/lib.rs"]), ("blind", &["docs/x.md"])]);
        features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .clear();

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string()],
            "nothing shows blind disjoint from the wave, so it does not join it"
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "blind".to_string(),
                reason: SkipReason::Blind,
            }]
        );
        assert!(
            batch.skipped[0]
                .to_string()
                .contains("no expected_touchpoints"),
            "the exclusion says why: {}",
            batch.skipped[0]
        );

        // Declare something disjoint and the same feature is offered.
        features.get_mut("blind").unwrap().expected_touchpoints = vec!["docs/x.md".into()];
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "blind".to_string()]
        );
    }

    /// The same policy applied to the head of the wave. A blind primary is
    /// still the primary — plan order owns that pick — but nothing can be
    /// shown disjoint from it, so no speculative slot is filled beside it.
    #[test]
    fn a_primary_that_declares_no_files_gets_no_speculative_company() {
        let (mut features, groups) =
            wave(&[("primary", &["src/lib.rs"]), ("other", &["docs/x.md"])]);
        features
            .get_mut("primary")
            .unwrap()
            .expected_touchpoints
            .clear();

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string()],
            "the primary is untouched by this rule; what runs beside it is not"
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "other".to_string(),
                reason: SkipReason::BlindNeighbour {
                    with: "primary".to_string(),
                },
            }]
        );
    }

    /// Disjoint work is not penalised: every slot the caller asked for still
    /// gets filled, and raising the bound reaches the fourth feature.
    #[test]
    fn select_batch_fills_every_speculative_slot_when_the_files_are_disjoint() {
        let (features, groups) = wave(&[
            ("primary", &["src/a.rs"]),
            ("one", &["src/b.rs"]),
            ("two", &["src/c.rs"]),
            ("three", &["src/d.rs"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "one".to_string(), "two".to_string()],
            "two speculative slots asked for, two filled"
        );
        assert!(
            batch.skipped.is_empty(),
            "nothing overlaps, so nothing is refused: {:?}",
            batch.skipped
        );
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 3).len(),
            4,
            "and a wider bound reaches the fourth"
        );
    }

    /// The documented hole, pinned so the docs cannot drift off it.
    ///
    /// `docs/architecture.md` and both plugin files now state that the head of
    /// the wave is ungated and that a `bump-now` head can be several features
    /// sharing a file. That is a claim about behaviour, so it gets a test: the
    /// head is built from `ordered[..bumped_count]` before the loop that
    /// compares touchpoints, so both bumped features come back and neither is
    /// recorded as a skip. If someone ever does gate the head, this test fails
    /// and points at the three prose sites that have to change with it.
    #[test]
    fn two_bumped_features_sharing_a_file_are_both_still_handed_out() {
        let (mut features, groups) = wave(&[("one", &["src/lib.rs"]), ("two", &["src/lib.rs"])]);
        for id in ["one", "two"] {
            features.get_mut(id).unwrap().bumped_now = true;
        }

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["one".to_string(), "two".to_string()],
            "a bumped head is not filtered on touchpoints, shared file and all"
        );
        assert!(
            batch.skipped.is_empty(),
            "and nothing is reported as skipped, so there is no SKIP line either: {:?}",
            batch.skipped
        );

        // Un-bump the second and the same pair is separated, which is what
        // makes the first half of this test a statement about `bumped_now`
        // rather than about the two declarations.
        features.get_mut("two").unwrap().bumped_now = false;
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.picks, vec!["one".to_string()]);
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "two".to_string(),
                reason: SkipReason::Overlap {
                    with: "one".to_string(),
                    paths: vec!["src/lib.rs".to_string()],
                },
            }],
            "as a speculative candidate the very same feature loses the slot"
        );
    }

    /// Pairwise, not star-shaped: a candidate is compared against every pick
    /// already in the wave, so two speculative picks cannot collide with each
    /// other while each stays clear of the primary.
    #[test]
    fn select_batch_compares_a_candidate_against_the_picks_it_already_accepted() {
        let (features, groups) = wave(&[
            ("primary", &["src/p.rs"]),
            ("first", &["src/shared.rs"]),
            ("second", &["src/shared.rs"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "first".to_string()]
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "second".to_string(),
                reason: SkipReason::Overlap {
                    with: "first".to_string(),
                    paths: vec!["src/shared.rs".to_string()],
                },
            }],
            "the collision is with the accepted speculative pick, and is named as such"
        );
    }

    /// The reproduction from `wave-width-invisible`'s problem statement: nine
    /// of ten ready features are `parallel_safe = false` — the default
    /// `add-feature` leaves every feature with — so the wave is exactly one
    /// wide and [`SpeculativeSkip`] (touchpoint-only) says nothing about any
    /// of them. `select_batch_explain` is what names the real reason, nine
    /// times over.
    #[test]
    fn explain_names_not_parallel_safe_nine_times_over() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for i in 0..10 {
            let id = format!("f{}", i);
            let mut f = touching(make_feature(&id), &[format!("src/{}.rs", id).as_str()]);
            f.parallel_safe = false;
            features.insert(id.clone(), f);
            let gid = format!("g{}", i);
            let mut g = make_group(&gid);
            g.children = vec![GroupChild::Feature(id.clone())];
            groups.insert(gid, g);
        }

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            explanation.picks,
            vec!["f0".to_string()],
            "nothing here is parallel_safe, so the wave never widens past the primary"
        );
        assert_eq!(explanation.skipped.len(), 9);
        let not_parallel_safe = explanation
            .skipped
            .iter()
            .filter(|s| matches!(s.reason, ExplainReason::NotParallelSafe))
            .count();
        assert_eq!(
            not_parallel_safe, 9,
            "every one of the nine left out is left out for the same reason: {:?}",
            explanation.skipped
        );
        assert_eq!(explanation.skipped[0].reason.explain(), "not parallel-safe");

        let (cause, count) = dominant_skip_cause(&explanation.skipped)
            .expect("nine identical reasons is a dominant cause");
        assert_eq!(cause, "not parallel-safe");
        assert_eq!(count, 9);
    }

    /// A candidate that is `parallel_safe` but sits in the primary's own
    /// group never reaches the touchpoint test — plan order already decided
    /// between the two — and `select_batch_with_skips` says nothing about it.
    /// `select_batch_explain` names it as `SameGroup`.
    #[test]
    fn explain_names_same_group_for_a_parallel_safe_sibling() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut primary = touching(make_feature("primary"), &["src/a.rs"]);
        primary.risk = 1;
        let mut sibling = touching(make_feature("sibling"), &["src/b.rs"]);
        sibling.risk = 2;
        sibling.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("sibling".to_string(), sibling);
        let mut g = make_group("g0");
        g.children = vec![
            GroupChild::Feature("primary".to_string()),
            GroupChild::Feature("sibling".to_string()),
        ];
        groups.insert("g0".to_string(), g);

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "sibling".to_string(),
                reason: ExplainReason::SameGroup {
                    primary: "g0".to_string(),
                },
            }],
            "parallel_safe alone does not earn a slot inside the primary's own group"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "same group as the primary (g0)"
        );
    }

    /// A candidate held by another caller never reaches `ready_ordered`
    /// (`selectable` drops it), so [`select_batch_with_skips`] never sees it
    /// at all. `select_batch_explain` widens the pool to `ready_features` —
    /// dependency-ready, claim-blind — precisely so a claimed feature is
    /// named rather than silently absent from the accounting.
    #[test]
    fn explain_names_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut taken = touching(make_feature("taken"), &["src/b.rs"]);
        taken.parallel_safe = true;
        taken.claimed_by = Some("agent-x".to_string());
        taken.claimed_at = Some(0);
        features.insert("primary".to_string(), primary);
        features.insert("taken".to_string(), taken);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("taken".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);

        // Claim-blind: `taken` never shows up as ready for this caller at all.
        assert_eq!(
            ready_ordered(&features, &groups, &[], Some("agent-y"), 1_000),
            vec!["primary".to_string()]
        );

        let explanation = select_batch_explain(&features, &groups, &[], Some("agent-y"), 1_000, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "taken".to_string(),
                reason: ExplainReason::Claimed {
                    by: "agent-x".to_string(),
                },
            }]
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "claimed by agent-x"
        );
    }

    /// A candidate that clears `parallel_safe` and the same-group test still
    /// loses on files: it reaches [`select_batch_with_skips`]'s touchpoint
    /// check, which records it as [`SkipReason::Overlap`], and
    /// `select_batch_explain` has to wrap that same record as
    /// `ExplainReason::Touchpoint` rather than falling through to some other
    /// arm. Every other `select_batch_explain` test above builds a candidate
    /// that never reaches the touchpoint test at all (not parallel-safe, same
    /// group, claimed) — none of them can tell the `Touchpoint` arm from a
    /// version that never took it. Proven: stubbing that arm's condition to
    /// `false` made the candidate fall through to `WaveFull` instead, and
    /// this test's `assert_eq!` on `explanation.skipped` then failed —
    /// `cargo test --workspace explain_names_touchpoint_for_a_parallel_safe_different_group_conflict`.
    #[test]
    fn explain_names_touchpoint_for_a_parallel_safe_different_group_conflict() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut conflict = touching(make_feature("conflict"), &["src/a.rs"]);
        conflict.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("conflict".to_string(), conflict);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("conflict".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "conflict".to_string(),
                reason: ExplainReason::Touchpoint(SkipReason::Overlap {
                    with: "primary".to_string(),
                    paths: vec!["src/a.rs".to_string()],
                }),
            }],
            "parallel-safe and a different group still loses on the shared touchpoint,\
             and the reason must come through as Touchpoint, not NotParallelSafe/SameGroup/WaveFull"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "touchpoints overlap primary at src/a.rs"
        );
    }

    /// A candidate that clears every other test — parallel-safe, a different
    /// group, declared touchpoints that do not collide with anything already
    /// accepted — can still miss the wave because `max_speculative` filled up
    /// before plan order reached it. `select_batch_with_skips` never looks at
    /// such a candidate at all (its loop breaks first), so it is absent from
    /// `skipped` too; `WaveFull` is `select_batch_explain`'s name for that
    /// silence. Proven: replacing that arm's `WaveFull` with a different
    /// reason made this test's `assert_eq!` on `explanation.skipped` fail —
    /// `cargo test --workspace explain_names_wave_full_for_a_candidate_the_speculative_loop_never_reached`.
    #[test]
    fn explain_names_wave_full_for_a_candidate_the_speculative_loop_never_reached() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut admitted = touching(make_feature("admitted"), &["src/b.rs"]);
        admitted.parallel_safe = true;
        let mut crowded_out = touching(make_feature("crowded-out"), &["src/c.rs"]);
        crowded_out.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("admitted".to_string(), admitted);
        features.insert("crowded-out".to_string(), crowded_out);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("admitted".to_string())];
        let mut g2 = make_group("g2");
        g2.children = vec![GroupChild::Feature("crowded-out".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);

        // max_speculative = 1: the primary plus exactly one speculative slot.
        // `admitted` fills it; the loop then breaks (`result.len() >
        // max_speculative`) before it ever inspects `crowded-out`, even
        // though `crowded-out` would have passed every test `admitted` did.
        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 1);
        assert_eq!(
            explanation.picks,
            vec!["primary".to_string(), "admitted".to_string()],
            "one speculative slot, filled by the first eligible candidate in plan order"
        );
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "crowded-out".to_string(),
                reason: ExplainReason::WaveFull,
            }],
            "crowded-out fails no test of its own; the wave was simply full by the time \
             plan order reached it, and that has to be named as WaveFull rather than \
             silently absent or misattributed to NotParallelSafe/SameGroup/Touchpoint"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "max_speculative was already filled before plan order reached it"
        );
    }

    /// `select_batch` and `check-clean` answer off one rule.
    ///
    /// `forgectl::features_claiming` — what `check-clean` and `tree-status`
    /// render a dirty path with — is a one-line forward to
    /// [`features_claiming`] here, and both it and [`shared_touchpoints`] test
    /// containment with [`touchpoint_covers`]. This pins the consequence: the
    /// path attribution that names both features and the scheduler refusal
    /// that separates them agree about the same directory-vs-file pair. A
    /// second matcher that dropped prefix awareness would break one half of
    /// this while leaving the other green.
    #[test]
    fn the_wave_check_and_the_dirty_path_attribution_use_the_same_rule() {
        let (features, groups) = wave(&[
            ("primary", &["plugins/forgectl/skills"]),
            ("under", &["plugins/forgectl/skills/next/SKILL.md"]),
        ]);
        assert_eq!(
            features_claiming(&features, "plugins/forgectl/skills/next/SKILL.md"),
            vec!["primary".to_string(), "under".to_string()],
            "check-clean attributes that file to both features"
        );
        assert!(
            !select_batch(&features, &groups, &[], None, 0, 2).contains(&"under".to_string()),
            "so the scheduler must not put both in one wave"
        );
        assert_eq!(
            features_claiming(&features, "plugins/forgectl/skills-extra/x.md"),
            Vec::<String>::new(),
            "and neither rule treats a sibling directory as covered"
        );
    }

    /// The containment rule itself, without a scheduler around it. The last
    /// two cases are what a plain `starts_with` would get wrong.
    #[test]
    fn a_touchpoint_covers_itself_and_what_sits_under_it() {
        assert!(touchpoint_covers("src/lib.rs", "src/lib.rs"), "exact match");
        assert!(
            touchpoint_covers("crates/core", "crates/core/src/dag.rs"),
            "a directory covers a file under it"
        );
        assert!(
            touchpoint_covers("crates/core/", "crates/core/src/dag.rs"),
            "a trailing slash on the declaration means the same thing"
        );
        assert!(
            !touchpoint_covers("crates/core/src/dag.rs", "crates/core"),
            "and not the other way round: a file does not cover its directory"
        );
        assert!(
            !touchpoint_covers("crates/core", "crates/core-extra/lib.rs"),
            "a sibling whose name merely starts the same is not covered"
        );
    }

    /// [`shared_touchpoints`] answers with the paths, so a caller can name
    /// them; and it answers the same whichever feature is `a`.
    #[test]
    fn shared_touchpoints_reports_the_narrower_path_from_either_side() {
        let broad = touching(make_feature("broad"), &["crates/core", "docs/"]);
        let narrow = touching(
            make_feature("narrow"),
            &["crates/core/src/dag.rs", "src/lib.rs"],
        );
        assert_eq!(
            shared_touchpoints(&broad, &narrow),
            vec!["crates/core/src/dag.rs".to_string()],
            "the file under the declared directory is the shared thing"
        );
        assert_eq!(
            shared_touchpoints(&narrow, &broad),
            shared_touchpoints(&broad, &narrow),
            "and the order of the arguments does not change the answer"
        );
        let elsewhere = touching(make_feature("elsewhere"), &["crates/core-extra/lib.rs"]);
        assert_eq!(
            shared_touchpoints(&broad, &elsewhere),
            Vec::<String>::new(),
            "a sibling directory is not shared territory"
        );
        assert_eq!(
            shared_touchpoints(&broad, &make_feature("blind")),
            Vec::<String>::new(),
            "an undeclared feature shares nothing, which is why an empty answer here is not a pass"
        );
    }

    #[test]
    fn select_batch_skips_spinning() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut a = make_feature("a");
        a.parallel_safe = true;
        a.branch_sha = Some("sha1".to_string());
        features.insert("a".to_string(), a);
        let mut g1 = make_group("p1");
        g1.children = vec![GroupChild::Feature("a".to_string())];
        groups.insert("p1".to_string(), g1);
        let history: Vec<SelectRecord> = (0..3)
            .map(|i| SelectRecord {
                feature_id: "a".to_string(),
                branch_sha: "sha1".to_string(),
                timestamp: i,
            })
            .collect();
        let batch = select_batch(&features, &groups, &history, None, 0, 2);
        assert!(batch.is_empty());
    }

    // --- Group nesting (new coverage: no equivalent existed for Phase/Release) ---

    #[test]
    fn group_complete_recurses_through_nested_groups() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.status = crate::model::FeatureStatus::Merged;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), make_feature("b"));

        let mut groups = HashMap::new();
        let mut leaf1 = make_group("leaf1");
        leaf1.children = vec![GroupChild::Feature("a".to_string())];
        let mut leaf2 = make_group("leaf2");
        leaf2.children = vec![GroupChild::Feature("b".to_string())];
        let mut top = make_group("top");
        top.children = vec![
            GroupChild::Group("leaf1".to_string()),
            GroupChild::Group("leaf2".to_string()),
        ];
        groups.insert("leaf1".to_string(), leaf1);
        groups.insert("leaf2".to_string(), leaf2);
        groups.insert("top".to_string(), top);

        // leaf1 done (a merged), leaf2 not done (b proposed) => top not done
        assert!(group_complete(&features, &groups, "leaf1"));
        assert!(!group_complete(&features, &groups, "leaf2"));
        assert!(!group_complete(&features, &groups, "top"));

        // finish b => leaf2 done => top done
        features.get_mut("b").unwrap().status = crate::model::FeatureStatus::Wontfix;
        assert!(group_complete(&features, &groups, "leaf2"));
        assert!(group_complete(&features, &groups, "top"));
    }

    #[test]
    fn completion_rule_any_child_done() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut b = make_feature("b");
        b.status = crate::model::FeatureStatus::Merged;
        features.insert("b".to_string(), b);

        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::AnyChildDone;
        g.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
        ];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        // zero children: AnyChildDone has nothing to be done, unlike AllChildrenDone's vacuous true
        let mut empty = make_group("empty");
        empty.completion = CompletionRule::AnyChildDone;
        groups.insert("empty".to_string(), empty);
        assert!(!group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn completion_rule_n_of_m() {
        let mut features = HashMap::new();
        for (id, done) in [("a", true), ("b", true), ("c", false)] {
            let mut f = make_feature(id);
            if done {
                f.status = crate::model::FeatureStatus::Merged;
            }
            features.insert(id.to_string(), f);
        }
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::NOfM(2);
        g.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
            GroupChild::Feature("c".to_string()),
        ];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        groups.get_mut("g").unwrap().completion = CompletionRule::NOfM(3);
        assert!(!group_complete(&features, &groups, "g"));
    }

    #[test]
    fn completion_rule_all_children_done_vacuous_for_empty() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        groups.insert("empty".to_string(), make_group("empty"));
        assert!(group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn group_complete_four_levels_deep() {
        let mut features = HashMap::new();
        features.insert("leaf".to_string(), make_feature("leaf"));
        let mut groups = HashMap::new();
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("leaf".to_string())];
        let mut g2 = make_group("g2");
        g2.children = vec![GroupChild::Group("g1".to_string())];
        let mut g3 = make_group("g3");
        g3.children = vec![GroupChild::Group("g2".to_string())];
        let mut g4 = make_group("g4");
        g4.children = vec![GroupChild::Group("g3".to_string())];
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);
        groups.insert("g3".to_string(), g3);
        groups.insert("g4".to_string(), g4);

        assert!(!group_complete(&features, &groups, "g4"));
        features.get_mut("leaf").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "g1"));
        assert!(group_complete(&features, &groups, "g2"));
        assert!(group_complete(&features, &groups, "g3"));
        assert!(group_complete(&features, &groups, "g4"));
    }

    #[test]
    fn group_complete_asymmetric_depth_branches_independent() {
        let mut features = HashMap::new();
        features.insert("shallow".to_string(), make_feature("shallow"));
        features.insert("deep".to_string(), make_feature("deep"));
        let mut groups = HashMap::new();
        let mut shallow = make_group("shallow_leaf");
        shallow.children = vec![GroupChild::Feature("shallow".to_string())];
        let mut deep_leaf = make_group("deep_leaf");
        deep_leaf.children = vec![GroupChild::Feature("deep".to_string())];
        let mut deep_mid = make_group("deep_mid");
        deep_mid.children = vec![GroupChild::Group("deep_leaf".to_string())];
        let mut root = make_group("root");
        root.children = vec![
            GroupChild::Group("shallow_leaf".to_string()),
            GroupChild::Group("deep_mid".to_string()),
        ];
        groups.insert("shallow_leaf".to_string(), shallow);
        groups.insert("deep_leaf".to_string(), deep_leaf);
        groups.insert("deep_mid".to_string(), deep_mid);
        groups.insert("root".to_string(), root);

        features.get_mut("shallow").unwrap().status = crate::model::FeatureStatus::Merged;
        // shallow branch complete, deep branch not => root not complete
        assert!(group_complete(&features, &groups, "shallow_leaf"));
        assert!(!group_complete(&features, &groups, "deep_mid"));
        assert!(!group_complete(&features, &groups, "root"));

        features.get_mut("deep").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "root"));
    }

    #[test]
    fn group_depends_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        groups.insert("a".to_string(), make_group("a"));
        groups.insert("b".to_string(), make_group("b"));
        groups.insert("c".to_string(), {
            let mut g = make_group("c");
            g.depends_on = vec!["b".to_string()];
            g
        });
        // mirrors dag.rs's has_cycle_test: c already depends on b.
        assert!(!has_group_depends_cycle(&groups, "a", "b")); // a->b would not cycle back
        assert!(!has_group_depends_cycle(&groups, "a", "c")); // a->c->b, no path back to a
        assert!(has_group_depends_cycle(&groups, "a", "a")); // self
        assert!(has_group_depends_cycle(&groups, "b", "c")); // b->c->b would cycle
    }

    #[test]
    fn group_containment_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        let mut a = make_group("a");
        a.children = vec![GroupChild::Group("b".to_string())];
        let b = make_group("b");
        groups.insert("a".to_string(), a.clone());
        groups.insert("b".to_string(), b);
        // a contains b; does a contain a (direct self)?
        assert!(has_group_containment_cycle(&groups, "a", "a"));
        // does b transitively contain a, if we point b -> a?
        groups.get_mut("b").unwrap().children = vec![GroupChild::Group("a".to_string())];
        assert!(has_group_containment_cycle(&groups, "a", "b"));
        a.children = vec![];
        groups.insert("a".to_string(), a);
        groups.get_mut("b").unwrap().children = vec![];
        assert!(!has_group_containment_cycle(&groups, "a", "b"));
    }

    #[test]
    fn audit_groups_catches_dangling_group_child() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.children = vec![GroupChild::Group("missing".to_string())];
        groups.insert("g".to_string(), g);
        let issues = audit_groups(&features, &groups);
        assert!(issues.iter().any(|i| i.contains("missing group 'missing'")));
    }

    #[test]
    fn audit_groups_reports_overlapping_paths_and_touchpoints_outside() {
        let mut features = HashMap::new();
        let mut f = make_feature("f");
        f.expected_touchpoints = vec!["crates/b/src".to_string()];
        features.insert("f".to_string(), f);
        let mut groups = HashMap::new();
        let mut a = make_group("a");
        a.children = vec![GroupChild::Feature("f".to_string())];
        a.paths = vec!["crates/a/**".to_string()];
        let mut b = make_group("b");
        b.children = vec![GroupChild::Feature("f".to_string())];
        b.paths = vec!["crates/a/src".to_string()];
        groups.insert("a".to_string(), a);
        groups.insert("b".to_string(), b);
        let issues = audit_groups(&features, &groups);
        assert!(
            issues.iter().any(|i| i.contains("a: path 'crates/a/**' overlaps group 'b'")),
            "{:?}",
            issues
        );
        assert!(
            issues.iter().any(|i| i.contains("feature 'f' touchpoint 'crates/b/src' is outside")),
            "{:?}",
            issues
        );
        // Groups without paths are never reported for either.
        groups.get_mut("a").unwrap().paths.clear();
        groups.get_mut("b").unwrap().paths.clear();
        let issues = audit_groups(&features, &groups);
        assert!(!issues.iter().any(|i| i.contains("path") || i.contains("outside")), "{:?}", issues);
    }

    #[test]
    fn group_position_and_bump_to_soonest_at_three_level_nesting() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut groups = HashMap::new();
        let mut phase1 = make_group("phase1");
        phase1.children = vec![GroupChild::Feature("a".to_string())];
        let phase2 = make_group("phase2");
        let mut release = make_group("release");
        release.children = vec![
            GroupChild::Group("phase1".to_string()),
            GroupChild::Group("phase2".to_string()),
        ];
        groups.insert("phase1".to_string(), phase1);
        groups.insert("phase2".to_string(), phase2);
        groups.insert("release".to_string(), release);

        // group_position finds the leaf group ("phase1"), ignoring the non-leaf "release" wrapper
        let pos = group_position(&features, &groups, "a").unwrap();
        assert!(pos.starts_with("group phase1"), "pos was: {}", pos);

        // bump_to_soonest only considers leaf groups too — phase2 is the only other one
        let target = bump_to_soonest(&features, &groups, "a").unwrap();
        assert_eq!(target, "phase2");
    }

    fn make_merge_ready_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    // --- Claim/lease ---

    #[test]
    fn claim_blocks_other_callers_within_the_lease() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(is_claim_blocking(&f, Some("agent-2"), 1_000));
        assert!(is_claim_blocking(&f, None, 1_000));
    }

    #[test]
    fn claim_never_blocks_the_same_caller() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(
            !is_claim_blocking(&f, Some("agent-1"), 1_000),
            "the caller that holds a feature must be able to reclaim/resume it"
        );
    }

    #[test]
    fn claim_stops_blocking_once_the_lease_expires() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(is_claim_blocking(
            &f,
            Some("agent-2"),
            1_000 + CLAIM_LEASE_SECS - 1
        ));
        assert!(
            !is_claim_blocking(&f, Some("agent-2"), 1_000 + CLAIM_LEASE_SECS),
            "a lease that has fully elapsed must stop blocking other callers"
        );
    }

    #[test]
    fn claim_state_reads_unclaimed_held_and_expired_apart() {
        let mut f = make_feature("a");
        assert_eq!(claim_state(&f, 1_000), ClaimState::Unclaimed);

        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert_eq!(
            claim_state(&f, 1_000 + CLAIM_LEASE_SECS - 1),
            ClaimState::Held {
                by: "agent-1".to_string(),
                secs_held: CLAIM_LEASE_SECS - 1
            },
            "inside the lease the claim is held"
        );
        assert_eq!(
            claim_state(&f, 1_000 + CLAIM_LEASE_SECS + 60),
            ClaimState::Expired {
                by: "agent-1".to_string(),
                secs_ago: 60
            },
            "past the lease it is expired, and says by how long"
        );
    }

    #[test]
    fn a_done_feature_reports_its_claim_released_whatever_the_field_says() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        f.status = FeatureStatus::Merged;
        assert_eq!(
            claim_state(&f, 1_001),
            ClaimState::Released {
                by: "agent-1".to_string()
            },
            "finished work is never held, even inside the lease window — this is \
             what makes rows written before merge released claims read correctly"
        );
    }

    #[test]
    fn only_a_held_claim_is_not_reclaimable() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(!claim_state(&f, 1_000).is_reclaimable());
        assert!(claim_state(&f, 1_000 + CLAIM_LEASE_SECS).is_reclaimable());
        assert!(claim_state(&make_feature("b"), 1_000).is_reclaimable());
    }

    #[test]
    fn claim_state_agrees_with_the_selector_about_who_is_blocked() {
        // The two must not drift: a state the display calls expired is
        // exactly one the selector will hand to somebody else.
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        for now in [
            1_000,
            1_000 + CLAIM_LEASE_SECS - 1,
            1_000 + CLAIM_LEASE_SECS,
        ] {
            assert_eq!(
                claim_state(&f, now).is_reclaimable(),
                !is_claim_blocking(&f, Some("agent-2"), now),
                "display and selector disagreed at now={}",
                now
            );
        }
    }

    #[test]
    fn release_claim_clears_both_fields_and_reports_whether_it_had_to() {
        let mut f = make_feature("a");
        assert!(
            !release_claim(&mut f),
            "nothing to release on a fresh feature"
        );
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(release_claim(&mut f));
        assert_eq!(f.claimed_by, None);
        assert_eq!(f.claimed_at, None);
        assert_eq!(claim_state(&f, 1_000), ClaimState::Unclaimed);
    }

    #[test]
    fn select_next_excludes_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let groups = HashMap::new();

        assert_eq!(
            select_next(&features, &groups, &[], Some("agent-2"), 1_000),
            None
        );
        assert_eq!(
            select_next(&features, &groups, &[], Some("agent-1"), 1_000),
            Some("a".to_string())
        );
        assert_eq!(
            select_next(
                &features,
                &groups,
                &[],
                Some("agent-2"),
                1_000 + CLAIM_LEASE_SECS
            ),
            Some("a".to_string())
        );
    }

    #[test]
    fn select_batch_excludes_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.parallel_safe = true;
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let mut g = make_group("p1");
        g.children = vec![GroupChild::Feature("a".to_string())];
        let mut groups = HashMap::new();
        groups.insert("p1".to_string(), g);

        assert!(
            select_batch(&features, &groups, &[], Some("agent-2"), 1_000, 2).is_empty(),
            "a feature claimed by someone else must not appear as primary or speculative"
        );
        assert_eq!(
            select_batch(&features, &groups, &[], Some("agent-1"), 1_000, 2),
            vec!["a".to_string()]
        );
        assert_eq!(
            select_batch(
                &features,
                &groups,
                &[],
                Some("agent-2"),
                1_000 + CLAIM_LEASE_SECS,
                2
            ),
            vec!["a".to_string()]
        );
    }

    // --- recompute_status ---

    /// The whole point of the feature: a recorded merge commit *is* merged-ness,
    /// so a feature that lost the status to a schema wipe recovers it rather
    /// than falling through to Proposed.
    #[test]
    fn recompute_status_derives_merged_from_a_recorded_merge_commit() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Proposed;
        f.merge_commit = Some("abc123".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// Merged outranks every spec-shape signal below it. Without this, a merged
    /// feature with no criteria and no branch derives Proposed — which is
    /// exactly how seven merged features came to read as unstarted.
    #[test]
    fn merged_outranks_an_empty_spec() {
        let mut f = make_feature("x");
        f.acceptance_criteria.clear();
        f.branch_sha = None;
        f.merge_commit = Some("abc123".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// No merge commit, no merged status — the derivation must not be able to
    /// promote work that has not landed.
    #[test]
    fn recompute_status_without_a_merge_commit_never_derives_merged() {
        let mut f = make_feature("x");
        f.merge_commit = None;
        f.branch_sha = Some("deadbeef".to_string());
        recompute_status(&mut f, 0);
        assert_ne!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// Wontfix is a human decision and outranks the derivation; nothing about
    /// git should be able to reopen it.
    #[test]
    fn wontfix_is_never_overridden_by_a_merge_commit() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Wontfix;
        f.merge_commit = Some("abc123".to_string());
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Wontfix);
    }

    /// Already-merged is a no-op, not a spurious change — callers report on the
    /// return value.
    #[test]
    fn recompute_status_on_an_already_merged_feature_reports_no_change() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Merged;
        f.merge_commit = Some("abc123".to_string());
        assert!(!recompute_status(&mut f, 0));
    }

    /// Absence of evidence must not demote. A feature merged before the marker
    /// existed — or whose merge git can no longer show — has to stay merged;
    /// falling through the ladder would hand back Proposed and destroy the very
    /// fact this derivation exists to protect.
    #[test]
    fn merged_without_a_recorded_marker_is_never_demoted() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Merged;
        f.merge_commit = None;
        f.acceptance_criteria.clear();
        f.branch_sha = None;
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    #[test]
    fn recompute_status_leaves_terminal_statuses_alone() {
        for terminal in [
            crate::model::FeatureStatus::Merged,
            crate::model::FeatureStatus::Wontfix,
        ] {
            let mut f = make_feature("a");
            f.status = terminal;
            assert!(
                !recompute_status(&mut f, 0),
                "{:?} must never be recomputed",
                terminal
            );
            assert_eq!(f.status, terminal);
        }
    }

    #[test]
    fn recompute_status_no_criteria_no_branch_is_proposed() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.acceptance_criteria = Vec::new();
        f.branch_sha = None;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Proposed);
    }

    #[test]
    fn recompute_status_criteria_no_branch_unclaimed_is_specced() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Proposed;
        f.branch_sha = None;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_expired_claim_falls_through_to_specced() {
        // A lease that has fully elapsed must not keep pinning the feature at
        // in-progress; it falls through to whatever the branch facts alone say.
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = None;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(0);
        assert!(recompute_status(&mut f, CLAIM_LEASE_SECS));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_active_claim_is_in_progress_even_without_a_branch() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.branch_sha = None;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
    }

    /// A claim is what says work is underway, even with nothing committed
    /// yet — the case the old `held || draft` disjunct was reaching for, and
    /// the half of it that was right.
    #[test]
    fn recompute_status_claimed_draft_branch_is_in_progress() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
    }

    /// This assertion used to run the other way, and that is the bug: `draft`
    /// means the branch has no commits of its own, so an unclaimed draft is a
    /// branch that was cut and abandoned. Reading it as `in-progress` left
    /// `ci-runs-unconfined` reporting work in flight, with no worker and no
    /// commits, and no command able to say otherwise.
    #[test]
    fn recompute_status_unclaimed_draft_branch_is_specced_not_in_progress() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    /// A lease running out has to clear the status the same way handing the
    /// claim back does, or the fix only works for workers that exit tidily.
    #[test]
    fn recompute_status_expired_claim_on_a_draft_branch_falls_back_to_specced() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        // Well past CLAIM_LEASE_SECS.
        assert!(recompute_status(&mut f, 1_000 + 60 * 60 * 24));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    /// The whole point of the fix, phrased as the live case that found it: a
    /// feature stuck at `in-progress` comes back on its own once nobody holds
    /// it, with no hand-editing and no `wontfix`.
    #[test]
    fn a_stuck_in_progress_feature_clears_itself_when_the_claim_goes() {
        let mut f = make_feature("ci-runs-unconfined");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("13b9006e".to_string());
        f.draft = true;
        f.claimed_by = Some("ultracode-iso".to_string());
        f.claimed_at = Some(1_000);
        // Still held: nothing changes.
        assert!(!recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
        // Released.
        f.claimed_by = None;
        f.claimed_at = None;
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_branch_with_commits_but_gates_not_green_is_coded() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.ci_checks_green = false;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Coded);
    }

    #[test]
    fn recompute_status_ci_green_but_stale_stays_coded_not_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        // CI is green, but against an old commit — branch has since moved on.
        f.ci_head_sha = Some("old-sha".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(
            f.status,
            crate::model::FeatureStatus::Coded,
            "stale-but-green CI must not be enough to reach qa"
        );
    }

    #[test]
    fn recompute_status_review_stale_stays_coded_not_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.review_head_sha = Some("old-sha".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(
            f.status,
            crate::model::FeatureStatus::Coded,
            "a stale review verdict must not be enough to reach qa"
        );
    }

    #[test]
    fn recompute_status_everything_green_and_fresh_is_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::Coded;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Qa);
    }

    #[test]
    fn recompute_status_returns_false_when_nothing_changed() {
        let mut f = make_merge_ready_feature("a"); // already qa
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Qa);
    }
