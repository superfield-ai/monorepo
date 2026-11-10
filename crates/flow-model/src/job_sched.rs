//! The pure job scheduler: which jobs are ready, what blocks, what the overall
//! result is, and how artifacts are pinned by digest.
//!
//! It owns no process, no clock and no node choice. A driver (`forge-ci`) asks
//! [`JobScheduler::ready`], takes one [`Admission`] at a time with
//! [`JobScheduler::admit`] and hands exactly that one job attempt to flowd,
//! then feeds the answer back with [`JobScheduler::report`]. flowd never sees
//! the graph and never picks a node.
//!
//! Rules, all enforced here and tested in `job_sched_tests.rs`:
//!
//! * A job is ready when every `needs:` job succeeded. An optional job
//!   (`required: false`) that failed or was cancelled counts as satisfied,
//!   unless the dependent consumes one of its artifacts.
//! * A required job that failed or was cancelled, or a job blocked by one,
//!   blocks every dependent. A blocked job is never run.
//! * An `always()` cleanup job is ready once its needs are terminal, whatever
//!   their outcome. The workflow is green only if every required job succeeded,
//!   cleanup jobs included, so a cleanup job can only keep or worsen a result.
//! * Artifacts move only by declared digest. A report must name exactly the
//!   declared outputs, each with a `sha256:` digest, or the job fails. A
//!   consumer is handed the recorded digest and must have it verified.
//! * State is plain data ([`JobRunState`]). After a restart a job that was
//!   admitted but never answered is listed by [`JobScheduler::in_flight`] and
//!   re-offered with [`JobScheduler::requeue`]. Each admission has a new
//!   attempt number, and a late answer for an old attempt is refused.

use crate::jobs::{is_valid_digest, ExpandedJob, JobGraph};
use crate::types::FlowStep;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Pending,
    Admitted { attempt: u32 },
    Succeeded,
    Failed { reason: String },
    Cancelled,
    Blocked { by: String },
}

impl JobState {
    pub fn is_terminal(&self) -> bool {
        !matches!(self, JobState::Pending | JobState::Admitted { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobConclusion {
    Success,
    Failure,
    Cancelled,
}

/// What a driver reports back for one admitted attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobReport {
    pub conclusion: JobConclusion,
    /// Output name to `sha256:` digest.
    pub artifacts: BTreeMap<String, String>,
}

impl JobReport {
    pub fn success(artifacts: &[(&str, &str)]) -> Self {
        JobReport {
            conclusion: JobConclusion::Success,
            artifacts: artifacts
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }
    pub fn failure() -> Self {
        JobReport {
            conclusion: JobConclusion::Failure,
            artifacts: BTreeMap::new(),
        }
    }
    pub fn cancelled() -> Self {
        JobReport {
            conclusion: JobConclusion::Cancelled,
            artifacts: BTreeMap::new(),
        }
    }
}

/// An artifact a job must verify on consume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactBinding {
    pub name: String,
    pub from: String,
    pub digest: String,
}

/// One job attempt, as handed to flowd. Note what is absent: no node.
#[derive(Debug, Clone)]
pub struct Admission {
    pub job: String,
    pub attempt: u32,
    /// `job#attempt`, the idempotency key for flowd.
    pub attempt_id: String,
    /// One private workspace per job attempt.
    pub workspace: String,
    /// One reservation per job attempt (the same key, sized once for the job).
    pub reservation: String,
    /// The job's steps, run sequentially and fail-fast inside that workspace.
    pub steps: Vec<FlowStep>,
    pub runs_on: Vec<String>,
    pub inputs: Vec<ArtifactBinding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowResult {
    Success,
    Failure,
    Cancelled,
}

/// The persistable half of a scheduler.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRunState {
    pub states: BTreeMap<String, JobState>,
    pub attempts: BTreeMap<String, u32>,
    pub artifacts: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone)]
pub struct JobScheduler {
    graph: JobGraph,
    run: JobRunState,
}

impl JobScheduler {
    pub fn new(graph: JobGraph) -> Self {
        let run = JobRunState {
            states: graph
                .jobs
                .iter()
                .map(|j| (j.id.clone(), JobState::Pending))
                .collect(),
            ..JobRunState::default()
        };
        let mut s = JobScheduler { graph, run };
        s.settle();
        s
    }

    /// Rebuild from saved state. The state must name exactly the graph's jobs.
    pub fn restore(graph: JobGraph, run: JobRunState) -> Result<Self, String> {
        let ids: Vec<&String> = graph.jobs.iter().map(|j| &j.id).collect();
        let have: Vec<&String> = run.states.keys().collect();
        let mut sorted = ids.clone();
        sorted.sort();
        if sorted != have {
            return Err("saved job state does not match the workflow's jobs".into());
        }
        let mut s = JobScheduler { graph, run };
        s.settle();
        Ok(s)
    }

    pub fn state(&self) -> &JobRunState {
        &self.run
    }

    pub fn graph(&self) -> &JobGraph {
        &self.graph
    }

    pub fn job_state(&self, id: &str) -> Option<&JobState> {
        self.run.states.get(id)
    }

    fn st(&self, id: &str) -> &JobState {
        &self.run.states[id]
    }

    /// Mark jobs blocked until nothing more changes.
    fn settle(&mut self) {
        loop {
            let mut changed = false;
            for j in &self.graph.jobs {
                if self.run.states[&j.id] != JobState::Pending || j.cleanup {
                    continue;
                }
                if let Some(by) = self.blocker(j) {
                    self.run
                        .states
                        .insert(j.id.clone(), JobState::Blocked { by });
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    /// The need that blocks `j`, if any.
    fn blocker(&self, j: &ExpandedJob) -> Option<String> {
        for n in &j.needs {
            let producer = self.graph.job(n).expect("validated");
            let s = self.st(n);
            let bad = matches!(
                s,
                JobState::Failed { .. } | JobState::Cancelled | JobState::Blocked { .. }
            );
            if bad && producer.required {
                return Some(n.clone());
            }
            if bad && j.inputs.iter().any(|i| &i.from == n) {
                return Some(n.clone());
            }
        }
        None
    }

    /// Job ids that may be admitted now, in graph order.
    pub fn ready(&self) -> Vec<String> {
        self.graph
            .jobs
            .iter()
            .filter(|j| self.run.states[&j.id] == JobState::Pending)
            .filter(|j| {
                if j.cleanup {
                    j.needs.iter().all(|n| self.st(n).is_terminal())
                } else {
                    j.needs.iter().all(|n| {
                        let p = self.graph.job(n).expect("validated");
                        match self.st(n) {
                            JobState::Succeeded => true,
                            s => s.is_terminal() && !p.required,
                        }
                    })
                }
            })
            .map(|j| j.id.clone())
            .collect()
    }

    pub fn in_flight(&self) -> Vec<(String, u32)> {
        self.run
            .states
            .iter()
            .filter_map(|(id, s)| match s {
                JobState::Admitted { attempt } => Some((id.clone(), *attempt)),
                _ => None,
            })
            .collect()
    }

    /// Admit one ready job. This is the only way a job starts.
    pub fn admit(&mut self, id: &str) -> Result<Admission, String> {
        if !self.ready().iter().any(|r| r == id) {
            return Err(format!("job '{id}' is not ready"));
        }
        let job = self.graph.job(id).expect("ready implies known").clone();
        let attempt = self.run.attempts.get(id).copied().unwrap_or(0) + 1;
        let mut inputs = Vec::new();
        for i in &job.inputs {
            let digest = self
                .run
                .artifacts
                .get(&i.from)
                .and_then(|m| m.get(&i.name))
                .ok_or_else(|| format!("no recorded digest for '{}' from '{}'", i.name, i.from))?;
            inputs.push(ArtifactBinding {
                name: i.name.clone(),
                from: i.from.clone(),
                digest: digest.clone(),
            });
        }
        self.run.attempts.insert(id.to_string(), attempt);
        self.run
            .states
            .insert(id.to_string(), JobState::Admitted { attempt });
        let key = format!("{}/{}#{}", self.graph.name, id, attempt);
        Ok(Admission {
            job: id.to_string(),
            attempt,
            attempt_id: format!("{id}#{attempt}"),
            workspace: key.clone(),
            reservation: key,
            steps: job.steps,
            runs_on: job.runs_on,
            inputs,
        })
    }

    /// Put an admitted job whose answer was lost (a restart) back to pending.
    /// Its next admission is a new attempt.
    pub fn requeue(&mut self, id: &str) -> Result<(), String> {
        match self.job_state(id) {
            Some(JobState::Admitted { .. }) => {
                self.run.states.insert(id.to_string(), JobState::Pending);
                Ok(())
            }
            _ => Err(format!("job '{id}' is not in flight")),
        }
    }

    /// Record the answer for one attempt. A stale or unknown attempt is refused
    /// and changes nothing.
    pub fn report(
        &mut self,
        id: &str,
        attempt: u32,
        report: JobReport,
    ) -> Result<JobState, String> {
        match self.job_state(id) {
            Some(JobState::Admitted { attempt: a }) if *a == attempt => {}
            Some(JobState::Admitted { attempt: a }) => {
                return Err(format!(
                    "stale report for job '{id}' attempt {attempt}: attempt {a} is in flight"
                ))
            }
            Some(_) => return Err(format!("job '{id}' is not in flight")),
            None => return Err(format!("unknown job '{id}'")),
        }
        let job = self.graph.job(id).expect("known").clone();
        let new = match report.conclusion {
            JobConclusion::Cancelled => JobState::Cancelled,
            JobConclusion::Failure => JobState::Failed {
                reason: "job failed".into(),
            },
            JobConclusion::Success => match check_outputs(&job, &report.artifacts) {
                Ok(()) => {
                    self.run
                        .artifacts
                        .insert(id.to_string(), report.artifacts.clone());
                    JobState::Succeeded
                }
                Err(reason) => JobState::Failed { reason },
            },
        };
        self.run.states.insert(id.to_string(), new.clone());
        self.settle();
        Ok(new)
    }

    /// Verify the digest a consumer observed for an input against the recorded
    /// one. Call it when the artifact is consumed, not just when it is produced.
    pub fn verify_consumed(&self, job: &str, name: &str, observed: &str) -> Result<(), String> {
        let j = self
            .graph
            .job(job)
            .ok_or_else(|| format!("unknown job '{job}'"))?;
        let input = j
            .inputs
            .iter()
            .find(|i| i.name == name)
            .ok_or_else(|| format!("job '{job}' did not declare input '{name}'"))?;
        let want = self
            .run
            .artifacts
            .get(&input.from)
            .and_then(|m| m.get(name))
            .ok_or_else(|| format!("no recorded digest for '{name}' from '{}'", input.from))?;
        if want == observed {
            Ok(())
        } else {
            Err(format!(
                "artifact '{name}' from '{}' failed digest check: expected {want}, got {observed}",
                input.from
            ))
        }
    }

    /// Cancel every job that has not started, except cleanup jobs, which still
    /// run. In-flight jobs are left for their own answer.
    pub fn cancel_pending(&mut self) {
        let pending: Vec<String> = self
            .graph
            .jobs
            .iter()
            .filter(|j| !j.cleanup && self.run.states[&j.id] == JobState::Pending)
            .map(|j| j.id.clone())
            .collect();
        for id in pending {
            self.run.states.insert(id, JobState::Cancelled);
        }
        self.settle();
    }

    pub fn is_finished(&self) -> bool {
        self.run.states.values().all(JobState::is_terminal)
    }

    /// `None` until every job is terminal. Green only when every required job
    /// succeeded. Cleanup jobs are required, so a failed one is red, and
    /// nothing a cleanup job does can change another job's state.
    pub fn result(&self) -> Option<WorkflowResult> {
        if !self.is_finished() {
            return None;
        }
        let mut cancelled = false;
        for j in &self.graph.jobs {
            if !j.required {
                continue;
            }
            match self.st(&j.id) {
                JobState::Succeeded => {}
                JobState::Failed { .. } => return Some(WorkflowResult::Failure),
                _ => cancelled = true,
            }
        }
        Some(if cancelled {
            WorkflowResult::Cancelled
        } else {
            WorkflowResult::Success
        })
    }
}

fn check_outputs(job: &ExpandedJob, got: &BTreeMap<String, String>) -> Result<(), String> {
    for name in got.keys() {
        if !job.outputs.contains(name) {
            return Err(format!("job reported undeclared artifact '{name}'"));
        }
    }
    for name in &job.outputs {
        match got.get(name) {
            None => return Err(format!("job did not report declared artifact '{name}'")),
            Some(d) if !is_valid_digest(d) => {
                return Err(format!("artifact '{name}' has an invalid digest '{d}'"))
            }
            Some(_) => {}
        }
    }
    Ok(())
}
