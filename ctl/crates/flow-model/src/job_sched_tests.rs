use crate::job_sched::*;
use crate::jobs::*;
use crate::jobs_tests::job;

fn d(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

/// build -> (left, right) -> join, with artifacts down both sides.
fn diamond() -> JobGraph {
    let mut build = job("build", &[]);
    build.outputs = vec!["bin".into()];
    let mut left = job("left", &["build"]);
    left.inputs = vec![ArtifactInput {
        name: "bin".into(),
        from: "build".into(),
    }];
    left.outputs = vec!["l".into()];
    let mut right = job("right", &["build"]);
    right.inputs = vec![ArtifactInput {
        name: "bin".into(),
        from: "build".into(),
    }];
    right.outputs = vec!["r".into()];
    let mut join = job("join", &["left", "right"]);
    join.inputs = vec![
        ArtifactInput {
            name: "l".into(),
            from: "left".into(),
        },
        ArtifactInput {
            name: "r".into(),
            from: "right".into(),
        },
    ];
    JobWorkflow {
        name: "ci".into(),
        jobs: vec![build, left, right, join],
    }
    .expand()
    .unwrap()
}

fn run(s: &mut JobScheduler, id: &str, r: JobReport) {
    let a = s.admit(id).unwrap();
    s.report(id, a.attempt, r).unwrap();
}

#[test]
fn diamond_runs_in_dependency_order_and_carries_digests() {
    let mut s = JobScheduler::new(diamond());
    assert_eq!(s.ready(), ["build"]);
    run(&mut s, "build", JobReport::success(&[("bin", &d('1'))]));
    assert_eq!(
        s.ready(),
        ["left", "right"],
        "independent jobs are ready together"
    );
    let a = s.admit("left").unwrap();
    assert_eq!(a.inputs.len(), 1);
    assert_eq!(a.inputs[0].digest, d('1'));
    assert_eq!(a.steps.len(), 1);
    s.report("left", a.attempt, JobReport::success(&[("l", &d('2'))]))
        .unwrap();
    assert_eq!(s.ready(), ["right"]);
    assert!(
        s.admit("join").is_err(),
        "join is not ready until both sides finish"
    );
    run(&mut s, "right", JobReport::success(&[("r", &d('3'))]));
    assert_eq!(s.ready(), ["join"]);
    let j = s.admit("join").unwrap();
    assert_eq!(
        j.inputs
            .iter()
            .map(|b| b.digest.clone())
            .collect::<Vec<_>>(),
        [d('2'), d('3')]
    );
    s.report("join", j.attempt, JobReport::success(&[]))
        .unwrap();
    assert_eq!(s.result(), Some(WorkflowResult::Success));
}

#[test]
fn an_admission_has_one_workspace_one_reservation_and_no_node() {
    let mut s = JobScheduler::new(diamond());
    let a = s.admit("build").unwrap();
    assert_eq!(a.workspace, "ci/build#1");
    assert_eq!(a.reservation, a.workspace);
    assert_eq!(a.attempt_id, "build#1");
    assert!(s.report("build", 7, JobReport::failure()).is_err());
}

#[test]
fn consumer_verifies_the_digest_on_consume() {
    let mut s = JobScheduler::new(diamond());
    run(&mut s, "build", JobReport::success(&[("bin", &d('1'))]));
    assert!(s.verify_consumed("left", "bin", &d('1')).is_ok());
    let e = s.verify_consumed("left", "bin", &d('9')).unwrap_err();
    assert!(e.contains("digest"), "{e}");
    assert!(s.verify_consumed("left", "nope", &d('1')).is_err());
}

#[test]
fn undeclared_missing_or_malformed_artifacts_fail_the_job() {
    for bad in [
        JobReport::success(&[]),
        JobReport::success(&[("bin", &d('1')), ("extra", &d('2'))]),
        JobReport::success(&[("bin", "md5:abc")]),
    ] {
        let mut s = JobScheduler::new(diamond());
        let a = s.admit("build").unwrap();
        let st = s.report("build", a.attempt, bad).unwrap();
        assert!(matches!(st, JobState::Failed { .. }), "{st:?}");
        assert!(matches!(
            s.job_state("left"),
            Some(JobState::Blocked { .. })
        ));
    }
}

#[test]
fn a_failed_job_blocks_all_dependents_transitively() {
    let mut s = JobScheduler::new(diamond());
    run(&mut s, "build", JobReport::failure());
    assert!(s.ready().is_empty());
    for id in ["left", "right", "join"] {
        assert!(
            matches!(s.job_state(id), Some(JobState::Blocked { .. })),
            "{id}"
        );
    }
    assert!(s.admit("left").is_err());
    assert_eq!(s.result(), Some(WorkflowResult::Failure));
}

#[test]
fn a_cancelled_required_job_blocks_dependents() {
    let mut s = JobScheduler::new(diamond());
    run(&mut s, "build", JobReport::cancelled());
    assert!(s.ready().is_empty());
    assert_eq!(s.result(), Some(WorkflowResult::Cancelled));
}

fn with_cleanup() -> JobGraph {
    let mut test = job("test", &[]);
    test.outputs = vec![];
    let mut clean = job("clean", &["test"]);
    clean.cleanup = true;
    JobWorkflow {
        name: "ci".into(),
        jobs: vec![test, clean],
    }
    .expand()
    .unwrap()
}

#[test]
fn cleanup_runs_after_failure_and_cannot_turn_the_result_green() {
    let mut s = JobScheduler::new(with_cleanup());
    run(&mut s, "test", JobReport::failure());
    assert_eq!(s.ready(), ["clean"], "cleanup still runs");
    assert_eq!(s.result(), None);
    run(&mut s, "clean", JobReport::success(&[]));
    assert_eq!(
        s.result(),
        Some(WorkflowResult::Failure),
        "green cleanup, red workflow"
    );
}

#[test]
fn cleanup_runs_after_cancel_and_a_failed_cleanup_is_red() {
    let mut s = JobScheduler::new(with_cleanup());
    s.cancel_pending();
    assert_eq!(s.ready(), ["clean"]);
    run(&mut s, "clean", JobReport::success(&[]));
    assert_eq!(s.result(), Some(WorkflowResult::Cancelled));

    let mut s = JobScheduler::new(with_cleanup());
    run(&mut s, "test", JobReport::success(&[]));
    run(&mut s, "clean", JobReport::failure());
    assert_eq!(s.result(), Some(WorkflowResult::Failure));
}

#[test]
fn cleanup_waits_for_in_flight_needs() {
    let mut s = JobScheduler::new(with_cleanup());
    s.admit("test").unwrap();
    assert!(s.ready().is_empty());
}

#[test]
fn optional_failure_does_not_block_or_fail_the_workflow() {
    let mut lint = job("lint", &[]);
    lint.required = false;
    let after = job("after", &["lint"]);
    let mut s = JobScheduler::new(
        JobWorkflow {
            name: "ci".into(),
            jobs: vec![lint, after],
        }
        .expand()
        .unwrap(),
    );
    run(&mut s, "lint", JobReport::failure());
    assert_eq!(s.ready(), ["after"]);
    run(&mut s, "after", JobReport::success(&[]));
    assert_eq!(s.result(), Some(WorkflowResult::Success));
}

#[test]
fn consuming_an_artifact_from_a_failed_optional_job_blocks() {
    let mut p = job("p", &[]);
    p.required = false;
    p.outputs = vec!["x".into()];
    let mut c = job("c", &["p"]);
    c.inputs = vec![ArtifactInput {
        name: "x".into(),
        from: "p".into(),
    }];
    let mut s = JobScheduler::new(
        JobWorkflow {
            name: "ci".into(),
            jobs: vec![p, c],
        }
        .expand()
        .unwrap(),
    );
    run(&mut s, "p", JobReport::failure());
    assert!(matches!(s.job_state("c"), Some(JobState::Blocked { .. })));
}

#[test]
fn restart_between_admission_and_response() {
    let mut s = JobScheduler::new(diamond());
    run(&mut s, "build", JobReport::success(&[("bin", &d('1'))]));
    let a = s.admit("left").unwrap();
    // The process dies here. Only plain state survives.
    let saved = serde_json::to_string(s.state()).unwrap();
    let restored: JobRunState = serde_json::from_str(&saved).unwrap();
    let mut s = JobScheduler::restore(diamond(), restored).unwrap();
    assert_eq!(s.in_flight(), [("left".to_string(), 1)]);
    assert!(
        !s.ready().contains(&"left".to_string()),
        "never double-admitted"
    );
    assert!(s.admit("left").is_err());
    s.requeue("left").unwrap();
    let again = s.admit("left").unwrap();
    assert_eq!(again.attempt, 2);
    assert_ne!(again.attempt_id, a.attempt_id);
    assert_eq!(
        again.inputs[0].digest,
        d('1'),
        "digests survive the restart"
    );
    let e = s
        .report("left", 1, JobReport::success(&[("l", &d('2'))]))
        .unwrap_err();
    assert!(e.contains("stale"), "{e}");
    s.report("left", 2, JobReport::success(&[("l", &d('2'))]))
        .unwrap();
    assert_eq!(s.job_state("left"), Some(&JobState::Succeeded));
}

#[test]
fn restore_rejects_state_for_a_different_graph() {
    let s = JobScheduler::new(diamond());
    let mut st = s.state().clone();
    st.states.remove("join");
    assert!(JobScheduler::restore(diamond(), st).is_err());
}

#[test]
fn a_report_is_accepted_once() {
    let mut s = JobScheduler::new(with_cleanup());
    let a = s.admit("test").unwrap();
    s.report("test", a.attempt, JobReport::success(&[]))
        .unwrap();
    assert!(s.report("test", a.attempt, JobReport::failure()).is_err());
    assert_eq!(s.job_state("test"), Some(&JobState::Succeeded));
}

#[test]
fn matrix_variants_are_independent_jobs_and_dependents_wait_for_all() {
    let mut b = job("build", &[]);
    b.matrix = [("os".to_string(), vec!["l".to_string(), "m".to_string()])].into();
    let pack = job("pack", &["build"]);
    let mut s = JobScheduler::new(
        JobWorkflow {
            name: "ci".into(),
            jobs: vec![b, pack],
        }
        .expand()
        .unwrap(),
    );
    assert_eq!(s.ready(), ["build[os=l]", "build[os=m]"]);
    run(&mut s, "build[os=l]", JobReport::success(&[]));
    assert!(!s.ready().contains(&"pack".to_string()));
    run(&mut s, "build[os=m]", JobReport::failure());
    assert!(matches!(
        s.job_state("pack"),
        Some(JobState::Blocked { .. })
    ));
}
