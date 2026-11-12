    use super::*;

    /// Declare a feature's files. `make_feature` leaves
    /// `expected_touchpoints` empty on purpose — that is what `add-feature`
    /// writes — and `select_batch` reports an empty declaration as
    /// `touchpoints_declared: false`, so a fixture that wants a clean report
    /// has to say what it edits.
    fn touching(mut f: Feature, paths: &[&str]) -> Feature {
        f.expected_touchpoints = paths.iter().map(|p| p.to_string()).collect();
        f
    }

    fn make_feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: crate::model::FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            checklist: Vec::new(),
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            kind: crate::model::FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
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
        }
    }

    #[test]
    fn has_cycle_test() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), make_feature("b"));
        features.insert("c".to_string(), {
            let mut f = make_feature("c");
            f.dependencies = vec!["b".to_string()];
            f
        });
        assert!(!has_cycle(&features, "a", "b"));
        assert!(!has_cycle(&features, "a", "c"));
        assert!(has_cycle(&features, "a", "a"));
        assert!(has_cycle(&features, "b", "c"));
    }

    fn make_group(id: &str) -> Group {
        Group {
            archived_at: None,
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: "g".to_string(),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: CompletionRule::AllChildrenDone,
            scout_feature_id: None,
            paths: Vec::new(),
        }
    }

    fn sel(fid: &str, sha: &str) -> SelectRecord {
        SelectRecord {
            feature_id: fid.to_string(),
            branch_sha: sha.to_string(),
            timestamp: 0,
        }
    }

    /// The regression this fixes: `bump-now` set the flag, `select_batch`
    /// honoured it, and `select_next` never read it — so prioritising a
    /// feature printed success and changed nothing.
    #[test]
    fn select_next_honours_bump_now() {
        let mut features = HashMap::new();
        // `early` wins on plan order (group "a" sorts first) and on risk.
        features.insert("early".to_string(), {
            let mut f = make_feature("early");
            f.risk = 1;
            f
        });
        features.insert("late".to_string(), {
            let mut f = make_feature("late");
            f.risk = 9;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("a".to_string(), {
            let mut g = make_group("a");
            g.children.push(GroupChild::Feature("early".to_string()));
            g
        });
        groups.insert("z".to_string(), {
            let mut g = make_group("z");
            g.children.push(GroupChild::Feature("late".to_string()));
            g
        });

        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("early".to_string())
        );

        features.get_mut("late").unwrap().bumped_now = true;
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("late".to_string()),
            "bump_now must override plan order"
        );
    }

    /// A bump reorders work; it never makes ineligible work eligible.
    #[test]
    fn bump_now_does_not_override_open_dependencies() {
        let mut features = HashMap::new();
        features.insert("blocker".to_string(), make_feature("blocker"));
        features.insert("bumped".to_string(), {
            let mut f = make_feature("bumped");
            f.dependencies = vec!["blocker".to_string()];
            f.bumped_now = true;
            f
        });
        let groups = HashMap::new();
        assert_ne!(
            select_next(&features, &groups, &[], None, 0),
            Some("bumped".to_string()),
            "a bumped feature with an open dependency must not be selected"
        );
    }

    /// Spin detection applies to bumped features too, so a bump cannot pin the
    /// loop to a feature that is making no progress.
    #[test]
    fn bump_now_still_respects_spin_detection() {
        let mut features = HashMap::new();
        features.insert("stuck".to_string(), {
            let mut f = make_feature("stuck");
            f.bumped_now = true;
            f.branch_sha = Some("deadbeef".to_string());
            f
        });
        features.insert("other".to_string(), make_feature("other"));
        let groups = HashMap::new();
        let history = vec![
            sel("stuck", "deadbeef"),
            sel("stuck", "deadbeef"),
            sel("stuck", "deadbeef"),
        ];
        assert_ne!(
            select_next(&features, &groups, &history, None, 0),
            Some("stuck".to_string()),
            "a spinning bumped feature must not be selected"
        );
    }

    /// Every bumped feature goes out in the batch, not just the first.
    ///
    /// This needs *two* bumped features to say anything, and that is the whole
    /// point of it. `select_batch` reads its bumped set off the front of
    /// `ready_ordered` as a prefix, and with only one such feature the prefix
    /// and the plain "take the head" fallback give the same answer — so a
    /// broken prefix computation still returns that one feature and every
    /// single-bump test passes. That was measured, not guessed: replacing the
    /// `take_while` predicate with `false` left the whole workspace suite
    /// green before this test existed. With two bumped features the fallback
    /// returns one and the prefix returns both, which is what `bump-now` on a
    /// pair is asking for.
    #[test]
    fn every_bumped_feature_reaches_the_batch_not_only_the_first() {
        let mut features = HashMap::new();
        features.insert("plain".to_string(), make_feature("plain"));
        for id in ["first", "second"] {
            features.insert(id.to_string(), {
                let mut f = make_feature(id);
                f.bumped_now = true;
                f
            });
        }
        let mut groups = HashMap::new();
        groups.insert("g".to_string(), {
            let mut g = make_group("g");
            for id in ["plain", "first", "second"] {
                g.children.push(GroupChild::Feature(id.to_string()));
            }
            g
        });

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        for id in ["first", "second"] {
            assert!(
                batch.contains(&id.to_string()),
                "`{id}` was bumped and did not reach the batch: {batch:?}"
            );
        }
        assert!(
            !batch.starts_with(&["plain".to_string()]),
            "unbumped work led a batch that had bumped work in it: {batch:?}"
        );
    }

    /// Both selectors must agree on what "bumped and eligible" means; they
    /// disagreed before because the rule was written out twice.
    #[test]
    fn both_selectors_agree_on_bumped_features() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.bumped_now = true;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("g".to_string(), {
            let mut g = make_group("g");
            g.children.push(GroupChild::Feature("a".to_string()));
            g.children.push(GroupChild::Feature("b".to_string()));
            g
        });

        let next = select_next(&features, &groups, &[], None, 0).unwrap();
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(next, "b");
        assert_eq!(
            batch.first(),
            Some(&"b".to_string()),
            "select_batch and select_next must pick the same bumped feature first"
        );
    }

    /// The regression this feature exists for: `bumped_ready` checked feature
    /// dependencies and spin and never asked whether the feature's *group*
    /// was blocked, so `bump-now` scheduled work whose phase had not started.
    ///
    /// Two-phase deliberately. "Not selected" alone cannot tell a working
    /// group check from a feature that was never eligible for some other
    /// reason, so the second half unblocks the group and shows the same
    /// bumped feature going straight to the head of both selectors.
    #[test]
    fn a_bumped_feature_in_a_blocked_group_is_not_selected() {
        let mut features = HashMap::new();
        features.insert("phase1-work".to_string(), make_feature("phase1-work"));
        features.insert("bumped".to_string(), {
            let mut f = make_feature("bumped");
            f.bumped_now = true;
            f
        });

        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![GroupChild::Feature("phase1-work".to_string())];
            g
        });
        groups.insert("g2".to_string(), {
            let mut g = make_group("g2");
            g.depends_on = vec!["g1".to_string()];
            g.children = vec![GroupChild::Feature("bumped".to_string())];
            g
        });

        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("phase1-work".to_string()),
            "a bump must not jump a feature over its own group's dependencies"
        );
        assert!(
            !select_batch(&features, &groups, &[], None, 0, 2).contains(&"bumped".to_string()),
            "select_batch must not offer a bumped feature whose group is blocked"
        );
        assert!(
            bumped_ready(&features, &groups, &[], None, 0).is_empty(),
            "the bumped set itself is where the group check belongs"
        );

        // g1 ships; g2's dependency closes and the bump takes effect.
        features.get_mut("phase1-work").unwrap().status = FeatureStatus::Merged;
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("bumped".to_string()),
            "with the group unblocked the bump is honoured as before"
        );
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 2).first(),
            Some(&"bumped".to_string())
        );
    }

    /// One fixture carrying every way a feature can be ineligible — open
    /// feature dependency, blocked group, spinning, held by another caller —
    /// asked of all three selection entry points at once.
    ///
    /// The point is not any single exclusion (each has its own test above);
    /// it is that the three answer identically, which they only do because
    /// they now share `selectable`. Phase two flips every condition at once
    /// and requires all three to change their minds together.
    ///
    /// One kind per feature, and no kind doubled up: only `bumped` sits in a
    /// group that waits on `g0`, so `dep-open`, `spun` and `held` are each
    /// excluded by their own conjunct of `selectable` and by nothing else.
    /// Blocking all four groups on `g0` is the tempting simplification and it
    /// guts the test: every feature is then ineligible on the group rule, the
    /// assertions hold with the other three conjuncts deleted, and what is
    /// left is `a_bumped_feature_in_a_blocked_group_is_not_selected` written
    /// four times.
    #[test]
    fn every_selector_applies_the_same_eligibility_rule() {
        let mut features = HashMap::new();
        features.insert("gate".to_string(), make_feature("gate"));
        features.insert("blocker".to_string(), make_feature("blocker"));
        for id in ["bumped", "dep-open", "spun", "held"] {
            let f = touching(make_feature(id), &[&format!("src/{}.rs", id)]);
            features.insert(id.to_string(), f);
        }
        features.get_mut("bumped").unwrap().bumped_now = true;
        features.get_mut("dep-open").unwrap().dependencies = vec!["blocker".to_string()];
        features.get_mut("spun").unwrap().branch_sha = Some("sha1".to_string());
        let held = features.get_mut("held").unwrap();
        held.claimed_by = Some("agent-1".to_string());
        held.claimed_at = Some(1_000);

        let mut groups = HashMap::new();
        groups.insert("g0".to_string(), {
            let mut g = make_group("g0");
            g.children = vec![GroupChild::Feature("gate".to_string())];
            g
        });
        // A group each, so that only g1 can wait on g0: g2, g3 and g4 are
        // clear from the start, so their features' sole disqualification is
        // the one the fixture gave them.
        for (gid, fid, blocked) in [
            ("g1", "bumped", true),
            ("g2", "dep-open", false),
            ("g3", "spun", false),
            ("g4", "held", false),
        ] {
            groups.insert(gid.to_string(), {
                let mut g = make_group(gid);
                if blocked {
                    g.depends_on = vec!["g0".to_string()];
                }
                g.children = vec![GroupChild::Feature(fid.to_string())];
                g
            });
        }

        let history = vec![
            sel("spun", "sha1"),
            sel("spun", "sha1"),
            sel("spun", "sha1"),
        ];
        let ineligible = ["bumped", "dep-open", "spun", "held"];

        let ordered = ready_ordered(&features, &groups, &history, Some("agent-2"), 1_000);
        let batch = select_batch(&features, &groups, &history, Some("agent-2"), 1_000, 10);
        let next = select_next(&features, &groups, &history, Some("agent-2"), 1_000);
        for id in ineligible {
            assert!(
                !ordered.contains(&id.to_string()),
                "{} is not eligible, so ready_ordered must not list it",
                id
            );
            assert!(
                !batch.contains(&id.to_string()),
                "{} is not eligible, so select_batch must not offer it",
                id
            );
            assert_ne!(next.as_deref(), Some(id), "select_next must refuse {}", id);
        }
        assert!(bumped_ready(&features, &groups, &history, Some("agent-2"), 1_000).is_empty());

        // Every condition lifted at once: g0 ships (unblocking g1), the open
        // dependency closes, `spun` moves to a new sha, and the claim's lease
        // runs out.
        features.get_mut("gate").unwrap().status = FeatureStatus::Merged;
        features.get_mut("blocker").unwrap().status = FeatureStatus::Merged;
        let later = 1_000 + CLAIM_LEASE_SECS;
        let mut history = history;
        history.push(sel("spun", "sha2"));

        let ordered = ready_ordered(&features, &groups, &history, Some("agent-2"), later);
        let batch = select_batch(&features, &groups, &history, Some("agent-2"), later, 10);
        for id in ineligible {
            assert!(
                ordered.contains(&id.to_string()),
                "{} is eligible now, so ready_ordered must list it",
                id
            );
            assert!(
                batch.contains(&id.to_string()),
                "{} is eligible now, so select_batch must offer it",
                id
            );
        }
        assert_eq!(
            select_next(&features, &groups, &history, Some("agent-2"), later),
            Some("bumped".to_string()),
            "and the bumped one leads, in every selector"
        );
        assert_eq!(batch.first(), Some(&"bumped".to_string()));
    }

    /// `select_next` and `select_batch` used to order a group by two different
    /// rules: `plan_score` ranks by risk within a group, while `select_batch`
    /// walked `children` in the order someone typed the `group-add-feature`
    /// commands. Both are live — `tick` goes through `select_batch` — so the
    /// plan handed out one feature and started another.
    ///
    /// The fixture is built so the two rules cannot agree by accident:
    /// `bold` is listed first and is the riskier, `careful` is listed second
    /// and is the safer, and id order matches `children` order rather than
    /// risk order so a lexicographic tie-break would side with the old code.
    #[test]
    fn select_next_and_select_batch_order_a_group_the_same_way() {
        let mut features = HashMap::new();
        features.insert("bold".to_string(), {
            let mut f = make_feature("bold");
            f.risk = 9;
            f
        });
        features.insert("careful".to_string(), {
            let mut f = make_feature("careful");
            f.risk = 1;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![
                GroupChild::Feature("bold".to_string()),
                GroupChild::Feature("careful".to_string()),
            ];
            g
        });

        let next = select_next(&features, &groups, &[], None, 0);
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(next, Some("careful".to_string()));
        assert_eq!(
            batch.first(),
            next.as_ref(),
            "both selectors must rank within a group by the one plan order"
        );
    }

    /// `select_next` used to reach the ready set through `ready_features_for`,
    /// which has no `history` and so cannot see spin; only `select_batch`'s
    /// primary walk and the bumped path checked it. Routing every selector
    /// through `selectable` gave `select_next` the check too, and this pins
    /// that on a feature that is *not* bumped — the bumped path already has
    /// `bump_now_still_respects_spin_detection`, and it exercises
    /// `bumped_ready`, not the scored one.
    ///
    /// The second half pins the other side of the same change: `show-ready`
    /// still reads `ready_features_for` and still lists the stuck feature.
    /// The two commands diverge here on purpose, so the divergence gets a
    /// test rather than a discovery.
    #[test]
    fn select_next_refuses_a_spinning_feature_that_was_not_bumped() {
        let mut features = HashMap::new();
        for id in ["spun", "other"] {
            let mut f = make_feature(id);
            f.branch_sha = Some("sha1".to_string());
            // `spun` is the lower id and the lower risk, so plan order puts it
            // first and only the spin check can move it.
            f.risk = if id == "spun" { 1 } else { 9 };
            features.insert(id.to_string(), f);
        }
        let groups = HashMap::new();
        let history = vec![
            sel("spun", "sha1"),
            sel("spun", "sha1"),
            sel("spun", "sha1"),
        ];

        assert_eq!(
            select_next(&features, &groups, &history, None, 0),
            Some("other".to_string()),
            "select_next must skip a spinning feature even though nothing bumped it"
        );
        assert!(
            !ready_ordered(&features, &groups, &history, None, 0).contains(&"spun".to_string()),
            "show-plan's READY NOW reads ready_ordered and must not offer it either"
        );
        assert!(
            ready_features_for(&features, &groups, None, 0).contains(&"spun".to_string()),
            "show-ready reads ready_features_for, spin-blind by design: a stuck \
             feature is exactly what that view is for"
        );
    }

    /// The primary pick is now `ready_ordered`'s head, so it converges with
    /// `select_next` on work the old walk could not reach at all: that walk
    /// only ever pushed a `GroupChild::Feature` of a leaf group, so an
    /// ungrouped feature was something `select-next` handed out and `tick`
    /// refused to start. The widening is intended; this is where it is
    /// stated.
    #[test]
    fn select_batch_primary_matches_select_next_for_ungrouped_work() {
        let mut features = HashMap::new();
        features.insert("loose".to_string(), make_feature("loose"));
        let groups = HashMap::new();

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.first(),
            Some(&"loose".to_string()),
            "an ungrouped feature is startable work, and tick must be able to start it"
        );
        assert_eq!(
            batch.first(),
            select_next(&features, &groups, &[], None, 0).as_ref(),
            "primary is select_next's answer, not a second traversal's"
        );
    }

    /// A feature in a group that also holds a sub-group is the other shape the
    /// old walk could not reach: `sorted_leaf_group_ids` skips such a group, so
    /// the walk never looked inside it.
    #[test]
    fn select_batch_primary_reaches_a_feature_in_a_non_leaf_group() {
        let mut features = HashMap::new();
        features.insert("held-high".to_string(), make_feature("held-high"));

        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![
                GroupChild::Group("gsub".to_string()),
                GroupChild::Feature("held-high".to_string()),
            ];
            g
        });
        groups.insert("gsub".to_string(), make_group("gsub"));
        assert!(
            !sorted_leaf_group_ids(&features, &groups).contains(&"g1"),
            "fixture is only meaningful while g1 is not a leaf group"
        );

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.first(),
            Some(&"held-high".to_string()),
            "tick must be able to start a feature its group's shape hid from the old walk"
        );
        assert_eq!(
            batch.first(),
            select_next(&features, &groups, &[], None, 0).as_ref()
        );
    }

    // --- The archive, as the selection algorithms see it ---
    //
    // A load leaves an archived record's body on disk and puts a stub in the
    // map instead: the id, the month, and `is_done()`. These pin the contract
    // that makes that safe, at the level where it is decided — none of the
    // functions below were changed for the archive, and the point of these
    // tests is that they did not need to be.

    /// A stub is done, so a dependency on it is closed.
    ///
    /// The alternative design — leave archived ids out of the map altogether —
    /// fails here and fails silently: `features.get(dep)` is `None`,
    /// `is_some_and` is `false`, the dependency never closes, and a plan whose
    /// first phase has shipped reports that there is nothing ready to work on.
    /// One entry per finished id is the price of not having that happen, and
    /// it buys it without any of this file changing.
    #[test]
    fn a_dependency_on_an_archived_feature_is_a_closed_dependency() {
        let mut features = HashMap::new();
        let mut next = make_feature("next");
        next.dependencies = vec!["shipped".to_string()];
        features.insert("next".to_string(), next);
        features.insert(
            "shipped".to_string(),
            Feature::archived_stub("shipped", 1_772_000_000),
        );

        assert!(feature_deps_closed(&features, "next"));
        assert_eq!(
            ready_features(&features, &HashMap::new()),
            vec!["next".to_string()],
            "and the archived feature is not itself offered as work"
        );
    }

    /// An archived group is complete, so nothing that depends on it is
    /// blocked.
    ///
    /// A stub group has no children, which makes `group_complete` vacuously
    /// true of it. That reads like an accident and is not one: a group is only
    /// ever archived once every feature beneath it is done, so there is no
    /// open work an empty child list could be hiding. The failure it avoids is
    /// the same shape as the one above and just as total — every phase that
    /// follows a finished phase blocked, permanently.
    #[test]
    fn an_archived_group_blocks_nothing_that_depends_on_it() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        features.insert("open".to_string(), make_feature("open"));
        let mut live = make_group("e2");
        live.children = vec![GroupChild::Feature("open".to_string())];
        live.depends_on = vec!["e1".to_string()];
        groups.insert("e2".to_string(), live);
        groups.insert("e1".to_string(), Group::archived_stub("e1", 1_772_000_000));

        assert!(group_complete(&features, &groups, "e1"));
        assert!(
            group_blocked(&features, &groups, "e2").is_empty(),
            "got {:?}",
            group_blocked(&features, &groups, "e2")
        );
        assert_eq!(ready_features(&features, &groups), vec!["open".to_string()]);
    }

    /// Two groups, three ready features, in the style the other selector tests
    /// use. `g1` sorts before `g2`, so plan order is deterministic.
    fn two_group_fixture() -> (HashMap<String, Feature>, HashMap<String, Group>) {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for (gid, fids) in [("g1", ["a", "b"]), ("g2", ["c", "d"])] {
            let mut g = make_group(gid);
            for fid in fids {
                features.insert(fid.to_string(), make_feature(fid));
                g.children.push(GroupChild::Feature(fid.to_string()));
            }
            groups.insert(gid.to_string(), g);
        }
        (features, groups)
    }

    /// The property the whole feature is for: the head of the ordering is what
    /// select_next hands out, bump or no bump. If these ever disagree, an agent
    /// reading the list picks something different from what the forge picks.
    #[test]
    fn ready_ordered_head_always_equals_select_next() {
        let (mut features, groups) = two_group_fixture();
        let history: Vec<SelectRecord> = Vec::new();

        let ordered = ready_ordered(&features, &groups, &history, None, 0);
        let picked = select_next(&features, &groups, &history, None, 0);
        assert_eq!(ordered.first().cloned(), picked, "unbumped");

        // Bump the feature that plan order puts last.
        let last = ordered.last().cloned().expect("no ready features");
        features.get_mut(&last).unwrap().bumped_now = true;

        let ordered = ready_ordered(&features, &groups, &history, None, 0);
        let picked = select_next(&features, &groups, &history, None, 0);
        assert_eq!(ordered.first().cloned(), picked, "bumped");
        assert_eq!(
            ordered.first(),
            Some(&last),
            "a bumped feature must lead the list, not sit where plan order left it"
        );
    }

    /// A bump reorders; it must not admit work that is not actually runnable.
    #[test]
    fn a_bumped_feature_with_unmet_dependencies_does_not_jump_the_queue() {
        let (mut features, groups) = two_group_fixture();
        let mut blocked = make_feature("blocked");
        blocked.dependencies = vec!["nonexistent-and-unmet".to_string()];
        blocked.bumped_now = true;
        features.insert("blocked".to_string(), blocked);

        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_ne!(
            ordered.first().map(|s| s.as_str()),
            Some("blocked"),
            "a bump must not override dependency correctness"
        );
    }

    /// With nothing bumped the ordering is plain plan order, so this change is
    /// not a behavioural one for the ordinary case.
    #[test]
    fn ready_ordered_with_no_bumps_is_plan_order() {
        let (features, groups) = two_group_fixture();
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        let sorted_leaf_ids = sorted_leaf_group_ids(&features, &groups);
        let mut expected: Vec<(String, u32)> = ready_features_for(&features, &groups, None, 0)
            .into_iter()
            .filter_map(|id| plan_score(&features, &groups, &sorted_leaf_ids, &id).map(|s| (id, s)))
            .collect();
        expected.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let expected: Vec<String> = expected.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ordered, expected);
    }

    /// The plan's spine is the *open* phases, so an archived group is not one
    /// of them.
    ///
    /// Two things fall out of that and both are user-visible. `plan-position`
    /// quotes "#k/N" over this list, so counting the archive makes the
    /// denominator grow with every month of history and gives a finished phase
    /// a rank ahead of every live one. And `bump_to_soonest` walks it looking
    /// for somewhere to move a feature to, which must never be a group that
    /// has already shipped.
    ///
    /// A group that has been *reopened* stays in, which is the second half of
    /// the test: clearing the date it was filed under is not what moves its
    /// file, so the membership test has to be completeness as well.
    #[test]
    fn an_archived_group_is_not_part_of_the_plans_spine() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();

        let mut done = make_feature("finished");
        done.status = FeatureStatus::Merged;
        done.archived_at = Some(1_600_000_000);
        features.insert("finished".to_string(), done);
        features.insert("live".to_string(), make_feature("live"));

        let mut old = make_group("a-old");
        old.archived_at = Some(1_600_000_000);
        old.children
            .push(GroupChild::Feature("finished".to_string()));
        groups.insert("a-old".to_string(), old);
        let mut now = make_group("b-now");
        now.children.push(GroupChild::Feature("live".to_string()));
        groups.insert("b-now".to_string(), now);

        assert_eq!(
            sorted_leaf_group_ids(&features, &groups),
            vec!["b-now"],
            "an archived group is history, not shape"
        );
        let position = group_position(&features, &groups, "live").expect("live is in a group");
        assert!(
            position.contains("(#1/1)"),
            "the count a human is shown must be of open phases: {}",
            position
        );

        // Reopen the feature and the group is a phase again, date or no date.
        features.get_mut("finished").unwrap().status = FeatureStatus::Proposed;
        assert_eq!(
            sorted_leaf_group_ids(&features, &groups),
            vec!["a-old", "b-now"],
            "a group that is no longer complete is back in the plan"
        );
    }

    /// Plan order is `group_index * 10 + risk`. Held in a u8 that arithmetic
    /// saturated at 255, so from the 26th leaf group onward every feature tied
    /// and risk stopped discriminating.
    #[test]
    fn plan_order_does_not_saturate_past_twenty_five_groups() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for i in 0..30 {
            let fid = format!("f{:02}", i);
            features.insert(fid.clone(), {
                let mut f = make_feature(&fid);
                f.risk = 5;
                f
            });
            let gid = format!("g{:02}", i);
            groups.insert(gid.clone(), {
                let mut g = make_group(&gid);
                g.children.push(GroupChild::Feature(fid));
                g
            });
        }
        let ids = sorted_leaf_group_ids(&features, &groups);
        let s26 = plan_score(&features, &groups, &ids, "f26").unwrap();
        let s29 = plan_score(&features, &groups, &ids, "f29").unwrap();
        assert!(
            s26 < s29,
            "scores must keep separating past group 25: {} vs {}",
            s26,
            s29
        );
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("f00".to_string())
        );
    }

    #[test]
    fn ready_features_test() {
        let mut features = HashMap::new();
        let groups = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.dependencies = vec!["a".to_string()];
            f
        });
        assert_eq!(ready_features(&features, &groups), vec!["a"]);
    }

    /// `ready_features` itself must stay claim-blind (it backs plain existence
    /// checks elsewhere); `ready_features_for` is what `show-ready` uses to
    /// hide work someone else currently holds.
    #[test]
    fn ready_features_for_hides_a_claim_held_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let groups = HashMap::new();

        assert_eq!(
            ready_features(&features, &groups),
            vec!["a"],
            "the claim-blind query must still see it"
        );
        assert!(ready_features_for(&features, &groups, Some("agent-2"), 1_000).is_empty());
        assert_eq!(
            ready_features_for(&features, &groups, Some("agent-1"), 1_000),
            vec!["a"]
        );
    }

    #[test]
    fn check_merge_ready_test() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a", false, &[], &[]).is_empty());
    }

    #[test]
    fn check_merge_ready_acceptance_criteria_empty() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"acceptance-criteria-empty"));
    }

    /// **Defeat test.** Merge-readiness must come only from real git/CI
    /// facts, never from checklist completion — criterion 7 of
    /// `structured-feature-checklists`, and the one invariant every mutation
    /// in `crate::types`'s checklist model has to respect. This test proves
    /// that: it completes *every* checklist item on a feature that has none
    /// of the real facts `check_merge_ready` actually looks at (no branch, no
    /// green CI, no review pass), and asserts the feature is still refused.
    ///
    /// It is proven to bite, not just to pass: delete the "completing every
    /// item does nothing" property — e.g. by having `check_merge_ready` (or
    /// `dag::recompute_status`) short-circuit on `Feature::checklist` being
    /// fully complete — and this test starts failing, because `reasons` would
    /// come back empty despite `draft`/`ci_checks_green`
    /// still being exactly as unready as they started. Nothing here is a
    /// no-op assertion: every reason asserted below is a fact this feature
    /// genuinely has not established.
    #[test]
    fn defeat_checklist_completion_does_not_grant_merge_readiness() {
        let mut features = HashMap::new();
        let mut f = make_feature("a"); // draft, no branch, no CI.
        f.add_checklist_group("ship", "Ship checklist", crate::model::ChecklistOrdering::Ordered)
            .unwrap();
        f.add_checklist_item("ship", "write-tests", "write the tests")
            .unwrap();
        f.add_checklist_item("ship", "update-docs", "update the docs")
            .unwrap();
        f.complete_checklist_item("ship", "write-tests", "agent-a", 100, None)
            .unwrap();
        f.complete_checklist_item("ship", "update-docs", "agent-a", 200, None)
            .unwrap();
        assert!(
            f.checklist[0].is_complete(),
            "the checklist must actually be fully complete for this test to mean anything"
        );
        features.insert("a".to_string(), f);

        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(
            !reasons.is_empty(),
            "a feature with a fully complete checklist and no real git/CI facts \
             must still be refused merge-readiness, but check_merge_ready returned no reasons"
        );
        // Named explicitly, not just "non-empty": these are the real facts
        // that make this feature unready, and none of them moved because a
        // checklist got completed.
        assert!(reasons.contains(&"branch-has-no-commits"));
        assert!(reasons.contains(&"checks-not-green"));
        assert!(reasons.contains(&"no-branch"));
    }

    /// `ctl-no-change-ci-skip`: a branch with no commits is reported as having
    /// none, not as missing a CI report; a branch with commits still is.
    #[test]
    fn no_commits_is_reported_instead_of_a_missing_ci_report() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.draft = true;
        f.ci_tests_collected = 0;
        features.insert("a".to_string(), f.clone());
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(reasons.contains(&"branch-has-no-commits"));
        assert!(!reasons.contains(&"ci-report-missing"));

        f.draft = false;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(reasons.contains(&"ci-report-missing"));
    }

    #[test]
    fn check_merge_ready_branch_behind() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.branch_behind = true;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"branch-behind"));
    }

    #[test]
    fn check_merge_ready_ci_stale() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        // Rebase landed a new commit; CI's verdict is still against the old one.
        f.branch_sha = Some("def".to_string());
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"ci-stale"));
    }

    #[test]
    fn check_merge_ready_ci_not_stale_when_shas_match() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(!reasons.contains(&"ci-stale"));
    }

    /// `ci-results-keyed-by-config` AC2/AC5: once `required_checks` is
    /// non-empty, the legacy implicit-check reasons (`checks-not-green`,
    /// `ci-stale`) are no longer emitted at all — a project that has opted
    /// into named steps is gated purely on those. Forced false here
    /// specifically so the test can tell "ignored" from "happened to already
    /// be satisfied": if the named-step path still consulted this field, a
    /// false value here would leak a `checks-not-green` into the result.
    #[test]
    fn required_checks_non_empty_stops_gating_on_the_legacy_implicit_check() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        // The legacy field says "not green" — if it still gated, this would
        // block. It must not: once named steps are configured, this field is
        // not consulted at all.
        f.ci_checks_green = false;
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string()];
        let steps_at = vec![(
            "ci".to_string(),
            Some("abc".to_string()),
            crate::types::StepConclusion::Success,
        )];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(
            !reasons.contains(&"checks-not-green"),
            "the legacy field must be ignored once required_checks is set: {reasons:?}"
        );
    }

    /// The other half: a required step with no matching result — because
    /// nothing ever ran it, or because the only result on file belongs to a
    /// different (sha, workflow, image) key than `steps_at` was looked up
    /// under — blocks the merge by name.
    #[test]
    fn required_checks_missing_result_blocks_with_a_named_reason() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string(), "lint".to_string()];
        // Only "ci" has a result; "lint" has none at all.
        let steps_at = vec![(
            "ci".to_string(),
            Some("abc".to_string()),
            crate::types::StepConclusion::Success,
        )];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(reasons.contains(&"required-check-missing"));
    }

    /// And the satisfied case: every required step has a matching-key,
    /// successful result, so this reason is absent — the same fixture that
    /// blocks above, completed.
    #[test]
    fn required_checks_all_satisfied_blocks_nothing() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string(), "lint".to_string()];
        let steps_at = vec![
            (
                "ci".to_string(),
                Some("abc".to_string()),
                crate::types::StepConclusion::Success,
            ),
            (
                "lint".to_string(),
                Some("abc".to_string()),
                crate::types::StepConclusion::Success,
            ),
        ];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(!reasons.contains(&"required-check-missing"));
        assert!(reasons.is_empty());
    }

    #[test]
    fn check_merge_ready_ci_never_run_emits_no_ci_stale() {
        // ci_head_sha still None: CI has simply never run. That must surface
        // as "checks-not-green" only — not an extra, redundant "ci-stale".
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.ci_checks_green = false;
        f.ci_head_sha = None;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"checks-not-green"));
        assert!(!reasons.contains(&"ci-stale"));
    }

    #[test]
    fn check_merge_ready_ci_stale_combines_with_other_reasons() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.branch_sha = Some("def".to_string());
        f.branch_behind = true;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"ci-stale"));
        assert!(reasons.contains(&"branch-behind"));
    }

    /// Criterion 3 (the regression guard): unknown evidence — 0 collected,
    /// which is what every one of the plan's 70 features report today —
    /// blocks nothing while `require_test_evidence` is `false`, with no
    /// change to that feature's own configuration.
    #[test]
    fn check_merge_ready_zero_collected_does_not_block_by_default() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        assert_eq!(f.ci_tests_collected, 0, "the case every real feature is in");
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a", false, &[], &[]).is_empty());
    }

    /// Criterion 4, and the hazard the feature is named for:
    /// `ci_command='true'` reports green with no evidence
    /// (`ci_tests_collected == 0`), and `require_test_evidence: true` is what
    /// closes that — a reason naming the missing report, not the feature.
    #[test]
    fn check_merge_ready_blocks_unknown_evidence_when_required() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(reasons.contains(&"ci-report-missing"), "got: {:?}", reasons);
    }

    /// A review is not a CI primitive: a mergeable feature with no review
    /// data has no review reason, and a red CI still blocks it.
    #[test]
    fn mergeable_feature_without_review_data_has_no_review_reason() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.is_empty(), "got: {:?}", reasons);

        features.get_mut("a").unwrap().ci_checks_green = false;
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(!reasons.iter().any(|r| r.contains("review")), "got: {:?}", reasons);
        assert!(reasons.contains(&"checks-not-green"), "got: {:?}", reasons);
    }

    /// A red run is named by its failure, not by the report it left out.
    #[test]
    fn red_run_does_not_report_missing_evidence() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.ci_checks_green = false;
        f.ci_tests_collected = 0;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(reasons.contains(&"checks-not-green"), "got: {:?}", reasons);
        assert!(!reasons.contains(&"ci-report-missing"), "got: {:?}", reasons);
    }

    /// A real, reported count — the CI command actually wrote
    /// `FORGECTL_CI_REPORT` — satisfies `require_test_evidence`: the reason is
    /// about *unknown* evidence, not about a bare number being small.
    #[test]
    fn check_merge_ready_reported_evidence_satisfies_the_requirement() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.ci_tests_collected = 12;
        f.ci_tests_executed = 12;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(
            !reasons.contains(&"ci-report-missing"),
            "got: {:?}",
            reasons
        );
    }

    #[test]
    fn select_batch_returns_primary_and_speculative() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let a = touching(make_feature("a"), &["src/a.rs"]);
        let b = touching(make_feature("b"), &["src/b.rs"]);
        let c = touching(make_feature("c"), &["src/c.rs"]);
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), b);
        features.insert("c".to_string(), c);
        let mut g1 = make_group("p1");
        g1.children = vec![GroupChild::Feature("a".to_string())];
        let mut g2 = make_group("p2");
        g2.children = vec![
            GroupChild::Feature("b".to_string()),
            GroupChild::Feature("c".to_string()),
        ];
        groups.insert("p1".to_string(), g1);
        groups.insert("p2".to_string(), g2);
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0], "a");
    }

    /// Every feature in one group, `g`, listed in the argument's order, with
    /// no dependency edges between them. The owner decisions of 12 November
    /// 2026 (`ctl/docs/decisions.md`) make this the case that matters: the
    /// group says nothing about order, so nothing here may serialise.
    fn one_group(specs: &[(&str, &[&str])]) -> (HashMap<String, Feature>, HashMap<String, Group>) {
        let mut features = HashMap::new();
        let mut g = make_group("g");
        for (id, paths) in specs {
            features.insert((*id).to_string(), touching(make_feature(id), paths));
            g.children.push(GroupChild::Feature((*id).to_string()));
        }
        let mut groups = HashMap::new();
        groups.insert("g".to_string(), g);
        (features, groups)
    }

    /// The reproduction from a Melt product, 12 November 2026: ready work in
    /// one group came back one feature wide. Three ready features with
    /// disjoint touchpoints, one group, no edges: `select_batch` with
    /// `max_speculative` 2 returns all three. Defeat target: restore the
    /// same-group `continue` in `select_batch_with_skips` and this fails.
    #[test]
    fn one_group_with_disjoint_touchpoints_and_no_edges_fills_the_wave() {
        let (features, groups) = one_group(&[
            ("a", &["src/a.rs"]),
            ("b", &["src/b.rs"]),
            ("c", &["src/c.rs"]),
        ]);
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            "sharing a group orders nothing; only depends_on does"
        );
    }

    /// Two ready features in one group that both declare `src/lib.rs`, no
    /// edges: both are picked, and the result reports the overlap on each
    /// side, naming the path. forgectl reports; the integrator decides.
    /// Defeat target: restore the overlap refusal in
    /// `select_batch_with_skips` and this fails.
    #[test]
    fn an_overlapping_pair_is_picked_together_and_the_overlap_is_reported() {
        let (features, groups) = one_group(&[("a", &["src/lib.rs"]), ("b", &["src/lib.rs"])]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 1);
        assert_eq!(batch.picks, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(
            batch.reports,
            vec![
                PickReport {
                    feature_id: "a".to_string(),
                    touchpoints_declared: true,
                    overlaps: vec![Overlap {
                        with: "b".to_string(),
                        paths: vec!["src/lib.rs".to_string()],
                        claimed: false,
                    }],
                },
                PickReport {
                    feature_id: "b".to_string(),
                    touchpoints_declared: true,
                    overlaps: vec![Overlap {
                        with: "a".to_string(),
                        paths: vec!["src/lib.rs".to_string()],
                        claimed: false,
                    }],
                },
            ]
        );
        assert_eq!(batch.reports[1].lines(), vec!["OVERLAP b a: src/lib.rs".to_string()]);
    }

    /// A ready feature with no touchpoints beside a declared one is picked,
    /// and reported as undeclared rather than refused.
    #[test]
    fn an_undeclared_feature_is_picked_and_reported_as_undeclared() {
        let (features, groups) = one_group(&[("a-declared", &["src/a.rs"]), ("b-blind", &[])]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.picks, vec!["a-declared".to_string(), "b-blind".to_string()]);
        assert!(batch.reports[0].touchpoints_declared);
        assert!(batch.reports[0].overlaps.is_empty());
        assert!(!batch.reports[1].touchpoints_declared);
        assert_eq!(batch.reports[1].lines(), vec!["UNDECLARED b-blind".to_string()]);
    }

    /// A feature whose touchpoints meet a feature another caller has claimed
    /// is still eligible, as the primary even, and the report names the
    /// claimed feature with `claimed: true` and the shared paths. It used to
    /// be dropped from every position.
    #[test]
    fn a_feature_overlapping_a_live_claim_can_be_the_primary_and_the_claim_is_reported() {
        let (mut features, groups) = one_group(&[
            ("held", &["src/lib.rs"]),
            ("next", &["src/lib.rs", "src/next.rs"]),
        ]);
        let held = features.get_mut("held").unwrap();
        held.claimed_by = Some("someone-else".to_string());
        held.claimed_at = Some(1_000);
        let batch = select_batch_with_skips(&features, &groups, &[], Some("me"), 1_000, 0);
        assert_eq!(batch.picks, vec!["next".to_string()], "the claim itself is not offered");
        assert_eq!(
            batch.reports[0].overlaps,
            vec![Overlap {
                with: "held".to_string(),
                paths: vec!["src/lib.rs".to_string()],
                claimed: true,
            }]
        );
        assert_eq!(
            batch.reports[0].lines(),
            vec!["OVERLAP next held: src/lib.rs (claimed, in flight)".to_string()]
        );
    }

    /// `depends_on` is the one thing that serialises: with `b` waiting on `a`
    /// the two are never picked together, and `b` is not eligible while `a`
    /// is open. Once `a` is done, `b` is offered.
    #[test]
    fn a_dependency_edge_is_the_only_thing_that_keeps_a_pair_apart() {
        let (mut features, groups) = one_group(&[
            ("a", &["src/a.rs"]),
            ("b", &["src/b.rs"]),
            ("c", &["src/c.rs"]),
        ]);
        features.get_mut("b").unwrap().dependencies = vec!["a".to_string()];
        for max in 0..4 {
            let batch = select_batch(&features, &groups, &[], None, 0, max);
            assert!(
                !(batch.contains(&"a".to_string()) && batch.contains(&"b".to_string())),
                "a and b are never picked together (max_speculative {max}): {batch:?}"
            );
            assert!(!batch.contains(&"b".to_string()), "b waits on a");
        }
        assert!(!ready_ordered(&features, &groups, &[], None, 0).contains(&"b".to_string()));
        features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 2),
            vec!["b".to_string(), "c".to_string()]
        );
    }

    /// The reproduce case at full size, through `next`: one group, 21 ready
    /// features with pairwise disjoint touchpoints and no edges, `next -n 3`
    /// gives 3 picks. The same fixture with all 21 declaring one shared path
    /// also gives 3 picks, each reporting its overlaps with the other two.
    #[test]
    fn twenty_one_ready_in_one_group_give_a_wave_of_three_with_or_without_overlap() {
        let ids: Vec<String> = (0..21).map(|i| format!("f{:02}", i)).collect();
        let disjoint: Vec<(String, String)> =
            ids.iter().map(|id| (id.clone(), format!("src/{id}.rs"))).collect();
        let build = |path_of: &dyn Fn(&str) -> String| {
            let mut features = HashMap::new();
            let mut g = make_group("g");
            for id in &ids {
                features.insert(id.clone(), touching(make_feature(id), &[&path_of(id)]));
                g.children.push(GroupChild::Feature(id.clone()));
            }
            let mut groups = HashMap::new();
            groups.insert("g".to_string(), g);
            (features, groups)
        };
        let path_for = |id: &str| -> String {
            disjoint.iter().find(|(i, _)| i == id).map(|(_, p)| p.clone()).unwrap()
        };
        let none = |_: &str| false;

        let (features, groups) = build(&path_for);
        let sel = crate::view::next_n(&features, &groups, &[], None, 0, 3, &none);
        assert_eq!(sel.picks.len(), 3, "{:?}", sel.picks);
        assert!(sel.reports.iter().all(|r| r.overlaps.is_empty() && r.touchpoints_declared));

        let (features, groups) = build(&|_: &str| "src/shared.rs".to_string());
        let sel = crate::view::next_n(&features, &groups, &[], None, 0, 3, &none);
        assert_eq!(sel.picks.len(), 3, "{:?}", sel.picks);
        for report in &sel.reports {
            assert_eq!(report.overlaps.len(), 2, "{report:?}");
            assert!(report
                .overlaps
                .iter()
                .all(|o| o.paths == vec!["src/shared.rs".to_string()] && !o.claimed));
        }
    }

    // --- priority_rank ---

    fn ranked(id: &str, rank: i64) -> Feature {
        let mut f = make_feature(id);
        f.priority_rank = rank;
        f
    }

    /// What `ready_ordered` did before `priority_rank` existed, written out
    /// independently: bumped-and-eligible first by id, then plan score, then
    /// id. The fixture here is what `two_group_fixture` and the risk tests
    /// above describe, so a drift in either direction shows.
    fn legacy_order(
        features: &HashMap<String, Feature>,
        groups: &HashMap<String, Group>,
    ) -> Vec<String> {
        let sorted_leaf_ids = sorted_leaf_group_ids(features, groups);
        let mut bumped: Vec<String> = features
            .iter()
            .filter(|(id, f)| f.bumped_now && selectable(features, groups, &[], None, 0, id))
            .map(|(id, _)| id.clone())
            .collect();
        bumped.sort();
        let mut scored: Vec<(String, u32)> = features
            .keys()
            .filter(|id| !bumped.contains(id))
            .filter(|id| selectable(features, groups, &[], None, 0, id))
            .filter_map(|id| {
                plan_score(features, groups, &sorted_leaf_ids, id).map(|s| (id.clone(), s))
            })
            .collect();
        scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        bumped.extend(scored.into_iter().map(|(id, _)| id));
        bumped
    }

    /// A plan nobody has ranked — every feature at the default 0 — is ordered
    /// exactly as it was before the key existed: groups, risk, bumps and the
    /// id tie-break all land the same. This is what makes the format bump a
    /// no-op for the live schedule.
    #[test]
    fn all_zero_ranks_preserve_the_legacy_order() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let layout: [(&str, &[&str]); 3] = [("g1", &["b", "a", "c"]), ("g2", &["e", "d"]), ("g3", &["f"])];
        for (gid, fids) in layout {
            let mut g = make_group(gid);
            for (i, fid) in fids.iter().enumerate() {
                let mut f = make_feature(fid);
                f.risk = [9, 1, 5][i];
                features.insert(fid.to_string(), f);
                g.children.push(GroupChild::Feature(fid.to_string()));
            }
            groups.insert(gid.to_string(), g);
        }
        features.insert("loose".to_string(), make_feature("loose"));
        features.get_mut("e").unwrap().bumped_now = true;
        features.get_mut("f").unwrap().bumped_now = true;
        assert!(features.values().all(|f| f.priority_rank == 0));

        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered, legacy_order(&features, &groups));
        assert_eq!(
            ordered,
            ["e", "f", "a", "c", "b", "d", "loose"],
            "bumped by id, then group order, then risk, then id, ungrouped last"
        );
    }

    /// A lower rank runs ahead of an earlier group and a lower risk: rank
    /// sits above the legacy plan order, not beside it.
    #[test]
    fn a_lower_rank_outranks_group_order_and_risk() {
        let (mut features, groups) = two_group_fixture();
        // `d` is in the later group and `b` is the riskier of its own group.
        features.get_mut("d").unwrap().priority_rank = -1;
        features.get_mut("b").unwrap().risk = 9;
        features.get_mut("b").unwrap().priority_rank = -5;
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered, ["b", "d", "a", "c"]);
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("b".to_string())
        );
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 2).first(),
            Some(&"b".to_string()),
            "both selectors read the one comparator"
        );
    }

    /// `bump-now` still comes first, however low the rank beneath it.
    #[test]
    fn a_bump_still_precedes_the_lowest_rank() {
        let (mut features, groups) = two_group_fixture();
        features.get_mut("a").unwrap().priority_rank = i64::MIN;
        features.get_mut("d").unwrap().bumped_now = true;
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered.first().map(String::as_str), Some("d"));
        assert_eq!(ordered.get(1).map(String::as_str), Some("a"));
    }

    /// Dependencies decide eligibility; a rank only orders what is eligible.
    #[test]
    fn a_lower_rank_cannot_bypass_an_unsatisfied_dependency() {
        let mut features = HashMap::new();
        features.insert("blocker".to_string(), ranked("blocker", 10));
        features.insert("eager".to_string(), {
            let mut f = ranked("eager", i64::MIN);
            f.dependencies = vec!["blocker".to_string()];
            f
        });
        let groups = HashMap::new();
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered, ["blocker"], "the ranked feature is not offered at any position");
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("blocker".to_string())
        );
        assert!(
            !select_batch(&features, &groups, &[], None, 0, 2).contains(&"eager".to_string())
        );

        // Nor does a bump on top of the rank.
        features.get_mut("eager").unwrap().bumped_now = true;
        assert_eq!(ready_ordered(&features, &groups, &[], None, 0), ["blocker"]);
    }

    /// A rank does not loosen a group gate either: a feature in a group that
    /// waits on an unfinished group is not offered however low its rank.
    #[test]
    fn a_lower_rank_cannot_bypass_a_group_gate() {
        let (mut features, mut groups) = two_group_fixture();
        groups.get_mut("g2").unwrap().depends_on = vec!["g1".to_string()];
        features.get_mut("c").unwrap().priority_rank = i64::MIN;
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered, ["a", "b"]);
    }

    /// `risk` stays risk: two features at different risks but one rank lower
    /// than the other order by rank, and risk never reorders across ranks.
    #[test]
    fn risk_never_reorders_across_ranks() {
        let mut features = HashMap::new();
        for (id, risk, rank) in [("safe", 1u8, 1i64), ("risky", 10, 0)] {
            let mut f = ranked(id, rank);
            f.risk = risk;
            features.insert(id.to_string(), f);
        }
        let groups = HashMap::new();
        assert_eq!(
            ready_ordered(&features, &groups, &[], None, 0),
            ["risky", "safe"]
        );
    }

    /// A tiny deterministic generator, so the property below runs over many
    /// group layouts without a dependency.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n.max(1)
        }
    }

    /// The property from the spec: renaming, reordering and reparenting
    /// semantic groups never changes feature selection once ranks decide.
    ///
    /// Each trial lays the same eight distinct-rank features out in a fresh
    /// group structure — random group ids (which is what the legacy plan
    /// order sorted on), random membership order, random nesting under a
    /// random parent, and a random subset left ungrouped — and the full
    /// ordering, `select_next` and the batch primary all come back identical
    /// to the groupless baseline. The same loop with every rank equal is
    /// what the legacy tie-break still answers, and that case is pinned by
    /// `all_zero_ranks_preserve_the_legacy_order` rather than here.
    #[test]
    fn group_structure_never_changes_selection_once_ranks_decide() {
        let ids = ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7"];
        let ranks: [i64; 8] = [3, -1, 7, 0, -4, 12, 1, -9];
        let mut baseline_features = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            let mut f = ranked(id, ranks[i]);
            f.risk = (i as u8 % 10) + 1;
            baseline_features.insert(id.to_string(), f);
        }
        let no_groups = HashMap::new();
        let baseline = ready_ordered(&baseline_features, &no_groups, &[], None, 0);
        assert_eq!(baseline, ["f7", "f4", "f1", "f3", "f6", "f0", "f2", "f5"]);

        let mut rng = Lcg(0x5eed);
        for trial in 0..200 {
            let mut groups: HashMap<String, Group> = HashMap::new();
            let group_count = 1 + rng.below(4);
            let gids: Vec<String> = (0..group_count)
                .map(|_| format!("g{:08x}", rng.next() as u32))
                .collect();
            for gid in &gids {
                groups.insert(gid.clone(), make_group(gid));
            }
            // Random reparenting: each group but the first may sit under an
            // earlier one, which is what turns a leaf into a non-leaf.
            for (i, gid) in gids.iter().enumerate().skip(1) {
                if rng.below(2) == 0 {
                    let parent = gids[rng.below(i)].clone();
                    groups
                        .get_mut(&parent)
                        .unwrap()
                        .children
                        .push(GroupChild::Group(gid.clone()));
                }
            }
            // Random membership and order; some features stay ungrouped.
            let mut order: Vec<&str> = ids.to_vec();
            for i in (1..order.len()).rev() {
                order.swap(i, rng.below(i + 1));
            }
            for fid in order {
                if rng.below(5) == 0 {
                    continue;
                }
                let gid = &gids[rng.below(gids.len())];
                groups
                    .get_mut(gid)
                    .unwrap()
                    .children
                    .push(GroupChild::Feature(fid.to_string()));
            }

            let ordered = ready_ordered(&baseline_features, &groups, &[], None, 0);
            assert_eq!(ordered, baseline, "trial {trial}: groups {gids:?}");
            assert_eq!(
                select_next(&baseline_features, &groups, &[], None, 0).as_deref(),
                Some("f7"),
                "trial {trial}"
            );
            assert_eq!(
                select_batch(&baseline_features, &groups, &[], None, 0, 2)
                    .first()
                    .map(String::as_str),
                Some("f7"),
                "trial {trial}"
            );
        }
    }

    /// `--explain` carries every ordering input per eligible candidate, in
    /// pick order, and the ids match the wave's ordering exactly.
    #[test]
    fn explain_lists_every_ordering_input_per_candidate() {
        let (mut features, groups) = two_group_fixture();
        features.get_mut("c").unwrap().priority_rank = -2;
        features.get_mut("d").unwrap().bumped_now = true;
        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        let order: Vec<&str> = explanation.ordering.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(order, ["d", "c", "a", "b"]);
        assert_eq!(
            order,
            ready_ordered(&features, &groups, &[], None, 0)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        let d = &explanation.ordering[0];
        assert!(d.bumped);
        assert_eq!(d.priority_rank, 0);
        let c = &explanation.ordering[1];
        assert!(!c.bumped);
        assert_eq!(c.priority_rank, -2);
        assert!(c.plan_order > explanation.ordering[2].plan_order, "c sits in the later group");
        assert_eq!(c.explain(), format!("c: bump=none rank=-2 plan_order={} tie-break=id", c.plan_order));
    }

    // --- Milestone barriers ---

    fn barrier(id: &str, prereqs: &[&str]) -> crate::barrier::Barrier {
        crate::barrier::Barrier::new(id, id, prereqs.iter().map(|s| s.to_string()).collect())
    }

    /// A barrier is a readiness gate like a dependency: the dependent is not
    /// in the ready set, not in the ordering, and not a pick until every
    /// prerequisite is done. A bare group map carries no barriers, so the
    /// same plan without them is wide open — which is also what keeps every
    /// pre-barrier call site above meaning what it meant.
    #[test]
    fn a_barrier_holds_a_feature_back_until_its_prerequisites_are_done() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), make_feature("b"));
        let mut z = make_feature("z");
        z.barriers = vec!["after-ab".to_string()];
        features.insert("z".to_string(), z);
        let groups: HashMap<String, Group> = HashMap::new();
        let mut barriers = HashMap::new();
        barriers.insert("after-ab".to_string(), barrier("after-ab", &["a", "b"]));
        let gated = crate::barrier::Gated {
            groups: &groups,
            barriers: &barriers,
        };

        let mut ready = ready_features(&features, &gated);
        ready.sort();
        assert_eq!(ready, vec!["a".to_string(), "b".to_string()]);
        assert!(!ready_ordered(&features, &gated, &[], None, 0).contains(&"z".to_string()));
        assert!(!select_batch(&features, &gated, &[], None, 0, 2).contains(&"z".to_string()));
        // Without the barrier map, nothing holds z.
        assert!(ready_features(&features, &groups).contains(&"z".to_string()));

        features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(!ready_features(&features, &gated).contains(&"z".to_string()));
        features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert_eq!(ready_features(&features, &gated), vec!["z".to_string()]);
        assert_eq!(select_next(&features, &gated, &[], None, 0), Some("z".to_string()));
    }

    /// `--explain` names the barrier, by id, as the reason a feature that is
    /// otherwise in order (not done, dependencies closed, group clear) is not
    /// ready. It is not in `ready_features`, so without this arm it would be
    /// silently absent — the one thing an operator asking "why is phase B
    /// not starting" cannot work with.
    #[test]
    fn select_batch_explain_names_the_open_barrier() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), touching(make_feature("a"), &["src/a.rs"]));
        let mut z = touching(make_feature("z"), &["src/z.rs"]);
        z.barriers = vec!["m".to_string()];
        features.insert("z".to_string(), z);
        let groups: HashMap<String, Group> = HashMap::new();
        let mut barriers = HashMap::new();
        barriers.insert("m".to_string(), barrier("m", &["a"]));
        let gated = crate::barrier::Gated {
            groups: &groups,
            barriers: &barriers,
        };

        let explanation = select_batch_explain(&features, &gated, &[], None, 0, 2);
        assert_eq!(explanation.picks, vec!["a".to_string()]);
        let z_skip = explanation
            .skipped
            .iter()
            .find(|s| s.feature_id == "z")
            .expect("z is explained");
        assert_eq!(
            z_skip.reason,
            ExplainReason::BarrierOpen {
                barrier: "m".to_string()
            }
        );
        assert_eq!(z_skip.to_string(), "z: waiting on barrier m (not complete)");
        assert!(!explanation.ordering.iter().any(|k| k.id == "z"));
        assert_eq!(
            dominant_skip_cause(&explanation.skipped),
            Some(("waiting on a barrier".to_string(), 1))
        );
    }

    /// The property the whole design rests on: a barrier is a copy of a
    /// group's features at creation. Renaming the group, moving it under a
    /// new parent and adding a feature to it afterwards change neither the
    /// barrier nor what it holds back.
    #[test]
    fn reparenting_and_renaming_groups_after_a_barrier_is_created_changes_nothing() {
        let mut features = HashMap::new();
        for id in ["a", "late", "z"] {
            features.insert(id.to_string(), make_feature(id));
        }
        features.get_mut("z").unwrap().barriers = vec!["after-phase-a".to_string()];
        let mut groups = HashMap::new();
        let mut phase_a = make_group("phase-a");
        phase_a.children = vec![GroupChild::Feature("a".to_string())];
        groups.insert("phase-a".to_string(), phase_a);

        let snapshot = crate::barrier::descendant_feature_ids(&groups, "phase-a");
        let mut barriers = HashMap::new();
        barriers.insert(
            "after-phase-a".to_string(),
            crate::barrier::Barrier::new("after-phase-a", "after phase A", snapshot),
        );
        features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        let before = {
            let gated = crate::barrier::Gated {
                groups: &groups,
                barriers: &barriers,
            };
            assert!(ready_features(&features, &gated).contains(&"z".to_string()));
            barriers["after-phase-a"].clone()
        };

        // Now rename, reparent, and grow the group.
        groups.get_mut("phase-a").unwrap().name = "Phase A (renamed)".to_string();
        groups
            .get_mut("phase-a")
            .unwrap()
            .children
            .push(GroupChild::Feature("late".to_string()));
        let mut release = make_group("release");
        release.children = vec![GroupChild::Group("phase-a".to_string())];
        groups.insert("release".to_string(), release);

        let gated = crate::barrier::Gated {
            groups: &groups,
            barriers: &barriers,
        };
        assert_eq!(barriers["after-phase-a"], before);
        assert!(
            ready_features(&features, &gated).contains(&"z".to_string()),
            "`late` joined the group after the snapshot, so it is not a prerequisite"
        );
        assert_eq!(
            crate::barrier::descendant_feature_ids(&groups, "phase-a").len(),
            2,
            "the group did change; the barrier did not follow it"
        );
    }

    /// A feature listed by two groups is one unit of work: it is dispatched
    /// once, and a rollup counts it once.
    #[test]
    fn duplicate_membership_never_duplicates_dispatch_or_completion() {
        let mut features = HashMap::new();
        features.insert("shared".to_string(), touching(make_feature("shared"), &["src/s.rs"]));
        features.insert("other".to_string(), touching(make_feature("other"), &["src/o.rs"]));
        let mut groups = HashMap::new();
        let mut g1 = make_group("g1");
        g1.children = vec![
            GroupChild::Feature("shared".to_string()),
            GroupChild::Feature("shared".to_string()),
        ];
        g1.completion = CompletionRule::NOfM(2);
        let mut g2 = make_group("g2");
        g2.children = vec![
            GroupChild::Feature("shared".to_string()),
            GroupChild::Feature("other".to_string()),
        ];
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);

        let picks = select_batch(&features, &groups, &[], None, 0, 4);
        assert_eq!(
            picks.iter().filter(|p| *p == "shared").count(),
            1,
            "{picks:?}"
        );
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_eq!(ordered.iter().filter(|p| *p == "shared").count(), 1);

        features.get_mut("shared").unwrap().status = FeatureStatus::Merged;
        assert!(
            !group_complete(&features, &groups, "g1"),
            "one distinct feature done is one, not two, toward n-of-m"
        );
        assert!(!group_complete(&features, &groups, "g2"));
        features.get_mut("other").unwrap().status = FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "g2"));
    }

    /// The empty cases, spelled out: All is vacuously complete, Any is not,
    /// and an n-of-m of zero is not a threshold anyone meant.
    #[test]
    fn empty_group_completion_is_explicit() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        groups.insert("all".to_string(), make_group("all"));
        let mut any = make_group("any");
        any.completion = CompletionRule::AnyChildDone;
        groups.insert("any".to_string(), any);
        let mut zero = make_group("zero");
        zero.completion = CompletionRule::NOfM(0);
        groups.insert("zero".to_string(), zero);
        assert!(group_complete(&features, &groups, "all"));
        assert!(!group_complete(&features, &groups, "any"));
        assert!(!group_complete(&features, &groups, "zero"));
    }

/// `killed-ci-run-recorded-as-failure`: a lost outcome is named, not read as
/// a red suite — and a real failure still is.
#[test]
fn an_interrupted_ci_run_is_named_as_such_and_not_as_checks_not_green() {
    let mut f = make_feature("killed");
    f.ci_checks_green = false;
    f.ci_interrupted = true;
    let mut features = HashMap::new();
    features.insert("killed".to_string(), f);
    let reasons = check_merge_ready(&features, "killed", false, &[], &[]);
    assert!(reasons.contains(&"ci-interrupted"), "{reasons:?}");
    assert!(!reasons.contains(&"checks-not-green"), "{reasons:?}");

    let mut g = make_feature("failed");
    g.ci_checks_green = false;
    g.ci_interrupted = false;
    let mut features = HashMap::new();
    features.insert("failed".to_string(), g);
    let reasons = check_merge_ready(&features, "failed", false, &[], &[]);
    assert!(reasons.contains(&"checks-not-green"), "{reasons:?}");
    assert!(!reasons.contains(&"ci-interrupted"), "{reasons:?}");
}

    fn external(reference: &str) -> crate::types::ExternalDependency {
        crate::types::ExternalDependency::new(reference).expect("a well-formed ref")
    }

    /// `forgectl-external-plan-dependency`: an unresolved dependency on another
    /// plan's feature keeps a feature out of `ready_features`, `ready_ordered`
    /// and `select_next`, exactly like an open same-plan dependency. Recording
    /// evidence releases it.
    #[test]
    fn external_dependency_unresolved_holds_a_feature_back_until_resolved() {
        let mut features = HashMap::new();
        let mut ui = make_feature("ui");
        ui.risk = 1;
        ui.external_dependencies = vec![external("web:login-page")];
        features.insert("ui".to_string(), ui);
        let mut other = make_feature("other");
        other.risk = 9;
        features.insert("other".to_string(), other);
        let groups: HashMap<String, Group> = HashMap::new();

        assert_eq!(ready_features(&features, &groups), vec!["other".to_string()]);
        assert_eq!(
            ready_ordered(&features, &groups, &[], None, 0),
            vec!["other".to_string()]
        );
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("other".to_string())
        );
        assert!(!feature_deps_closed(&features, "ui"));
        assert_eq!(
            crate::view::waits_on(&features, &groups, "ui"),
            vec!["external:web:login-page".to_string()]
        );
        // Nor can it start stacked: there is no branch here to stand on.
        assert!(!crate::feature_deps_stackable(&features, "ui", 3, &|_| None));

        features.get_mut("ui").unwrap().external_dependencies[0].evidence =
            Some("web merged login-page at abc123".to_string());
        let mut ready = ready_features(&features, &groups);
        ready.sort();
        assert_eq!(ready, vec!["other".to_string(), "ui".to_string()]);
        assert_eq!(
            ready_ordered(&features, &groups, &[], None, 0),
            vec!["ui".to_string(), "other".to_string()],
            "resolved, it takes its place in pick order (lower risk first)"
        );
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("ui".to_string())
        );
        assert!(crate::view::waits_on(&features, &groups, "ui").is_empty());
    }

    /// Every unresolved ref must be resolved, not just one; and a feature
    /// with both kinds of dependency waits on both.
    #[test]
    fn external_dependency_every_ref_and_every_same_plan_dependency_must_close() {
        let mut features = HashMap::new();
        features.insert("base".to_string(), make_feature("base"));
        let mut z = make_feature("z");
        z.dependencies = vec!["base".to_string()];
        z.external_dependencies = vec![external("web:a"), external("melt:b")];
        features.insert("z".to_string(), z);
        let groups: HashMap<String, Group> = HashMap::new();
        assert_eq!(
            crate::view::waits_on(&features, &groups, "z"),
            vec![
                "base".to_string(),
                "external:web:a".to_string(),
                "external:melt:b".to_string()
            ]
        );
        features.get_mut("base").unwrap().status = FeatureStatus::Merged;
        features.get_mut("z").unwrap().external_dependencies[0].evidence = Some("e".into());
        assert!(!ready_features(&features, &groups).contains(&"z".to_string()));
        features.get_mut("z").unwrap().external_dependencies[1].evidence = Some("e".into());
        assert_eq!(ready_features(&features, &groups), vec!["z".to_string()]);
    }

    /// The merge gate names the reason, and only while the ref is unresolved.
    #[test]
    fn external_dependency_check_merge_ready_names_the_reason_until_resolved() {
        let mut features = HashMap::new();
        let mut f = make_feature("f");
        f.draft = false;
        f.ci_checks_green = true;
        f.branch_sha = Some("abc".to_string());
        f.ci_head_sha = Some("abc".to_string());
        f.mergeable = true;
        f.external_dependencies = vec![external("web:login-page")];
        features.insert("f".to_string(), f);
        let reasons = check_merge_ready(&features, "f", false, &[], &[]);
        assert_eq!(reasons, vec!["external-dependency-unresolved"]);
        features.get_mut("f").unwrap().external_dependencies[0].evidence = Some("done".into());
        assert!(check_merge_ready(&features, "f", false, &[], &[]).is_empty());
    }

    /// The ref syntax: `<plan-or-repo>:<feature-id>`, both parts named.
    #[test]
    fn external_dependency_ref_syntax_is_checked() {
        assert_eq!(
            crate::types::ExternalDependency::parse_reference("web:login").unwrap(),
            ("web", "login")
        );
        for bad in ["login", ":login", "web:", " : ", "", "web:a:b", "web :a"] {
            assert!(
                crate::types::ExternalDependency::parse_reference(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(!external("web:x").is_resolved());
    }
