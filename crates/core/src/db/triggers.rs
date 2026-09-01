use super::{Database, StartOptions};
use crate::types::FlowTrigger;

impl Database {
    /// Start a flow in response to one of the observables the Actions-shaped
    /// surface names. An untriggered legacy flow remains manually startable;
    /// a flow that declares `on:` must name this event.
    pub fn flow_start_for_trigger(
        &mut self,
        flow_id: &str,
        trigger: FlowTrigger,
    ) -> Result<String, String> {
        self.flow_start_for_trigger_with_options(flow_id, trigger, StartOptions::default())
    }

    pub fn flow_start_for_trigger_with_options(
        &mut self,
        flow_id: &str,
        trigger: FlowTrigger,
        opts: StartOptions,
    ) -> Result<String, String> {
        let flow = self
            .flows
            .get(flow_id)
            .ok_or_else(|| format!("flow {flow_id} not found"))?;
        if !flow.triggers.is_empty() && !flow.triggers.contains(&trigger) {
            return Err(format!("flow {flow_id} does not declare on: {trigger:?}"));
        }
        self.flow_start_with_options(flow_id, opts)
    }

    /// As [`flow_start_for_trigger`], with the branch SHA observed for a push.
    /// A repeated SHA is intentionally a no-op rather than another run.
    pub fn flow_start_for_observed_trigger(
        &mut self,
        flow_id: &str,
        trigger: FlowTrigger,
        push_sha: Option<&str>,
    ) -> Result<String, String> {
        if trigger == FlowTrigger::Push {
            let sha = push_sha.ok_or_else(|| "push trigger requires a branch SHA".to_string())?;
            if self
                .flows
                .get(flow_id)
                .and_then(|flow| flow.last_push_sha.as_deref())
                == Some(sha)
            {
                return Err(format!("flow {flow_id} already observed push SHA {sha}"));
            }
            let execution = self.flow_start_for_trigger(flow_id, trigger)?;
            self.flows
                .get_mut(flow_id)
                .expect("flow existed while starting")
                .last_push_sha = Some(sha.to_string());
            Ok(execution)
        } else {
            self.flow_start_for_trigger(flow_id, trigger)
        }
    }

    /// Keep parsed triggers beside the live steps rather than trusting callers
    /// to re-parse raw YAML every time an observable arrives.
    pub fn flow_set_triggers(
        &mut self,
        flow_id: &str,
        triggers: Vec<FlowTrigger>,
    ) -> Result<(), String> {
        let flow = self
            .flows
            .get_mut(flow_id)
            .ok_or_else(|| format!("flow {flow_id} not found"))?;
        flow.triggers = triggers;
        Ok(())
    }
}
