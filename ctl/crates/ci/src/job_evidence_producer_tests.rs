//! Tests for `dag-evidence-policy` end to end: a real scheduler run, real
//! receipt signing through the flowd key, the evidence written into the plan
//! store's result file, and the merge gate's verdict on what was read back.

use super::*;
use forge_core::executor_trust::{
    job_evidence_refusals, merge_blockers_at, set_bindings, trust_executor, JOB_EVIDENCE_REFUSED,
};
use forge_core::plan::results::{
    read_step_result, write_step_result, ResultKey, StepResultFile, RESULT_FORMAT_VERSION,
};
use forge_core::StepConclusion;
use forge_flow::parse_job_workflow;
use forge_flowd_protocol::TrustedExecutor;
use std::path::PathBuf;

const SHA: &str = "c0ffee0000000000000000000000000000000001";
const NOW: u64 = 1_000;
const STEP: &str = "ci";
const WF: &str = "wfhash";

const TWO_JOBS: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  build:
    outputs: [bin]
    steps:
      - id: compile
        run: echo build
  test:
    needs: build
    inputs:
      - {name: bin, from: build}
    steps:
      - id: unit
        run: echo test
"#;

fn digest() -> String {
    format!("sha256:{}", "1".repeat(64))
}

fn store(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "forge-ci-jep-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("proj.plan");
    forge_core::plan::bootstrap(&store).unwrap();
    (root, store)
}

fn trust(store: &Path, key: &ReceiptKey) {
    trust_executor(
        store,
        "proj",
        TrustedExecutor {
            key_id: key.key_id().to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: Vec::new(),
        },
        &forge_core::node::Signer::default(),
    )
    .unwrap();
}

/// The state a finished run leaves, with `fail` as a job that fails. The run
/// itself is covered by `fan_out_host`'s tests. Here the producer is given the
/// state those runs end in: build, then test, with test blocked or run.
fn run(fail: Option<&str>) -> (JobGraph, JobRunState) {
    let graph = parse_job_workflow(TWO_JOBS, "ci.yml").unwrap();
    let mut state = JobRunState::default();
    let d = digest();
    let build_ok = fail != Some("build");
    state.attempts.insert("build".to_string(), 1);
    if build_ok {
        state.states.insert("build".to_string(), JobState::Succeeded);
        state.artifacts.insert(
            "build".to_string(),
            [("bin".to_string(), d)].into_iter().collect(),
        );
        state.attempts.insert("test".to_string(), 1);
        state.states.insert(
            "test".to_string(),
            if fail == Some("test") {
                JobState::Failed {
                    reason: "job failed".into(),
                }
            } else {
                JobState::Succeeded
            },
        );
    } else {
        state.states.insert(
            "build".to_string(),
            JobState::Failed {
                reason: "job failed".into(),
            },
        );
        state.states.insert(
            "test".to_string(),
            JobState::Blocked {
                by: "build".into(),
            },
        );
    }
    (graph, state)
}

fn finished(execution_id: &str) -> FinishedRun<'_> {
    FinishedRun {
        sha: SHA,
        workflow_hash: WF,
        execution_id,
        started_at: 900,
        finished_at: 950,
    }
}

fn key_for(store_cfg_hash: &str) -> ResultKey {
    ResultKey {
        sha: SHA.to_string(),
        workflow: "ci".to_string(),
        workflow_hash: store_cfg_hash.to_string(),
        image: String::new(),
    }
}

fn record(store: &Path, ev: Option<forge_flowd_protocol::job_evidence::JobEvidence>) {
    write_step_result(
        store,
        &StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: SHA.to_string(),
            workflow: "ci".to_string(),
            workflow_hash: WF.to_string(),
            image: String::new(),
            step: STEP.to_string(),
            conclusion: StepConclusion::Success,
            tests_collected: 0,
            tests_executed: 0,
            tests_skipped: 0,
            recorded_at: 1,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: ev,
            sandbox: None,
            prefetch: None,
            package_selection: None,
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        },
    )
    .unwrap();
}

fn blockers(store: &Path) -> Vec<&'static str> {
    merge_blockers_at(store, &key_for(WF), &[STEP.to_string()], NOW)
}

#[test]
fn a_real_run_produces_evidence_the_gate_accepts() {
    let (root, store) = store("ok");
    let key = ReceiptKey::generate("rk-jep", "node").unwrap();
    trust(&store, &key);
    let (graph, state) = run(None);
    let ev = job_evidence_for_run(&store, Some(&key), &finished("run-1"), &graph, &state).unwrap();
    // Producer digests were recorded for the one selected attempt.
    let build = ev.jobs.iter().find(|e| e.job == "build").unwrap();
    assert_eq!(build.selected_attempt, Some(1));
    assert_eq!(build.attempts[0].producer_digests["bin"], digest());
    record(&store, Some(ev.clone()));
    // Round-trips through the result file, and the gate accepts it.
    let back = read_step_result(&store, &key_for(WF), STEP).unwrap();
    assert_eq!(back.job_evidence, Some(ev));
    assert_eq!(blockers(&store), Vec::<&str>::new());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_policy_no_key_or_a_pinned_manifest_owes_no_evidence() {
    let (root, store) = store("none");
    let key = ReceiptKey::generate("rk-jep", "node").unwrap();
    let (graph, state) = run(None);
    let make = |k: Option<&ReceiptKey>| {
        job_evidence_for_run(&store, k, &finished("run-1"), &graph, &state)
    };
    assert!(make(Some(&key)).is_none(), "no policy");
    trust(&store, &key);
    assert!(make(None).is_none(), "no key");
    let pinned = format!("sha256:{}", "2".repeat(64));
    set_bindings(&store, "", &pinned, 0, &forge_core::node::Signer::default()).unwrap();
    assert!(make(Some(&key)).is_none(), "pinned manifest fails closed");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_required_job_and_its_skipped_dependent_fail_the_gate() {
    let (root, store) = store("fail");
    let key = ReceiptKey::generate("rk-jep", "node").unwrap();
    trust(&store, &key);
    let (graph, state) = run(Some("build"));
    let ev = job_evidence_for_run(&store, Some(&key), &finished("run-1"), &graph, &state).unwrap();
    // `test` never ran: it is recorded as skipped, not as success.
    let t = ev.jobs.iter().find(|e| e.job == "test").unwrap();
    assert_eq!(t.outcome, JobOutcome::Skipped);
    record(&store, Some(ev));
    assert_eq!(blockers(&store), vec![JOB_EVIDENCE_REFUSED]);
    let why = job_evidence_refusals(&store, &key_for(WF), &[STEP.to_string()], NOW);
    assert!(why[0].contains(JOB_EVIDENCE_SCHEMA) && why[0].contains("job 'build'"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn receipts_from_two_executions_cannot_be_mixed() {
    let (root, store) = store("mixed");
    let key = ReceiptKey::generate("rk-jep", "node").unwrap();
    trust(&store, &key);
    let (graph, state) = run(None);
    let a = job_evidence_for_run(&store, Some(&key), &finished("run-A"), &graph, &state).unwrap();
    let b = job_evidence_for_run(&store, Some(&key), &finished("run-B"), &graph, &state).unwrap();
    record(&store, Some(a.clone()));
    assert!(blockers(&store).is_empty());
    // Run B's evidence with run A's genuine receipt for `test`.
    let mut mixed = b.clone();
    let from_a = a.jobs.iter().find(|e| e.job == "test").unwrap().clone();
    let slot = mixed.jobs.iter_mut().find(|e| e.job == "test").unwrap();
    *slot = from_a;
    record(&store, Some(mixed));
    assert_eq!(blockers(&store), vec![JOB_EVIDENCE_REFUSED]);
    let why = job_evidence_refusals(&store, &key_for(WF), &[STEP.to_string()], NOW);
    assert!(why[0].contains("job 'test'"), "{}", why[0]);
    // Job substitution: `build`'s receipt moved to `test` in the same run.
    let mut swapped = b;
    let build = swapped.jobs[0].clone();
    swapped.jobs[1].attempts = build.attempts;
    record(&store, Some(swapped));
    assert_eq!(blockers(&store), vec![JOB_EVIDENCE_REFUSED]);
    let _ = std::fs::remove_dir_all(&root);
}
