    // --- `forgectl scores` (workctl-dev-queue-from-forgectl-scores) --------
    //
    // forgectl reports, it does not rank. These fixtures pin the formula the
    // dev queue reads: w = priority_weight + risk, priority_weight the dense
    // index over the distinct open ranks, and downstream_value = w(t) plus
    // w(d) over every open transitive dependent, each once.

    mod scores {
        use super::*;
        use crate::dag;

        fn open(id: &str, risk: u8, rank: i64, deps: &[&str]) -> Feature {
            let mut f = make_feature(id);
            f.risk = risk;
            f.priority_rank = rank;
            f.dependencies = deps.iter().map(|d| d.to_string()).collect();
            f
        }

        fn plan(fs: Vec<Feature>) -> HashMap<String, Feature> {
            fs.into_iter().map(|f| (f.id.clone(), f)).collect()
        }

        fn score<'a>(all: &'a [dag::FeatureScore], id: &str) -> &'a dag::FeatureScore {
            all.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("{id} not scored"))
        }

        /// a <- b, a <- c, b <- d, c <- d: two paths reach d from a, and d
        /// counts once in value(a).
        #[test]
        fn a_diamond_counts_the_shared_dependent_once() {
            let features = plan(vec![
                open("a", 1, 0, &[]),
                open("b", 2, 0, &["a"]),
                open("c", 3, 0, &["a"]),
                open("d", 4, 0, &["b", "c"]),
            ]);
            let groups: HashMap<String, Group> = HashMap::new();
            let all = dag::scores(&features, &groups, 0);
            // One distinct rank: every weight is 1, so w = 1 + risk.
            let a = score(&all, "a");
            assert_eq!(a.priority_weight, 1);
            assert_eq!(a.dependents_direct_open, ["b", "c"]);
            assert_eq!(a.dependents_transitive_open, ["b", "c", "d"]);
            assert_eq!(a.downstream_value, 2 + 3 + 4 + 5, "d is counted once");
            assert_eq!(score(&all, "b").downstream_value, 3 + 5);
            assert_eq!(score(&all, "d").downstream_value, 5);
            assert!(score(&all, "d").dependents_transitive_open.is_empty());
            let ids: Vec<&str> = all.iter().map(|s| s.id.as_str()).collect();
            assert_eq!(ids, ["a", "b", "c", "d"], "sorted by id");
        }

        /// Ranks -1, 0 and 600 are three levels: weights 3, 2, 1. A sparse
        /// gap in the ranks is not importance.
        #[test]
        fn priority_weight_is_the_dense_index() {
            let features = plan(vec![
                open("first", 0, -1, &[]),
                open("middle", 0, 0, &[]),
                open("also-middle", 0, 0, &[]),
                open("last", 0, 600, &[]),
            ]);
            let groups: HashMap<String, Group> = HashMap::new();
            let all = dag::scores(&features, &groups, 0);
            assert_eq!(score(&all, "first").priority_weight, 3);
            assert_eq!(score(&all, "middle").priority_weight, 2);
            assert_eq!(score(&all, "also-middle").priority_weight, 2);
            assert_eq!(score(&all, "last").priority_weight, 1);
            assert_eq!(score(&all, "last").downstream_value, 1);
        }

        /// Done dependents, an external dependency and a dependent reached
        /// only through a done feature add nothing; a barrier naming t does.
        #[test]
        fn done_and_external_add_nothing_and_a_barrier_adds_its_dependent() {
            let mut merged = open("merged", 5, 0, &["t"]);
            merged.status = FeatureStatus::Merged;
            let mut wontfix = open("wontfix", 5, 0, &["t"]);
            wontfix.status = FeatureStatus::Wontfix;
            // `beyond` depends on t only through the merged feature.
            let beyond = open("beyond", 7, 0, &["merged"]);
            let mut ext = open("ext", 6, 0, &[]);
            ext.external_dependencies = vec![crate::types::ExternalDependency::new("other-plan:t")
                .expect("a well-formed ref")];
            let mut gated_one = open("gated", 2, 0, &[]);
            gated_one.barriers = vec!["after-t".to_string()];
            let features = plan(vec![open("t", 1, 0, &[]), merged, wontfix, beyond, ext, gated_one]);

            let groups: HashMap<String, Group> = HashMap::new();
            let mut barriers = HashMap::new();
            barriers.insert(
                "after-t".to_string(),
                crate::barrier::Barrier::new("after-t", "after-t", ["t".to_string()].into_iter().collect()),
            );
            let gates = crate::barrier::Gated {
                groups: &groups,
                barriers: &barriers,
            };
            let all = dag::scores(&features, &gates, 0);
            assert!(all.iter().all(|s| s.id != "merged" && s.id != "wontfix"), "done features are absent");
            let t = score(&all, "t");
            assert_eq!(t.dependents_direct_open, ["gated"], "only the barrier dependent is open and reaches t");
            assert_eq!(t.dependents_transitive_open, ["gated"]);
            assert_eq!(t.downstream_value, (1 + 1) + (1 + 2));
            // `beyond` waits on nothing open, `ext` on its external ref.
            assert!(score(&all, "beyond").deps_closed);
            assert_eq!(score(&all, "ext").external_open, ["other-plan:t"]);
            assert!(!score(&all, "ext").deps_closed);
            assert_eq!(score(&all, "gated").barriers_open, ["after-t"]);
            assert!(!score(&all, "gated").deps_closed);
            assert_eq!(score(&all, "ext").downstream_value, 1 + 6, "an external ref is never an edge");
        }

        /// deps_closed is eligibility's own answer: an open dependency, a
        /// closed group gate and a claim each show in their own field.
        #[test]
        fn the_facts_beside_the_numbers() {
            let mut held = open("held", 3, 0, &[]);
            held.claimed_by = Some("someone".to_string());
            held.claimed_at = Some(100);
            held.bumped_now = true;
            let features = plan(vec![open("x", 1, 0, &[]), open("y", 1, 0, &["x"]), held, open("late", 1, 0, &[])]);
            let mut groups = HashMap::new();
            let mut first = make_group("first");
            first.children.push(GroupChild::Feature("x".to_string()));
            groups.insert("first".to_string(), first);
            let mut second = make_group("second");
            second.children.push(GroupChild::Feature("late".to_string()));
            second.depends_on = vec!["first".to_string()];
            groups.insert("second".to_string(), second);

            let all = dag::scores(&features, &groups, 200);
            assert_eq!(score(&all, "y").depends_on_open, ["x"]);
            assert!(!score(&all, "y").deps_closed);
            assert_eq!(score(&all, "late").group_gates_open, ["first"]);
            assert!(!score(&all, "late").deps_closed);
            let h = score(&all, "held");
            assert_eq!(h.claimed_by.as_deref(), Some("someone"));
            assert!(h.claim_active);
            assert!(h.bumped);
            assert!(h.deps_closed);
            assert_eq!(h.status, "proposed");
        }
    }
