use super::*;
use crate::{parse_flow_yaml, JobState};
use forge_flow_model::job_sched::{Admission, JobReport, JobScheduler, WorkflowResult};

/// Test-local driver: runs a scheduler to completion one job at a time in
/// ready order, returning the order jobs ran and the result.
fn drive_in_ready_order(
    scheduler: &mut JobScheduler,
    runner: &mut dyn FnMut(&Admission) -> JobReport,
) -> Result<(Vec<String>, WorkflowResult), String> {
    let mut order = Vec::new();
    while let Some(next) = scheduler.ready().into_iter().next() {
        let admission = scheduler.admit(&next).expect("ready jobs admit");
        let report = runner(&admission);
        scheduler
            .report(&next, admission.attempt, report)
            .expect("the attempt just admitted is in flight");
        order.push(next);
    }
    let result = scheduler.result().ok_or_else(|| {
        "jobs are still in flight or unreachable: requeue or report them first".to_string()
    })?;
    Ok((order, result))
}

const DIAMOND: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  build:
    outputs: [bin]
    steps:
      - id: compile
        run: ["cargo build", "cargo test --no-run"]
  left:
    needs: build
    inputs:
      - {name: bin, from: build}
    outputs: [l]
    steps:
      - id: a
        run: echo left
  right:
    needs: [build]
    inputs:
      - {name: bin, from: build}
    outputs: [r]
    steps:
      - id: a
        run: echo right
  join:
    needs: [left, right]
    inputs:
      - {name: l, from: left}
      - {name: r, from: right}
    steps:
      - id: a
        run: echo join
  clean:
    needs: [join]
    if: always()
    steps:
      - id: a
        run: echo clean
"#;

fn d(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

fn outputs_for(a: &Admission) -> JobReport {
    match a.job.as_str() {
        "build" => JobReport::success(&[("bin", &d('1'))]),
        "left" => JobReport::success(&[("l", &d('2'))]),
        "right" => JobReport::success(&[("r", &d('3'))]),
        _ => JobReport::success(&[]),
    }
}

#[test]
fn parses_a_diamond_and_runs_it_in_order() {
    let g = parse_job_workflow(DIAMOND, "ci.yml").unwrap();
    assert_eq!(g.jobs.len(), 5);
    assert_eq!(
        g.job("build").unwrap().steps[0].run.len(),
        2,
        "a job is a sequential step list"
    );
    let mut s = JobScheduler::new(g);
    let mut seen_inputs = Vec::new();
    let (order, result) = drive_in_ready_order(&mut s, &mut |a: &Admission| {
        seen_inputs.push((a.job.clone(), a.inputs.len()));
        outputs_for(a)
    })
    .unwrap();
    assert_eq!(order, ["build", "left", "right", "join", "clean"]);
    assert_eq!(result, WorkflowResult::Success);
    assert!(seen_inputs.contains(&("join".to_string(), 2)));
}

#[test]
fn a_failing_job_blocks_dependents_and_cleanup_stays_red() {
    let mut s = JobScheduler::new(parse_job_workflow(DIAMOND, "ci.yml").unwrap());
    let (order, result) = drive_in_ready_order(&mut s, &mut |a: &Admission| {
        if a.job == "left" {
            JobReport::failure()
        } else {
            outputs_for(a)
        }
    })
    .unwrap();
    // Cleanup waits only for its own needs, so it may run before the
    // unrelated `right`; join is blocked and never runs.
    assert!(!order.contains(&"join".to_string()));
    assert!(order.contains(&"clean".to_string()) && order.contains(&"right".to_string()));
    assert_eq!(result, WorkflowResult::Failure);
    assert!(matches!(
        s.job_state("join"),
        Some(JobState::Blocked { .. })
    ));
}

#[test]
fn the_gate_is_explicit() {
    assert!(is_job_workflow(DIAMOND));
    assert!(!is_job_workflow(
        &DIAMOND.replace("format_version: 1\n", "")
    ));
    assert!(!is_job_workflow(
        &DIAMOND.replace("mode: scheduled", "mode: routed")
    ));
    assert!(!is_job_workflow(
        "name: ci\nsteps:\n  - id: a\n    run: echo\n"
    ));
    assert!(parse_job_workflow("name: ci\nsteps:\n  - id: a\n    run: echo\n", "x.yml").is_err());
}

#[test]
fn the_legacy_parser_does_not_adopt_job_files() {
    assert!(parse_flow_yaml(DIAMOND).is_err());
}

#[test]
fn legacy_sequential_flow_is_unchanged() {
    let y = "name: ci\nsteps:\n  - id: build\n    run: cargo build\n  - id: test\n    run: cargo test\n";
    let f = parse_flow_yaml(y).unwrap();
    assert!(!is_job_workflow(y));
    assert!(!f.is_scheduled(), "no needs: appears from nowhere");
    assert_eq!(
        f.steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["build", "test"]
    );
    assert!(f.steps.iter().all(|s| s.needs.is_empty()));
    assert!(f.format_version.is_none() && f.mode.is_none());
}

#[test]
fn a_versioned_scheduled_step_flow_is_not_a_job_workflow() {
    let y = "format_version: 1\nmode: scheduled\nname: ci\nsteps:\n  - id: a\n    run: echo a\n  - id: b\n    run: echo b\n    needs: a\n";
    assert!(!is_job_workflow(y));
    let f = parse_flow_yaml(y).unwrap();
    assert_eq!(f.steps.len(), 2);
}

#[test]
fn matrix_cap_is_an_error_naming_the_cap() {
    let axis = |n: &str| {
        format!(
            "        {n}: [{}]\n",
            (0..17).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
        )
    };
    let y = format!(
        "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  t:\n    strategy:\n      matrix:\n{}{}    steps:\n      - id: a\n        run: echo\n",
        axis("a"),
        axis("b")
    );
    let e = parse_job_workflow(&y, "ci.yml").unwrap_err();
    assert!(e.contains("256"), "{e}");
}

#[test]
fn matrix_job_expands_with_stable_ids_and_substitution() {
    let y = "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  t:\n    strategy:\n      matrix:\n        os: [linux, mac]\n    steps:\n      - id: a\n        run: echo ${{ matrix.os }}\n  done:\n    needs: t\n    steps:\n      - id: a\n        run: echo ok\n";
    let g = parse_job_workflow(y, "ci.yml").unwrap();
    let ids: Vec<_> = g.jobs.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["done", "t[os=linux]", "t[os=mac]"]);
    assert_eq!(g.job("done").unwrap().needs, ["t[os=linux]", "t[os=mac]"]);
}

#[test]
fn refuses_unsupported_job_syntax() {
    let base = |extra: &str| {
        format!("format_version: 1\nmode: scheduled\nname: ci\njobs:\n  a:\n{extra}    steps:\n      - id: s\n        run: echo\n")
    };
    assert!(parse_job_workflow(&base("    if: success()\n"), "p")
        .unwrap_err()
        .contains("always()"));
    assert!(parse_job_workflow(&base("    bogus: 1\n"), "p").is_err());
    let step_needs = "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  a:\n    steps:\n      - id: s\n        run: echo\n        needs: x\n";
    assert!(parse_job_workflow(step_needs, "p")
        .unwrap_err()
        .contains("belong on the job"));
}

#[test]
fn restart_with_saved_state_between_admission_and_response() {
    let g = || parse_job_workflow(DIAMOND, "ci.yml").unwrap();
    let mut s = JobScheduler::new(g());
    let a = s.admit("build").unwrap();
    s.report("build", a.attempt, outputs_for(&a)).unwrap();
    let _lost = s.admit("left").unwrap();
    let saved = serde_json::to_string(s.state()).unwrap();
    let mut s = JobScheduler::restore(g(), serde_json::from_str(&saved).unwrap()).unwrap();
    assert!(
        drive_in_ready_order(&mut s, &mut outputs_for_runner).is_err(),
        "in-flight jobs are not silently skipped"
    );
    s.requeue("left").unwrap();
    let (_, r) = drive_in_ready_order(&mut s, &mut outputs_for_runner).unwrap();
    assert_eq!(r, WorkflowResult::Success);
}

fn outputs_for_runner(a: &Admission) -> JobReport {
    outputs_for(a)
}
