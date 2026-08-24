use crate::types::{Flow, FlowExecutedStep, FlowState};
use std::collections::HashMap;

pub struct FlowExecutor {
    flow: Flow,
    state: FlowState,
}

impl FlowExecutor {
    pub fn new(flow: Flow) -> Self {
        let start_id = flow.steps.first().map(|s| s.id.clone()).unwrap_or_default();
        FlowExecutor {
            flow,
            state: FlowState {
                current_step: start_id,
                variables: HashMap::new(),
                executed: Vec::new(),
                done: false,
            },
        }
    }

    pub fn from_state(flow: Flow, state: FlowState) -> Self {
        FlowExecutor { flow, state }
    }

    pub fn state(&self) -> &FlowState {
        &self.state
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

        if let Some(next) = next_id {
            if self.flow.steps.iter().any(|s| s.id == next) {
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
