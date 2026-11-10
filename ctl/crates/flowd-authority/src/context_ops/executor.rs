//! Bounded execution of one leased step (`ctx-executor-budgets`,
//! `docs/contextctl/architecture.md` §§7.1, 8.2, 10).
//!
//! The runtime ([`super::runtime`]) leases a step to an executor and accepts
//! its report. This module is the part in between that enforces what the plan
//! declared, for any executor adapter behind the [`ContextStepExecutor`] trait:
//!
//! - **Budgets.** Input bytes are checked before the executor runs at all, so
//!   an oversize input spends nothing. Wall time is a deadline the runner
//!   enforces from outside (an executor that ignores its cancel token is
//!   abandoned, not trusted); output bytes, tokens, model calls and cost are
//!   checked against what the executor reports through its [`Meter`]. A step
//!   that exceeds any of them, fails, is cancelled or times out is reported
//!   with no output digest, so it can never become an accepted candidate.
//! - **Scoped authority.** What an executor may hold (credentials, tools,
//!   egress) is a [`Grants`] the server intersects with a per-capability
//!   [`GrantPolicy`]; a request for more is refused before anything runs.
//! - **Server-assigned input envelopes.** The runner, never the executor,
//!   builds the [`InputEnvelope`]: operation, step, the lease's fencing token,
//!   the pinned snapshot and the digest of every input. The envelope and the
//!   output digest are retained together in the [`CandidateStore`].
//! - **Trust in inputs.** An executor confined to the envelope's inputs gives
//!   an [`InputTrust::EnforcedInput`] attestation. An external agent gives
//!   only an assertion, and its ambient knowledge is recorded as unknown.
//!
//! Nothing here can publish knowledge: a retained candidate is evidence for
//! contextctl's acceptance (`ctx-operation-publication`), which this module
//! neither performs nor bypasses.

use super::runtime::{ContextOperationRuntime, RuntimeError};
use super::state::{InputSnapshotRef, Lease, OperationState, Usage};
use super::StepBudget;
use forge_flow_model::types::StepConclusion;
use forge_flowd_protocol::OperationId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// --- trust ------------------------------------------------------------

/// What an input attestation is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputTrust {
    /// The executor could read only the envelope's inputs: the runtime's own
    /// confinement is the evidence.
    EnforcedInput,
    /// An external agent says it used only the envelope's inputs. Nothing
    /// stops it knowing more, so its ambient knowledge is unknown.
    ExternalAssertion,
}

impl InputTrust {
    pub fn ambient_knowledge_known(self) -> bool {
        matches!(self, InputTrust::EnforcedInput)
    }

    pub fn label(self) -> &'static str {
        match self {
            InputTrust::EnforcedInput => {
                "enforced input: the executor could read only the envelope"
            }
            InputTrust::ExternalAssertion => {
                "external assertion: ambient knowledge unknown, not evidence of independence"
            }
        }
    }
}

// --- envelope ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputItem {
    pub name: String,
    pub digest: String,
    pub bytes: u64,
}

/// What the server tells an executor it may use, with the lease's token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEnvelope {
    pub operation_id: OperationId,
    pub step_id: String,
    /// The lease's fencing token: a submission under any other is refused.
    pub fence: u64,
    pub snapshot: InputSnapshotRef,
    pub inputs: Vec<InputItem>,
    pub trust: InputTrust,
    /// Digest of the fields above.
    pub digest: String,
}

impl InputEnvelope {
    fn build(
        operation_id: OperationId,
        step_id: &str,
        fence: u64,
        snapshot: &InputSnapshotRef,
        inputs: Vec<InputItem>,
        trust: InputTrust,
    ) -> Self {
        let mut e = InputEnvelope {
            operation_id,
            step_id: step_id.to_string(),
            fence,
            snapshot: snapshot.clone(),
            inputs,
            trust,
            digest: String::new(),
        };
        e.digest = sha256_hex(&serde_json::to_vec(&e).unwrap_or_default());
        e
    }
}

/// One input's bytes, as the caller supplies them to the runner.
#[derive(Debug, Clone)]
pub struct StepInput {
    pub name: String,
    pub bytes: Vec<u8>,
}

// --- grants -----------------------------------------------------------

/// A credential value that never prints.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// What one step's executor may hold. Names are the scope; values exist only
/// for credentials, and never print.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants {
    pub credentials: BTreeMap<String, Secret>,
    pub tools: BTreeSet<String>,
    /// Hosts the executor may reach. Empty means no network at all.
    pub egress: BTreeSet<String>,
}

impl Grants {
    /// Every credential value, for redacting text that might echo one.
    pub fn secrets(&self) -> Vec<&str> {
        self.credentials
            .values()
            .map(Secret::expose)
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Replace every occurrence of every secret in `text`.
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "[redacted]");
        }
    }
    out
}

/// The most each executor capability may be granted.
#[derive(Debug, Clone, Default)]
pub struct GrantPolicy {
    allowed: BTreeMap<String, AllowedGrants>,
}

#[derive(Debug, Clone, Default)]
pub struct AllowedGrants {
    pub credentials: BTreeSet<String>,
    pub tools: BTreeSet<String>,
    pub egress: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRefusal {
    pub capability: String,
    pub kind: &'static str,
    pub name: String,
}

impl std::fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "capability {:?} may not be granted {} {:?}",
            self.capability, self.kind, self.name
        )
    }
}

impl GrantPolicy {
    pub fn allow(&mut self, capability: &str, allowed: AllowedGrants) {
        self.allowed.insert(capability.to_string(), allowed);
    }

    /// `requested` if it is within what `capability` may hold; otherwise the
    /// first thing it asked for beyond that.
    pub fn scope(&self, capability: &str, requested: &Grants) -> Result<Grants, GrantRefusal> {
        let none = AllowedGrants::default();
        let allowed = self.allowed.get(capability).unwrap_or(&none);
        let refuse = |kind: &'static str, name: &str| GrantRefusal {
            capability: capability.to_string(),
            kind,
            name: name.to_string(),
        };
        if let Some(n) = requested
            .credentials
            .keys()
            .find(|n| !allowed.credentials.contains(*n))
        {
            return Err(refuse("credential", n));
        }
        if let Some(n) = requested.tools.iter().find(|n| !allowed.tools.contains(*n)) {
            return Err(refuse("tool", n));
        }
        if let Some(n) = requested
            .egress
            .iter()
            .find(|n| !allowed.egress.contains(*n))
        {
            return Err(refuse("egress", n));
        }
        Ok(requested.clone())
    }
}

// --- meter and cancellation -------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    WallTime,
    InputBytes,
    OutputBytes,
    Tokens,
    ModelCalls,
    Cost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetExceeded {
    pub kind: BudgetKind,
    pub limit: u64,
    pub attempted: u64,
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} budget exceeded: {} attempted, {} allowed",
            self.kind, self.attempted, self.limit
        )
    }
}

#[derive(Debug, Default)]
struct MeterState {
    usage: Usage,
    exceeded: Option<BudgetExceeded>,
}

/// What an executor spends against its step's budget. Cloneable: the runner
/// keeps a handle to read the total after the executor returns, or is
/// abandoned.
#[derive(Clone)]
pub struct Meter {
    budget: StepBudget,
    state: Arc<Mutex<MeterState>>,
}

impl Meter {
    /// A meter against `budget`. The runner makes one per step; adapters'
    /// own tests make one to call `execute` directly.
    pub fn new(budget: StepBudget) -> Self {
        Meter {
            budget,
            state: Arc::new(Mutex::new(MeterState::default())),
        }
    }

    /// Account one model call. Refused (and remembered) when it would pass the
    /// call, token or cost budget; the call must not be made.
    pub fn charge_model_call(&self, tokens: u64, cost_units: u64) -> Result<(), BudgetExceeded> {
        let mut s = self.state.lock().unwrap();
        let checks = [
            (
                BudgetKind::ModelCalls,
                s.usage.model_calls + 1,
                self.budget.model_calls,
            ),
            (
                BudgetKind::Tokens,
                s.usage.tokens + tokens,
                self.budget.tokens,
            ),
            (
                BudgetKind::Cost,
                s.usage.cost_units + cost_units,
                self.budget.cost_units,
            ),
        ];
        for (kind, attempted, limit) in checks {
            if attempted > limit {
                let e = BudgetExceeded {
                    kind,
                    limit,
                    attempted,
                };
                s.exceeded.get_or_insert(e);
                return Err(e);
            }
        }
        s.usage.model_calls += 1;
        s.usage.tokens += tokens;
        s.usage.cost_units += cost_units;
        Ok(())
    }

    pub fn usage(&self) -> Usage {
        self.state.lock().unwrap().usage
    }

    pub fn exceeded(&self) -> Option<BudgetExceeded> {
        self.state.lock().unwrap().exceeded
    }
}

/// Cooperative cancellation: set by the runner on cancellation or timeout.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

// --- the executor boundary --------------------------------------------

/// Everything an executor is given. It is the whole of its authority.
pub struct StepRequest<'a> {
    pub envelope: &'a InputEnvelope,
    pub inputs: &'a [StepInput],
    pub grants: &'a Grants,
    pub budget: &'a StepBudget,
}

#[derive(Debug)]
pub enum ExecFailure {
    Failed(String),
    Budget(BudgetExceeded),
    Cancelled,
}

/// An executor adapter: a confined command, a model call, an external agent.
pub trait ContextStepExecutor: Send + Sync {
    /// The capability the plan step names (`executor_capability`).
    fn capability(&self) -> &str;
    /// What an attestation from this executor is worth.
    fn trust(&self) -> InputTrust;
    fn execute(
        &self,
        request: &StepRequest<'_>,
        meter: &Meter,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, ExecFailure>;
}

// --- retained candidates ----------------------------------------------

/// What is kept for a successful step: the output's digest with the envelope
/// and usage it was produced under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedCandidate {
    pub digest: String,
    pub bytes: u64,
    pub envelope: InputEnvelope,
    pub usage: Usage,
}

pub struct CandidateStore {
    dir: PathBuf,
}

impl CandidateStore {
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(CandidateStore {
            dir: dir.to_path_buf(),
        })
    }

    fn bytes_path(&self, digest: &str) -> PathBuf {
        self.dir.join(format!("{digest}.bin"))
    }

    /// Keyed by the operation as well as the fence: two operations whose
    /// outputs happen to be identical under the same fence number are two
    /// candidates, and neither may overwrite the other's record.
    fn meta_path(&self, digest: &str, operation: OperationId, fence: u64) -> PathBuf {
        self.dir
            .join(format!("{digest}.fence-{fence}.op-{operation}.json"))
    }

    fn retain(&self, output: &[u8], candidate: &RetainedCandidate) -> std::io::Result<()> {
        let bytes = self.bytes_path(&candidate.digest);
        write_atomic(&bytes, output)?;
        write_atomic(
            &self.meta_path(
                &candidate.digest,
                candidate.envelope.operation_id,
                candidate.envelope.fence,
            ),
            &serde_json::to_vec_pretty(candidate).map_err(std::io::Error::other)?,
        )
    }

    /// Remove a retained candidate. Its bytes go with it unless another
    /// submission still names them.
    pub fn discard(&self, candidate: &RetainedCandidate) {
        let _ = std::fs::remove_file(self.meta_path(
            &candidate.digest,
            candidate.envelope.operation_id,
            candidate.envelope.fence,
        ));
        // The bytes are content-addressed; drop them only if no other
        // submission still names them.
        let still_named = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&format!("{}.fence-", candidate.digest))
                })
            })
            .unwrap_or(false);
        if !still_named {
            let _ = std::fs::remove_file(self.bytes_path(&candidate.digest));
        }
    }

    /// The retained output, verified against its digest.
    pub fn read(&self, digest: &str) -> Option<Vec<u8>> {
        let bytes = std::fs::read(self.bytes_path(digest)).ok()?;
        (sha256_hex(&bytes) == digest).then_some(bytes)
    }

    /// Every retained candidate record.
    pub fn list(&self) -> Vec<RetainedCandidate> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.contains(".fence-") && name.ends_with(".json") {
                    if let Ok(text) = std::fs::read(e.path()) {
                        if let Ok(c) = serde_json::from_slice::<RetainedCandidate>(&text) {
                            out.push(c);
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| (&a.digest, a.envelope.fence).cmp(&(&b.digest, b.envelope.fence)));
        out
    }

    /// The retained record for a digest `operation` submitted under `fence`.
    pub fn record(
        &self,
        digest: &str,
        operation: OperationId,
        fence: u64,
    ) -> Option<RetainedCandidate> {
        let text = std::fs::read(self.meta_path(digest, operation, fence)).ok()?;
        serde_json::from_slice(&text).ok()
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

// --- the runner -------------------------------------------------------

#[derive(Debug)]
pub enum RunError {
    Runtime(RuntimeError),
    Io(std::io::Error),
    Grant(GrantRefusal),
    /// The executor's capability is not the one the plan step names.
    CapabilityMismatch {
        step: String,
        plan: String,
        executor: String,
    },
    /// The operation is not running, or not at a step.
    NotRunning(String),
    /// An input the plan step does not name.
    UngrantedInput(String),
    /// An input was withdrawn by a purge; the step was not started.
    InputWithdrawn,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Runtime(e) => write!(f, "{e}"),
            RunError::Io(e) => write!(f, "io: {e}"),
            RunError::Grant(g) => write!(f, "{g}"),
            RunError::CapabilityMismatch {
                step,
                plan,
                executor,
            } => write!(
                f,
                "step {step} needs executor capability {plan:?}; this executor is {executor:?}"
            ),
            RunError::NotRunning(why) => write!(f, "operation is not running a step: {why}"),
            RunError::UngrantedInput(n) => write!(f, "input {n:?} is not one the plan step grants"),
            RunError::InputWithdrawn => {
                write!(f, "an input has been withdrawn; the step was not started")
            }
        }
    }
}

impl std::error::Error for RunError {}

impl From<RuntimeError> for RunError {
    fn from(e: RuntimeError) -> Self {
        RunError::Runtime(e)
    }
}
impl From<std::io::Error> for RunError {
    fn from(e: std::io::Error) -> Self {
        RunError::Io(e)
    }
}

/// How a run of one step ended.
// A run is returned once per step, never stored in bulk, so the size gap
// between the variants costs nothing worth a box on every consumer.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum StepRun {
    /// Reported to the runtime. `retained` is set only for a success.
    Reported {
        state: OperationState,
        conclusion: StepConclusion,
        retained: Option<RetainedCandidate>,
        /// Why a failed step failed, with every granted secret redacted.
        error: Option<String>,
        usage: Usage,
    },
    /// Cancelled before it finished. Nothing was reported or retained: the
    /// caller finishes the cancellation through the runtime's fence.
    Cancelled { usage: Usage },
}

pub struct ContextStepRunner<'a> {
    pub runtime: &'a ContextOperationRuntime,
    pub store: &'a CandidateStore,
    pub policy: &'a GrantPolicy,
    /// Whether an input's digest has been withdrawn by a purge: a step is not
    /// started on withdrawn content.
    pub withdrawn: Option<&'a dyn Fn(&str) -> bool>,
    /// How long, after cancelling, a runner waits for a cooperative executor
    /// before abandoning it.
    pub grace: Duration,
}

impl<'a> ContextStepRunner<'a> {
    pub fn new(
        runtime: &'a ContextOperationRuntime,
        store: &'a CandidateStore,
        policy: &'a GrantPolicy,
    ) -> Self {
        ContextStepRunner {
            runtime,
            store,
            policy,
            withdrawn: None,
            grace: Duration::from_millis(500),
        }
    }

    /// Run the step the operation is leased on, under `lease`.
    // Every argument is a distinct fact the caller owns (identity, lease,
    // executor, inputs, grants, cancellation, clock); a bundle struct would
    // only rename them.
    #[allow(clippy::too_many_arguments)]
    pub fn run_step(
        &self,
        id: OperationId,
        lease: &Lease,
        executor: Arc<dyn ContextStepExecutor>,
        inputs: Vec<StepInput>,
        requested: &Grants,
        cancel: &CancelToken,
        now: u64,
    ) -> Result<StepRun, RunError> {
        let record = self
            .runtime
            .get(id)
            .ok_or(RunError::Runtime(RuntimeError::UnknownOperation(id)))?;
        let step_id = match &record.state {
            OperationState::Running { step } => step.clone(),
            other => return Err(RunError::NotRunning(other.name().to_string())),
        };
        if record.last_fence != lease.fence {
            return Err(RunError::Runtime(RuntimeError::FenceSuperseded {
                presented: lease.fence,
                current: record.last_fence,
            }));
        }
        let plan_step = record
            .plan
            .step(&step_id)
            .ok_or_else(|| RunError::Runtime(RuntimeError::UnknownStep(step_id.clone())))?
            .clone();
        if plan_step.executor_capability != executor.capability() {
            return Err(RunError::CapabilityMismatch {
                step: step_id,
                plan: plan_step.executor_capability,
                executor: executor.capability().to_string(),
            });
        }
        let grants = self
            .policy
            .scope(&plan_step.executor_capability, requested)
            .map_err(RunError::Grant)?;
        if let Some(extra) = inputs.iter().find(|i| !plan_step.inputs.contains(&i.name)) {
            return Err(RunError::UngrantedInput(extra.name.clone()));
        }
        if let Some(withdrawn) = self.withdrawn {
            if inputs.iter().any(|i| withdrawn(&sha256_hex(&i.bytes))) {
                return Err(RunError::InputWithdrawn);
            }
        }
        let envelope = InputEnvelope::build(
            id,
            &step_id,
            lease.fence,
            &record.input_snapshot,
            inputs
                .iter()
                .map(|i| InputItem {
                    name: i.name.clone(),
                    digest: sha256_hex(&i.bytes),
                    bytes: i.bytes.len() as u64,
                })
                .collect(),
            executor.trust(),
        );
        let budget = plan_step.budget.clone();
        let secrets: Vec<String> = grants.secrets().iter().map(|s| s.to_string()).collect();
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();

        // Nothing is spent until the inputs are within budget.
        let input_total: u64 = inputs.iter().map(|i| i.bytes.len() as u64).sum();
        if input_total > budget.input_bytes {
            let why = BudgetExceeded {
                kind: BudgetKind::InputBytes,
                limit: budget.input_bytes,
                attempted: input_total,
            };
            return self.report_failure(
                id,
                lease,
                StepConclusion::Failure,
                Usage {
                    input_bytes: input_total,
                    ..Usage::default()
                },
                format!("{why}; the executor was not started"),
                now,
                &secret_refs,
            );
        }

        let meter = Meter::new(budget.clone());
        let started = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let (meter, cancel) = (meter.clone(), cancel.clone());
            let (budget, envelope, grants) = (budget.clone(), envelope.clone(), grants.clone());
            let executor = Arc::clone(&executor);
            std::thread::spawn(move || {
                let request = StepRequest {
                    envelope: &envelope,
                    inputs: &inputs,
                    grants: &grants,
                    budget: &budget,
                };
                let _ = tx.send(executor.execute(&request, &meter, &cancel));
            });
        }
        let wall = Duration::from_secs(budget.wall_time_secs);
        let mut timed_out = false;
        let mut cancelled = false;
        let result = loop {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(r) => break Some(r),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Some(Err(ExecFailure::Failed("executor panicked".into())))
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            let fenced = matches!(
                self.runtime.get(id).map(|r| r.state),
                Some(OperationState::CancelRequested { .. })
            );
            if cancel.is_cancelled() || fenced {
                cancelled = true;
            } else if started.elapsed() >= wall {
                timed_out = true;
            }
            if cancelled || timed_out {
                cancel.cancel();
                // A cooperative executor returns; one that does not is
                // abandoned, and its late answer goes nowhere.
                break rx.recv_timeout(self.grace).ok();
            }
        };
        let mut usage = meter.usage();
        usage.wall_time_secs = started.elapsed().as_secs();
        usage.input_bytes = input_total;

        if cancelled {
            return Ok(StepRun::Cancelled { usage });
        }
        if timed_out {
            let why = BudgetExceeded {
                kind: BudgetKind::WallTime,
                limit: budget.wall_time_secs,
                attempted: usage.wall_time_secs.max(budget.wall_time_secs),
            };
            return self.report_failure(
                id,
                lease,
                StepConclusion::TimedOut,
                usage,
                why.to_string(),
                now,
                &secret_refs,
            );
        }
        match result {
            Some(Ok(output)) => {
                usage.output_bytes = output.len() as u64;
                if let Some(over) = meter.exceeded() {
                    // The executor made a call it was refused and returned
                    // anyway: its output is not trusted.
                    return self.report_failure(
                        id,
                        lease,
                        StepConclusion::Failure,
                        usage,
                        over.to_string(),
                        now,
                        &secret_refs,
                    );
                }
                if output.len() as u64 > budget.output_bytes {
                    let over = BudgetExceeded {
                        kind: BudgetKind::OutputBytes,
                        limit: budget.output_bytes,
                        attempted: output.len() as u64,
                    };
                    return self.report_failure(
                        id,
                        lease,
                        StepConclusion::Failure,
                        usage,
                        over.to_string(),
                        now,
                        &secret_refs,
                    );
                }
                let candidate = RetainedCandidate {
                    digest: sha256_hex(&output),
                    bytes: output.len() as u64,
                    envelope,
                    usage,
                };
                self.store.retain(&output, &candidate)?;
                match self.runtime.report_step(
                    id,
                    lease.fence,
                    StepConclusion::Success,
                    Some(candidate.digest.clone()),
                    usage,
                    now,
                ) {
                    Ok(state) => Ok(StepRun::Reported {
                        state,
                        conclusion: StepConclusion::Success,
                        retained: Some(candidate),
                        error: None,
                        usage,
                    }),
                    Err(e) => {
                        // A superseded or fenced lease cannot publish: what
                        // was retained for it goes with it.
                        self.store.discard(&candidate);
                        Err(RunError::Runtime(e))
                    }
                }
            }
            Some(Err(ExecFailure::Budget(over))) => self.report_failure(
                id,
                lease,
                StepConclusion::Failure,
                usage,
                over.to_string(),
                now,
                &secret_refs,
            ),
            Some(Err(ExecFailure::Failed(why))) => self.report_failure(
                id,
                lease,
                StepConclusion::Failure,
                usage,
                why,
                now,
                &secret_refs,
            ),
            Some(Err(ExecFailure::Cancelled)) => Ok(StepRun::Cancelled { usage }),
            None => self.report_failure(
                id,
                lease,
                StepConclusion::Interrupted,
                usage,
                "the executor did not return after it was cancelled and was abandoned".into(),
                now,
                &secret_refs,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn report_failure(
        &self,
        id: OperationId,
        lease: &Lease,
        conclusion: StepConclusion,
        usage: Usage,
        error: String,
        now: u64,
        secrets: &[&str],
    ) -> Result<StepRun, RunError> {
        let state =
            self.runtime
                .report_step(id, lease.fence, conclusion.clone(), None, usage, now)?;
        Ok(StepRun::Reported {
            state,
            conclusion,
            retained: None,
            error: Some(redact(&error, secrets)),
            usage,
        })
    }
}
