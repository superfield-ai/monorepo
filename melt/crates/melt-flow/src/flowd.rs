//! Semantic seam for the flowd execution-attempt protocol (`ctl/docs/flowd-transports.md` 8.1,
//! `BeginExecution`, `SubmitRun` per step, `GetExecution`, `CancelExecution`).
//!
//! THIS IS NOT THE WIRE. The canonical carrier is gRPC over HTTP/2 and TLS with generated protobuf messages and an
//! enrolled session. Melt has no gRPC stack, and adding one is a buy-versus-build decision that is open (recorded in
//! `melt/docs/architecture.md`). `FlowdPeer` carries the documented method semantics: caller-generated idempotency
//! keys on every effectful admission, `SubmitRun` accepts exactly the next manifest step, a cancel invalidates the
//! attempt, and scope is never caller-asserted (a graph names a pinned manifest and step, flowd resolves the rest).
//! A real carrier implements `FlowdPeer`. No ctl crate is linked: the types here restate the documented fields.
use crate::runner::{StepExecutor, StepOutcome, StepRequest};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub execution_id: String,
    pub resolved_manifest_digest: String,
    pub required_step_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub exit_code: i32,
    pub attempt_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    /// Flowd refused (policy, busy, wrong step, unsupported capability). Not retried.
    Refused(String),
    /// The request was never admitted. Safe to retry with the same key.
    Unreachable(String),
}

pub trait FlowdPeer: Sync {
    fn begin_execution(&self, manifest: &str, idempotency_key: &str) -> Result<Begun, PeerError>;
    fn submit_step(
        &self,
        execution_id: &str,
        step_id: &str,
        idempotency_key: &str,
    ) -> Result<StepResult, PeerError>;
    fn cancel_execution(&self, execution_id: &str) -> Result<(), PeerError>;
}

/// A graph deployment name maps to a pinned manifest digest and a step id. Anything else is refused.
#[derive(Debug, Clone)]
pub struct ManifestStep {
    pub manifest_digest: String,
    pub step_id: String,
}

pub struct FlowdStepExecutor<'a> {
    peer: &'a dyn FlowdPeer,
    steps: BTreeMap<String, ManifestStep>,
    open: Mutex<BTreeMap<String, Vec<String>>>,
}

impl<'a> FlowdStepExecutor<'a> {
    pub fn new(peer: &'a dyn FlowdPeer, steps: BTreeMap<String, ManifestStep>) -> Self {
        Self {
            peer,
            steps,
            open: Default::default(),
        }
    }
}

impl StepExecutor for FlowdStepExecutor<'_> {
    fn run(&self, req: &StepRequest) -> StepOutcome {
        let Some(ms) = self.steps.get(req.deployment) else {
            return StepOutcome::Fatal(format!(
                "deployment `{}` has no pinned manifest step",
                req.deployment
            ));
        };
        let key = format!("{}/{}/{}", req.execution, req.node, req.attempt);
        let begun = match self
            .peer
            .begin_execution(&ms.manifest_digest, &format!("{key}/begin"))
        {
            Ok(b) => b,
            Err(PeerError::Unreachable(m)) => return StepOutcome::Retryable(m),
            Err(PeerError::Refused(m)) => return StepOutcome::Fatal(m),
        };
        // The pin: flowd must have resolved exactly the manifest the graph named, and the step must be required.
        if begun.resolved_manifest_digest != ms.manifest_digest
            || !begun.required_step_ids.contains(&ms.step_id)
        {
            let _ = self.peer.cancel_execution(&begun.execution_id);
            return StepOutcome::Fatal(
                "flowd resolved a different manifest or step than the graph pinned".into(),
            );
        }
        self.open
            .lock()
            .unwrap()
            .entry(req.execution.into())
            .or_default()
            .push(begun.execution_id.clone());
        let r = self
            .peer
            .submit_step(&begun.execution_id, &ms.step_id, &format!("{key}/step"));
        self.open
            .lock()
            .unwrap()
            .entry(req.execution.into())
            .or_default()
            .retain(|e| e != &begun.execution_id);
        match r {
            Ok(StepResult { exit_code: 0, .. }) => StepOutcome::Acknowledged,
            Ok(StepResult { exit_code, .. }) => StepOutcome::Retryable(format!("exit {exit_code}")),
            // A lost reply after admission is not safe to repeat blindly: the key makes a repeat a lookup.
            Err(PeerError::Unreachable(m)) => StepOutcome::Retryable(m),
            Err(PeerError::Refused(m)) => StepOutcome::Fatal(m),
        }
    }
    fn cancel(&self, execution: &str) {
        let ids: Vec<String> = self
            .open
            .lock()
            .unwrap()
            .get(execution)
            .cloned()
            .unwrap_or_default();
        for id in ids {
            if self.peer.cancel_execution(&id).is_ok() {
                self.open
                    .lock()
                    .unwrap()
                    .entry(execution.into())
                    .or_default()
                    .retain(|e| e != &id);
            }
        }
    }
    fn active_children(&self, execution: &str) -> usize {
        self.open.lock().unwrap().get(execution).map_or(0, Vec::len)
    }
}
