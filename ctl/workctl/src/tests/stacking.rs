    // --- Features stacked on a dependency's branch (`stacking.rs`) ---

    const STACK_HEAD_A: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    /// A dependency that is coded, committed at `head`, with CI under way.
    fn coded_dependency(id: &str, head: &str) -> Feature {
        let mut feature = Feature {
            id: id.to_string(),
            branch_name: format!("feature/{id}"),
            status: forge_core::FeatureStatus::Coded,
            dependencies: Vec::new(),
            draft: false,
            branch_sha: Some(head.to_string()),
            ci_run_started_at: Some(now_secs()),
            ci_run_pid: Some(std::process::id()),
            expected_touchpoints: vec![format!("src/{id}.rs")],
            parallel_safe: true,
            ..work_feature()
        };
        feature.acceptance_criteria = vec!["it works".to_string()];
        feature
    }

    fn stacked_on(id: &str, dep: &str) -> Feature {
        Feature {
            id: id.to_string(),
            branch_name: format!("feature/{id}"),
            dependencies: vec![dep.to_string()],
            parallel_safe: true,
            expected_touchpoints: vec![format!("src/{id}.rs")],
            ..work_feature()
        }
    }

    fn merged_feature(mut feature: Feature) -> Feature {
        feature.status = forge_core::FeatureStatus::Merged;
        feature.merge_commit = Some("c0ffee".to_string());
        feature
    }

    /// A plan holding `features`, with the fast gate recorded as passed at
    /// each of `gated`'s heads.
    fn stack_plan(name: &str, features: Vec<Feature>, gated: &[(&str, &str)]) -> (TempStore, std::path::PathBuf, Database) {
        let (store, db_path, db) = wave_plan(name, features);
        for (id, head) in gated {
            forge_core::record_fast_gate(&db_path, id, head).unwrap();
        }
        (store, db_path, db)
    }

    fn record_for(dep: &str, base: &str) -> stacking::StackRecord {
        stacking::StackRecord {
            dep: dep.to_string(),
            base_sha: base.to_string(),
            stale: None,
        }
    }

    #[test]
    fn a_feature_with_nothing_open_and_no_record_is_ordinary() {
        let (_s, p, db) = stack_plan("stance-ordinary", vec![merged_feature(coded_dependency("a", STACK_HEAD_A)), stacked_on("b", "a")], &[]);
        assert_eq!(stacking::stance(&db, &p, "b", None), stacking::Stance::Ordinary);
    }

    #[test]
    fn a_dependency_in_ci_with_a_passing_gate_starts_the_feature_on_its_head() {
        let (_s, p, db) = stack_plan(
            "stance-start",
            vec![coded_dependency("a", STACK_HEAD_A), stacked_on("b", "a")],
            &[("a", STACK_HEAD_A)],
        );
        assert_eq!(
            stacking::stance(&db, &p, "b", None),
            stacking::Stance::Start { dep: "a".into(), head: STACK_HEAD_A.into() }
        );
        assert_eq!(
            stacking::stance(&db, &p, "b", Some(&record_for("a", STACK_HEAD_A))),
            stacking::Stance::Current { dep: "a".into() }
        );
    }

    #[test]
    fn a_dependency_that_is_only_specced_holds_the_feature() {
        let mut specced = coded_dependency("a", STACK_HEAD_A);
        specced.status = forge_core::FeatureStatus::Specced;
        specced.branch_sha = None;
        specced.draft = true;
        let (_s, p, db) = stack_plan("stance-specced", vec![specced, stacked_on("b", "a")], &[("a", STACK_HEAD_A)]);
        let stacking::Stance::Hold(reason) = stacking::stance(&db, &p, "b", None) else {
            panic!("a specced dependency has nothing to stand on");
        };
        assert!(reason.contains("a is specced"), "{reason}");
    }

    #[test]
    fn a_dependency_without_a_gate_pass_at_its_head_holds_the_feature() {
        let (_s, p, db) = stack_plan(
            "stance-no-gate",
            vec![coded_dependency("a", STACK_HEAD_A), stacked_on("b", "a")],
            &[("a", "an-older-head")],
        );
        let stacking::Stance::Hold(reason) = stacking::stance(&db, &p, "b", None) else {
            panic!("evidence for another head is no evidence");
        };
        assert!(reason.contains("no passing fast gate"), "{reason}");
    }

    #[test]
    fn a_dependency_whose_ci_failed_holds_the_feature() {
        let mut failed = coded_dependency("a", STACK_HEAD_A);
        failed.ci_run_started_at = None;
        failed.ci_run_pid = None;
        failed.ci_head_sha = Some(STACK_HEAD_A.to_string());
        failed.ci_checks_green = false;
        let (_s, p, db) = stack_plan("stance-ci-failed", vec![failed, stacked_on("b", "a")], &[("a", STACK_HEAD_A)]);
        let stacking::Stance::Hold(reason) = stacking::stance(&db, &p, "b", Some(&record_for("a", STACK_HEAD_A))) else {
            panic!("a dependency whose CI failed is about to be reworked");
        };
        assert!(reason.contains("failed CI"), "{reason}");
    }

    #[test]
    fn a_dependency_that_moved_on_asks_for_a_catch_up() {
        let new_head = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
        let (_s, p, db) = stack_plan(
            "stance-catch-up",
            vec![coded_dependency("a", new_head), stacked_on("b", "a")],
            &[("a", new_head)],
        );
        assert_eq!(
            stacking::stance(&db, &p, "b", Some(&record_for("a", STACK_HEAD_A))),
            stacking::Stance::CatchUp { dep: "a".into(), from: STACK_HEAD_A.into(), onto: new_head.into() }
        );
    }

    #[test]
    fn a_merged_dependency_asks_for_the_base_to_be_checked_against_trunk() {
        let (_s, p, db) = stack_plan("stance-verify", vec![merged_feature(coded_dependency("a", STACK_HEAD_A)), stacked_on("b", "a")], &[]);
        assert_eq!(
            stacking::stance(&db, &p, "b", Some(&record_for("a", STACK_HEAD_A))),
            stacking::Stance::Verify { dep: "a".into(), base: STACK_HEAD_A.into() }
        );
    }

    #[test]
    fn two_open_dependencies_hold_the_feature() {
        let mut b = stacked_on("b", "a1");
        b.dependencies.push("a2".to_string());
        let (_s, p, db) = stack_plan(
            "stance-two-deps",
            vec![coded_dependency("a1", STACK_HEAD_A), coded_dependency("a2", STACK_HEAD_A), b],
            &[("a1", STACK_HEAD_A), ("a2", STACK_HEAD_A)],
        );
        assert!(matches!(stacking::stance(&db, &p, "b", None), stacking::Stance::Hold(_)));
    }

    #[test]
    fn a_failed_ci_on_the_dependency_marks_the_stacked_feature_stale_and_a_new_head_marks_it_for_a_rebase() {
        let (_s, p, mut db) = stack_plan(
            "marks-stale",
            vec![coded_dependency("a", STACK_HEAD_A), stacked_on("b", "a")],
            &[("a", STACK_HEAD_A)],
        );
        let store = stacking::StackStore::at(&p);
        store.set("b", record_for("a", STACK_HEAD_A)).unwrap();

        assert_eq!(stacking::refresh_marks(&db, &p, &store).unwrap(), Vec::new(), "nothing is wrong yet");
        assert_eq!(store.get("b").unwrap().unwrap().stale, None);

        let failed = db.features.get_mut("a").unwrap();
        failed.ci_run_started_at = None;
        failed.ci_run_pid = None;
        failed.ci_head_sha = Some(STACK_HEAD_A.to_string());
        let stale = stacking::refresh_marks(&db, &p, &store).unwrap();
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert_eq!(stale[0].0, "b");
        assert!(stale[0].1.contains("failed CI"), "{stale:?}");
        assert!(store.get("b").unwrap().unwrap().stale.unwrap().contains("failed CI"));
        assert_eq!(
            stacking::refresh_marks(&db, &p, &store).unwrap(),
            Vec::new(),
            "a feature already marked stale is not reported again"
        );

        let new_head = "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
        let reworked = db.features.get_mut("a").unwrap();
        reworked.branch_sha = Some(new_head.to_string());
        forge_core::record_fast_gate(&p, "a", new_head).unwrap();
        let stale = stacking::refresh_marks(&db, &p, &store).unwrap();
        assert!(stale[0].1.contains("moved from"), "{stale:?}");
        assert!(store.get("b").unwrap().unwrap().stale.is_some(), "stale until it has been rebased");
    }

    #[test]
    fn a_record_of_a_feature_that_merged_is_forgotten() {
        let (_s, p, db) = stack_plan(
            "marks-forget",
            vec![merged_feature(coded_dependency("a", STACK_HEAD_A)), merged_feature(stacked_on("b", "a"))],
            &[],
        );
        let store = stacking::StackStore::at(&p);
        store.set("b", record_for("a", STACK_HEAD_A)).unwrap();
        stacking::refresh_marks(&db, &p, &store).unwrap();
        assert_eq!(store.get("b").unwrap(), None);
    }

    #[test]
    fn a_stacked_feature_is_never_merged_while_its_dependency_is_open() {
        let store = TempStore::new("stacked-merge-order");
        let db_path = store.path();
        let (forge, calls) = recording_forge(&store);
        let cfg = merge_dispatch(forge, Vec::new());
        let mut auth = green_feature();
        auth.dependencies = vec!["scout".to_string()];
        let mut db = Database::new();
        db.add_feature(auth);
        db.add_feature(coded_dependency("scout", STACK_HEAD_A));
        db.save(&db_path).unwrap();
        stacking::StackStore::at(&db_path).set("auth", record_for("scout", STACK_HEAD_A)).unwrap();

        let refused = attempt_merge(&cfg, &db_path, "auth");
        assert!(
            matches!(&refused, Err(DispatchOutcome::Waiting(reason)) if reason.contains("scout")),
            "{refused:?}"
        );
        assert!(merge_calls(&calls).is_empty(), "the forge was never asked to merge it");

        let mut db = Database::load(&db_path).unwrap();
        *db.get_feature_mut("scout").unwrap() = merged_feature(coded_dependency("scout", STACK_HEAD_A));
        db.save(&db_path).unwrap();
        assert_eq!(attempt_merge(&cfg, &db_path, "auth"), Ok(()));
        assert_eq!(merge_calls(&calls), vec!["auth".to_string()]);
    }

    #[test]
    fn a_feature_that_was_never_stacked_keeps_the_old_merge_rule() {
        let store = TempStore::new("unstacked-merge");
        let db_path = store.path();
        let (forge, calls) = recording_forge(&store);
        let cfg = merge_dispatch(forge, Vec::new());
        let mut auth = green_feature();
        auth.dependencies = vec!["scout".to_string()];
        let mut db = Database::new();
        db.add_feature(auth);
        db.add_feature(coded_dependency("scout", STACK_HEAD_A));
        db.save(&db_path).unwrap();
        assert_eq!(attempt_merge(&cfg, &db_path, "auth"), Ok(()));
        assert_eq!(merge_calls(&calls).len(), 1);
    }

    // --- Which stacked candidates a pick offers ---

    /// `a` is coded and in CI under another agent's claim, so only `b` and
    /// `c`, which stand on it, are candidates. `free` is ready work.
    fn stack_wave_plan(name: &str, mutate: impl FnOnce(&mut HashMap<String, Feature>)) -> (TempStore, std::path::PathBuf, Database) {
        let mut a = coded_dependency("a", STACK_HEAD_A);
        a.claimed_by = Some("someone-else".to_string());
        a.claimed_at = Some(now_secs());
        let mut features = vec![a, stacked_on("b", "a"), stacked_on("c", "a"), parallel_feature("free", &["src/free.rs"])];
        features.iter_mut().for_each(|f| f.parallel_safe = true);
        let (store, p, mut db) = stack_plan(name, features, &[("a", STACK_HEAD_A)]);
        mutate(&mut db.features);
        (store, p, db)
    }

    #[test]
    fn a_pick_offers_ready_work_first_and_stacked_work_in_the_slots_left() {
        let (_s, p, db) = stack_wave_plan("pick-stacked", |_| {});
        assert_eq!(wave_stacking(&p, &db, 1, &[], &[], 2), vec!["free"], "a ready feature takes the slot first");
        assert_eq!(wave_stacking(&p, &db, 3, &[], &[], 2), vec!["b", "c", "free"]);
        assert_eq!(
            wave_stacking(&p, &db, 3, &[], &[], 0),
            vec!["free"],
            "--stack-depth 0 is the old rule: only ready work"
        );
    }

    #[test]
    fn a_pick_holds_stacked_work_to_the_touchpoints_beside_running_units() {
        let (_s, p, db) = stack_wave_plan("pick-stacked-touchpoints", |features| {
            features.get_mut("c").unwrap().expected_touchpoints = vec!["src/b.rs".to_string()];
        });
        assert_eq!(
            wave_stacking(&p, &db, 3, &[], &[], 2),
            vec!["b", "free"],
            "c overlaps b, so only one of the two stacked features is in the wave"
        );
        assert_eq!(
            wave_stacking(&p, &db, 3, &["free"], &[], 2),
            vec!["b"],
            "beside a running unit, stacked work still has to be disjoint from it"
        );
        let (_s, p, db) = stack_wave_plan("pick-stacked-parallel-unsafe", |features| {
            features.get_mut("b").unwrap().parallel_safe = false;
        });
        assert_eq!(wave_stacking(&p, &db, 3, &["free"], &[], 2), vec!["c"]);
    }

    #[test]
    fn a_pick_leaves_out_stacked_work_this_run_holds_or_has_nothing_to_do() {
        let (_s, p, db) = stack_wave_plan("pick-stacked-held", |_| {});
        assert_eq!(wave_stacking(&p, &db, 3, &[], &["b"], 2), vec!["c", "free"]);

        let (_s, p, db) = stack_wave_plan("pick-stacked-waiting", |features| {
            let waiting = features.get_mut("b").unwrap();
            *waiting = Feature {
                dependencies: vec!["a".to_string()],
                ..Feature { id: "b".to_string(), branch_name: "feature/b".to_string(), expected_touchpoints: vec!["src/b.rs".to_string()], parallel_safe: true, ..green_feature() }
            };
        });
        let store = stacking::StackStore::at(&p);
        assert_eq!(wave_stacking(&p, &db, 3, &[], &[], 2), vec!["b", "c", "free"], "not yet stacked: it starts");
        store.set("b", record_for("a", STACK_HEAD_A)).unwrap();
        assert_eq!(
            wave_stacking(&p, &db, 3, &[], &[], 2),
            vec!["c", "free"],
            "stacked, current and ready to merge: it only waits for a to merge"
        );
        store.set("b", record_for("a", "an-older-head")).unwrap();
        assert_eq!(
            wave_stacking(&p, &db, 3, &[], &[], 2),
            vec!["b", "c", "free"],
            "a base that moved on is rebased first, even if the feature was ready"
        );
    }

    #[test]
    fn a_pick_never_offers_work_stacked_deeper_than_the_depth() {
        let mut b = stacked_on("b", "a");
        b.status = forge_core::FeatureStatus::Coded;
        b.draft = false;
        b.branch_sha = Some("b-head".to_string());
        let mut a = coded_dependency("a", STACK_HEAD_A);
        a.claimed_by = Some("someone-else".to_string());
        a.claimed_at = Some(now_secs());
        let (_s, p, db) = stack_plan(
            "pick-stacked-depth",
            vec![a, b, stacked_on("c", "b")],
            &[("a", STACK_HEAD_A), ("b", "b-head")],
        );
        assert_eq!(wave_stacking(&p, &db, 3, &[], &[], 2), vec!["b", "c"]);
        assert_eq!(wave_stacking(&p, &db, 3, &[], &[], 1), vec!["b"], "c would be the second stacked link");
    }

    // --- Settling a stack in a real repository ---

    /// `main`, a branch `feature/a` checked out in `wt-a`, and the worktree
    /// `wt-b` of the stacked feature `b`, whose forge answers `find-worktree`.
    struct StackRepo {
        store: TempStore,
        repo: PathBuf,
        wt_a: PathBuf,
        wt_b: PathBuf,
        forge: PathBuf,
    }

    impl StackRepo {
        fn new(name: &str) -> StackRepo {
            let store = TempStore::new(name);
            let repo = store.dir().join("repo");
            let (wt_a, wt_b) = (store.dir().join("wt-a"), store.dir().join("wt-b"));
            std::fs::create_dir_all(&repo).unwrap();
            trunk_git(&repo, &["init", "-q", "-b", "main"]);
            trunk_git(&repo, &["config", "user.name", "workctl test"]);
            trunk_git(&repo, &["config", "user.email", "workctl@test.invalid"]);
            std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
            trunk_git(&repo, &["add", "-A"]);
            trunk_git(&repo, &["commit", "-q", "-m", "base"]);
            trunk_git(&repo, &["worktree", "add", "-q", "-b", "feature/a", wt_a.to_str().unwrap(), "main"]);
            let forge = fake_forge(
                &store,
                "stack-forge",
                &format!("case \"$1\" in\n  find-worktree) echo \"$2: {}\" ;;\n  *) exit 0 ;;\nesac", wt_b.display()),
            );
            let fixture = StackRepo { store, repo, wt_a, wt_b, forge };
            fixture.commit(&fixture.wt_a, "a.txt", "a\n", "a work");
            trunk_git(&fixture.repo, &["worktree", "add", "-q", "-b", "feature/b", fixture.wt_b.to_str().unwrap(), "main"]);
            fixture
        }

        fn commit(&self, worktree: &Path, file: &str, content: &str, message: &str) -> String {
            std::fs::write(worktree.join(file), content).unwrap();
            trunk_git(worktree, &["add", file]);
            trunk_git(worktree, &["commit", "-q", "-m", message]);
            self.head(worktree)
        }

        fn head(&self, dir: &Path) -> String {
            trunk_git(dir, &["rev-parse", "HEAD"]).trim().to_string()
        }

        /// A plan with `a` coded at the head of `wt-a` and `b` stacked on it.
        fn plan(&self) -> (std::path::PathBuf, Database) {
            let db_path = self.store.path();
            let head = self.head(&self.wt_a);
            let mut db = Database::new();
            db.add_feature(coded_dependency("a", &head));
            db.add_feature(stacked_on("b", "a"));
            db.save(&db_path).unwrap();
            forge_core::record_fast_gate(&db_path, "a", &head).unwrap();
            (db_path, db)
        }

        fn settle(&self, db_path: &Path, db: &Database, stance: &stacking::Stance) -> stacking::Settled {
            stacking::settle(self.forge.to_str().unwrap(), db_path, db, "b", stance)
        }
    }

    #[test]
    fn a_start_puts_the_dependencys_work_under_the_feature_and_records_the_base() {
        let repo = StackRepo::new("settle-start");
        let (p, db) = repo.plan();
        let head = repo.head(&repo.wt_a);
        let stance = stacking::stance(&db, &p, "b", None);
        assert_eq!(repo.settle(&p, &db, &stance), stacking::Settled::Stacked { dep: "a".into() });
        assert!(trunk_is_ancestor(&repo.wt_b, &head, "HEAD"), "b's worktree now holds a's head");
        assert!(repo.wt_b.join("a.txt").is_file());
        assert_eq!(
            stacking::StackStore::at(&p).get("b").unwrap(),
            Some(record_for("a", &head)),
        );
        assert_eq!(
            stacking::stance(&db, &p, "b", stacking::StackStore::at(&p).get("b").unwrap().as_ref()),
            stacking::Stance::Current { dep: "a".into() }
        );
    }

    #[test]
    fn a_new_dependency_head_rebases_the_features_own_commits_onto_it() {
        let repo = StackRepo::new("settle-catch-up");
        let (p, mut db) = repo.plan();
        let old = repo.head(&repo.wt_a);
        repo.settle(&p, &db, &stacking::stance(&db, &p, "b", None));
        repo.commit(&repo.wt_b, "b.txt", "b\n", "b work");

        let new = repo.commit(&repo.wt_a, "a2.txt", "a2\n", "a rework");
        db.get_feature_mut("a").unwrap().branch_sha = Some(new.clone());
        forge_core::record_fast_gate(&p, "a", &new).unwrap();
        let record = stacking::StackStore::at(&p).get("b").unwrap();
        let stance = stacking::stance(&db, &p, "b", record.as_ref());
        assert_eq!(stance, stacking::Stance::CatchUp { dep: "a".into(), from: old, onto: new.clone() });

        assert_eq!(repo.settle(&p, &db, &stance), stacking::Settled::CaughtUp { onto: new.clone() });
        assert_eq!(trunk_git(&repo.wt_b, &["rev-parse", "HEAD~1"]).trim(), new, "b's one commit sits on a's new head");
        assert!(repo.wt_b.join("b.txt").is_file() && repo.wt_b.join("a2.txt").is_file());
        let record = stacking::StackStore::at(&p).get("b").unwrap().unwrap();
        assert_eq!((record.base_sha.as_str(), record.stale), (new.as_str(), None));
    }

    #[test]
    fn a_rebase_that_conflicts_is_aborted_and_leaves_the_branch_as_it_was() {
        let repo = StackRepo::new("settle-conflict");
        let (p, mut db) = repo.plan();
        let old = repo.head(&repo.wt_a);
        repo.settle(&p, &db, &stacking::stance(&db, &p, "b", None));
        let own = repo.commit(&repo.wt_b, "a.txt", "b's version\n", "b rewrites a.txt");

        let new = repo.commit(&repo.wt_a, "a.txt", "a's second version\n", "a rewrites a.txt");
        db.get_feature_mut("a").unwrap().branch_sha = Some(new.clone());
        forge_core::record_fast_gate(&p, "a", &new).unwrap();
        let record = stacking::StackStore::at(&p).get("b").unwrap();
        let stance = stacking::stance(&db, &p, "b", record.as_ref());

        assert_eq!(repo.settle(&p, &db, &stance), stacking::Settled::Conflict(vec!["a.txt".to_string()]));
        assert_eq!(repo.head(&repo.wt_b), own, "the rebase was aborted");
        assert!(trunk_git(&repo.wt_b, &["status", "--porcelain", "--untracked-files=no"]).trim().is_empty());
        assert_eq!(stacking::StackStore::at(&p).get("b").unwrap().unwrap().base_sha, old, "the base did not move");
    }

    #[test]
    fn a_merged_dependency_whose_head_reached_trunk_clears_the_record() {
        let repo = StackRepo::new("settle-verify-in-trunk");
        let (p, mut db) = repo.plan();
        repo.settle(&p, &db, &stacking::stance(&db, &p, "b", None));
        let own = repo.commit(&repo.wt_b, "b.txt", "b\n", "b work");
        trunk_git(&repo.repo, &["merge", "--no-ff", "-q", "-m", "merge: a", "feature/a"]);
        *db.get_feature_mut("a").unwrap() = merged_feature(db.features["a"].clone());

        let record = stacking::StackStore::at(&p).get("b").unwrap();
        let stance = stacking::stance(&db, &p, "b", record.as_ref());
        assert!(matches!(stance, stacking::Stance::Verify { .. }), "{stance:?}");
        assert_eq!(repo.settle(&p, &db, &stance), stacking::Settled::Cleared);
        assert_eq!(repo.head(&repo.wt_b), own, "nothing needed rebasing");
        assert_eq!(stacking::StackStore::at(&p).get("b").unwrap(), None);
    }

    #[test]
    fn a_merged_dependency_whose_head_never_reached_trunk_is_rebased_onto_trunk() {
        let repo = StackRepo::new("settle-verify-rebase");
        let (p, mut db) = repo.plan();
        repo.settle(&p, &db, &stacking::stance(&db, &p, "b", None));
        repo.commit(&repo.wt_b, "b.txt", "b\n", "b work");
        // `a` was rewritten and landed as different commits: its old head, the
        // one `b` stands on, is not in trunk.
        trunk_git(&repo.repo, &["checkout", "-q", "-b", "a-rewritten", "main"]);
        std::fs::write(repo.repo.join("a-final.txt"), "final\n").unwrap();
        trunk_git(&repo.repo, &["add", "a-final.txt"]);
        trunk_git(&repo.repo, &["commit", "-q", "-m", "a, rewritten"]);
        trunk_git(&repo.repo, &["checkout", "-q", "main"]);
        trunk_git(&repo.repo, &["merge", "--no-ff", "-q", "-m", "merge: a", "a-rewritten"]);
        *db.get_feature_mut("a").unwrap() = merged_feature(db.features["a"].clone());

        let record = stacking::StackStore::at(&p).get("b").unwrap();
        let stance = stacking::stance(&db, &p, "b", record.as_ref());
        assert_eq!(repo.settle(&p, &db, &stance), stacking::Settled::CaughtUp { onto: "main".to_string() });
        assert!(trunk_is_ancestor(&repo.wt_b, "main", "HEAD"));
        assert!(repo.wt_b.join("a-final.txt").is_file() && repo.wt_b.join("b.txt").is_file());
        assert!(!repo.wt_b.join("a.txt").exists(), "the superseded head is gone from b's branch");
        assert_eq!(stacking::StackStore::at(&p).get("b").unwrap(), None);
    }
