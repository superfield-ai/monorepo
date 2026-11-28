    // --- `workctl queue`: the dev queue (workctl-dev-queue-from-forgectl-scores) ---

    mod queue_tests {
        use super::*;
        use crate::queue;

        const NOW: u64 = 1_000_000;
        const ME: &str = "me";

        fn feat(id: &str, rank: i64, deps: &[&str]) -> Feature {
            let mut f = ready_to_work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{id}");
            f.priority_rank = rank;
            f.risk = 1;
            f.expected_touchpoints = vec![format!("src/{id}.rs")];
            f.dependencies = deps.iter().map(|d| d.to_string()).collect();
            f
        }

        fn plan(fs: Vec<Feature>) -> HashMap<String, Feature> {
            fs.into_iter().map(|f| (f.id.clone(), f)).collect()
        }

        fn ids(features: &HashMap<String, Feature>, caller: &str) -> Vec<String> {
            let groups: HashMap<String, forge_core::Group> = HashMap::new();
            queue::build(features, &groups, &[], Some(caller), NOW).ids()
        }

        /// Two ready features at equal bump and equal rank: the one whose
        /// open dependents carry more value goes first, though its id sorts
        /// later.
        #[test]
        fn queue_equal_priority_puts_the_higher_downstream_value_first() {
            let features = plan(vec![
                feat("a-leaf", 0, &[]),
                feat("z-unblocker", 0, &[]),
                feat("held-1", 0, &["z-unblocker"]),
                feat("held-2", 0, &["held-1"]),
            ]);
            assert_eq!(ids(&features, ME), ["z-unblocker", "a-leaf"]);
        }

        /// A lower rank beats a higher downstream value, and a bump beats
        /// both.
        #[test]
        fn queue_rank_beats_value_and_bump_beats_both() {
            let mut features = plan(vec![
                feat("ranked-first", -1, &[]),
                feat("valuable", 0, &[]),
                feat("d1", 0, &["valuable"]),
                feat("d2", 0, &["valuable"]),
                feat("bumped-late", 5, &[]),
            ]);
            assert_eq!(ids(&features, ME), ["ranked-first", "valuable", "bumped-late"]);
            features.get_mut("bumped-late").unwrap().bumped_now = true;
            assert_eq!(ids(&features, ME), ["bumped-late", "ranked-first", "valuable"]);
        }

        /// An open dependency, an unresolved external dependency, an open
        /// barrier, a closed group gate and a foreign live claim each keep a
        /// feature out. The caller's own claim does not.
        #[test]
        fn queue_excludes_blocked_and_foreign_claimed_work_and_keeps_the_callers_own() {
            let mut ext = feat("external-wait", 0, &[]);
            ext.external_dependencies =
                vec![forge_core::ExternalDependency::new("web:login").expect("a well-formed ref")];
            let mut barred = feat("barrier-wait", 0, &[]);
            barred.barriers = vec!["after-root".to_string()];
            let mut theirs = feat("theirs", 0, &[]);
            theirs.claimed_by = Some("someone-else".to_string());
            theirs.claimed_at = Some(NOW);
            let mut mine = feat("mine", 0, &[]);
            mine.claimed_by = Some(ME.to_string());
            mine.claimed_at = Some(NOW);
            let features = plan(vec![
                feat("root", 0, &[]),
                feat("dep-wait", 0, &["root"]),
                ext,
                barred,
                feat("gate-wait", 0, &[]),
                theirs,
                mine,
            ]);
            let mut groups = HashMap::new();
            let mut first = forge_core::Group::archived_stub("first", 0);
            first.archived_at = None;
            first.children = vec![forge_core::GroupChild::Feature("root".to_string())];
            groups.insert("first".to_string(), first);
            let mut later = forge_core::Group::archived_stub("later", 0);
            later.archived_at = None;
            later.children = vec![forge_core::GroupChild::Feature("gate-wait".to_string())];
            later.depends_on = vec!["first".to_string()];
            groups.insert("later".to_string(), later);
            let mut barriers = HashMap::new();
            barriers.insert(
                "after-root".to_string(),
                forge_core::Barrier::new("after-root", "after-root", ["root".to_string()].into_iter().collect()),
            );
            let gates = forge_core::Gated {
                groups: &groups,
                barriers: &barriers,
            };
            let q = queue::build(&features, &gates, &[], Some(ME), NOW);
            let queued = q.ids();
            for absent in ["dep-wait", "external-wait", "barrier-wait", "gate-wait", "theirs"] {
                assert!(!queued.contains(&absent.to_string()), "{absent} must not be queued: {queued:?}");
            }
            assert!(queued.contains(&"mine".to_string()), "the caller's own claim stays: {queued:?}");
            assert!(queued.contains(&"root".to_string()));
            assert_eq!(
                q.left_out,
                vec![queue::LeftOut {
                    id: "theirs".to_string(),
                    reason: "claimed by someone-else".to_string()
                }]
            );
            // The same plan read by someone else: `mine` is now foreign.
            let other = queue::build(&features, &gates, &[], Some("someone-else"), NOW).ids();
            assert!(!other.contains(&"mine".to_string()));
            assert!(other.contains(&"theirs".to_string()));
        }

        /// A feature merged with checklist items open is not queued: it is
        /// listed as left out, with the reason, and its dependent still waits.
        #[test]
        fn queue_leaves_out_a_merge_waiting_on_its_checklist() {
            let mut pending = feat("pending", 0, &[]);
            pending.status = forge_core::FeatureStatus::MergedPendingCriteria;
            let features = plan(vec![pending, feat("dependent", 0, &["pending"])]);
            let groups: HashMap<String, forge_core::Group> = HashMap::new();
            let q = queue::build(&features, &groups, &[], Some(ME), NOW);
            assert!(q.ids().is_empty(), "{:?}", q.ids());
            assert_eq!(q.left_out.len(), 1, "{:?}", q.left_out);
            assert_eq!(q.left_out[0].id, "pending");
            assert!(q.left_out[0].reason.contains("checklist items open"));
        }

        /// The queue's value for each entry is the number forgectl reports,
        /// read back from the JSON `forgectl scores --json` prints, over the
        /// same saved plan commit.
        #[test]
        fn queue_values_equal_forgectl_scores() {
            let store = TempStore::new("queue-scores");
            let db_path = store.path();
            let mut db = Database::new();
            for f in [
                feat("a", 0, &[]),
                feat("b", 0, &["a"]),
                feat("c", -1, &["a"]),
                feat("d", 0, &["b", "c"]),
                feat("e", 3, &[]),
            ] {
                db.add_feature(f);
            }
            db.save(&db_path).unwrap();
            let db = Database::load(&db_path).unwrap();
            let printed = serde_json::to_string_pretty(&db.scores(NOW)).unwrap();
            let scores: Vec<forge_core::FeatureScore> = serde_json::from_str(&printed).unwrap();
            let q = queue::build(&db.features, &db.gated(), &db.select_history, Some(ME), NOW);
            assert!(!q.queue.is_empty());
            for entry in &q.queue {
                let s = scores.iter().find(|s| s.id == entry.id).unwrap();
                assert_eq!(entry.downstream_value, s.downstream_value, "{}", entry.id);
                assert_eq!(entry.priority_rank, s.priority_rank, "{}", entry.id);
            }
            assert_eq!(q.ids(), ["a", "e"]);
        }

        /// pick_wave and the loop top-up take their candidates from the queue
        /// in queue order: with one slot and nothing running, the pick is the
        /// queue's head, not forgectl's listing head (id order).
        #[test]
        fn queue_order_is_what_pick_wave_and_the_loop_top_up_take() {
            let mut db = Database::new();
            for f in [feat("a-leaf", 0, &[]), feat("z-unblocker", 0, &[]), feat("held", 0, &["z-unblocker"])] {
                db.add_feature(f);
            }
            assert_eq!(db.ready_ordered(Some(ME), NOW).first().map(String::as_str), Some("a-leaf"));
            let gated = db.gated();
            let wave = queue::wave(&db.features, &gated, &db.select_history, Some(ME), NOW, 1);
            assert_eq!(wave.picks, ["z-unblocker", "a-leaf"]);

            let store = TempStore::new("queue-pick");
            let execs = ExecutionStore::at(&store.path());
            let parking = ParkingStore::at(&store.path());
            let none: HashMap<String, String> = HashMap::new();
            let retry: HashMap<String, RetryState> = HashMap::new();
            let held: HashSet<String> = HashSet::new();
            let ctx = PickCtx {
                caller: ME,
                now: NOW,
                needs_operator: &none,
                retry_state: &retry,
                execs: &execs,
                parking: &parking,
                held: &held,
                running: &[],
                db_path: &store.path(),
                stack_depth: 0,
            };
            assert_eq!(pick_wave(&db, &ctx, 1).chosen, ["z-unblocker"]);
            assert_eq!(
                pick_candidate(&db, ME, NOW, &none, &retry, &execs, &parking).as_deref(),
                Some("z-unblocker")
            );

            let mut batch = Vec::new();
            let mut finished = Vec::new();
            let held_back = loop_top_up(&db, wave, 2, &mut batch, &mut finished, &|_| false, &|_, _| false);
            assert!(held_back.is_empty(), "{held_back:?}");
            assert_eq!(batch, ["z-unblocker", "a-leaf"], "in queue order");
        }
    }
