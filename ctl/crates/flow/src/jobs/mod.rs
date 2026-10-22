//! The job workflow surface: the explicit syntax that opts a file into job DAG
//! scheduling, and a deterministic reference driver.
//!
//! A file is a job workflow only when ALL of these hold: `format_version` is
//! set, `mode: scheduled`, and a `jobs:` map is present
//! ([`is_job_workflow`]). Everything else, every legacy flow and every
//! `ci.workflow` step list included, keeps its existing parser and runs
//! sequentially exactly as before. [`parse_job_workflow`] refuses a file that
//! does not meet the gate, and the legacy parser (`deny_unknown_fields`) still
//! refuses a `jobs:` key, so neither path can adopt the other's files.
//!
//! The scheduling rules themselves live in `forge_flow_model::job_sched`.

use crate::parse::{job_steps, StepYaml, StringOrMany, SUPPORTED_FORMAT_VERSIONS};
use forge_flow_model::job_sched::{Admission, JobReport, JobScheduler, WorkflowResult};
use forge_flow_model::jobs::{ArtifactInput, JobGraph, JobSpec, JobWorkflow};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobsFile {
    format_version: Option<u32>,
    mode: Option<String>,
    #[serde(default)]
    extensions: Option<serde_json::Value>,
    name: String,
    jobs: BTreeMap<String, JobYaml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobYaml {
    #[serde(default)]
    needs: StringOrMany,
    #[serde(default, rename = "runs-on")]
    runs_on: StringOrMany,
    #[serde(default, rename = "if")]
    if_condition: Option<String>,
    #[serde(default = "yes")]
    required: bool,
    #[serde(default)]
    strategy: Option<StrategyYaml>,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default)]
    inputs: Vec<InputYaml>,
    steps: Vec<StepYaml>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrategyYaml {
    matrix: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputYaml {
    name: String,
    from: String,
}

#[derive(Deserialize)]
struct Gate {
    format_version: Option<u32>,
    mode: Option<String>,
    jobs: Option<serde::de::IgnoredAny>,
}

/// The one explicit gate. False for anything that is not versioned, scheduled
/// and carrying `jobs:`, including every file that fails to parse.
pub fn is_job_workflow(yaml: &str) -> bool {
    serde_saphyr::from_str::<Gate>(yaml)
        .map(|g| {
            g.format_version.is_some() && g.mode.as_deref() == Some("scheduled") && g.jobs.is_some()
        })
        .unwrap_or(false)
}

/// Parse a job workflow and expand its matrices into a validated graph.
pub fn parse_job_workflow(yaml: &str, path: &str) -> Result<JobGraph, String> {
    if !is_job_workflow(yaml) {
        return Err(format!(
            "{path}: not a job workflow (needs format_version, mode: scheduled and jobs:)"
        ));
    }
    let f: JobsFile =
        serde_saphyr::from_str(yaml).map_err(|e| format!("{path}: YAML parse error: {e}"))?;
    let _ = f.extensions;
    match f.format_version {
        Some(v) if SUPPORTED_FORMAT_VERSIONS.contains(&v) => {}
        v => return Err(format!("{path}: unsupported format_version {v:?}")),
    }
    let _ = f.mode;
    let mut jobs = Vec::new();
    // BTreeMap order: job order is by id, so the graph never depends on how a
    // YAML library orders a map.
    for (id, j) in f.jobs {
        let cleanup = match j.if_condition.as_deref() {
            None => false,
            Some(c) if c.trim() == "always()" => true,
            Some(c) => {
                return Err(format!(
                    "{path}: job '{id}' if: '{c}' is not supported (only always())"
                ))
            }
        };
        let matrix = match j.strategy {
            None => BTreeMap::new(),
            Some(s) if s.matrix.is_empty() => {
                return Err(format!(
                    "{path}: job '{id}' strategy.matrix must name an axis"
                ))
            }
            Some(s) => s.matrix,
        };
        let steps = job_steps(&id, j.steps).map_err(|e| format!("{path}: {e}"))?;
        jobs.push(JobSpec {
            id,
            needs: j.needs.into_values(),
            runs_on: j.runs_on.into_values(),
            steps,
            matrix,
            cleanup,
            required: j.required,
            outputs: j.outputs,
            inputs: j
                .inputs
                .into_iter()
                .map(|i| ArtifactInput {
                    name: i.name,
                    from: i.from,
                })
                .collect(),
        });
    }
    JobWorkflow { name: f.name, jobs }
        .expand()
        .map_err(|e| format!("{path}: {e}"))
}

/// Runs one admitted job attempt. The reference driver below calls it for one
/// job at a time. The real driver (`forge-ci`) sends the same `Admission` to
/// flowd, which admits that one attempt and does not choose a node.
pub trait JobRunner {
    fn run(&mut self, admission: &Admission) -> JobReport;
}

impl<F: FnMut(&Admission) -> JobReport> JobRunner for F {
    fn run(&mut self, a: &Admission) -> JobReport {
        self(a)
    }
}

/// Drive a scheduler to completion one job at a time in ready order, returning
/// the order jobs ran and the result. Deterministic. Concurrency is a driver
/// choice and never changes the rules.
pub fn run_jobs_sequential(
    scheduler: &mut JobScheduler,
    runner: &mut dyn JobRunner,
) -> Result<(Vec<String>, WorkflowResult), String> {
    let mut order = Vec::new();
    while let Some(next) = scheduler.ready().into_iter().next() {
        let admission = scheduler.admit(&next).expect("ready jobs admit");
        let report = runner.run(&admission);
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

#[cfg(test)]
mod tests;
