//! The `fan-out` strategy's pure half: how a job workflow becomes flows, and
//! how an event log folds back into the scheduler's state
//! (`control-flow-design.md`, section 1 and step 13).
//!
//! A job workflow is a graph of jobs ([`crate::jobs::JobGraph`]). The scheduler
//! ([`crate::job_sched::JobScheduler`]) owns the graph rules: what is ready,
//! what blocks, and what the result is. Each admitted job attempt is one
//! execution of a small routed flow built here by [`job_flow`]: an entry step,
//! the job's own steps in order, and a collect step when the job declares
//! outputs. The driver performs every one of those steps as a `run` command and
//! records it as an event.
//!
//! One run is one log. The log is a list of sections. A section starts at an
//! `Event::Started` whose execution id names the job attempt
//! ([`section_id`]), and it holds that attempt's events and commands. A section
//! with no conclusion is a job attempt that was in flight when the run stopped.
//! [`replay`] folds each section through [`crate::reduce::reduce`] and feeds the
//! scheduler what each concluded, so the scheduler's state is always a fold of
//! the log and never a second record. A rerun of an in-flight job is the next
//! section, under the next attempt number (open question 4 of the design: CI
//! keeps its requeue rule).
//!
//! Pure: no process, no clock, no file.

use crate::event_log::{fold, Entry, LogRecord};
use crate::job_sched::{Admission, JobConclusion, JobReport, JobScheduler};
use crate::jobs::JobGraph;
use crate::reduce::{Event, ExecState};
use crate::strategy::Strategy;
use crate::types::{Flow, FlowBranch, FlowExpect, FlowStep, StepConclusion};
use std::collections::BTreeMap;

/// The first step of a job attempt: slot, workspace and verified inputs.
pub const ENTER_STEP: &str = "__enter";
/// The last step of a job that declares outputs: store them and name their
/// digests.
pub const COLLECT_STEP: &str = "__collect";
/// The variable the collect step's reply is kept in, whole.
pub const ARTIFACTS_VAR: &str = "__artifacts";
/// Where a chain ends. No step has this id.
const END: &str = "__end";

/// Whether `id` names a step the host adds, not one the workflow wrote.
pub fn is_synthetic(id: &str) -> bool {
    id == ENTER_STEP || id == COLLECT_STEP
}

/// Chain `steps` into a routed flow: each step leads to the next. With
/// `fail_fast` a step that fails ends the flow, and without it the next step
/// still runs. A refused step ends the flow either way (the reducer never
/// routes past a refusal).
///
/// Each step keeps what it runs and loses its own routing: a workflow step's
/// `if:`, `needs:`, `branches:` and `default:` do not apply inside a job. Its
/// reply is text, whatever `expect:` it was parsed with.
pub fn command_flow(name: &str, steps: &[FlowStep], fail_fast: bool) -> Flow {
    let mut chained: Vec<FlowStep> = Vec::with_capacity(steps.len());
    for (at, step) in steps.iter().enumerate() {
        let mut step = step.clone();
        step.needs = Vec::new();
        step.if_condition = None;
        // A command has an exit status and no JSON reply to parse.
        step.expect = FlowExpect::Text;
        step.default = Some(
            steps
                .get(at + 1)
                .map_or_else(|| END.to_string(), |next| next.id.clone()),
        );
        step.branches = if fail_fast {
            vec![FlowBranch {
                condition: "failure()".to_string(),
                goto: END.to_string(),
            }]
        } else {
            Vec::new()
        };
        chained.push(step);
    }
    Flow {
        format_version: None,
        mode: None,
        name: name.to_string(),
        steps: chained,
        vendor: None,
        worktree: Default::default(),
        triggers: Vec::new(),
    }
}

fn synthetic_step(id: &str, output: Option<&str>) -> FlowStep {
    FlowStep {
        id: id.to_string(),
        run: vec![id.to_string()],
        output: output.map(str::to_string),
        ..FlowStep::default()
    }
}

/// The flow of one admitted job attempt.
pub fn job_flow(adm: &Admission, outputs: &[String]) -> Flow {
    let mut steps = vec![synthetic_step(ENTER_STEP, None)];
    steps.extend(adm.steps.iter().cloned());
    if !outputs.is_empty() {
        steps.push(synthetic_step(COLLECT_STEP, Some(ARTIFACTS_VAR)));
    }
    command_flow(&adm.workspace, &steps, true)
}

/// Every step of `flow` on the `fan-out` strategy, for `Event::Started`.
pub fn fan_out_strategies(flow: &Flow) -> BTreeMap<String, Strategy> {
    flow.steps
        .iter()
        .map(|s| (s.id.clone(), Strategy::FanOut))
        .collect()
}

/// The execution id of one job attempt's section. `identity` names the run
/// (the commit and the workflow), so a log is never read as another run's.
pub fn section_id(identity: &str, job: &str, attempt: u32) -> String {
    format!("{identity}:{job}#{attempt}")
}

/// The job and attempt a section's execution id names, if it belongs to
/// `identity`.
pub fn parse_section_id(identity: &str, exec_id: &str) -> Option<(String, u32)> {
    let rest = exec_id.strip_prefix(identity)?.strip_prefix(':')?;
    let (job, attempt) = rest.rsplit_once('#')?;
    Some((job.to_string(), attempt.parse().ok()?))
}

/// How a job attempt ended, as its log section says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEnd {
    pub conclusion: JobConclusion,
    /// Output name to digest, from the collect step's reply.
    pub artifacts: BTreeMap<String, String>,
    /// Why it failed, as the log kept it (truncated like every logged reply).
    pub note: Option<String>,
}

/// `Some` once the attempt concluded. `None` while a step is still in flight:
/// the attempt was cut off, and the scheduler requeues it.
pub fn job_end(flow: &Flow, state: &ExecState) -> Option<JobEnd> {
    let refused = state
        .flow
        .executed
        .iter()
        .find(|e| e.conclusion == StepConclusion::Refused);
    let failed = state
        .flow
        .executed
        .iter()
        .find(|e| e.conclusion != StepConclusion::Success);
    if let Some(bad) = refused.or(failed) {
        return Some(JobEnd {
            conclusion: JobConclusion::Failure,
            artifacts: BTreeMap::new(),
            note: Some(bad.response.clone()),
        });
    }
    if !state.closed {
        return None;
    }
    let all_ran = flow
        .steps
        .iter()
        .all(|s| state.flow.executed.iter().any(|e| e.step_id == s.id));
    if !all_ran {
        return Some(JobEnd {
            conclusion: JobConclusion::Failure,
            artifacts: BTreeMap::new(),
            note: Some("the job ended before all of its steps ran".to_string()),
        });
    }
    let artifacts = match state.flow.variables.get(ARTIFACTS_VAR) {
        None => BTreeMap::new(),
        Some(text) => match serde_json::from_str::<BTreeMap<String, String>>(text) {
            Ok(found) => found,
            Err(e) => {
                return Some(JobEnd {
                    conclusion: JobConclusion::Failure,
                    artifacts: BTreeMap::new(),
                    note: Some(format!("the collect reply is not an artifact map: {e}")),
                })
            }
        },
    };
    Some(JobEnd {
        conclusion: JobConclusion::Success,
        artifacts,
        note: None,
    })
}

/// The report the scheduler is given for a concluded attempt.
pub fn report_of(end: &JobEnd) -> JobReport {
    JobReport {
        conclusion: end.conclusion,
        artifacts: end.artifacts.clone(),
    }
}

/// The index of each section's first record.
fn section_starts(records: &[LogRecord]) -> Vec<usize> {
    records
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r.entry, Entry::Event(Event::Started { .. })))
        .map(|(at, _)| at)
        .collect()
}

/// The execution id a section's `Started` event carries.
fn section_exec_id(record: &LogRecord) -> &str {
    match &record.entry {
        Entry::Event(Event::Started { exec_id, .. }) => exec_id,
        _ => "",
    }
}

/// One section of a log, folded.
pub struct Section {
    pub job: String,
    pub attempt: u32,
    pub end: Option<JobEnd>,
}

/// The scheduler a log describes, and the sections that built it. Each section
/// is admitted in the order the log holds it. A concluded attempt is reported,
/// and an attempt with no conclusion is requeued, so its job's next admission
/// is the next attempt.
///
/// Errors when the log belongs to another run, or when a section does not
/// follow from the scheduler's own rules (a corrupt or foreign log).
pub fn replay(
    graph: JobGraph,
    identity: &str,
    records: &[LogRecord],
) -> Result<(JobScheduler, Vec<Section>), String> {
    let mut sched = JobScheduler::new(graph);
    let mut sections = Vec::new();
    let starts = section_starts(records);
    for (n, &from) in starts.iter().enumerate() {
        let to = starts.get(n + 1).copied().unwrap_or(records.len());
        let exec_id = section_exec_id(&records[from]);
        let Some((job, attempt)) = parse_section_id(identity, exec_id) else {
            return Err(format!(
                "the event log belongs to another run (section {exec_id}); use a fresh run directory"
            ));
        };
        let adm = sched
            .admit(&job)
            .map_err(|e| format!("the event log does not follow the workflow: {e}"))?;
        if adm.attempt != attempt {
            return Err(format!(
                "the event log does not follow the workflow: job '{job}' is attempt {} here and {attempt} in the log",
                adm.attempt
            ));
        }
        let outputs = sched
            .graph()
            .job(&job)
            .map(|j| j.outputs.clone())
            .unwrap_or_default();
        let flow = job_flow(&adm, &outputs);
        let state = fold(&flow, &records[from..to]);
        let end = job_end(&flow, &state);
        match &end {
            Some(end) => {
                sched.report(&job, attempt, report_of(end))?;
            }
            None => sched.requeue(&job)?,
        }
        sections.push(Section { job, attempt, end });
    }
    Ok((sched, sections))
}
