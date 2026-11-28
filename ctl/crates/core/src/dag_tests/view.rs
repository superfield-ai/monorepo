    // --- `show` / `next` coherence (forgectl-unified-show-and-next) ---------
    //
    // These tests are about one claim: `show` and `next` cannot disagree,
    // because both read `crate::view`. The fixtures are generated, not
    // hand-picked, so a disagreement has to survive a few hundred plans.

    mod view_coherence {
        use super::*;
        use crate::dag;
        use crate::view::*;

        const NOW: u64 = 1_000_000;
        const ME: &str = "me";

        /// A tiny deterministic generator: the property tests need variety,
        /// not cryptography, and a fixed seed makes a failure reproducible.
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                self.0 >> 33
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
        }

        const PATHS: [&str; 4] = ["a/x.rs", "a", "b/y.rs", "c/z.rs"];

        fn generated(seed: u64) -> (HashMap<String, Feature>, HashMap<String, Group>) {
            let mut r = Lcg(seed);
            let n = 3 + r.below(12) as usize;
            let mut features = HashMap::new();
            let ids: Vec<String> = (0..n).map(|i| format!("f{i:02}")).collect();
            for (i, id) in ids.iter().enumerate() {
                let mut f = make_feature(id);
                f.risk = 1 + r.below(9) as u8;
                // Was the retired parallel flag; still drawn so every seed
                // generates the plan it always did.
                let _ = r.below(4);
                for _ in 0..r.below(3) {
                    if i > 0 {
                        let dep = ids[r.below(i as u64) as usize].clone();
                        if !f.dependencies.contains(&dep) {
                            f.dependencies.push(dep);
                        }
                    }
                }
                if r.below(5) != 0 {
                    for _ in 0..1 + r.below(2) {
                        let p = PATHS[r.below(4) as usize].to_string();
                        if !f.expected_touchpoints.contains(&p) {
                            f.expected_touchpoints.push(p);
                        }
                    }
                }
                match r.below(6) {
                    0 => f.status = crate::model::FeatureStatus::Merged,
                    1 => f.status = crate::model::FeatureStatus::InProgress,
                    _ => {}
                }
                match r.below(6) {
                    0 => {
                        f.claimed_by = Some("other".to_string());
                        f.claimed_at = Some(NOW - r.below(1000));
                    }
                    1 => {
                        f.claimed_by = Some(ME.to_string());
                        f.claimed_at = Some(NOW);
                    }
                    _ => {}
                }
                features.insert(id.clone(), f);
            }
            let mut groups: HashMap<String, Group> = HashMap::new();
            let group_count = 1 + r.below(3) as usize;
            for g in 0..group_count {
                groups.insert(format!("g{g}"), make_group(&format!("g{g}")));
            }
            for id in &ids {
                // One in five features is left ungrouped on purpose.
                if r.below(5) == 0 {
                    continue;
                }
                let g = format!("g{}", r.below(group_count as u64));
                groups
                    .get_mut(&g)
                    .unwrap()
                    .children
                    .push(GroupChild::Feature(id.clone()));
            }
            if group_count > 1 && r.below(2) == 0 {
                groups.get_mut("g1").unwrap().depends_on.push("g0".to_string());
            }
            (features, groups)
        }

        fn none(_: &str) -> bool {
            false
        }

        fn filters() -> Vec<ShowFilter> {
            let d = ShowFilter::default();
            vec![
                d.clone(),
                ShowFilter { ready: true, ..d.clone() },
                ShowFilter { ready: true, include_claimed: true, ..d.clone() },
                ShowFilter { completed: true, ..d.clone() },
                ShowFilter { claimed: true, ..d.clone() },
                ShowFilter { unclaimed: true, ..d.clone() },
                ShowFilter { blocked: true, ..d.clone() },
                ShowFilter { all: true, ..d.clone() },
                ShowFilter { group: Some("g0".to_string()), ..d.clone() },
                ShowFilter { claimed: true, blocked: true, ..d },
            ]
        }

        /// Everything that must hold between the ready rows `show` printed and
        /// the set `next` draws from. Returns the violations, so the defeat
        /// test below can run the same checker against a broken `show`.
        fn violations(
            features: &HashMap<String, Feature>,
            groups: &HashMap<String, Group>,
            shown_ready: &[String],
        ) -> Vec<String> {
            let mut bad = Vec::new();
            let strict = ready_ids(features, groups, &[], Some(ME), NOW, false);
            let mut a: Vec<&String> = shown_ready.iter().collect();
            let mut b: Vec<&String> = strict.iter().collect();
            a.sort();
            b.sort();
            if a != b {
                bad.push(format!("show --ready {a:?} != the ready set {b:?}"));
            }
            for id in shown_ready {
                let f = &features[id];
                if dag::is_claim_blocking(f, Some(ME), NOW) {
                    bad.push(format!("{id} is shown ready while another caller holds it"));
                }
            }
            bad
        }

        /// The properties above are vacuous on plans that never reach the
        /// interesting states, so say the generator reaches all of them.
        #[test]
        fn generated_plans_reach_every_state_and_a_conflict() {
            let mut seen = HashSet::new();
            let mut conflicts = 0;
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let view = show_view(
                    &features,
                    &groups,
                    &[],
                    Some(ME),
                    NOW,
                    &ShowFilter { all: true, ..Default::default() },
                    &none,
                )
                .unwrap();
                for r in &view.rows {
                    seen.insert(r.state);
                }
                let picked = next_n(&features, &groups, &[], Some(ME), NOW, 1000, &none);
                conflicts += picked.reports.iter().map(|r| r.overlaps.len()).sum::<usize>();
            }
            for state in [ReadyState::Done, ReadyState::Ready, ReadyState::Claimed, ReadyState::Blocked] {
                assert!(seen.contains(&state), "no generated plan reached {state:?}");
            }
            assert!(conflicts > 20, "only {conflicts} reported overlaps across 300 plans");
        }

        #[test]
        fn coherence_next_is_a_subset_of_show_ready() {
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let ready = ready_ids(&features, &groups, &[], Some(ME), NOW, false);
                let shown = show_view(
                    &features,
                    &groups,
                    &[],
                    Some(ME),
                    NOW,
                    &ShowFilter { ready: true, ..Default::default() },
                    &none,
                )
                .unwrap();
                let shown_ids: Vec<String> = shown.rows.iter().map(|r| r.id.clone()).collect();
                assert_eq!(shown_ids, ready, "seed {seed}: show --ready is the ready set, in order");
                for n in 1..=ready.len() + 2 {
                    let picked = next_n(&features, &groups, &[], Some(ME), NOW, n, &none);
                    assert!(picked.picks.len() <= n, "seed {seed}: -n {n} returned {}", picked.picks.len());
                    for id in &picked.picks {
                        assert!(
                            shown_ids.contains(id),
                            "seed {seed}: next -n {n} picked {id}, which show --ready does not list"
                        );
                    }
                    // Overlaps are reported, never refused: anything ready
                    // means something is picked.
                    if !ready.is_empty() {
                        assert!(!picked.picks.is_empty(), "seed {seed}: something is ready, next named nothing");
                    }
                }
            }
        }

        #[test]
        fn coherence_counts_equal_the_rows_printed() {
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                for filter in filters() {
                    let view =
                        show_view(&features, &groups, &[], Some(ME), NOW, &filter, &none).unwrap();
                    let c = &view.counts;
                    assert_eq!(c.total, view.rows.len(), "seed {seed} {filter:?}");
                    assert_eq!(
                        c.total,
                        c.done + c.ready + c.claimed + c.spinning + c.blocked + c.pending_criteria,
                        "seed {seed} {filter:?}: every row is in exactly one state"
                    );
                    let by = |s| view.rows.iter().filter(|r| r.state == s).count();
                    assert_eq!(c.ready, by(ReadyState::Ready), "seed {seed} {filter:?}");
                    assert_eq!(c.claimed, by(ReadyState::Claimed), "seed {seed} {filter:?}");
                    assert_eq!(c.blocked, by(ReadyState::Blocked), "seed {seed} {filter:?}");
                }
            }
        }

        #[test]
        fn coherence_include_claimed_is_a_superset_of_ready() {
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let strict = ready_ids(&features, &groups, &[], Some(ME), NOW, false);
                let wide = ready_ids(&features, &groups, &[], Some(ME), NOW, true);
                for id in &strict {
                    assert!(wide.contains(id), "seed {seed}: {id} ready but not in the wider set");
                }
                for id in wide.iter().filter(|id| !strict.contains(id)) {
                    assert!(
                        dag::is_claim_blocking(&features[id], Some(ME), NOW),
                        "seed {seed}: {id} is in the wider set only because another caller holds it"
                    );
                }
                let shown = show_view(
                    &features,
                    &groups,
                    &[],
                    Some(ME),
                    NOW,
                    &ShowFilter { ready: true, include_claimed: true, ..Default::default() },
                    &none,
                )
                .unwrap();
                let ids: Vec<&String> = shown.rows.iter().map(|r| &r.id).collect();
                assert_eq!(ids.len(), wide.len(), "seed {seed}");
            }
        }

        #[test]
        fn coherence_a_large_n_returns_every_ready_feature_that_does_not_conflict() {
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let ready = ready_ids(&features, &groups, &[], Some(ME), NOW, false);
                let picked = next_n(&features, &groups, &[], Some(ME), NOW, 1000, &none);
                for id in &ready {
                    let named = picked.picks.contains(id)
                        || picked.skipped.iter().any(|s| &s.id == id);
                    assert!(named, "seed {seed}: ready {id} is neither picked nor explained");
                }
                // Every pair of picks that shares a touchpoint is reported on
                // both sides, and no other pair is.
                for (i, a) in picked.picks.iter().enumerate() {
                    for b in &picked.picks {
                        if a == b {
                            continue;
                        }
                        let shared = shared_touchpoints(&features[a], &features[b]);
                        let reported = picked.reports[i]
                            .overlaps
                            .iter()
                            .find(|o| &o.with == b && !o.claimed)
                            .map(|o| o.paths.clone());
                        assert_eq!(
                            reported,
                            (!shared.is_empty()).then_some(shared),
                            "seed {seed}: the report on {a} about {b}"
                        );
                    }
                }
            }
        }

        #[test]
        fn coherence_show_ready_rows_agree_with_the_ready_set_and_are_unclaimed() {
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let shown = show_view(
                    &features,
                    &groups,
                    &[],
                    Some(ME),
                    NOW,
                    &ShowFilter { ready: true, ..Default::default() },
                    &none,
                )
                .unwrap();
                let ids: Vec<String> = shown.rows.iter().map(|r| r.id.clone()).collect();
                let bad = violations(&features, &groups, &ids);
                assert!(bad.is_empty(), "seed {seed}: {bad:?}");
            }
        }

        /// The defeat run, kept as a test: the readiness `status-summary` used
        /// (`ready_features`, which ignores claims) fails the same checker that
        /// passes `show`, on a plan where an unblocked feature is claimed.
        #[test]
        fn coherence_checker_rejects_the_old_claim_blind_readiness() {
            let mut features = HashMap::new();
            let mut held = make_feature("held");
            held.claimed_by = Some("other".to_string());
            held.claimed_at = Some(NOW);
            features.insert("held".to_string(), held);
            features.insert("free".to_string(), make_feature("free"));
            let groups: HashMap<String, Group> = HashMap::new();

            let old = ready_features(&features, &groups);
            let bad = violations(&features, &groups, &old);
            assert!(!bad.is_empty(), "claim-blind readiness must be flagged");

            let view = show_view(
                &features,
                &groups,
                &[],
                Some(ME),
                NOW,
                &ShowFilter { ready: true, ..Default::default() },
                &none,
            )
            .unwrap();
            let ids: Vec<String> = view.rows.iter().map(|r| r.id.clone()).collect();
            assert_eq!(ids, vec!["free".to_string()]);
            assert!(violations(&features, &groups, &ids).is_empty());
        }

        /// Two ready features that edit the same file are offered together,
        /// and the shared file is reported on both.
        #[test]
        fn next_offers_two_features_that_share_a_touchpoint_and_reports_it() {
            let mut features = HashMap::new();
            for (id, path) in [("one", "src/lib.rs"), ("two", "src/lib.rs"), ("three", "docs")] {
                let mut f = make_feature(id);
                f.expected_touchpoints = vec![path.to_string()];
                features.insert(id.to_string(), f);
            }
            let mut groups = HashMap::new();
            for id in ["one", "two", "three"] {
                let mut g = make_group(&format!("g-{id}"));
                g.children.push(GroupChild::Feature(id.to_string()));
                groups.insert(g.id.clone(), g);
            }
            let picked = next_n(&features, &groups, &[], Some(ME), NOW, 3, &none);
            assert_eq!(picked.picks.len(), 3, "{picked:?}");
            assert!(picked.skipped.is_empty(), "{picked:?}");
            for (id, other) in [("one", "two"), ("two", "one")] {
                let i = picked.picks.iter().position(|p| p == id).unwrap();
                assert_eq!(picked.reports[i].overlaps.len(), 1);
                assert_eq!(picked.reports[i].overlaps[0].with, other);
                assert_eq!(picked.reports[i].overlaps[0].paths, vec!["src/lib.rs".to_string()]);
            }
        }

        /// Violations of "every claimed feature whose files a pick meets is
        /// reported on that pick": a pick that shares a declared path with a
        /// feature another caller holds, and whose report does not say so.
        fn unreported_claim_overlaps(
            features: &HashMap<String, Feature>,
            picked: &NextSelection,
        ) -> Vec<String> {
            let mut bad = Vec::new();
            for (i, id) in picked.picks.iter().enumerate() {
                for (oid, o) in features {
                    if oid != id
                        && !o.status.is_done()
                        && dag::is_claim_blocking(o, Some(ME), NOW)
                        && !features[id].expected_touchpoints.is_empty()
                        && !o.expected_touchpoints.is_empty()
                        && !shared_touchpoints(&features[id], o).is_empty()
                        && !picked.reports[i].overlaps.iter().any(|ov| &ov.with == oid && ov.claimed)
                    {
                        bad.push(format!("{id} meets {oid}'s claimed files and does not say so"));
                    }
                }
            }
            bad
        }

        /// A claimed feature, an overlapping ready feature and a disjoint one.
        fn claimed_overlap_plan() -> (HashMap<String, Feature>, HashMap<String, Group>) {
            let mut features = HashMap::new();
            for (id, path) in [
                ("claimant", "platform/src"),
                ("clash", "platform/src/deploy.rs"),
                ("apart", "docs"),
            ] {
                let mut f = make_feature(id);
                f.expected_touchpoints = vec![path.to_string()];
                features.insert(id.to_string(), f);
            }
            let c = features.get_mut("claimant").unwrap();
            c.claimed_by = Some("other".to_string());
            c.claimed_at = Some(NOW);
            let mut groups = HashMap::new();
            for id in ["claimant", "clash", "apart"] {
                let mut g = make_group(&format!("g-{id}"));
                g.children.push(GroupChild::Feature(id.to_string()));
                groups.insert(g.id.clone(), g);
            }
            (features, groups)
        }

        /// Golden: one claimed feature, one overlapping ready feature, one
        /// disjoint. `next -n 2` offers both ready ones and reports the claim
        /// on the overlapping pick; `show` prints the same overlap on the same
        /// row.
        #[test]
        fn next_offers_a_feature_overlapping_a_claimed_one_and_reports_the_claim() {
            let (features, groups) = claimed_overlap_plan();
            let picked = next_n(&features, &groups, &[], Some(ME), NOW, 2, &none);
            let mut picks = picked.picks.clone();
            picks.sort();
            assert_eq!(picks, vec!["apart".to_string(), "clash".to_string()], "{picked:?}");
            let i = picked.picks.iter().position(|p| p == "clash").unwrap();
            let overlap = &picked.reports[i].overlaps;
            assert_eq!(overlap.len(), 1, "{overlap:?}");
            assert!(overlap[0].claimed);
            assert_eq!(overlap[0].with, "claimant");
            assert_eq!(overlap[0].paths, vec!["platform/src/deploy.rs".to_string()]);
            let why = overlap[0].explain();

            let view = show_view(
                &features, &groups, &[], Some(ME), NOW,
                &ShowFilter { all: true, ..Default::default() }, &none,
            )
            .unwrap();
            let row = view.rows.iter().find(|r| r.id == "clash").unwrap();
            assert_eq!(row.conflict.as_deref(), Some(why.as_str()));
            let apart = view.rows.iter().find(|r| r.id == "apart").unwrap();
            assert_eq!(apart.conflict, None);
        }

        /// The primary slot is covered too: a lone overlapping ready feature
        /// is offered as the primary, with the claim reported.
        #[test]
        fn next_offers_an_overlapping_feature_as_the_primary() {
            let (mut features, groups) = claimed_overlap_plan();
            features.remove("apart");
            let picked = next_n(&features, &groups, &[], Some(ME), NOW, 1, &none);
            assert_eq!(picked.picks, vec!["clash".to_string()], "{picked:?}");
            assert!(picked.reports[0].overlaps[0].claimed);
        }

        /// A claim the caller holds itself is its own work, not someone
        /// else's in-flight files: only other callers' claims are reported as
        /// claimed.
        #[test]
        fn a_claim_held_by_the_caller_is_not_reported_as_claimed() {
            let (mut features, groups) = claimed_overlap_plan();
            features.get_mut("claimant").unwrap().claimed_by = Some(ME.to_string());
            let picked = next_n(&features, &groups, &[], Some(ME), NOW, 3, &none);
            assert!(picked.picks.contains(&"clash".to_string()));
            assert!(!picked
                .reports
                .iter()
                .flat_map(|r| &r.overlaps)
                .any(|o| o.claimed));
        }

        #[test]
        fn coherence_every_claimed_overlap_is_reported_on_the_pick_and_in_show() {
            let mut checked = 0;
            for seed in 0..300 {
                let (features, groups) = generated(seed);
                let ready = ready_ids(&features, &groups, &[], Some(ME), NOW, false);
                let view = show_view(
                    &features, &groups, &[], Some(ME), NOW,
                    &ShowFilter { all: true, ..Default::default() }, &none,
                )
                .unwrap();
                for n in [1, 2, 3, 1000] {
                    let picked = next_n(&features, &groups, &[], Some(ME), NOW, n, &none);
                    let bad = unreported_claim_overlaps(&features, &picked);
                    assert!(bad.is_empty(), "seed {seed} -n {n}: {bad:?}");
                    for id in &ready {
                        let Some(overlap) = dag::claimed_conflict(&features, Some(ME), NOW, id) else {
                            continue;
                        };
                        checked += 1;
                        if let Some(i) = picked.picks.iter().position(|p| p == id) {
                            assert_eq!(
                                picked.reports[i].overlaps.iter().find(|o| o.claimed),
                                Some(&overlap),
                                "seed {seed}: next and show name different claims for {id}"
                            );
                        }
                        let row = view.rows.iter().find(|r| &r.id == id).unwrap();
                        assert_eq!(row.conflict, Some(overlap.explain()), "seed {seed}: show differs");
                    }
                }
                // `show` marks a conflict on no row `next` would offer.
                for r in view.rows.iter().filter(|r| r.conflict.is_some()) {
                    assert_eq!(r.state, ReadyState::Ready, "seed {seed}");
                }
            }
            assert!(checked > 20, "only {checked} claimed-overlap cases across 300 plans");
        }

        /// The defeat run, kept as a test: a report that leaves out the claimed
        /// overlap fails the checker the real `next` passes.
        #[test]
        fn coherence_checker_rejects_a_report_that_drops_the_claimed_overlap() {
            let (features, groups) = claimed_overlap_plan();
            let real = next_n(&features, &groups, &[], Some(ME), NOW, 3, &none);
            assert!(unreported_claim_overlaps(&features, &real).is_empty());
            let mut silent = real.clone();
            for r in &mut silent.reports {
                r.overlaps.retain(|o| !o.claimed);
            }
            assert!(!unreported_claim_overlaps(&features, &silent).is_empty());
        }

        #[test]
        fn next_explains_a_claimed_feature_and_a_blocked_one() {
            let mut features = HashMap::new();
            let mut held = make_feature("held");
            held.claimed_by = Some("other".to_string());
            held.claimed_at = Some(NOW);
            features.insert("held".to_string(), held);
            features.insert("free".to_string(), make_feature("free"));
            let mut late = make_feature("late");
            late.dependencies = vec!["free".to_string()];
            features.insert("late".to_string(), late);
            let groups: HashMap<String, Group> = HashMap::new();
            let picked = next_n(&features, &groups, &[], Some(ME), NOW, 2, &none);
            assert_eq!(picked.picks, vec!["free".to_string()]);
            assert!(picked
                .skipped
                .iter()
                .any(|s| s.id == "held" && s.reason == NextSkipReason::Claimed { by: "other".to_string() }));
            assert_eq!(picked.blocked, vec![("late".to_string(), vec!["free".to_string()])]);
        }
    }
