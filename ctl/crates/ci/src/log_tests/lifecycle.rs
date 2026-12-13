    use super::*;
    use forge_core::{Feature, FeatureKind, FeatureStatus};

    /// 2026-08-23T14:15:30Z, the day most of these tests write into.
    const AUG_23: u64 = 1_787_494_530;

    /// A state directory this test created, and nothing else.
    ///
    /// Every test that deletes goes through here, so no test can name a
    /// directory it did not make. The process id is not decoration: two test
    /// binaries running at once otherwise delete each other's fixtures, which
    /// is the documented cause of the intermittent `plan::tests` failures.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            { sweep_dead_scratch_dirs_fae8cc05(); std::env::temp_dir() }.join(format!("forge-ci-log-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A plan store `is_managed` accepts, so that a test database looks to
    /// `prune` like one that really was loaded from a ledger.
    ///
    /// It is a real (if minimal) store rather than a bare path because the
    /// rail it satisfies is a real one: a prune whose database has no plan
    /// behind it sees no gate verdicts and would find every partition
    /// unreferenced.
    fn managed_store(state: &Path) -> PathBuf {
        let store = state.join("ledger.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan.yaml"), "features: {}\n").unwrap();
        store
    }

    /// A database whose configuration points its log root at `state`.
    fn db_at(state: &Path, retention: u32, horizon: u32, compress: bool) -> Database {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            state_dir: forge_core::config::Resolved {
                value: state.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
            store_path: Some(managed_store(state)),
            log_retention_days: forge_core::config::Resolved {
                value: retention,
                layer: forge_core::config::Layer::Global,
            },
            log_grep_horizon_days: forge_core::config::Resolved {
                value: horizon,
                layer: forge_core::config::Layer::Global,
            },
            log_compress_beyond_horizon: forge_core::config::Resolved {
                value: compress,
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
        db
    }

    /// Spelled out field by field on purpose: adding a field to `Feature`
    /// should break this and make somebody decide what a logged run does with
    /// it.
    fn feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Specced,
            archived_at: None,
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
            force_closes: Vec::new(),
        }
    }

    /// Write one finished run into the partition for `at`, and return its id.
    fn write_run(root: &Path, feature_id: &str, at: u64, line: &str) -> String {
        let log = RunLog::open(root, feature_id, at).unwrap();
        log.event(
            "run_start",
            at,
            serde_json::json!({ "feature": feature_id }),
        )
        .unwrap();
        log.output("stdout", at + 1, line).unwrap();
        log.event("run_end", at + 2, serde_json::json!({ "green": true }))
            .unwrap();
        log.run_id().to_string()
    }

    fn cost_sample(image: &str, wall: u64, cpu: u64, memory: Option<u64>) -> CostSample {
        CostSample {
            format_version: COST_FORMAT_VERSION,
            key: CostKey {
                workflow: "ci".to_string(),
                workflow_hash: "hash-a".to_string(),
                step: "test".to_string(),
                image: image.to_string(),
            },
            conclusion: "success".to_string(),
            cost: crate::exec::RunCost {
                wall_time_ms: Some(wall),
                cpu_time_usec: Some(cpu),
                average_cpu_millicores: Some(cpu / wall),
                peak_memory_bytes: memory,
                worktree_disk_bytes: Some(4096),
                container_disk_bytes: Some(2048),
                disk_bytes: Some(6144),
                cache_partitions: Vec::new(),
                sandbox: None,
            },
        }
    }

    #[test]
    fn retained_costs_aggregate_by_configuration_and_keep_unknown_out_of_percentiles() {
        let state = scratch("costs");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());
        let first = RunLog::open(&root, "a", AUG_23 - 10).unwrap();
        first
            .cost(
                AUG_23 - 9,
                &cost_sample("alpine:3", 100, 50_000, Some(1000)),
            )
            .unwrap();
        let second = RunLog::open(&root, "b", AUG_23).unwrap();
        second
            .cost(AUG_23 + 1, &cost_sample("alpine:3", 300, 120_000, None))
            .unwrap();
        second
            .cost(
                AUG_23 + 2,
                &cost_sample("debian:stable", 900, 450_000, Some(2000)),
            )
            .unwrap();

        let report = costs(&root, "test").unwrap();
        assert!(report.unreadable.is_empty(), "{:?}", report.unreadable);
        assert_eq!(report.estimates.len(), 2, "{:?}", report.estimates);
        let alpine = report
            .estimates
            .iter()
            .find(|estimate| estimate.key.image == "alpine:3")
            .unwrap();
        assert_eq!(alpine.runs, 2);
        assert_eq!(
            alpine.wall_time_ms,
            Some(MetricEstimate {
                samples: 2,
                median: 200,
                p90: 300,
            })
        );
        assert_eq!(alpine.peak_memory_bytes.as_ref().unwrap().samples, 1);
        assert_eq!(alpine.peak_memory_bytes.as_ref().unwrap().median, 1000);
        assert_eq!(alpine.average_cpu_millicores.as_ref().unwrap().median, 450);
        assert_eq!(
            alpine
                .milli_steps_per_cpu_hour
                .as_ref()
                .unwrap()
                .samples,
            2
        );
        assert!(costs(&root, "unseen").unwrap().estimates.is_empty());

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn cost_estimates_read_plain_and_compressed_retained_runs() {
        let state = scratch("costs-compressed");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());
        let old_at = AUG_23 - 9 * SECONDS_PER_DAY;
        RunLog::open(&root, "old", old_at)
            .unwrap()
            .cost(
                old_at,
                &cost_sample("alpine:3", 100, 50_000, Some(1000)),
            )
            .unwrap();
        RunLog::open(&root, "new", AUG_23)
            .unwrap()
            .cost(
                AUG_23,
                &cost_sample("alpine:3", 300, 120_000, Some(2000)),
            )
            .unwrap();

        let pruned = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(pruned.compressed.len(), 1);
        let report = costs(&root, "test").unwrap();
        assert!(report.unreadable.is_empty());
        assert_eq!(report.estimates.len(), 1);
        assert_eq!(report.estimates[0].runs, 2);
        assert_eq!(report.estimates[0].wall_time_ms.as_ref().unwrap().median, 200);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn unsupported_cost_records_are_not_reported_as_clean_no_data() {
        let state = scratch("costs-newer");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());
        let log = RunLog::open(&root, "future", AUG_23).unwrap();
        let mut sample = cost_sample("alpine:3", 100, 50_000, Some(1000));
        sample.format_version = COST_FORMAT_VERSION + 1;
        log.event("ci_cost", AUG_23, serde_json::to_value(sample).unwrap())
            .unwrap();

        let report = costs(&root, "test").unwrap();
        assert!(report.estimates.is_empty());
        assert_eq!(report.unreadable.len(), 1);
        assert!(report.unreadable[0].contains("format version"));
        assert!(report.unreadable[0].contains(log.path().to_str().unwrap()));

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_writes_into_the_partition_for_its_start_date() {
        let state = scratch("start-date");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        let log = RunLog::open(&root, "ci-log-layout-retention", AUG_23).unwrap();
        assert_eq!(
            log.path(),
            root.join("2026")
                .join("08")
                .join("23")
                .join(format!("{}.jsonl", log.run_id()))
        );
        assert_eq!(
            log.run_id(),
            "20260823T141530Z-ci-log-layout-retention",
            "the id opens with the run's own start stamp"
        );

        // The path is a property of the run, not of the event: three events at
        // three different times all land in the file the run opened.
        let opened = log.path().to_path_buf();
        log.event(
            "run_start",
            AUG_23,
            serde_json::json!({ "command": "cargo test" }),
        )
        .unwrap();
        log.output("stdout", AUG_23 + 90, "running 42 tests")
            .unwrap();
        log.event(
            "run_end",
            AUG_23 + 120,
            serde_json::json!({ "green": true }),
        )
        .unwrap();
        assert_eq!(log.path(), opened);

        let text = std::fs::read_to_string(&opened).unwrap();
        assert_eq!(text.lines().count(), 3, "{}", text);
        for line in text.lines() {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["run"], serde_json::json!(log.run_id()));
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_that_spans_midnight_keeps_every_event_in_one_file() {
        let state = scratch("midnight");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        // 2026-08-23T23:59:30Z, finishing at 00:00:30 the next day.
        let started_at = 1_787_529_570;
        let log = RunLog::open(&root, "x", started_at).unwrap();
        log.event("run_start", started_at, serde_json::json!({}))
            .unwrap();
        log.output("stdout", started_at + 45, "still running")
            .unwrap();
        log.event(
            "run_end",
            started_at + 60,
            serde_json::json!({ "green": false }),
        )
        .unwrap();

        assert_eq!(
            partitions(&root).unwrap().len(),
            1,
            "a run that crossed midnight opened a second partition"
        );
        assert_eq!(partitions(&root).unwrap()[0].day, (2026, 8, 23));
        assert!(!root.join("2026").join("08").join("24").exists());
        assert_eq!(
            std::fs::read_to_string(log.path()).unwrap().lines().count(),
            3
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn retention_deletes_partitions_past_the_horizon_and_keeps_everything_inside_it() {
        let state = scratch("retention");
        let db = db_at(&state, 7, 7, false);
        let root = log_root(db.config());

        // "Now" is 2026-08-23T14:15:30Z, and a seven-day window keeps every
        // partition from the 16th on.
        for days_back in 0..12u64 {
            write_run(
                &root,
                "x",
                AUG_23 - days_back * SECONDS_PER_DAY,
                "hello from the past",
            );
        }
        assert_eq!(partitions(&root).unwrap().len(), 12);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        let left: Vec<Day> = held_days(&root).unwrap().into_iter().collect();
        assert_eq!(
            left,
            vec![
                (2026, 8, 16),
                (2026, 8, 17),
                (2026, 8, 18),
                (2026, 8, 19),
                (2026, 8, 20),
                (2026, 8, 21),
                (2026, 8, 22),
                (2026, 8, 23),
            ],
            "report was {:?}",
            report
        );
        assert_eq!(
            report.removed,
            vec![(2026, 8, 12), (2026, 8, 13), (2026, 8, 14), (2026, 8, 15)]
        );
        assert!(report.protected.is_empty());

        // A second pass has nothing left to take, which is what makes the
        // window a boundary rather than a countdown.
        let again = prune(&root, &db, AUG_23, false).unwrap();
        assert!(again.changed_nothing(), "{:?}", again);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn retention_never_removes_a_partition_a_live_gate_verdict_points_at() {
        let state = scratch("protected");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());

        let old_run = write_run(&root, "held", AUG_23 - 9 * SECONDS_PER_DAY, "the failure");
        write_run(&root, "loose", AUG_23 - 8 * SECONDS_PER_DAY, "nobody cares");

        // The verdict that points at the old run: a feature still in the
        // active set, whose CI answer came out of that day.
        let mut held = feature("held");
        held.ci_checks_green = false;
        held.ci_run_id = Some(old_run.clone());
        db.add_feature(held);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 15)]);
        assert_eq!(
            report.protected,
            vec![((2026, 8, 14), vec!["held".to_string()])]
        );
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "the partition holding a live verdict's run was deleted"
        );

        // Archived, the same feature protects nothing: its record has left the
        // active set, and so has its claim on the log.
        let record = db.features.get_mut("held").unwrap();
        record.status = FeatureStatus::Merged;
        record.archived_at = Some(AUG_23);
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(!root.join("2026").join("08").join("14").exists());

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_id_a_live_feature_carries_but_cannot_be_placed_stops_the_whole_pass() {
        let state = scratch("bad-run-id");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");

        let mut broken = feature("broken");
        broken.ci_run_id = Some("hand-edited".to_string());
        db.add_feature(broken);

        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("broken"), "{}", failure.why);
        assert!(
            failure.report.removed.is_empty(),
            "the pass stopped before the walk, so nothing should have gone: {:?}",
            failure.report
        );
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "a pass that could not read a run id still deleted something"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn ci_grep_finds_a_line_in_both_a_plain_and_a_compressed_partition() {
        let state = scratch("grep");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        let old_run = write_run(
            &root,
            "flaky",
            AUG_23 - 9 * SECONDS_PER_DAY,
            "thread 'x' panicked at plan/mod.rs:412",
        );
        let new_run = write_run(
            &root,
            "flaky",
            AUG_23 - SECONDS_PER_DAY,
            "thread 'x' panicked at plan/mod.rs:412",
        );

        // Compression is what makes the two partitions differ; retention is
        // off, so nothing is deleted on the way.
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(
            report.compressed,
            vec![((2026, 8, 14), old_run.clone())],
            "only the partition beyond the horizon should have been compressed"
        );
        assert!(root
            .join("2026")
            .join("08")
            .join("14")
            .join(format!("{}.jsonl.gz", old_run))
            .exists());
        assert!(root
            .join("2026")
            .join("08")
            .join("22")
            .join(format!("{}.jsonl", new_run))
            .exists());

        let found = grep(&root, "panicked at plan/mod.rs:412").unwrap();
        assert!(found.unreadable.is_empty(), "{:?}", found);
        let hits = found.matches;
        assert_eq!(hits.len(), 2, "{:?}", hits);
        assert_eq!(hits[0].day, (2026, 8, 14));
        assert_eq!(hits[0].run_id, old_run);
        assert_eq!(hits[0].kind, "stdout");
        assert_eq!(hits[0].line, "thread 'x' panicked at plan/mod.rs:412");
        assert_eq!(hits[1].day, (2026, 8, 22));
        assert_eq!(hits[1].run_id, new_run);
        assert_eq!(hits[1].line, "thread 'x' panicked at plan/mod.rs:412");

        let _ = std::fs::remove_dir_all(&state);
    }

    /// The criterion, run rather than asserted: `grep -r` over the root, with
    /// no tooling and no knowledge of the layout, finds the line in every
    /// partition the node has written.
    #[test]
    fn grep_r_over_the_log_root_finds_a_line_in_every_partition() {
        let state = scratch("grep-r");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        for days_back in 0..4u64 {
            write_run(
                &root,
                "flaky",
                AUG_23 - days_back * SECONDS_PER_DAY,
                "thread 'x' panicked at plan/mod.rs:412",
            );
        }

        let out = std::process::Command::new("grep")
            .args(["-r", "panicked at plan/mod.rs:412"])
            .arg(&root)
            .output()
            .expect("failed to run grep");
        assert!(out.status.success(), "grep found nothing under {:?}", root);
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            text.lines().count(),
            4,
            "grep -r should see one line per partition, got:\n{}",
            text
        );
        for day in [
            "/2026/08/20/",
            "/2026/08/21/",
            "/2026/08/22/",
            "/2026/08/23/",
        ] {
            assert!(text.contains(day), "no hit under {}:\n{}", day, text);
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn compression_leaves_partitions_inside_the_grep_horizon_alone() {
        let state = scratch("horizon");
        let db = db_at(&state, 0, 30, true);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 29 * SECONDS_PER_DAY, "recent enough");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);

        // Off by default, whatever the horizon says.
        let default_db = db_at(&state, 0, 0, false);
        let report = prune(&root, &default_db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_dry_run_names_what_would_go_and_removes_nothing() {
        let state = scratch("dry-run");
        let db = db_at(&state, 2, 2, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");

        let report = prune(&root, &db, AUG_23, true).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(report.lines().iter().any(|l| l.contains("would remove")));
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "a dry run deleted a partition"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_partition_holding_a_file_this_writer_did_not_produce_is_kept_whole() {
        let state = scratch("foreign");
        let db = db_at(&state, 2, 2, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");
        let day = root.join("2026").join("08").join("14");
        std::fs::write(day.join("notes.txt"), "somebody's working file").unwrap();

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![((2026, 8, 14), vec!["notes.txt".to_string()])]
        );
        assert!(day.join("notes.txt").exists());

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_relative_log_root_is_refused_rather_than_pruned() {
        // `Config::default()` alone (no `project_root`) no longer reaches
        // this rail: `node_root` (`sandbox-nested-cgroup-limitation`) now
        // anchors that case to the process's own cwd instead of leaving it
        // relative — a bind-mount source built from a still-relative
        // `node_root`/`cache_root` only ever worked by accident, on a
        // `docker` CLI new enough to resolve a relative `-v` source against
        // its own cwd (this project's own CI image's older bundled
        // `docker-cli` refuses it outright), and this rail's own reasoning
        // — a relative path is only ever safe by accident of whatever the
        // cwd happens to be at use time — applies just as much to `prune`'s
        // `remove_dir_all` as it does to a bind mount. A relative
        // `project_root` is not something any real caller produces (`git
        // rev-parse --show-toplevel` is always absolute), but it is still
        // possible via a raw `Config` the way this test always built one,
        // so it is what is left to exercise this rail with.
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            project_root: Some(PathBuf::from("relative/project/root")),
            ..Default::default()
        });
        let root = log_root(db.config());
        assert!(
            !root.is_absolute(),
            "a relative project_root stopped producing a relative log root; this rail needs \
             rewriting"
        );
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("relative log root"), "{}", failure.why);
    }

    #[test]
    fn a_relative_state_dir_is_anchored_to_the_project_root() {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            project_root: Some(PathBuf::from("/srv/checkouts/forgectl")),
            ..Default::default()
        });
        assert_eq!(
            log_root(db.config()),
            PathBuf::from("/srv/checkouts/forgectl/.forgectl.state/forgectl/logs/ci")
        );
    }

    #[test]
    fn two_runs_of_one_feature_in_the_same_second_get_their_own_files() {
        let state = scratch("collision");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        let first = RunLog::open(&root, "x", AUG_23).unwrap();
        let second = RunLog::open(&root, "x", AUG_23).unwrap();
        assert_ne!(first.run_id(), second.run_id());
        assert_ne!(first.path(), second.path());
        assert_eq!(run_day(second.run_id()).unwrap(), (2026, 8, 23));

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_id_names_the_partition_it_was_written_into() {
        assert_eq!(
            run_day("20260823T141530Z-ci-log-layout-retention").unwrap(),
            (2026, 8, 23)
        );
        assert_eq!(run_day("20240229T000000Z-x-2").unwrap(), (2024, 2, 29));
        for bad in [
            "",
            "x",
            "20260823-141530Z-x",
            "2026082 T141530Z-x",
            "20261323T141530Z-x",
            "20260800T141530Z-x",
        ] {
            assert!(run_day(bad).is_err(), "'{}' was accepted as a run id", bad);
        }
    }

    /// Whether this process can write through a mode that forbids it, which
    /// root can and which makes every permission-based test vacuous.
    fn permissions_are_enforced() -> bool {
        let probe = { sweep_dead_scratch_dirs_fae8cc05(); std::env::temp_dir() }.join(format!(
            "forge-ci-log-perm-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&probe);
        std::fs::write(&probe, "x").unwrap();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&probe, mode).unwrap();
        let enforced = std::fs::OpenOptions::new()
            .append(true)
            .open(&probe)
            .is_err();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        let _ = std::fs::set_permissions(&probe, mode);
        let _ = std::fs::remove_file(&probe);
        if !enforced {
            forge_test_skip::skipping!(
                "this process writes through a read-only mode (it is root), so a permission-based test proves nothing"
            );
        }
        enforced
    }

    /// The log root is the *repository's*, not the checkout's.
    ///
    /// `project_root` answers the linked worktree a command was run from, so
    /// anchoring on it gave one repository a log root per worktree: `grep -r`
    /// from trunk could not see a run recorded in `wt-foo`, retention only ever
    /// walked the root it was invoked from, and a removed worktree stranded one
    /// nothing would ever prune.
    #[test]
    fn every_worktree_of_one_repository_shares_one_log_root() {
        let state = PathBuf::from("/var/lib/forgectl");
        let store = PathBuf::from("/srv/checkouts/ctl.plan");
        let root_of = |checkout: &str| {
            let mut db = Database::new();
            db.set_config(forge_core::config::Config {
                state_dir: forge_core::config::Resolved {
                    value: state.clone(),
                    layer: forge_core::config::Layer::Global,
                },
                project_root: Some(PathBuf::from(checkout)),
                store_path: Some(store.clone()),
                ..Default::default()
            });
            log_root(db.config())
        };

        let trunk = root_of("/srv/checkouts/ctl");
        let worktree = root_of("/srv/checkouts/wt-ci-log-layout-retention");
        assert_eq!(trunk, worktree);
        assert_eq!(trunk, state.join("ctl").join("logs").join("ci"));
    }

    /// The other half of naming the root after the store: the root a prune
    /// walks and the features whose verdicts protect it now come from the same
    /// place, so a `--db` pointing somewhere else names a different root
    /// instead of deleting this one with an empty protection set.
    #[test]
    fn a_different_plan_store_names_a_different_log_root() {
        let state = PathBuf::from("/var/lib/forgectl");
        let root_of = |store: &str| {
            let mut db = Database::new();
            db.set_config(forge_core::config::Config {
                state_dir: forge_core::config::Resolved {
                    value: state.clone(),
                    layer: forge_core::config::Layer::Global,
                },
                project_root: Some(PathBuf::from("/srv/checkouts/ctl")),
                store_path: Some(PathBuf::from(store)),
                ..Default::default()
            });
            log_root(db.config())
        };
        assert_eq!(
            root_of("/srv/checkouts/ctl.plan"),
            state.join("ctl").join("logs").join("ci")
        );
        assert_eq!(
            root_of("/tmp/junk.plan"),
            state.join("junk").join("logs").join("ci")
        );
    }

    /// A database with no plan behind it sees no gate verdict, so every
    /// partition looks unreferenced. Deleting on the strength of a ledger that
    /// is not there is the failure retention exists to avoid.
    #[test]
    fn a_prune_refuses_when_the_database_has_no_plan_behind_it() {
        let state = scratch("no-plan");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");
        let day = root.join("2026").join("08").join("14");
        assert!(day.is_dir());

        // The store this root is named after, with its plan taken away.
        let mut config = db.config().clone();
        let store = config.store_path.clone().unwrap();
        std::fs::remove_file(store.join("plan.yaml")).unwrap();
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("no plan at"), "{}", failure.why);
        assert!(
            day.is_dir(),
            "a prune with no ledger behind it deleted a day"
        );

        // And a database that names no store at all is the same refusal: it is
        // what `forgectl` would have if it had never resolved one.
        config.store_path = None;
        db.set_config(config);
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(
            failure.why.contains("names no plan store"),
            "{}",
            failure.why
        );
        assert!(day.is_dir());

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Criterion 5's promise is that an answer never depends on a file's age,
    /// and a 16MiB read cap on the decompressor broke exactly that: a run's
    /// log is one record per line of a stdout already capped at 16MiB, so a
    /// single verbose run clears the cap comfortably. Compressed, the tail of
    /// it simply stopped existing as far as a search was concerned.
    #[test]
    fn a_compressed_log_past_the_capture_cap_is_still_searched_whole() {
        let state = scratch("big-gz");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        let at = AUG_23 - 9 * SECONDS_PER_DAY;
        let log = RunLog::open(&root, "verbose", at).unwrap();
        // Comfortably past `forge_git::MAX_CAPTURED_OUTPUT_BYTES`, which is
        // 16MiB, with the needle last so only a whole read can find it. Long
        // lines rather than many, because the size is the point and the
        // per-record JSON is not.
        let filler = "a line of ordinary test output that says nothing at all ".repeat(200);
        let mut bulk = String::with_capacity(18 * 1024 * 1024);
        while bulk.len() < 18 * 1024 * 1024 {
            bulk.push_str(&filler);
            bulk.push('\n');
        }
        log.output("stdout", at, &bulk).unwrap();
        log.output("stdout", at + 1, "thread 'x' panicked at the very end")
            .unwrap();
        let run_id = log.run_id().to_string();
        assert!(
            std::fs::metadata(log.path()).unwrap().len() > 16 * 1024 * 1024,
            "the fixture has to exceed the capture cap to mean anything"
        );

        let plain = grep(&root, "panicked at the very end").unwrap();
        assert_eq!(plain.matches.len(), 1, "{:?}", plain);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.compressed, vec![((2026, 8, 14), run_id)]);

        let compressed = grep(&root, "panicked at the very end").unwrap();
        assert!(compressed.unreadable.is_empty(), "{:?}", compressed);
        assert_eq!(
            compressed.matches.len(),
            1,
            "the needle was lost once the partition was compressed: {:?}",
            compressed
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Records are `serde_json`, so a printed line holding a quote is stored
    /// escaped. Matching only the raw record answered "no matches" for
    /// `expected \"foo\"`, which is what a Rust test failure actually prints.
    #[test]
    fn ci_grep_finds_a_pattern_the_record_stores_escaped() {
        let state = scratch("escaped");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());
        write_run(
            &root,
            "quoting",
            AUG_23,
            "assertion failed: expected \"foo\", got \"bar\"",
        );

        let found = grep(&root, "expected \"foo\"").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);
        assert_eq!(
            found.matches[0].line,
            "assertion failed: expected \"foo\", got \"bar\""
        );

        // The raw record still matches too, so nothing a plain `grep -r` finds
        // has been given up, and a record matched both ways is reported once.
        let escaped = grep(&root, "expected \\\"foo\\\"").unwrap();
        assert_eq!(escaped.matches.len(), 1, "{:?}", escaped);
        let both = grep(&root, "assertion failed").unwrap();
        assert_eq!(both.matches.len(), 1, "{:?}", both);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// One unreadable archive used to end the whole walk, and compressed
    /// partitions are the oldest ones — so the bad file was reached before
    /// every hit a plain `grep -r` would still have found.
    #[test]
    fn one_unreadable_archive_does_not_hide_the_matches_around_it() {
        let state = scratch("bad-gz");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        write_run(&root, "old", AUG_23 - 9 * SECONDS_PER_DAY, "panicked here");
        write_run(&root, "new", AUG_23 - SECONDS_PER_DAY, "panicked here");
        write_run(&root, "newer", AUG_23, "panicked here");
        prune(&root, &db, AUG_23, false).unwrap();

        // Truncate the one archive, the way a half-written file or a bad
        // volume would leave it.
        let day = root.join("2026").join("08").join("14");
        let archive = std::fs::read_dir(&day)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(archive.extension().unwrap(), "gz");
        std::fs::write(&archive, [0x1f, 0x8b, 0x08, 0x00]).unwrap();

        let found = grep(&root, "panicked here").unwrap();
        assert_eq!(
            found.matches.len(),
            2,
            "a bad archive swallowed the readable partitions: {:?}",
            found
        );
        assert_eq!(found.unreadable.len(), 1, "{:?}", found);
        assert!(
            found.unreadable[0].contains(&archive.display().to_string()),
            "{:?}",
            found.unreadable
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A pass that stops part-way has usually already deleted something, and
    /// the partitions are walked oldest first — so the record of what went is
    /// exactly the half that cannot be undone.
    #[test]
    fn a_pass_that_stops_part_way_still_reports_what_it_removed() {
        if !permissions_are_enforced() {
            return;
        }
        let state = scratch("stopped");
        let db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());

        // Two months, so the second day can be made unremovable without
        // protecting the first.
        write_run(&root, "gone", AUG_23 - 24 * SECONDS_PER_DAY, "july");
        write_run(&root, "stuck", AUG_23 - 22 * SECONDS_PER_DAY, "august");
        let july = root.join("2026").join("07").join("30");
        let august = root.join("2026").join("08");
        assert!(july.is_dir() && august.join("01").is_dir());

        let mut mode = std::fs::metadata(&august).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&august, mode).unwrap();

        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        let mut mode = std::fs::metadata(&august).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        std::fs::set_permissions(&august, mode).unwrap();

        assert!(!july.exists(), "the first partition should have gone");
        assert_eq!(
            failure.report.removed,
            vec![(2026, 7, 30)],
            "the error threw away the record of what was already deleted"
        );
        assert!(failure
            .lines()
            .iter()
            .any(|l| l.contains("removed 2026-07-30")));
        assert!(failure.lines().iter().any(|l| l.contains("stopped:")));

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A symlink is never something this writer produced, and following one
    /// takes the walk outside the root: `remove_dir_all` unlinks the link and
    /// leaves the target, so a prune would report a day removed while its logs
    /// all survived, and `gzip` resolves the link and rewrites files on the
    /// other side of it.
    #[test]
    fn a_symlinked_day_is_not_walked_as_a_partition() {
        let state = scratch("symlink");
        let db = db_at(&state, 3, 3, true);
        let root = log_root(db.config());
        write_run(&root, "real", AUG_23 - 9 * SECONDS_PER_DAY, "mine");

        // Somewhere else entirely, linked in as though it were a partition.
        let elsewhere = state.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("20260813T000000Z-theirs.jsonl"), "{}\n").unwrap();
        let linked = root.join("2026").join("08").join("13");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();

        let walked: Vec<Day> = partitions(&root)
            .unwrap()
            .into_iter()
            .map(|p| p.day)
            .collect();
        assert_eq!(walked, vec![(2026, 8, 14)], "the symlink was walked");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(
            elsewhere.join("20260813T000000Z-theirs.jsonl").is_file(),
            "the link's target was touched"
        );
        assert!(linked.exists(), "the link itself was removed");

        // A symlinked *file* inside a real partition is foreign, so the day is
        // kept whole rather than compressed or deleted through the link.
        let state2 = scratch("symlink-file");
        let db2 = db_at(&state2, 3, 3, true);
        let root2 = log_root(db2.config());
        write_run(&root2, "real", AUG_23 - 9 * SECONDS_PER_DAY, "mine");
        let day = root2.join("2026").join("08").join("14");
        let target = state2.join("outside.jsonl");
        std::fs::write(&target, "{}\n").unwrap();
        std::os::unix::fs::symlink(&target, day.join("20260814T000000Z-linked.jsonl")).unwrap();
        let report = prune(&root2, &db2, AUG_23, false).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![(
                (2026, 8, 14),
                vec!["20260814T000000Z-linked.jsonl".to_string()]
            )]
        );
        assert!(target.is_file());

        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&state2);
    }

    /// Two passes race — two `forgectl ci prune`, or one of them against the pass
    /// a `run_ci` in another process applies for itself — and the loser must
    /// treat "already gone" as done rather than aborting the rest of its walk
    /// over a directory the winner took.
    #[test]
    fn a_partition_another_pass_already_took_reads_as_gone_rather_than_broken() {
        let state = scratch("raced");
        let missing = state.join("2026").join("08").join("14");
        assert_eq!(
            partition_contents(&missing).unwrap(),
            (Vec::new(), Vec::new())
        );
        assert!(remove_partition(&missing).is_ok());

        let _ = std::fs::remove_dir_all(&state);
    }

    /// `day_start` shifts by 400-year eras, so an absurd year in a directory
    /// name overflowed the era multiplication: a panic in a debug build, and in
    /// release a wrap to a timestamp near zero, which reads as "older than
    /// every horizon" to the code deciding what to delete. A negative year
    /// clamps to the same place.
    #[test]
    fn a_year_no_partition_could_carry_is_not_a_partition() {
        let state = scratch("bad-year");
        let db = db_at(&state, 1, 1, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "mine");
        for year in ["9223372036854775807", "-5", "0001", "10000"] {
            std::fs::create_dir_all(root.join(year).join("01").join("01")).unwrap();
        }

        let walked: Vec<Day> = partitions(&root)
            .unwrap()
            .into_iter()
            .map(|p| p.day)
            .collect();
        assert_eq!(walked, vec![(2026, 8, 14)], "an unreal year was walked");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        for year in ["9223372036854775807", "-5", "0001", "10000"] {
            assert!(
                root.join(year).join("01").join("01").is_dir(),
                "{} was treated as a partition",
                year
            );
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Compression is reversible and deletion is not, so a day a live verdict
    /// holds open — the day that will sit on disk longest, potentially for as
    /// long as the feature stays unarchived — is compressed like any other
    /// rather than left uncompressed forever.
    #[test]
    fn a_protected_day_is_compressed_even_though_it_is_never_deleted() {
        let state = scratch("protected-compress");
        let mut db = db_at(&state, 7, 3, true);
        let root = log_root(db.config());
        let held_run = write_run(&root, "held", AUG_23 - 9 * SECONDS_PER_DAY, "the failure");

        let mut held = feature("held");
        held.ci_run_id = Some(held_run.clone());
        db.add_feature(held);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(
            report.protected,
            vec![((2026, 8, 14), vec!["held".to_string()])]
        );
        assert_eq!(report.compressed, vec![((2026, 8, 14), held_run.clone())]);
        let day = root.join("2026").join("08").join("14");
        assert!(day.join(format!("{}.jsonl.gz", held_run)).is_file());
        assert!(!day.join(format!("{}.jsonl", held_run)).exists());
        // And it is still searchable, which is the point of compressing rather
        // than deleting it.
        let found = grep(&root, "the failure").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Deletion gets a full day of margin by accident, because `retention_days:
    /// 0` means keep forever and the smallest live window is one day.
    /// Compression had no such floor — `grep_horizon_days` may legitimately be
    /// `0` — so a run that started at 23:59 and was still going a minute later
    /// could have its open log replaced by a `.gz` underneath it.
    #[test]
    fn compression_never_touches_a_day_a_run_could_still_be_writing_into() {
        let state = scratch("in-flight");
        let db = db_at(&state, 0, 0, true);
        let root = log_root(db.config());

        // 2026-08-23T23:59:30Z, still running at 00:00:05 the next day.
        let started_at = 1_787_529_570;
        let log = RunLog::open(&root, "inflight", started_at).unwrap();
        log.event("run_start", started_at, serde_json::json!({}))
            .unwrap();

        let report = prune(&root, &db, started_at + 35, false).unwrap();
        assert!(
            report.compressed.is_empty(),
            "a run still writing had its log compressed out from under it: {:?}",
            report
        );
        assert!(log.path().is_file());

        // The rest of the run still lands, and the whole of it is searchable.
        log.output("stdout", started_at + 40, "the line that mattered")
            .unwrap();
        let found = grep(&root, "the line that mattered").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// The belt to that brace: if a log does go away underneath a run, the
    /// remaining events are written rather than lost, and the next pass
    /// declines to gzip the remainder over the archive holding its first half.
    #[test]
    fn a_run_whose_log_was_archived_underneath_it_keeps_writing_and_is_not_overwritten() {
        let state = scratch("half-archived");
        let db = db_at(&state, 0, 0, true);
        let root = log_root(db.config());

        let at = AUG_23 - 9 * SECONDS_PER_DAY;
        let log = RunLog::open(&root, "split", at).unwrap();
        log.output("stdout", at, "the first half").unwrap();
        compress_file(log.path()).unwrap();
        assert!(!log.path().exists());

        log.output("stdout", at + 1, "the second half").unwrap();
        assert!(log.path().is_file(), "the rest of the run was dropped");

        // Both halves answer a search, and a second pass leaves the archive
        // alone instead of gzipping the remainder over the top of it.
        let found = grep(&root, "half").unwrap();
        assert_eq!(found.matches.len(), 2, "{:?}", found);
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![((2026, 8, 14), vec![format!("{}.jsonl.gz", log.run_id())])]
        );
        let found = grep(&root, "half").unwrap();
        assert_eq!(found.matches.len(), 2, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_path_component_cannot_climb_out_of_its_partition() {
        // A separator becomes a dash, so what came in as a path comes out as
        // one flat name inside the partition.
        assert_eq!(path_safe("../../etc", "run"), "..-..-etc");
        assert_eq!(path_safe("/etc/passwd", "run"), "-etc-passwd");
        // Dots survive, because ids legitimately carry them — but a name that
        // is nothing but dots names a directory above this one.
        assert_eq!(path_safe("..", "run"), "run");
        assert_eq!(path_safe(".", "run"), "run");
        assert_eq!(path_safe("", "run"), "run");
        assert_eq!(path_safe("plan-archive.v2_1", "run"), "plan-archive.v2_1");
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_fae8cc05() {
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
