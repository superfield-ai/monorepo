mod common;
use forge_eval::runner::read_results;
use forge_eval::{
    run_all, ExecError, ExternalFixtureConfig, ExternalFixtureExecutor, FakeExecutor, KindRouter,
    Outcome, Refusal, RunObservation, RunOptions, RunnerError,
};

#[test]
fn every_task_arm_and_run_index_produces_exactly_one_record() {
    let m = common::manifest();
    let dir = common::scratch("runner-all");
    let path = dir.join("results.jsonl");
    let fake = FakeExecutor::new();
    let s = run_all(&m, &fake, &path, &RunOptions::default()).unwrap();
    assert_eq!((s.executed, s.skipped, s.interrupted), (20, 0, false));
    let recs = read_results(&path, false).unwrap();
    assert_eq!(recs.len(), 20);
    let mut keys: Vec<_> = recs.iter().map(|r| r.key()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 20);
    let mut planned = m.plan();
    planned.sort();
    assert_eq!(keys, planned);
}

#[test]
fn killing_the_runner_midway_and_restarting_repeats_no_finished_run() {
    let m = common::manifest();
    let dir = common::scratch("runner-resume");
    let path = dir.join("results.jsonl");
    let first = FakeExecutor::new();
    let s = run_all(
        &m,
        &first,
        &path,
        &RunOptions {
            stop_after: Some(7),
        },
    )
    .unwrap();
    assert_eq!((s.executed, s.interrupted), (7, true));
    assert_eq!(first.calls(), 7);

    let second = FakeExecutor::new();
    let s = run_all(&m, &second, &path, &RunOptions::default()).unwrap();
    assert_eq!((s.executed, s.skipped), (13, 7));
    assert_eq!(
        second.calls(),
        13,
        "finished runs must not be executed again"
    );
    assert_eq!(read_results(&path, false).unwrap().len(), 20);

    let third = FakeExecutor::new();
    let s = run_all(&m, &third, &path, &RunOptions::default()).unwrap();
    assert_eq!((s.executed, s.skipped, third.calls()), (0, 20, 0));
}

#[test]
fn a_torn_last_line_is_dropped_and_that_run_is_redone() {
    let m = common::manifest();
    let dir = common::scratch("runner-torn");
    let path = dir.join("results.jsonl");
    run_all(
        &m,
        &FakeExecutor::new(),
        &path,
        &RunOptions {
            stop_after: Some(3),
        },
    )
    .unwrap();
    // A kill in the middle of the fourth write.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"schema_version\":1,\"arm\":\"fo");
    std::fs::write(&path, bytes).unwrap();
    let exec = FakeExecutor::new();
    let s = run_all(&m, &exec, &path, &RunOptions::default()).unwrap();
    assert_eq!((s.skipped, s.executed), (3, 17));
    assert_eq!(read_results(&path, false).unwrap().len(), 20);
}

#[test]
fn a_results_file_with_a_foreign_or_repeated_record_is_refused() {
    let m = common::manifest();
    let dir = common::scratch("runner-bad");
    let path = dir.join("results.jsonl");
    run_all(
        &m,
        &FakeExecutor::new(),
        &path,
        &RunOptions {
            stop_after: Some(1),
        },
    )
    .unwrap();
    let line = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{line}{line}")).unwrap();
    let e = run_all(&m, &FakeExecutor::new(), &path, &RunOptions::default()).unwrap_err();
    assert!(matches!(e, RunnerError::BadResults(_)), "{e}");
    std::fs::write(&path, line.replace("task-a", "task-zzz")).unwrap();
    let e = run_all(&m, &FakeExecutor::new(), &path, &RunOptions::default()).unwrap_err();
    assert!(matches!(e, RunnerError::BadResults(_)), "{e}");
}

#[test]
fn an_invalid_manifest_never_reaches_the_executor() {
    let mut m = common::manifest();
    m.runs_per_arm = 4;
    let path = common::scratch("runner-invalid").join("r.jsonl");
    let fake = FakeExecutor::new();
    let e = run_all(&m, &fake, &path, &RunOptions::default()).unwrap_err();
    assert!(matches!(e, RunnerError::Manifest(_)));
    assert_eq!(fake.calls(), 0);
    assert!(!path.exists());
}

#[test]
fn a_failed_run_is_recorded_and_an_unavailable_executor_stops_the_run() {
    let m = common::manifest();
    let dir = common::scratch("runner-errors");
    let path = dir.join("results.jsonl");
    let fake = FakeExecutor::new().script(
        "forgectl",
        "task-a",
        1,
        Err(ExecError::RunFailed("boom".into())),
    );
    run_all(
        &m,
        &fake,
        &path,
        &RunOptions {
            stop_after: Some(1),
        },
    )
    .unwrap();
    let recs = read_results(&path, false).unwrap();
    assert_eq!(recs[0].observation.outcome, Outcome::Failed);
    assert_eq!(recs[0].observation.note.as_deref(), Some("boom"));
    assert_eq!(recs[0].observation.tokens, None);

    let path2 = dir.join("r2.jsonl");
    let fake = FakeExecutor::new().script(
        "forgectl",
        "task-a",
        1,
        Err(ExecError::Unavailable("down".into())),
    );
    let e = run_all(&m, &fake, &path2, &RunOptions::default()).unwrap_err();
    assert!(matches!(e, RunnerError::Executor(_)));
    assert!(read_results(&path2, false).unwrap().is_empty());
}

#[test]
fn scripted_runs_win_over_generated_ones() {
    let mut o = RunObservation::unmeasured(Outcome::Merged);
    o.tokens = Some(42);
    let m = common::manifest();
    let path = common::scratch("runner-script").join("r.jsonl");
    let fake = FakeExecutor::new().script("baseline", "task-b", 3, Ok(o));
    run_all(&m, &fake, &path, &RunOptions::default()).unwrap();
    let recs = read_results(&path, false).unwrap();
    let r = recs
        .iter()
        .find(|r| r.arm == "baseline" && r.task == "task-b" && r.run == 3)
        .unwrap();
    assert_eq!(r.observation.tokens, Some(42));
}

// --- the external fixture arm ---

fn config(dir: &std::path::Path, opt_in: bool, fixture: &std::path::Path) -> ExternalFixtureConfig {
    ExternalFixtureConfig {
        opt_in,
        fixture_path: fixture.to_path_buf(),
        working_repository: dir.join("working-repo"),
    }
}

fn layout(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = common::scratch(name);
    std::fs::create_dir_all(dir.join("working-repo/sub")).unwrap();
    std::fs::create_dir_all(dir.join("fixture")).unwrap();
    let fixture = dir.join("fixture");
    (dir, fixture)
}

#[test]
fn the_external_arm_refuses_without_the_opt_in_flag() {
    let (dir, fixture) = layout("ext-no-flag");
    let e = ExternalFixtureExecutor::new(&config(&dir, false, &fixture)).err();
    assert_eq!(e, Some(Refusal::NoOptIn));
}

#[test]
fn the_external_arm_refuses_the_working_repository_and_its_neighbours() {
    let (dir, _) = layout("ext-repo");
    for bad in [
        dir.join("working-repo"),
        dir.join("working-repo/sub"),
        dir.clone(),
    ] {
        let e = ExternalFixtureExecutor::new(&config(&dir, true, &bad)).err();
        assert!(
            matches!(e, Some(Refusal::WorkingRepository { .. })),
            "{bad:?} gave {e:?}"
        );
    }
    let e = ExternalFixtureExecutor::new(&config(&dir, true, &dir.join("missing"))).err();
    assert!(matches!(e, Some(Refusal::FixtureUnreadable { .. })));
}

#[test]
fn the_external_arm_builds_only_with_the_flag_and_a_clear_fixture_and_is_still_a_skeleton() {
    let (dir, fixture) = layout("ext-ok");
    let ext = ExternalFixtureExecutor::new(&config(&dir, true, &fixture)).unwrap();
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: Some(ext),
        coding: None,
    };
    let mut m = common::manifest();
    m.arms[1].kind = forge_eval::ArmKind::ExternalFixture;
    let path = dir.join("r.jsonl");
    let e = run_all(&m, &router, &path, &RunOptions::default()).unwrap_err();
    assert!(
        matches!(e, RunnerError::Executor(ExecError::Unavailable(_))),
        "{e}"
    );
}

#[test]
fn a_router_without_the_external_executor_refuses_external_arms() {
    let mut m = common::manifest();
    m.arms[0].kind = forge_eval::ArmKind::ExternalFixture;
    let path = common::scratch("ext-router").join("r.jsonl");
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: None,
        coding: None,
    };
    let e = run_all(&m, &router, &path, &RunOptions::default()).unwrap_err();
    assert!(e.to_string().contains("opt-in"), "{e}");
}
