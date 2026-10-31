//! Fixture adapters for the runner ports. ADVISORY evidence only: no container, credential host or telemetry store
//! is behind them. The knobs (`dedupe`, `clears_children`) exist so a defeat run can show the acceptance tests notice
//! a repeated effect or lost child cleanup.
use crate::graph::NodeIntent;
use crate::runner::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

pub struct FixtureExecutor {
    /// Count of applied effects per effect key.
    pub effects: Mutex<BTreeMap<String, u32>>,
    /// Retryable failures still to hand out, per node.
    pub fail_times: Mutex<BTreeMap<String, u32>>,
    /// Nodes that fail fatally.
    pub fatal: Mutex<BTreeSet<String>>,
    /// While running this node the executor starts a child, then requests cancel.
    pub cancel_on: Mutex<Option<String>>,
    pub children: Mutex<BTreeMap<String, usize>>,
    /// An acknowledged effect key is applied once (the contract). `false` is the defeat knob.
    pub dedupe: bool,
    /// `cancel` stops children (the contract). `false` is the defeat knob.
    pub clears_children: bool,
}

impl Default for FixtureExecutor {
    fn default() -> Self {
        Self {
            effects: Default::default(),
            fail_times: Default::default(),
            fatal: Default::default(),
            cancel_on: Default::default(),
            children: Default::default(),
            dedupe: true,
            clears_children: true,
        }
    }
}

impl FixtureExecutor {
    pub fn effect_count(&self, key: &str) -> u32 {
        self.effects.lock().unwrap().get(key).copied().unwrap_or(0)
    }
}

impl StepExecutor for FixtureExecutor {
    fn run(&self, req: &StepRequest) -> StepOutcome {
        if self.cancel_on.lock().unwrap().as_deref() == Some(req.node) {
            *self
                .children
                .lock()
                .unwrap()
                .entry(req.execution.into())
                .or_default() += 1;
            req.cancel.cancel();
            return StepOutcome::Cancelled;
        }
        if self.fatal.lock().unwrap().contains(req.node) {
            return StepOutcome::Fatal("fixture fatal".into());
        }
        if let Some(n) = self.fail_times.lock().unwrap().get_mut(req.node) {
            if *n > 0 {
                *n -= 1;
                return StepOutcome::Retryable("fixture transient".into());
            }
        }
        let mut e = self.effects.lock().unwrap();
        let c = e.entry(req.effect_key.into()).or_default();
        if *c == 0 || !self.dedupe {
            *c += 1;
        }
        StepOutcome::Acknowledged
    }
    fn cancel(&self, execution: &str) {
        if self.clears_children {
            self.children.lock().unwrap().remove(execution);
        }
    }
    fn active_children(&self, execution: &str) -> usize {
        self.children
            .lock()
            .unwrap()
            .get(execution)
            .copied()
            .unwrap_or(0)
    }
}

/// Hands out leases scoped to `execution/node`. Fixture signer: no real credential exists.
#[derive(Default)]
pub struct FixtureBroker {
    pub live: Mutex<BTreeSet<String>>,
    pub issued: Mutex<Vec<Lease>>,
    pub refuse: bool,
}
impl CredentialBroker for FixtureBroker {
    fn lease(&self, scope: &str, _deployment: &str) -> Result<Lease, String> {
        if self.refuse {
            return Err("fixture broker refuses".into());
        }
        let mut issued = self.issued.lock().unwrap();
        let l = Lease {
            id: format!("lease-{}", issued.len()),
            scope: scope.into(),
        };
        self.live.lock().unwrap().insert(l.id.clone());
        issued.push(l.clone());
        Ok(l)
    }
    fn revoke(&self, lease: &Lease) {
        self.live.lock().unwrap().remove(&lease.id);
    }
}

/// Approvals keyed by node id. A node with no entry is pending.
#[derive(Default)]
pub struct FixtureApprovals {
    pub decisions: Mutex<BTreeMap<String, ApprovalDecision>>,
}
impl FixtureApprovals {
    pub fn set(&self, node: &str, d: ApprovalDecision) {
        self.decisions.lock().unwrap().insert(node.into(), d);
    }
}
impl ApprovalSource for FixtureApprovals {
    fn decide(&self, _execution: &str, node: &NodeIntent) -> ApprovalDecision {
        self.decisions
            .lock()
            .unwrap()
            .get(&node.id)
            .cloned()
            .unwrap_or(ApprovalDecision::Pending)
    }
}

#[derive(Default)]
pub struct FixtureTelemetry {
    pub spans: Mutex<Vec<Span>>,
}
impl Telemetry for FixtureTelemetry {
    fn span(&self, span: Span) {
        self.spans.lock().unwrap().push(span);
    }
}
