use crate::scheduler::Scheduler;
use crate::types::{Flow, FlowExecutedStep, FlowState};
use std::collections::HashMap;

/// The routed half of "one engine" (`docs/technical/statemachine-dsl-unification.md`
/// §3). `scheduler` is not decoration: [`FlowExecutor::advance`] decides
/// every transition by calling [`Scheduler::ready`] on it, the identical
/// method [`crate::scheduler::run_scheduled`] calls for a scheduled flow —
/// see `crate::scheduler`'s module doc comment for why that is the literal
/// form of "a routed flow is the scheduled flow where every step needs the
/// one before it", not merely an equivalent output.
pub struct FlowExecutor {
    flow: Flow,
    state: FlowState,
    scheduler: Scheduler,
}

impl FlowExecutor {
    pub fn new(flow: Flow) -> Self {
        let start_id = flow.steps.first().map(|s| s.id.clone()).unwrap_or_default();
        let scheduler = Scheduler::for_routed_flow(&start_id);
        FlowExecutor {
            flow,
            state: FlowState {
                current_step: start_id,
                variables: HashMap::new(),
                executed: Vec::new(),
                done: false,
            },
            scheduler,
        }
    }

    /// Resumes at `state.current_step`, treated as a fresh frontier: this
    /// executor does not replay `state.executed` into the scheduler's
    /// discovered graph, so the resumed run's [`Scheduler::needs_graph`]
    /// only ever reflects steps taken *after* the resume, not before it.
    /// That is unchanged from before this type held a scheduler at all —
    /// resuming here has never looked at history beyond `current_step` — and
    /// nothing yet depends on the graph surviving a resume; `advance`'s
    /// dependency on `scheduler.ready()` (see the struct doc comment) is
    /// what would need this replayed if a caller ever did.
    pub fn from_state(flow: Flow, state: FlowState) -> Self {
        let scheduler = Scheduler::for_routed_flow(&state.current_step);
        FlowExecutor {
            flow,
            state,
            scheduler,
        }
    }

    pub fn state(&self) -> &FlowState {
        &self.state
    }

    /// The dependency graph this routed run has discovered so far — see
    /// [`Scheduler::needs_graph`]. Exposed for
    /// `a_routed_flow_and_its_needs_chained_equivalent_share_the_scheduler`
    /// (criterion 4), which checks it against a hand-written scheduled
    /// flow's own `needs:`.
    pub fn discovered_needs(&self) -> &HashMap<String, Vec<String>> {
        self.scheduler.needs_graph()
    }

    pub fn current_step(&self) -> Option<&crate::types::FlowStep> {
        self.flow
            .steps
            .iter()
            .find(|s| s.id == self.state.current_step)
    }

    pub fn build_prompt(&self) -> String {
        let step = self.current_step().expect("no current step");
        let mut prompt = step.prompt.clone();

        for (name, value) in &self.state.variables {
            let placeholder = format!("${{{}}}", name);
            prompt = prompt.replace(&placeholder, value);
        }

        prompt
    }

    pub fn advance(&mut self, response: String) -> Result<Option<String>, String> {
        let step_id = self.state.current_step.clone();
        let step = self
            .flow
            .steps
            .iter()
            .find(|s| s.id == step_id)
            .ok_or_else(|| format!("step not found: {}", step_id))?;

        let parsed: Option<serde_json::Value> = match step.expect {
            crate::types::FlowExpect::Json => Some(
                serde_json::from_str(&response).map_err(|e| format!("JSON parse error: {}", e))?,
            ),
            crate::types::FlowExpect::Text => None,
        };

        let mut variables = Vec::new();
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    serde_json::to_string(json).unwrap_or_else(|_| response.clone())
                })
            } else {
                response.clone()
            };
            self.state
                .variables
                .insert(output_name.clone(), value.clone());
            variables.push(crate::types::FlowVariable {
                name: output_name.clone(),
                value,
            });
        }

        self.state.executed.push(FlowExecutedStep {
            step_id: step.id.clone(),
            response: response.clone(),
            parsed: parsed.clone(),
            variables,
            status: crate::types::StepStatus::Completed,
            conclusion: crate::types::StepConclusion::Success,
            // This executor is driven in-process by a caller that holds the
            // clock and the node identity; `Database::flow_advance_on` is the
            // surface that records them, and inventing a time here would put a
            // second answer in the record.
            started_at: None,
            finished_at: None,
            node: None,
        });

        let next_id = if let Some(ref json) = parsed {
            crate::evaluate_condition_on(json, &step.branches)
                .or_else(|| step.default.as_ref().cloned())
        } else {
            step.default
                .as_ref()
                .cloned()
                .or_else(|| step.branches.first().map(|b| b.goto.clone()))
        };

        // `step_id`'s turn is over regardless of where routing sends it next
        // — mark it done in the scheduler before deciding `next`, the same
        // order a scheduled wave marks a step done before recomputing
        // readiness.
        self.scheduler.mark_done(&step_id);

        if let Some(next) = next_id {
            if self.flow.steps.iter().any(|s| s.id == next) {
                // The one write to the scheduler's graph a routed run ever
                // makes: `next` needs exactly the step that just ran. This
                // is the literal edge "a routed flow is the scheduled flow
                // where every step needs the one before it" describes —
                // criterion 4's discovered-graph test reads it back via
                // `discovered_needs`.
                self.scheduler.learn_edge(&next, vec![step_id.clone()]);

                // `next` must actually be ready per the shared scheduler —
                // trivially true the first time a step id is reached (its
                // only dependency, `step_id`, was just marked done above),
                // but false if `next` is a step this run has already
                // completed: `Scheduler::ready` filters out anything already
                // done, the same rule a scheduled wave lives under. A
                // `branches:`/`default:` loop back onto a finished step is
                // therefore refused here rather than run twice silently —
                // a real behavioral consequence of going through the same
                // dispatcher a scheduled flow does, not a decorative check.
                let ready = self.scheduler.ready();
                if !ready.contains(&next) {
                    return Err(format!(
                        "step '{}' already ran; a routed flow may not revisit a completed step \
                         under the shared scheduler (ready: {:?})",
                        next, ready
                    ));
                }

                self.state.current_step = next;
                Ok(Some(self.state.current_step.clone()))
            } else {
                self.state.done = true;
                Ok(None)
            }
        } else {
            self.state.done = true;
            Ok(None)
        }
    }

    pub fn is_done(&self) -> bool {
        self.state.done
    }

    pub fn variables(&self) -> &HashMap<String, String> {
        &self.state.variables
    }
}
