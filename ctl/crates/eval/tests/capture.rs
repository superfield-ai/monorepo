//! The capture ingest of the real-workload arms: what it accepts, and every
//! mismatch it refuses rather than scoring.
//!
//! A capture is the one record of an expensive run, so a wrong one must never
//! read as a result. Each test here writes a capture directory by hand and
//! asks the arm for one run.

mod common;

use forge_eval::capture::{Capture, CaptureSet, CAPTURE_SCHEMA_VERSION};
use forge_eval::{
    run_all, ArmExecutor, ArmKind, ExecError, ExternalFixtureConfig, ExternalFixtureExecutor,
    FakeExecutor, ForgectlArmExecutor, KindRouter, Manifest, Outcome, Refusal, RunObservation,
    RunOptions, RunnerError,
};
use std::path::{Path, PathBuf};

const HARNESS: (&str, &str) = ("claude-code", "2.0.76");

/// The fixture manifest's first arm and first task, with a scratch repository
/// path that is not the working repository.
fn capture_of(m: &Manifest, run: u32, repo: &Path) -> Capture {
    let arm = &m.arms[0];
    let task = &m.tasks[0];
    let mut o = RunObservation::unmeasured(Outcome::Merged);
    o.tokens = Some(12_345);
    o.cost_micro_usd = Some(25_390);
    o.coordination_calls = Some(3);
    o.correct = Some(true);
    Capture::new(
        &arm.id,
        &task.id,
        run,
        HARNESS,
        &arm.model,
        (&repo.display().to_string(), &task.snapshot),
        o,
    )
    .with_detail("reply", "tests=5")
}

fn write(root: &Path, capture: &Capture) -> PathBuf {
    let path = root
        .join(&capture.arm)
        .join(&capture.task)
        .join(format!("{}.json", capture.run));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, capture.to_text()).unwrap();
    path
}

/// A scratch layout: a capture root, a stand-in working repository, and a
/// captured repository beside it.
struct Layout {
    dir: PathBuf,
    captures: PathBuf,
    working_repo: PathBuf,
    captured_repo: PathBuf,
}

fn layout(name: &str) -> Layout {
    let dir = common::scratch(name);
    for sub in ["captures", "working-repo/sub", "captured-repo"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    Layout {
        captures: dir.join("captures"),
        working_repo: dir.join("working-repo"),
        captured_repo: dir.join("captured-repo"),
        dir,
    }
}

fn config(l: &Layout, opt_in: bool) -> ExternalFixtureConfig {
    ExternalFixtureConfig {
        opt_in,
        capture_root: l.captures.clone(),
        working_repository: l.working_repo.clone(),
    }
}

// --- the ingest itself ---

#[test]
fn a_recorded_run_is_read_back_with_every_measurement_it_carried() {
    let l = layout("cap-read");
    let m = common::manifest();
    let c = capture_of(&m, 1, &l.captured_repo);
    write(&l.captures, &c);

    let set = CaptureSet::open(&l.captures).unwrap();
    let read = set.read(&m.arms[0], &m.tasks[0], 1).unwrap();
    assert_eq!(read, c);
    assert_eq!(read.observation.tokens, Some(12_345));
    assert_eq!(read.observation.cost_micro_usd, Some(25_390));
    assert_eq!(read.harness, HARNESS.0);
    assert_eq!(
        read.detail.get("reply").map(String::as_str),
        Some("tests=5"),
        "the uninterpreted detail of the run comes back as it was recorded"
    );
}

#[test]
fn a_run_the_real_step_has_not_recorded_is_unavailable_by_path() {
    let l = layout("cap-missing");
    let m = common::manifest();
    let set = CaptureSet::open(&l.captures).unwrap();
    let e = set.read(&m.arms[0], &m.tasks[0], 4).unwrap_err();
    let text = e.to_string();
    assert!(matches!(e, ExecError::Unavailable(_)), "{text}");
    assert!(text.contains("has not recorded it"), "{text}");
    assert!(text.contains("4.json"), "{text}");
}

#[test]
fn a_capture_for_another_run_a_model_or_a_snapshot_is_refused_by_name() {
    let l = layout("cap-mismatch");
    let m = common::manifest();
    let set = CaptureSet::open(&l.captures).unwrap();

    let mut other_run = capture_of(&m, 1, &l.captured_repo);
    other_run.run = 2;
    let path = write(&l.captures, &capture_of(&m, 1, &l.captured_repo));
    std::fs::write(&path, other_run.to_text()).unwrap();
    let e = set
        .read(&m.arms[0], &m.tasks[0], 1)
        .unwrap_err()
        .to_string();
    assert!(e.contains("records arm"), "{e}");

    let mut other_model = capture_of(&m, 1, &l.captured_repo);
    other_model.model = "some-other-model".into();
    std::fs::write(&path, other_model.to_text()).unwrap();
    let e = set
        .read(&m.arms[0], &m.tasks[0], 1)
        .unwrap_err()
        .to_string();
    assert!(e.contains("some-other-model"), "{e}");
    assert!(e.contains("registered to"), "{e}");

    let mut other_snapshot = capture_of(&m, 1, &l.captured_repo);
    other_snapshot.snapshot = "b".repeat(40);
    std::fs::write(&path, other_snapshot.to_text()).unwrap();
    let e = set
        .read(&m.arms[0], &m.tasks[0], 1)
        .unwrap_err()
        .to_string();
    assert!(e.contains("snapshot"), "{e}");

    let mut ahead = capture_of(&m, 1, &l.captured_repo);
    ahead.schema_version = CAPTURE_SCHEMA_VERSION + 1;
    std::fs::write(&path, ahead.to_text()).unwrap();
    let e = set
        .read(&m.arms[0], &m.tasks[0], 1)
        .unwrap_err()
        .to_string();
    assert!(e.contains("unsupported schema_version"), "{e}");

    std::fs::write(&path, "not json at all\n").unwrap();
    let e = set
        .read(&m.arms[0], &m.tasks[0], 1)
        .unwrap_err()
        .to_string();
    assert!(e.contains("is not a capture"), "{e}");
}

// --- the external fixture arm ---

#[test]
fn the_external_arm_refuses_without_the_opt_in_flag() {
    let l = layout("ext-no-flag");
    assert_eq!(
        ExternalFixtureExecutor::new(&config(&l, false)).err(),
        Some(Refusal::NoOptIn)
    );
}

#[test]
fn the_external_arm_refuses_a_capture_directory_it_cannot_read() {
    let l = layout("ext-no-captures");
    let mut c = config(&l, true);
    c.capture_root = l.dir.join("missing");
    let e = ExternalFixtureExecutor::new(&c).err();
    assert!(
        matches!(e, Some(Refusal::CapturesUnreadable { .. })),
        "{e:?}"
    );
}

#[test]
fn the_external_arm_refuses_a_run_captured_inside_the_working_repository() {
    let l = layout("ext-working-repo");
    let m = common::manifest();
    let arm = &m.arms[0];
    let task = &m.tasks[0];
    let ext = ExternalFixtureExecutor::new(&config(&l, true)).unwrap();
    for inside in [l.working_repo.clone(), l.working_repo.join("sub")] {
        write(&l.captures, &capture_of(&m, 1, &inside));
        let e = ext.execute(arm, task, 1).unwrap_err().to_string();
        assert!(e.contains("overlaps the working repository"), "{e}");
    }
    // The same run, captured beside it, is read.
    write(&l.captures, &capture_of(&m, 1, &l.captured_repo));
    assert_eq!(
        ext.execute(arm, task, 1).unwrap().tokens,
        Some(12_345),
        "a captured repository clear of the working one is read"
    );
}

#[test]
fn the_external_arm_runs_a_whole_manifest_out_of_its_captures() {
    let l = layout("ext-whole-run");
    let mut m = common::manifest();
    m.arms[0].kind = ArmKind::ExternalFixture;
    for task in &m.tasks {
        for run in 1..=m.runs_per_arm {
            let mut c = capture_of(&m, run, &l.captured_repo);
            c.task = task.id.clone();
            c.snapshot = task.snapshot.clone();
            write(&l.captures, &c);
        }
    }
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: Some(ExternalFixtureExecutor::new(&config(&l, true)).unwrap()),
        forgectl: None,
    };
    let results = l.dir.join("results.jsonl");
    let summary = run_all(&m, &router, &results, &RunOptions::default()).unwrap();
    assert_eq!(summary.executed, m.plan().len());

    // Resumable: a second call re-runs nothing.
    let again = run_all(&m, &router, &results, &RunOptions::default()).unwrap();
    assert_eq!((again.executed, again.skipped), (0, m.plan().len()));

    let recs = forge_eval::runner::read_results(&results, false).unwrap();
    let external: Vec<_> = recs.iter().filter(|r| r.arm == m.arms[0].id).collect();
    assert_eq!(external.len(), m.tasks.len() * m.runs_per_arm as usize);
    assert!(external
        .iter()
        .all(|r| r.observation.tokens == Some(12_345)));
}

#[test]
fn an_unfinished_real_run_stops_the_runner_and_records_nothing_for_it() {
    let l = layout("ext-unfinished");
    let mut m = common::manifest();
    m.arms[0].kind = ArmKind::ExternalFixture;
    // Only the first run of the first task was captured.
    write(&l.captures, &capture_of(&m, 1, &l.captured_repo));
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: Some(ExternalFixtureExecutor::new(&config(&l, true)).unwrap()),
        forgectl: None,
    };
    let results = l.dir.join("results.jsonl");
    let e = run_all(&m, &router, &results, &RunOptions::default()).unwrap_err();
    assert!(
        matches!(e, RunnerError::Executor(ExecError::Unavailable(_))),
        "{e}"
    );
    let recs = forge_eval::runner::read_results(&results, false).unwrap();
    assert_eq!(recs.len(), 1, "only the captured run landed");
}

// --- the forgectl arm ---

#[test]
fn the_forgectl_arm_reads_the_captures_of_its_workctl_runs() {
    let l = layout("forgectl-arm");
    let mut m = common::manifest();
    m.arms[0].kind = ArmKind::Forgectl;
    let c = capture_of(&m, 1, &l.captured_repo);
    write(&l.captures, &c);
    let e = ForgectlArmExecutor::open(&l.captures).unwrap();
    assert_eq!(
        e.execute(&m.arms[0], &m.tasks[0], 1).unwrap().correct,
        Some(true)
    );
    assert!(matches!(
        ForgectlArmExecutor::open(&l.dir.join("missing")).err(),
        Some(Refusal::CapturesUnreadable { .. })
    ));
}

#[test]
fn a_router_without_a_real_executor_refuses_that_kind_by_name() {
    let l = layout("router-bare");
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: None,
        forgectl: None,
    };
    for (kind, expected) in [
        (ArmKind::ExternalFixture, "opt-in"),
        (ArmKind::Forgectl, "--capture-root"),
    ] {
        let mut m = common::manifest();
        m.arms[0].kind = kind;
        let results = l.dir.join(format!("{expected}.jsonl").replace('-', "_"));
        let e = run_all(&m, &router, &results, &RunOptions::default())
            .unwrap_err()
            .to_string();
        assert!(e.contains(expected), "{kind:?} gave {e}");
    }
}
