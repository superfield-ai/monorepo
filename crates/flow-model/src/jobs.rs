//! Jobs: the explicit, opt-in unit of DAG scheduling.
//!
//! A **job** is a sequential list of steps that runs in one private workspace
//! under one reservation. Jobs connect with `needs:`. Outputs move between jobs
//! only as declared artifacts, each pinned by a digest (see [`crate::job_sched`]).
//!
//! Nothing here runs for a legacy workflow. A job workflow exists only for a
//! file with `format_version` set, `mode: scheduled` and a `jobs:` map (that
//! gate is `forge_flow::jobs`); `ci.workflow` step lists and every other flow
//! stay sequential and never reach this module.
//!
//! This file is the static half: the spec, the deterministic matrix expansion
//! and the graph checks. [`JobWorkflow::expand`] turns a spec into a
//! [`JobGraph`] whose job ids are stable and whose `needs:` are exact.

use crate::types::FlowStep;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The most jobs one `strategy.matrix` may expand to. Over it is an error that
/// names this number; it is never silently truncated.
pub const MATRIX_CAP: usize = 256;

/// One artifact a job consumes: `name`, produced by the job `from`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactInput {
    pub name: String,
    pub from: String,
}

/// A job as written, before matrix expansion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub needs: Vec<String>,
    pub runs_on: Vec<String>,
    pub steps: Vec<FlowStep>,
    /// Axis name to values. Empty means no matrix.
    pub matrix: BTreeMap<String, Vec<String>>,
    /// `if: always()`: the job runs once its needs are terminal, whatever their
    /// outcome. It can never turn a red workflow green.
    pub cleanup: bool,
    /// A job that is not required may fail or be cancelled without blocking its
    /// dependents or failing the workflow.
    pub required: bool,
    pub outputs: Vec<String>,
    pub inputs: Vec<ArtifactInput>,
}

impl JobSpec {
    pub fn new(id: &str, steps: Vec<FlowStep>) -> Self {
        JobSpec {
            id: id.to_string(),
            steps,
            required: true,
            ..JobSpec::default()
        }
    }
}

/// A whole job workflow as written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobWorkflow {
    pub name: String,
    pub jobs: Vec<JobSpec>,
}

/// One schedulable job after expansion. `id` is stable: the base id for a plain
/// job, `base[axis=value,axis=value]` (axes sorted by name) for a variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedJob {
    pub id: String,
    pub base: String,
    pub matrix: BTreeMap<String, String>,
    pub needs: Vec<String>,
    pub runs_on: Vec<String>,
    pub steps: Vec<FlowStep>,
    pub cleanup: bool,
    pub required: bool,
    pub outputs: Vec<String>,
    pub inputs: Vec<ArtifactInput>,
}

/// The expanded, validated graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobGraph {
    pub name: String,
    pub jobs: Vec<ExpandedJob>,
}

impl JobGraph {
    pub fn job(&self, id: &str) -> Option<&ExpandedJob> {
        self.jobs.iter().find(|j| j.id == id)
    }
}

/// Every variant of `axes`, axes in name order and values in written order.
/// Errors, naming [`MATRIX_CAP`], when the product is over the cap. The size is
/// checked before anything is built.
pub fn expand_matrix(
    job: &str,
    axes: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<BTreeMap<String, String>>, String> {
    if axes.is_empty() {
        return Ok(vec![BTreeMap::new()]);
    }
    let mut total: usize = 1;
    for (axis, values) in axes {
        if values.is_empty() {
            return Err(format!(
                "job '{job}': strategy.matrix.{axis} must not be empty"
            ));
        }
        total = match total.checked_mul(values.len()) {
            Some(t) if t <= MATRIX_CAP => t,
            _ => {
                return Err(format!(
                    "job '{job}': matrix expands to more than {MATRIX_CAP} jobs, over the cap of {MATRIX_CAP}"
                ))
            }
        };
    }
    let mut out = vec![BTreeMap::new()];
    for (axis, values) in axes {
        let mut next = Vec::with_capacity(out.len() * values.len());
        for base in &out {
            for v in values {
                let mut m = base.clone();
                m.insert(axis.clone(), v.clone());
                next.push(m);
            }
        }
        out = next;
    }
    Ok(out)
}

/// The stable id of one variant.
pub fn variant_id(base: &str, vars: &BTreeMap<String, String>) -> String {
    if vars.is_empty() {
        return base.to_string();
    }
    let parts: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{base}[{}]", parts.join(","))
}

/// A digest this model accepts: `sha256:` and 64 lowercase hex digits.
pub fn is_valid_digest(d: &str) -> bool {
    d.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

impl JobWorkflow {
    /// Validate and expand. Deterministic: the same spec always gives the same
    /// graph in the same order (declared job order, variants in matrix order).
    pub fn expand(&self) -> Result<JobGraph, String> {
        if self.jobs.is_empty() {
            return Err("a job workflow must have at least one job".into());
        }
        let mut bases = BTreeSet::new();
        for j in &self.jobs {
            if j.id.is_empty() || j.id.contains(['[', ']', ',', '=']) {
                return Err(format!(
                    "job id '{}' must be non-empty and contain none of [ ] , =",
                    j.id
                ));
            }
            if !bases.insert(j.id.as_str()) {
                return Err(format!("duplicate job id: {}", j.id));
            }
            if j.steps.is_empty() {
                return Err(format!("job '{}' must have at least one step", j.id));
            }
            let mut sids = BTreeSet::new();
            for s in &j.steps {
                if !sids.insert(s.id.as_str()) {
                    return Err(format!("job '{}': duplicate step id: {}", j.id, s.id));
                }
            }
            if j.cleanup && !j.inputs.is_empty() {
                return Err(format!(
                    "job '{}': an always() cleanup job may not consume artifacts",
                    j.id
                ));
            }
        }
        // base id -> expanded ids, in order.
        let mut ids: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut variants: Vec<Vec<BTreeMap<String, String>>> = Vec::new();
        for j in &self.jobs {
            let vs = expand_matrix(&j.id, &j.matrix)?;
            ids.insert(&j.id, vs.iter().map(|v| variant_id(&j.id, v)).collect());
            variants.push(vs);
        }
        let mut jobs = Vec::new();
        let mut seen = BTreeSet::new();
        for (j, vs) in self.jobs.iter().zip(variants) {
            let mut needs = Vec::new();
            for n in &j.needs {
                if n == &j.id {
                    return Err(format!("job '{}' needs itself", j.id));
                }
                let exp = ids
                    .get(n.as_str())
                    .ok_or_else(|| format!("job '{}' needs unknown job: {n}", j.id))?;
                for e in exp {
                    if !needs.contains(e) {
                        needs.push(e.clone());
                    }
                }
            }
            for vars in vs {
                let id = variant_id(&j.id, &vars);
                if !seen.insert(id.clone()) {
                    return Err(format!("matrix expansion produces duplicate job ID: {id}"));
                }
                let mut steps = j.steps.clone();
                for s in &mut steps {
                    crate::versioned::expand_step(s, &vars)
                        .map_err(|m| format!("job '{id}' step '{}': {m}", s.id))?;
                }
                jobs.push(ExpandedJob {
                    id,
                    base: j.id.clone(),
                    matrix: vars,
                    needs: needs.clone(),
                    runs_on: j.runs_on.clone(),
                    steps,
                    cleanup: j.cleanup,
                    required: j.required,
                    outputs: j.outputs.clone(),
                    inputs: j.inputs.clone(),
                });
            }
        }
        let graph = JobGraph {
            name: self.name.clone(),
            jobs,
        };
        check_graph(&graph)?;
        Ok(graph)
    }
}

fn check_graph(g: &JobGraph) -> Result<(), String> {
    for j in &g.jobs {
        let mut outs = BTreeSet::new();
        for o in &j.outputs {
            if o.is_empty() || !outs.insert(o) {
                return Err(format!("job '{}': empty or duplicate output '{o}'", j.id));
            }
        }
        let mut ins = BTreeSet::new();
        for i in &j.inputs {
            if !ins.insert((&i.name, &i.from)) {
                return Err(format!("job '{}': duplicate input '{}'", j.id, i.name));
            }
            if !j.needs.contains(&i.from) {
                return Err(format!(
                    "job '{}' consumes '{}' from '{}', which it does not need \
                     (for a matrix job name the exact variant id)",
                    j.id, i.name, i.from
                ));
            }
            let producer = g.job(&i.from).expect("needs were resolved");
            if !producer.outputs.contains(&i.name) {
                return Err(format!(
                    "job '{}' consumes artifact '{}' that job '{}' does not declare as an output",
                    j.id, i.name, i.from
                ));
            }
        }
    }
    // Kahn: anything left over is on or behind a cycle.
    let mut indeg: BTreeMap<&str, usize> = g
        .jobs
        .iter()
        .map(|j| (j.id.as_str(), j.needs.len()))
        .collect();
    let mut queue: Vec<&str> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut done = 0;
    while let Some(n) = queue.pop() {
        done += 1;
        for j in &g.jobs {
            if j.needs.iter().any(|x| x == n) {
                let d = indeg.get_mut(j.id.as_str()).expect("known");
                *d -= 1;
                if *d == 0 {
                    queue.push(&j.id);
                }
            }
        }
    }
    if done != g.jobs.len() {
        let stuck: Vec<&str> = indeg
            .iter()
            .filter(|(_, d)| **d > 0)
            .map(|(k, _)| *k)
            .collect();
        return Err(format!(
            "job needs: form a cycle involving: {}",
            stuck.join(", ")
        ));
    }
    Ok(())
}
