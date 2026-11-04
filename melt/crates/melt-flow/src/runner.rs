//! The graph runner: validation, bounded execution, approval, cancellation and restart.
//!
//! First subset: acyclic graphs of `Workload`, `HumanApproval` and `Join` nodes. Anything else refuses with
//! `FlowError::Refused` before any step runs. No conditionals, loops, dynamic fan-out, sub-graphs or timers.
use crate::graph::{ActionIntent, GraphIntent, NodeIntent};
use crate::journal::{Event, Journal, JournalError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const MAX_NODES: usize = 64;
pub const MAX_ATTEMPTS: u64 = 5;

#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);
impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct StepRequest<'a> {
    pub execution: &'a str,
    pub node: &'a str,
    pub attempt: u64,
    pub deployment: &'a str,
    /// Stable across retries and restarts. The executor deduplicates the effect on it.
    pub effect_key: &'a str,
    pub lease: &'a Lease,
    pub cancel: &'a CancelToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Acknowledged,
    Retryable(String),
    Fatal(String),
    Cancelled,
}

/// Runs one pinned step. The production adapter is a `melt-runtime` provider job (not built in this feature).
pub trait StepExecutor: Sync {
    fn run(&self, req: &StepRequest) -> StepOutcome;
    /// Stop every child of the execution. Called on cancel.
    fn cancel(&self, execution: &str);
    /// Children of the execution still alive. The runner refuses to report a clean cancel while this is not zero.
    fn active_children(&self, execution: &str) -> usize;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub id: String,
    /// `execution/node`: a lease is never shared between nodes.
    pub scope: String,
}

/// Scoped, short-lived credentials. `lease_broker::LeaseBroker` adapts the melt-cred lease store. Wiring it into
/// the credential orchestration of `melt-runtime` is not built.
pub trait CredentialBroker: Sync {
    fn lease(&self, scope: &str, deployment: &str) -> Result<Lease, String>;
    fn revoke(&self, lease: &Lease);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalGrant {
    pub action_digest: [u8; 32],
    pub artifact_digest: [u8; 32],
    pub environment: String,
    pub approver: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Pending,
    Granted(ApprovalGrant),
    Denied,
}

/// Explicit approval authority. Approval is never inferred from a step output or a string.
pub trait ApprovalSource: Sync {
    fn decide(&self, execution: &str, node: &NodeIntent) -> ApprovalDecision;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub execution: String,
    pub node: String,
    pub name: &'static str,
    pub attempt: u64,
    /// Never carries credential material.
    pub detail: String,
}
pub trait Telemetry: Sync {
    fn span(&self, span: Span);
}

pub struct Ports<'a> {
    pub executor: &'a dyn StepExecutor,
    pub credentials: &'a dyn CredentialBroker,
    pub approvals: &'a dyn ApprovalSource,
    pub telemetry: &'a dyn Telemetry,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FlowError {
    Refused(String),
    Journal(JournalError),
    /// Cancel returned while children of the execution were still alive.
    ChildCleanupLost(usize),
}
impl From<JournalError> for FlowError {
    fn from(e: JournalError) -> Self {
        FlowError::Journal(e)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunState {
    Completed,
    /// Pending approvals. A later `run` with the same journal continues.
    Waiting(Vec<String>),
    Cancelled,
    Failed {
        node: String,
        reason: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunReport {
    pub state: RunState,
    pub done: Vec<String>,
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn refuse<T>(m: impl Into<String>) -> Result<T, FlowError> {
    Err(FlowError::Refused(m.into()))
}

/// Refuse any graph outside the first subset.
pub fn validate(g: &GraphIntent) -> Result<(), FlowError> {
    if g.nodes.is_empty() || g.nodes.len() > MAX_NODES {
        return refuse(format!("graph needs 1..={MAX_NODES} nodes"));
    }
    if !ident_ok(&g.cancellation_id) {
        return refuse("cancellation_id is not a plain identifier");
    }
    let mut ids = BTreeSet::new();
    let mut effects = BTreeSet::new();
    for n in &g.nodes {
        if !ident_ok(&n.id) || !ids.insert(n.id.as_str()) {
            return refuse(format!("node id `{}` is invalid or duplicated", n.id));
        }
        if n.attempts.get() > MAX_ATTEMPTS {
            return refuse(format!(
                "node `{}` asks for more than {MAX_ATTEMPTS} attempts",
                n.id
            ));
        }
        let mut seen = BTreeSet::new();
        if !n.needs.iter().all(|d| seen.insert(d)) {
            return refuse(format!("node `{}` repeats a dependency", n.id));
        }
        match &n.action {
            ActionIntent::Workload {
                deployment,
                effect_key,
            } => {
                if !ident_ok(deployment)
                    || !ident_ok(effect_key)
                    || !effects.insert(effect_key.as_str())
                {
                    return refuse(format!(
                        "node `{}` has a bad deployment or a shared effect key",
                        n.id
                    ));
                }
                if n.attempts.get() > 1 && effect_key.is_empty() {
                    return refuse("retries need an effect key");
                }
            }
            ActionIntent::HumanApproval {
                action_digest,
                artifact_digest,
                environment,
            } => {
                if *action_digest == [0; 32]
                    || *artifact_digest == [0; 32]
                    || !ident_ok(environment)
                {
                    return refuse(format!(
                        "approval `{}` is not pinned to an action, artifact and environment",
                        n.id
                    ));
                }
                if n.attempts.get() != 1 {
                    return refuse("an approval is not retried");
                }
            }
            ActionIntent::Join => {
                if n.needs.len() < 2 {
                    return refuse(format!("join `{}` needs at least two inputs", n.id));
                }
            }
        }
    }
    for n in &g.nodes {
        if let Some(d) = n.needs.iter().find(|d| !ids.contains(d.as_str())) {
            return refuse(format!("node `{}` needs unknown node `{d}`", n.id));
        }
    }
    // Kahn: refuse cycles.
    let mut left: BTreeMap<&str, usize> = g
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n.needs.len()))
        .collect();
    let mut ready: Vec<&str> = left
        .iter()
        .filter(|(_, c)| **c == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut visited = 0;
    while let Some(id) = ready.pop() {
        visited += 1;
        for n in g.nodes.iter().filter(|n| n.needs.iter().any(|d| d == id)) {
            let c = left.get_mut(n.id.as_str()).expect("known node");
            *c -= 1;
            if *c == 0 {
                ready.push(n.id.as_str());
            }
        }
    }
    if visited != g.nodes.len() {
        return refuse("graph has a cycle");
    }
    Ok(())
}

/// Run or resume `execution`. State lives in the journal. A pending approval returns `Waiting`.
pub fn run<J: Journal + ?Sized>(
    g: &GraphIntent,
    execution: &str,
    cancel: &CancelToken,
    ports: &Ports,
    journal: &mut J,
) -> Result<RunReport, FlowError> {
    validate(g)?;
    if !ident_ok(execution) {
        return refuse("execution id is not a plain identifier");
    }
    journal.bind(execution, &g.digest)?;
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut used: BTreeMap<String, u64> = BTreeMap::new();
    let mut was_cancelled = false;
    for ev in journal.replay()? {
        match ev {
            Event::Started { node, attempt } => {
                let u = used.entry(node).or_default();
                *u = (*u).max(attempt);
            }
            Event::Done { node } => {
                done.insert(node);
            }
            Event::Cancelled => was_cancelled = true,
        }
    }
    let span = |node: &str, name: &'static str, attempt: u64, detail: String| {
        ports.telemetry.span(Span {
            execution: execution.into(),
            node: node.into(),
            name,
            attempt,
            detail,
        })
    };
    let finish_cancel =
        |journal: &mut J, done: &BTreeSet<String>| -> Result<RunReport, FlowError> {
            ports.executor.cancel(execution);
            let alive = ports.executor.active_children(execution);
            if alive > 0 {
                return Err(FlowError::ChildCleanupLost(alive));
            }
            if !was_cancelled {
                journal.append(Event::Cancelled)?;
            }
            span("", "flow.cancelled", 0, g.cancellation_id.clone());
            Ok(RunReport {
                state: RunState::Cancelled,
                done: done.iter().cloned().collect(),
            })
        };
    if was_cancelled {
        return finish_cancel(journal, &done);
    }
    loop {
        if cancel.is_cancelled() {
            return finish_cancel(journal, &done);
        }
        let ready: Vec<&NodeIntent> = g
            .nodes
            .iter()
            .filter(|n| !done.contains(&n.id) && n.needs.iter().all(|d| done.contains(d)))
            .collect();
        if ready.is_empty() {
            let report = RunReport {
                state: RunState::Completed,
                done: done.iter().cloned().collect(),
            };
            span("", "flow.completed", 0, String::new());
            return Ok(report);
        }
        let mut progressed = false;
        let mut waiting = Vec::new();
        let mut workloads = Vec::new();
        for n in ready {
            match &n.action {
                ActionIntent::Join => {
                    journal.append(Event::Done { node: n.id.clone() })?;
                    done.insert(n.id.clone());
                    span(&n.id, "flow.join", 0, String::new());
                    progressed = true;
                }
                ActionIntent::HumanApproval {
                    action_digest,
                    artifact_digest,
                    environment,
                } => {
                    match ports.approvals.decide(execution, n) {
                        ApprovalDecision::Pending => waiting.push(n.id.clone()),
                        ApprovalDecision::Denied => {
                            span(&n.id, "flow.approval.denied", 0, String::new());
                            return Ok(RunReport {
                                state: RunState::Failed {
                                    node: n.id.clone(),
                                    reason: "approval denied".into(),
                                },
                                done: done.iter().cloned().collect(),
                            });
                        }
                        ApprovalDecision::Granted(grant) => {
                            // The grant must name exactly what the graph pinned. Anything else is a bypass attempt.
                            if grant.action_digest != *action_digest
                                || grant.artifact_digest != *artifact_digest
                                || grant.environment != *environment
                                || !ident_ok(&grant.approver)
                            {
                                span(&n.id, "flow.approval.mismatch", 0, String::new());
                                return refuse(format!(
                                    "approval for `{}` does not match its pinned digests",
                                    n.id
                                ));
                            }
                            journal.append(Event::Done { node: n.id.clone() })?;
                            done.insert(n.id.clone());
                            span(
                                &n.id,
                                "flow.approval.granted",
                                0,
                                format!("approver={}", grant.approver),
                            );
                            progressed = true;
                        }
                    }
                }
                ActionIntent::Workload { .. } => workloads.push(n),
            }
        }
        if !workloads.is_empty() {
            progressed = true;
            let shared = Mutex::new(&mut *journal);
            let results: Vec<(String, Result<StepOutcome, FlowError>)> = std::thread::scope(|s| {
                let hs: Vec<_> = workloads
                    .iter()
                    .map(|n| {
                        let shared = &shared;
                        let first = used.get(&n.id).copied().unwrap_or(0);
                        let h =
                            s.spawn(move || run_node(n, execution, first, cancel, ports, shared));
                        (n.id.clone(), h)
                    })
                    .collect();
                hs.into_iter()
                    .map(|(id, h)| (id, h.join().expect("node thread")))
                    .collect()
            });
            let mut failed = None;
            for (id, r) in results {
                match r? {
                    StepOutcome::Acknowledged => {
                        done.insert(id);
                    }
                    StepOutcome::Cancelled => cancel.cancel(),
                    StepOutcome::Retryable(m) | StepOutcome::Fatal(m) => {
                        failed.get_or_insert((id, m));
                    }
                }
            }
            if cancel.is_cancelled() {
                continue;
            }
            if let Some((node, reason)) = failed {
                return Ok(RunReport {
                    state: RunState::Failed { node, reason },
                    done: done.iter().cloned().collect(),
                });
            }
        }
        if !progressed {
            return Ok(RunReport {
                state: RunState::Waiting(waiting),
                done: done.iter().cloned().collect(),
            });
        }
    }
}

/// One workload with a bounded retry loop. Lease, run, revoke, and a `Done` event only after the acknowledgement.
fn run_node<J: Journal + ?Sized>(
    n: &NodeIntent,
    execution: &str,
    used: u64,
    cancel: &CancelToken,
    ports: &Ports,
    journal: &Mutex<&mut J>,
) -> Result<StepOutcome, FlowError> {
    let ActionIntent::Workload {
        deployment,
        effect_key,
    } = &n.action
    else {
        unreachable!("workloads only")
    };
    let max = n.attempts.get();
    let span = |name: &'static str, attempt: u64, detail: String| {
        ports.telemetry.span(Span {
            execution: execution.into(),
            node: n.id.clone(),
            name,
            attempt,
            detail,
        })
    };
    let mut last = StepOutcome::Fatal("retry bound exhausted by earlier attempts".into());
    for attempt in used + 1..=max {
        if cancel.is_cancelled() {
            return Ok(StepOutcome::Cancelled);
        }
        journal.lock().expect("journal").append(Event::Started {
            node: n.id.clone(),
            attempt,
        })?;
        let lease = match ports
            .credentials
            .lease(&format!("{execution}/{}", n.id), deployment)
        {
            Ok(l) => l,
            Err(e) => return Ok(StepOutcome::Fatal(format!("credential lease refused: {e}"))),
        };
        span("flow.step.start", attempt, format!("lease={}", lease.id));
        let out = ports.executor.run(&StepRequest {
            execution,
            node: &n.id,
            attempt,
            deployment,
            effect_key,
            lease: &lease,
            cancel,
        });
        ports.credentials.revoke(&lease);
        span("flow.step.end", attempt, format!("{out:?}"));
        match out {
            StepOutcome::Acknowledged => {
                journal
                    .lock()
                    .expect("journal")
                    .append(Event::Done { node: n.id.clone() })?;
                return Ok(out);
            }
            StepOutcome::Retryable(_) => last = out,
            other => return Ok(other),
        }
    }
    Ok(match last {
        StepOutcome::Retryable(m) => StepOutcome::Fatal(format!("retries exhausted: {m}")),
        other => other,
    })
}
