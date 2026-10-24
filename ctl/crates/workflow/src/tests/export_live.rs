// `export-live-ci-run` — `include!`d into the same `mod tests` as `sync.rs`,
// sharing its helpers.

    /// While `run_ci` executes, the plan on disk says a run is in flight, and
    /// after the verdict it does not. Starts a container, so it is listed in
    /// ci/not-run-in-ci.tsv.
    #[test]
    fn run_ci_marks_the_plan_live_while_the_command_runs_and_clears_it_after() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-live-test");
        let plan = repo.join("live.plan");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "sleep 8");
        let mut config = db.config().clone();
        config.plan_path.value = Some(plan.clone());
        db.set_config(config);
        sync_branch(&mut db, "x").unwrap();
        db.save(&plan).unwrap();

        let watch_plan = plan.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watching = done.clone();
        let poller = std::thread::spawn(move || {
            let mut seen_live = false;
            while !watching.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(seen) = Database::load(&watch_plan) {
                    if let Some(f) = seen.features.get("x") {
                        if f.ci_run_active() && f.ci_run_started_at.is_some() {
                            seen_live = true;
                            break;
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            seen_live
        });
        let outcome = run_ci(&mut db, "x");
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let seen_live = poller.join().unwrap();
        std::env::set_current_dir(&previous).unwrap();
        outcome.unwrap();

        assert!(seen_live, "the plan never showed the run as in flight");
        let f = &db.features["x"];
        assert!(f.ci_run_started_at.is_none() && f.ci_run_pid.is_none());
        assert!(!f.ci_run_active());
        db.save(&plan).unwrap();
        let after = Database::load(&plan).unwrap();
        assert!(!after.features["x"].ci_run_active());

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A stamp whose process is gone reads as not running.
    #[test]
    fn a_stamp_left_by_a_dead_executor_reads_inactive() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let mut f = feature("x", "feature/x");
        f.ci_run_started_at = Some(1);
        f.ci_run_pid = Some(pid);
        assert!(!f.ci_run_active());
        f.ci_run_pid = Some(std::process::id());
        assert!(f.ci_run_active());
        f.ci_run_started_at = None;
        assert!(!f.ci_run_active());
    }
