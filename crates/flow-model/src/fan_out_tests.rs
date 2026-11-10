use crate::event_log::{record, LogRecord};
use crate::fan_out::*;
use crate::job_sched::{JobScheduler, JobState};
use crate::jobs::{ArtifactInput, JobGraph, JobSpec, JobWorkflow};
use crate::reduce::{AttemptKey, Event, ExecState, Verdict};
use crate::spend::Spend;
use crate::types::{FlowExpect, FlowStep};
use std::collections::BTreeMap;

const ID: &str = "sha1:wf1";

fn step(id: &str) -> FlowStep {
    FlowStep {
        id: id.to_string(),
        run: vec![format!("echo {id}")],
        expect: FlowExpect::Json,
        ..FlowStep::default()
    }
}

fn graph() -> JobGraph {
    let mut a = JobSpec::new("a", vec![step("a1"), step("a2")]);
    a.outputs = vec!["out".into()];
    let mut b = JobSpec::new("b", vec![step("b1")]);
    b.needs = vec!["a".into()];
    b.inputs = vec![ArtifactInput {
        name: "out".into(),
        from: "a".into(),
    }];
    JobWorkflow {
        name: "ci".into(),
        jobs: vec![a, b],
    }
    .expand()
    .unwrap()
}

fn digest() -> String {
    format!("sha256:{}", "a".repeat(64))
}

/// Append one attempt's section the way the driver would: a `Started`, then a
/// reply for each of `replies` in flow order.
fn section(
    log: &mut Vec<LogRecord>,
    flow: &crate::types::Flow,
    exec_id: &str,
    replies: &[(Verdict, String)],
) {
    let mut state = ExecState::new();
    let from = log.len();
    let mut section = Vec::new();
    state = record(
        flow,
        state,
        &mut section,
        Event::Started {
            exec_id: exec_id.to_string(),
            budget: None,
            strategies: fan_out_strategies(flow),
            now: 1,
        },
    );
    for (verdict, reply) in replies {
        let Some(key) = state.in_flight.first().cloned() else {
            break;
        };
        state = record(
            flow,
            state,
            &mut section,
            Event::StepFinished {
                key,
                verdict: *verdict,
                reply: reply.clone(),
                spend: Spend::default(),
                node: None,
                now: 2,
            },
        );
    }
    for (at, mut r) in section.into_iter().enumerate() {
        r.seq = (from + at) as u64;
        log.push(r);
    }
}

fn ok() -> (Verdict, String) {
    (Verdict::Finished, String::new())
}

fn flow_of(
    sched: &mut JobScheduler,
    job: &str,
) -> (crate::job_sched::Admission, crate::types::Flow) {
    let adm = sched.admit(job).unwrap();
    let outputs = sched.graph().job(job).unwrap().outputs.clone();
    let flow = job_flow(&adm, &outputs);
    (adm, flow)
}

#[test]
fn a_job_flow_is_enter_then_the_steps_then_collect_when_there_are_outputs() {
    let mut sched = JobScheduler::new(graph());
    let (_, a) = flow_of(&mut sched, "a");
    let ids: Vec<&str> = a.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [ENTER_STEP, "a1", "a2", COLLECT_STEP]);
    assert!(a.steps.iter().all(|s| s.expect == FlowExpect::Text));
    assert!(!a.is_scheduled(), "a job's steps are a chain, not a wave");
    let reply = (
        Verdict::Finished,
        serde_json::json!({ "out": digest() }).to_string(),
    );
    let mut log = Vec::new();
    section(
        &mut log,
        &a,
        &section_id(ID, "a", 1),
        &[ok(), ok(), ok(), reply],
    );
    let (b, _) = (graph(), ());
    let (restored, sections) = replay(b, ID, &log).unwrap();
    assert_eq!(restored.job_state("a"), Some(&JobState::Succeeded));
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].end.as_ref().unwrap().artifacts["out"], digest());

    // b has no outputs, so it has no collect step.
    let mut next = JobScheduler::new(graph());
    let _ = flow_of(&mut next, "a");
    next.report(
        "a",
        1,
        crate::job_sched::JobReport::success(&[("out", &digest())]),
    )
    .unwrap();
    let (_, b) = flow_of(&mut next, "b");
    let ids: Vec<&str> = b.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [ENTER_STEP, "b1"]);
}

#[test]
fn a_failed_step_ends_the_job_and_a_refused_step_keeps_its_text() {
    let mut sched = JobScheduler::new(graph());
    let (_, a) = flow_of(&mut sched, "a");
    let mut log = Vec::new();
    section(
        &mut log,
        &a,
        &section_id(ID, "a", 1),
        &[ok(), (Verdict::Failed, "boom".into())],
    );
    let (restored, sections) = replay(graph(), ID, &log).unwrap();
    assert!(matches!(
        restored.job_state("a"),
        Some(JobState::Failed { .. })
    ));
    assert_eq!(
        sections[0].end.as_ref().unwrap().note.as_deref(),
        Some("boom")
    );
    assert_eq!(
        restored.job_state("b"),
        Some(&JobState::Blocked { by: "a".into() })
    );

    let mut log = Vec::new();
    section(
        &mut log,
        &a,
        &section_id(ID, "a", 1),
        &[ok(), (Verdict::Refused, "declined".into())],
    );
    let (_, sections) = replay(graph(), ID, &log).unwrap();
    assert_eq!(
        sections[0].end.as_ref().unwrap().note.as_deref(),
        Some("declined")
    );
}

#[test]
fn an_attempt_with_no_conclusion_is_requeued_and_the_next_one_is_attempt_two() {
    let mut sched = JobScheduler::new(graph());
    let (_, a) = flow_of(&mut sched, "a");
    let mut log = Vec::new();
    section(&mut log, &a, &section_id(ID, "a", 1), &[ok(), ok()]);
    let (mut restored, sections) = replay(graph(), ID, &log).unwrap();
    assert!(sections[0].end.is_none());
    assert_eq!(restored.job_state("a"), Some(&JobState::Pending));
    assert_eq!(restored.admit("a").unwrap().attempt, 2);
}

#[test]
fn a_log_of_another_run_is_refused() {
    let mut sched = JobScheduler::new(graph());
    let (_, a) = flow_of(&mut sched, "a");
    let mut log = Vec::new();
    section(&mut log, &a, &section_id("other:run", "a", 1), &[ok()]);
    let err = replay(graph(), ID, &log).err().unwrap();
    assert!(err.contains("another run"), "{err}");
}

#[test]
fn a_section_that_does_not_follow_the_graph_is_refused() {
    // b is not ready before a succeeded, so a log that starts with b is foreign.
    let mut sched = JobScheduler::new(graph());
    let _ = flow_of(&mut sched, "a");
    sched
        .report(
            "a",
            1,
            crate::job_sched::JobReport::success(&[("out", &digest())]),
        )
        .unwrap();
    let (_, b_flow) = flow_of(&mut sched, "b");
    let mut log = Vec::new();
    section(&mut log, &b_flow, &section_id(ID, "b", 1), &[ok()]);
    let err = replay(graph(), ID, &log).err().unwrap();
    assert!(err.contains("does not follow"), "{err}");
}

#[test]
fn a_section_id_round_trips_and_names_its_run() {
    let id = section_id(ID, "build[os=linux]", 3);
    assert_eq!(
        parse_section_id(ID, &id),
        Some(("build[os=linux]".to_string(), 3))
    );
    assert_eq!(parse_section_id("other", &id), None);
    assert!(is_synthetic(ENTER_STEP) && is_synthetic(COLLECT_STEP) && !is_synthetic("a1"));
}

#[test]
fn a_chain_without_fail_fast_goes_on_after_a_failure() {
    let steps = vec![step("x"), step("y")];
    let flow = command_flow("c", &steps, false);
    assert!(flow.steps.iter().all(|s| s.branches.is_empty()));
    let mut state = ExecState::new();
    let mut log = Vec::new();
    state = record(
        &flow,
        state,
        &mut log,
        Event::Started {
            exec_id: "c".into(),
            budget: None,
            strategies: BTreeMap::new(),
            now: 1,
        },
    );
    let key = state.in_flight[0].clone();
    assert_eq!(
        key,
        AttemptKey {
            exec_id: "c".into(),
            step_id: "x".into(),
            attempt: 1
        }
    );
    state = record(
        &flow,
        state,
        &mut log,
        Event::StepFinished {
            key,
            verdict: Verdict::Failed,
            reply: "no".into(),
            spend: Spend::default(),
            node: None,
            now: 2,
        },
    );
    assert_eq!(state.in_flight[0].step_id, "y", "the next step still runs");
}
