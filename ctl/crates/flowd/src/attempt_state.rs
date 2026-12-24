//! The attempt lifecycle state machine (`attempt-state-machine`; spec:
//! `docs/code-reivew/20260917-134455-astra/02-durability-lifecycle-and-evidence.md`,
//! "Attempt state machine").
//!
//! ## States and the forward path
//!
//! ```text
//! Preparing → Ready(0) → Running(0) → Ready(1) → … → Running(n) → Finalizing → Succeeded
//! ```
//!
//! Every other exit goes through `Stopping(cause)`:
//!
//! ```text
//! {Preparing, Ready, Running, Finalizing, Reconciling} → Stopping(cause)
//! Stopping(cause) → Failed | Cancelled | TimedOut      (termination AND cleanup confirmed)
//! Stopping(cause) → Reconciling                        (termination or cleanup not confirmed)
//! {Running, Finalizing, Ready, Preparing} → Reconciling (runtime fate unknown)
//! Reconciling → Ready(n)                               (only when nothing was running)
//! Reconciling → Stopping(cause) | Unknown              (budget exhausted)
//! Unknown → Stopping(cause)                            (runtime later confirmed gone, or a cancel confirmed it)
//! ```
//!
//! The table is [`check_transition`]; an illegal move is the typed error
//! [`IllegalTransition`]. [`AttemptEngine::advance`] is the only writer: it
//! checks the table, persists the new state, and only then returns so the
//! caller can act on it. **Every transition is durable before its effect.**
//!
//! ## What the uncertainty states guarantee
//!
//! `Reconciling` and `Unknown` never release the project's slot
//! ([`AttemptState::holds_slot`]) and never produce passing evidence
//! ([`AttemptState::may_emit_success`]; the receipt path refuses them). A
//! runtime whose outcome the daemon cannot see — a runner that could not
//! report, a restart mid-step, a container that will not confirm it is
//! gone — sits in `Reconciling` while the reaper probes it; once the
//! reconcile budget is spent with no conclusion the attempt becomes
//! `Unknown` and keeps its slot until its outcome is established. The reaper
//! and every start look at an `Unknown` attempt's runtime again, and a
//! `CancelExecution` asks the supervisor to end it again
//! ([`AttemptEngine::resolve_unknown`]). Once the runtime is confirmed gone
//! the attempt ends as its recorded stop cause says, never as a pass, and the
//! slot is free. While the runtime cannot be confirmed gone the attempt stays
//! `Unknown`, and only the host's operator can end what holds it.
//!
//! ## A failed step ends the whole attempt
//!
//! There is no per-step retry. A non-zero step, a lost step, a deadline,
//! a lapsed lease or a cancellation ends the complete attempt; every step
//! not yet run is marked skipped. A retry is a **new attempt** with a new
//! attempt id, a new slot reservation and a **fresh workspace** — the old
//! workspace is removed as part of confirmed cleanup and is never resumed.
//! On restart an attempt whose start outcome is uncertain is never
//! blindly re-run: a `Running` attempt is adopted into `Reconciling`, and
//! only a `Ready` one (nothing was executing) may continue.
//!
//! ## Runtime supervision hook
//!
//! Confirming termination is a question for the runtime, so it goes
//! through [`RuntimeSupervisor`]. Production asks Docker by the attempt's
//! labels ([`DockerRuntimeSupervisor`]); tests inject a fake and script the
//! answers (found / absent / undeterminable).

use std::sync::Arc;

use forge_flowd_protocol::{
    AttemptRecord, AttemptState, AttemptStatus, AttemptStepStatus, OperationId, OperationStatus,
    ProtocolError, StopCause,
};

use crate::execution::{AttemptEngine, LogView};
use crate::runtime_identity::RuntimeInspection;

/// How long an attempt may sit in `Reconciling` with no conclusion before
/// it is declared `Unknown` (seconds).
pub const DEFAULT_RECONCILE_BUDGET_SECONDS: u64 = 300;

/// A move the transition table refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IllegalTransition {
    pub from: AttemptState,
    pub to: AttemptState,
}

impl std::fmt::Display for IllegalTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "illegal attempt transition: {} -> {}",
            self.from, self.to
        )
    }
}

impl std::error::Error for IllegalTransition {}

impl From<IllegalTransition> for ProtocolError {
    fn from(e: IllegalTransition) -> Self {
        ProtocolError::StalePrecondition(e.to_string())
    }
}

/// The transition table. Pure; the only place legality is decided.
pub fn check_transition(from: AttemptState, to: AttemptState) -> Result<(), IllegalTransition> {
    use AttemptState::*;
    let legal = match (from, to) {
        // Only an attempt that was between steps may come back from
        // Reconciling; nothing that was executing ever resumes.
        (
            _,
            Reconciling {
                resumable: true, ..
            },
        ) => matches!(from, Ready { .. }),
        (Preparing, Ready { next_step: 0 }) => true,
        (Preparing, Stopping { .. }) | (Preparing, Reconciling { .. }) => true,
        (Ready { next_step }, Running { step }) => next_step == step,
        (Ready { .. }, Stopping { .. }) | (Ready { .. }, Reconciling { .. }) => true,
        (Running { step }, Ready { next_step }) => next_step == step + 1,
        (Running { .. }, Finalizing) => true,
        (Running { .. }, Stopping { .. }) | (Running { .. }, Reconciling { .. }) => true,
        (Finalizing, Succeeded) => true,
        (Finalizing, Stopping { .. }) | (Finalizing, Reconciling { .. }) => true,
        (Stopping { cause }, Failed) => matches!(
            cause,
            StopCause::StepFailed
                | StopCause::Interrupted
                | StopCause::Superseded
                | StopCause::CleanupFailed
                | StopCause::OutputLimitExceeded
                | StopCause::RuntimeLost
                | StopCause::StartUncertain
        ),
        (Stopping { cause }, Cancelled) => cause == StopCause::Cancelled,
        (Stopping { cause }, TimedOut) => {
            matches!(cause, StopCause::DeadlineExceeded | StopCause::LeaseExpired)
        }
        (Stopping { .. }, Reconciling { .. }) => true,
        (Reconciling { resumable, .. }, Ready { .. }) => resumable,
        (Reconciling { .. }, Stopping { .. }) | (Reconciling { .. }, Unknown) => true,
        // Later verified evidence may resolve an unknown outcome (`docs/flowd-transports.md`, "Unknown is an
        // unresolved outcome"): once the runtime is confirmed gone the attempt leaves through `Stopping`, as every
        // other exit does. It never leaves to a state that can pass.
        (Unknown, Stopping { .. }) => true,
        _ => false,
    };
    if legal {
        Ok(())
    } else {
        Err(IllegalTransition { from, to })
    }
}

/// The terminal state a `Stopping(cause)` settles into once termination and
/// cleanup are confirmed.
pub fn settled_state(cause: StopCause) -> AttemptState {
    match cause {
        StopCause::Cancelled => AttemptState::Cancelled,
        StopCause::DeadlineExceeded | StopCause::LeaseExpired => AttemptState::TimedOut,
        StopCause::StepFailed
        | StopCause::Interrupted
        | StopCause::Superseded
        | StopCause::CleanupFailed
        | StopCause::OutputLimitExceeded
        | StopCause::RuntimeLost
        | StopCause::StartUncertain => AttemptState::Failed,
    }
}

/// The legacy `AttemptStatus` every existing consumer (gRPC conversion,
/// gate, client) still reads, derived from the explicit state so the two
/// can never disagree.
pub fn legacy_status(state: AttemptState, stop_cause: Option<StopCause>) -> AttemptStatus {
    match state {
        AttemptState::Preparing => AttemptStatus::Preparing,
        AttemptState::Ready { .. } => AttemptStatus::Ready,
        AttemptState::Running { .. } => AttemptStatus::RunningStep,
        AttemptState::Finalizing => AttemptStatus::Finalizing,
        AttemptState::Succeeded => AttemptStatus::Succeeded,
        AttemptState::Stopping { .. } => AttemptStatus::Cancelling,
        AttemptState::Failed => AttemptStatus::Failed,
        AttemptState::Cancelled => AttemptStatus::Cancelled,
        AttemptState::TimedOut => match stop_cause {
            Some(StopCause::LeaseExpired) => AttemptStatus::Abandoned,
            _ => AttemptStatus::Failed,
        },
        AttemptState::Reconciling { .. } => AttemptStatus::Reconciling,
        AttemptState::Unknown => AttemptStatus::Unknown,
    }
}

/// What the runtime supervisor can establish about an attempt's runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeProbe {
    /// The runtime (container/builder) exists.
    Found,
    /// The runtime is confirmed gone.
    Absent,
    /// The runtime could not be asked (daemon down, query failed).
    Undeterminable,
}

/// Where confirmation of termination comes from.
pub trait RuntimeSupervisor: Send + Sync {
    /// Look for the attempt's runtime without touching it.
    fn probe(&self, record: &AttemptRecord) -> RuntimeProbe;
    /// Request termination and report what is known afterwards. `Absent`
    /// is the only answer that counts as confirmed termination.
    fn terminate(&self, record: &AttemptRecord) -> RuntimeProbe;
    /// Look for the attempt's runtime *by its persisted name*
    /// (`runtime-name-reconcile`), telling running from exited from
    /// absent. The default collapses [`RuntimeSupervisor::probe`]: a found
    /// runtime counts as running.
    fn inspect(&self, record: &AttemptRecord) -> RuntimeInspection {
        match self.probe(record) {
            RuntimeProbe::Found => RuntimeInspection::Running,
            RuntimeProbe::Absent => RuntimeInspection::Absent,
            RuntimeProbe::Undeterminable => RuntimeInspection::Undeterminable,
        }
    }
}

/// The production supervisor: Docker, by the attempt's persisted runtime
/// name when the record carries one, and by the labels every step
/// container (`flowd.execution=<id>`) and builder (`flowd.builder=<id>`)
/// carries otherwise (records from before names were persisted).
#[derive(Debug, Default)]
pub struct DockerRuntimeSupervisor;

impl DockerRuntimeSupervisor {
    fn labels(id: OperationId) -> [String; 2] {
        [
            format!("flowd.execution={id}"),
            format!("flowd.builder={id}"),
        ]
    }

    /// The name-based answer, when the record has a persisted name.
    fn inspect_named(record: &AttemptRecord) -> Option<RuntimeInspection> {
        let name = record.runtime_name.as_deref()?;
        Some(crate::runtime_identity::inspect_container(name))
    }

    /// `docker ps -aq --filter label=<label>`. A host with no `docker`
    /// binary at all cannot be running a container flowd started, so that
    /// is `Absent`; a daemon that exists but will not answer is
    /// `Undeterminable`.
    fn containers(label: &str) -> Result<Vec<String>, RuntimeProbe> {
        let output = std::process::Command::new("docker")
            .args(["ps", "-aq", "--filter", &format!("label={label}")])
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    RuntimeProbe::Absent
                } else {
                    RuntimeProbe::Undeterminable
                }
            })?;
        if !output.status.success() {
            return Err(RuntimeProbe::Undeterminable);
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect())
    }

    fn look(id: OperationId) -> RuntimeProbe {
        let mut found = false;
        for label in Self::labels(id) {
            match Self::containers(&label) {
                Ok(ids) if ids.is_empty() => {}
                Ok(_) => found = true,
                Err(RuntimeProbe::Absent) => return RuntimeProbe::Absent,
                Err(_) => return RuntimeProbe::Undeterminable,
            }
        }
        if found {
            RuntimeProbe::Found
        } else {
            RuntimeProbe::Absent
        }
    }
}

impl RuntimeSupervisor for DockerRuntimeSupervisor {
    /// By name first: a named container that exists (running or exited)
    /// is `Found`; a name confirmed absent still falls through to the
    /// labels, so a leftover builder container is not missed.
    fn probe(&self, record: &AttemptRecord) -> RuntimeProbe {
        match Self::inspect_named(record) {
            Some(RuntimeInspection::Running) | Some(RuntimeInspection::Exited(_)) => {
                RuntimeProbe::Found
            }
            Some(RuntimeInspection::Undeterminable) => RuntimeProbe::Undeterminable,
            Some(RuntimeInspection::Absent) | None => Self::look(record.execution_id),
        }
    }

    fn inspect(&self, record: &AttemptRecord) -> RuntimeInspection {
        match Self::inspect_named(record) {
            Some(RuntimeInspection::Absent) | None => match Self::look(record.execution_id) {
                RuntimeProbe::Found => RuntimeInspection::Running,
                RuntimeProbe::Absent => RuntimeInspection::Absent,
                RuntimeProbe::Undeterminable => RuntimeInspection::Undeterminable,
            },
            Some(named) => named,
        }
    }

    fn terminate(&self, record: &AttemptRecord) -> RuntimeProbe {
        if let Some(name) = record.runtime_name.as_deref() {
            if Self::inspect_named(record) != Some(RuntimeInspection::Absent) {
                let _ = crate::spawn::remove_container(name);
            }
        }
        for label in Self::labels(record.execution_id) {
            if let Ok(ids) = Self::containers(&label) {
                for id in ids {
                    let _ = crate::spawn::remove_container(&id);
                }
            }
        }
        self.probe(record)
    }
}

/// What one reaper pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    pub settled: Vec<OperationId>,
    pub reconciling: Vec<OperationId>,
    pub unknown: Vec<OperationId>,
}

impl AttemptEngine {
    /// Inject the runtime supervisor (tests). Default: Docker by label.
    pub fn with_runtime_supervisor(mut self, supervisor: Arc<dyn RuntimeSupervisor>) -> Self {
        self.supervisor = supervisor;
        self
    }

    /// Set the reconcile budget (seconds) after which an attempt with no
    /// conclusion becomes `Unknown`.
    pub fn with_reconcile_budget(mut self, seconds: u64) -> Self {
        self.reconcile_budget_seconds = seconds;
        self
    }

    /// The one writer of `lifecycle`: refuse an illegal move, persist the
    /// new state (and the derived legacy status), then return. Nothing acts
    /// on a transition that is not yet on disk.
    pub(crate) fn advance(
        &self,
        record: &mut AttemptRecord,
        to: AttemptState,
        now: u64,
    ) -> Result<(), ProtocolError> {
        let from = record.state();
        check_transition(from, to)?;
        let cause = match from {
            AttemptState::Stopping { cause } => Some(cause),
            _ => None,
        };
        record.lifecycle = Some(to);
        record.lifecycle_history.push(to);
        record.status = legacy_status(to, cause);
        record.updated_at = now;
        if to.is_terminal() && record.finished_at.is_none() {
            record.finished_at = Some(now);
        }
        self.save(record)?;
        self.append_event(
            record.execution_id,
            serde_json::json!({
                "state": to.label(),
                "lifecycle": to,
                "from": from.label(),
                "step": record.current_step_index(),
                "manifest_digest": record.manifest_digest,
            }),
        );
        Ok(())
    }

    fn skip_pending_steps(record: &mut AttemptRecord, now: u64) {
        for step in &mut record.steps {
            if !step.status.is_terminal() {
                if step.status == AttemptStepStatus::Running {
                    step.status = AttemptStepStatus::Failed;
                    step.finished_at = Some(now);
                } else {
                    step.status = AttemptStepStatus::Skipped;
                }
            }
        }
    }

    fn reconciling(&self, since: u64, resumable: bool, cause: Option<StopCause>) -> AttemptState {
        AttemptState::Reconciling {
            since,
            budget_seconds: self.reconcile_budget_seconds,
            resumable,
            cause,
        }
    }

    /// Settle the operation journal and release the slot for a confirmed
    /// terminal state. Never called for `Unknown`: it keeps the slot.
    fn release(&self, record: &mut AttemptRecord) {
        self.remove_secret_dir(record.execution_id);
        self.release_slot(&record.project_id, record.execution_id);
        if let Some(guard) = &self.protection {
            guard.ended(record.execution_id);
        }
        let op = match record.state() {
            AttemptState::Succeeded => OperationStatus::Succeeded,
            AttemptState::Cancelled => OperationStatus::Cancelled,
            _ => OperationStatus::Failed,
        };
        self.transition_operation(record.execution_id, op);
    }

    /// Leave the forward path for `cause`: persist `Stopping`, ask the
    /// supervisor to terminate the runtime, confirm cleanup, and only then
    /// settle into `Failed | Cancelled | TimedOut`. Anything short of
    /// confirmation parks the attempt in `Reconciling` with its slot held.
    /// Idempotent for a record already `Stopping` (restart, reaper retry).
    pub(crate) fn stop(
        &self,
        record: &mut AttemptRecord,
        cause: StopCause,
        reason: Option<String>,
        now: u64,
    ) -> Result<AttemptState, ProtocolError> {
        // The reconcile budget runs from the moment the attempt's fate became uncertain. A caller that ran a step
        // passes the time the step began as `now`: a step longer than the budget then became `Unknown` at the first
        // look, with no time to see its runtime go (the forge demo, 23 December 2026).
        let since = match record.state() {
            AttemptState::Reconciling { since, .. } => since,
            _ => (self.clock)().max(now),
        };
        if record.state() != (AttemptState::Stopping { cause }) {
            self.advance(record, AttemptState::Stopping { cause }, now)?;
        }
        if let Some(reason) = reason {
            record.failure_reason = Some(crate::profile_limits::terminal_reason(&reason));
        }
        record.stop_cause = Some(cause);
        Self::skip_pending_steps(record, now);
        self.save(record)?;

        if let Some(wd) = record.active_watchdog_id.take() {
            let _ = self.watchdog_manager.disarm(&wd);
        }

        let probe = self.supervisor.terminate(record);
        // `execution-watchdog`: tell the independent watchdog whether this
        // process confirmed termination; when it did not, the watchdog
        // probes and enforces by itself.
        let _ = self.attempt_watchdog.disarm(
            &record.execution_id.to_string(),
            probe == RuntimeProbe::Absent,
        );
        match probe {
            RuntimeProbe::Absent => {}
            RuntimeProbe::Found => {
                let next = self.reconciling(since, false, Some(cause));
                self.advance(record, next, now)?;
                return Ok(next);
            }
            RuntimeProbe::Undeterminable => {
                record.degraded = true;
                self.set_degraded(true);
                let next = self.reconciling(since, false, Some(cause));
                self.advance(record, next, now)?;
                return Ok(next);
            }
        }

        if record.manifest.authority_owned_workspace() {
            if let Err(e) = self.remove_workspace(&record.project_id, record.execution_id) {
                record.failure_reason = Some(format!(
                    "{}; cleanup not confirmed: {}",
                    record.failure_reason.clone().unwrap_or_default(),
                    e
                ));
                let next = self.reconciling(since, false, Some(cause));
                self.advance(record, next, now)?;
                return Ok(next);
            }
        }
        let settled = settled_state(cause);
        self.advance(record, settled, now)?;
        self.release(record);
        Ok(settled)
    }

    /// Finish a passing attempt: `Finalizing` is already persisted; confirm
    /// cleanup, then `Succeeded` and the receipt. A cleanup failure is a
    /// stop, not a pass.
    pub(crate) fn finalize(
        &self,
        record: &mut AttemptRecord,
        now: u64,
    ) -> Result<AttemptState, ProtocolError> {
        debug_assert_eq!(record.state(), AttemptState::Finalizing);
        if record.manifest.authority_owned_workspace() {
            if let Err(e) = self.remove_workspace(&record.project_id, record.execution_id) {
                return self.stop(
                    record,
                    StopCause::CleanupFailed,
                    Some(format!("cleanup failed after the final step: {e}")),
                    now,
                );
            }
        }
        self.advance(record, AttemptState::Succeeded, now)?;
        // `crate::closed_account`: the last look comes directly before the signature. With no guard there is no verdict,
        // so a record that an earlier start made under that profile is not signed as one.
        if self.protection.is_none() && record.profile == crate::closed_account::RECEIPT_PROFILE {
            record.profile = forge_flowd_protocol::InstallProfile::Developer;
        }
        if let Some(guard) = &self.protection {
            let verdict = guard.verdict(record.execution_id);
            record.profile = match verdict {
                Ok(()) => crate::closed_account::RECEIPT_PROFILE,
                Err(_) => forge_flowd_protocol::InstallProfile::Developer,
            };
            self.append_event(
                record.execution_id,
                serde_json::json!({
                    "protection": crate::closed_account::PROFILE_NAME,
                    "held": verdict.is_ok(),
                    "because": verdict.err(),
                }),
            );
        }
        if let Some(rk) = &self.receipt_key {
            if let Ok(receipt) = rk.sign_attempt(record, now, true) {
                record.receipt = Some(receipt);
                self.save(record)?;
            }
        }
        self.release(record);
        Ok(AttemptState::Succeeded)
    }

    /// One reconciliation step for an attempt in `Reconciling`: probe the
    /// runtime, settle when it is confirmed gone, and declare `Unknown`
    /// once the budget is spent with no conclusion. A resumable record
    /// (nothing was running) is left for the next submission or the lease.
    pub(crate) fn reconcile_uncertain(
        &self,
        record: &mut AttemptRecord,
        now: u64,
    ) -> Result<AttemptState, ProtocolError> {
        let AttemptState::Reconciling {
            since,
            budget_seconds,
            resumable,
            cause,
        } = record.state()
        else {
            return Ok(record.state());
        };
        if resumable {
            return Ok(record.state());
        }
        let cause = cause.unwrap_or(StopCause::Interrupted);
        let probe = self.supervisor.probe(record);
        if probe == RuntimeProbe::Undeterminable && !record.degraded {
            record.degraded = true;
            self.set_degraded(true);
            self.save(record)?;
        }
        if probe == RuntimeProbe::Absent {
            let reason = record.failure_reason.clone().or_else(|| {
                Some(format!(
                    "runtime confirmed absent during reconciliation ({})",
                    cause.as_str()
                ))
            });
            return self.stop(record, cause, reason, now);
        }
        if now >= since.saturating_add(budget_seconds) {
            record.failure_reason = Some(format!(
                "no conclusion within the {budget_seconds}s reconcile budget (runtime {}); slot retained",
                match probe {
                    RuntimeProbe::Found => "still present",
                    _ => "undeterminable",
                }
            ));
            self.advance(record, AttemptState::Unknown, now)?;
            self.transition_operation(record.execution_id, OperationStatus::Unknown);
            return Ok(AttemptState::Unknown);
        }
        if probe == RuntimeProbe::Found {
            // A runtime still present after its daemon lost it: terminate
            // it (its outcome cannot be collected) and settle on confirmation.
            return self.stop(record, cause, None, now);
        }
        Ok(record.state())
    }

    /// Look again at an attempt whose outcome is `Unknown`. `terminate` asks the supervisor to end the runtime first
    /// (a `CancelExecution`); without it the runtime is only looked at (the reaper, a start). When the runtime is
    /// confirmed gone, the attempt ends through `Stopping` as its recorded stop cause says (`Cancelled` when a cancel
    /// found no cause recorded), its workspace is removed and its slot is free. That is evidence of where the runtime
    /// is, never of a result the attempt did not record: no path from here reaches `Succeeded`. While the runtime is
    /// found or cannot be asked, the attempt stays `Unknown` with its slot.
    pub(crate) fn resolve_unknown(
        &self,
        record: &mut AttemptRecord,
        terminate: bool,
        now: u64,
    ) -> Result<AttemptState, ProtocolError> {
        if record.state() != AttemptState::Unknown {
            return Ok(record.state());
        }
        let probe = if terminate {
            self.supervisor.terminate(record)
        } else {
            self.supervisor.probe(record)
        };
        if probe != RuntimeProbe::Absent {
            return Ok(AttemptState::Unknown);
        }
        let cause = record.stop_cause.unwrap_or(if terminate {
            StopCause::Cancelled
        } else {
            StopCause::Interrupted
        });
        let was = record.failure_reason.clone().unwrap_or_default();
        let reason = format!(
            "settled after an unknown outcome: the runtime is confirmed gone ({}); before that: {was}",
            cause.as_str()
        );
        self.stop(record, cause, Some(reason), now)
    }

    /// Rebuild the reservation table from durable attempt records and
    /// adopt every live attempt into the state machine. Never restarts
    /// work: a `Running` attempt becomes `Reconciling` (then `Failed` only
    /// once its runtime is confirmed absent, or `Unknown` when nothing can
    /// be determined within the budget); a `Ready` one may continue.
    pub fn reconcile(&self) -> Result<usize, String> {
        let now = (self.clock)();
        let _triggered = self.watchdog_manager.reconcile_watchdogs(now)?;
        let docker_available = (self.docker_ready)();
        if !docker_available {
            self.set_degraded(true);
        }
        // `execution-watchdog`: the independent registry's verdicts. An
        // attempt the watchdog could not confirm terminated is adopted as
        // degraded — `Reconciling`/`Unknown`, never a passing state. A
        // watchdog that cannot be asked degrades the executor as a whole.
        let watchdog_degraded: std::collections::HashSet<String> =
            match self.attempt_watchdog.status() {
                Ok(report) => report
                    .entries
                    .iter()
                    .filter(|e| e.status == crate::watchdog::WatchdogEntryStatus::Degraded)
                    .map(|e| e.attempt_id.clone())
                    .collect(),
                Err(_) => {
                    self.set_degraded(true);
                    Default::default()
                }
            };

        let mut attempts = self
            .durable
            .list_attempts()
            .map_err(|e| format!("cannot read attempt records: {}", e))?;
        attempts.sort_by_key(|a| a.created_at);
        let mut reconciled = 0;
        for mut record in attempts {
            if record.state().is_terminal() {
                if record.state() == AttemptState::Unknown {
                    // Unknown keeps its slot across restarts.
                    self.state
                        .lock()
                        .unwrap()
                        .reservations
                        .entry(record.project_id.clone())
                        .or_insert(record.execution_id);
                    // Its runtime may be gone by now. Then it ends, and the slot is free.
                    if self
                        .resolve_unknown(&mut record, false, now)
                        .is_ok_and(|state| state != AttemptState::Unknown)
                    {
                        reconciled += 1;
                    }
                }
                continue;
            }
            let superseded = {
                let mut state = self.state.lock().unwrap();
                match state.reservations.get(&record.project_id) {
                    Some(existing) if *existing != record.execution_id => true,
                    Some(_) => false,
                    None => {
                        state
                            .reservations
                            .insert(record.project_id.clone(), record.execution_id);
                        false
                    }
                }
            };
            let outcome = if superseded {
                self.stop(
                    &mut record,
                    StopCause::Superseded,
                    Some(
                        "abandoned at startup: another attempt holds the project's one slot".into(),
                    ),
                    now,
                )
                .map(|_| ())
            } else {
                let degraded = watchdog_degraded.contains(&record.execution_id.to_string());
                self.adopt(&mut record, now, docker_available && !degraded, degraded)
            };
            outcome
                .map_err(|e| format!("cannot reconcile attempt {}: {e}", record.execution_id))?;
            reconciled += 1;
        }
        Ok(reconciled)
    }

    /// A record that says `Running(step)` after a restart: settle it from what
    /// the runtime's persisted name shows. Nothing is run again.
    fn settle_running_after_restart(
        &self,
        record: &mut AttemptRecord,
        step: usize,
        inspection: RuntimeInspection,
        now: u64,
        docker_available: bool,
    ) -> Result<(), ProtocolError> {
        match inspection {
            RuntimeInspection::Exited(code) => {
                // The container finished while no daemon was watching:
                // record its exit, then leave through Stopping.
                if let Some(s) = record.steps.get_mut(step) {
                    s.exit_code = code;
                    s.finished_at = Some(now);
                    s.status = AttemptStepStatus::Failed;
                }
                // The step failed, so a predicted reuse of it was a miss. After an exit of 0 nobody read the output, and
                // that is no result.
                if code.is_some_and(|c| c != 0) {
                    if let Some(id) = record.steps.get(step).map(|s| s.step_id.clone()) {
                        self.shadow_end(record.execution_id, &id, false);
                    }
                }
                let cause = if code == Some(0) {
                    StopCause::Interrupted
                } else {
                    StopCause::StepFailed
                };
                let reason = format!(
                    "step {step} container exited with {} while the daemon was down; its \
                         output was not collected",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "no code".into())
                );
                self.stop(record, cause, Some(reason), now)?;
            }
            RuntimeInspection::Absent => {
                self.stop(
                    record,
                    StopCause::RuntimeLost,
                    Some(format!(
                        "step {step} was running but no container with the attempt's \
                             runtime name exists after restart: termination confirmed absent, \
                             outcome lost"
                    )),
                    now,
                )?;
            }
            RuntimeInspection::Running | RuntimeInspection::Undeterminable => {
                record.degraded = !docker_available;
                let next = self.reconciling(now, false, Some(StopCause::Interrupted));
                self.advance(record, next, now)?;
                if docker_available {
                    self.reconcile_uncertain(record, now)?;
                }
            }
        }
        Ok(())
    }

    fn adopt(
        &self,
        record: &mut AttemptRecord,
        now: u64,
        docker_available: bool,
        watchdog_degraded: bool,
    ) -> Result<(), ProtocolError> {
        if watchdog_degraded {
            record.degraded = true;
            self.set_degraded(true);
        }
        if let Some(deadline) = record.absolute_deadline {
            if now >= deadline && !record.state().is_uncertain() {
                self.stop(
                    record,
                    StopCause::DeadlineExceeded,
                    Some(format!(
                        "attempt deadline expired at {deadline}; terminated during reconciliation"
                    )),
                    now,
                )?;
                return Ok(());
            }
        }
        // The record is a projection of the attempt's event log
        // (`flowd-gate-lane-on-the-flow-driver`). A live record with no log
        // was written before the gate lane ran on the driver: it is stopped,
        // its slot is freed once its runtime is confirmed gone, and a retry is
        // a new attempt. A `Ready` record the log does not agree with is not
        // continued either.
        let mut log_agrees = false;
        if matches!(
            record.state(),
            AttemptState::Ready { .. }
                | AttemptState::Running { .. }
                | AttemptState::Finalizing
                | AttemptState::Reconciling {
                    resumable: true,
                    ..
                }
        ) {
            match self.gate_log_view(record) {
                LogView::Missing => {
                    self.stop(
                        record,
                        StopCause::Interrupted,
                        Some(
                            "interrupted at startup: the attempt has no event log (it was recorded \
                             before the gate lane ran on the flow driver); a retry is a new attempt"
                                .into(),
                        ),
                        now,
                    )?;
                    return Ok(());
                }
                LogView::Disagrees(why)
                    if matches!(
                        record.state(),
                        AttemptState::Ready { .. } | AttemptState::Reconciling { .. }
                    ) =>
                {
                    self.stop(
                        record,
                        StopCause::Interrupted,
                        Some(format!("interrupted at startup: {why}")),
                        now,
                    )?;
                    return Ok(());
                }
                LogView::Disagrees(_) => {}
                LogView::Agrees => log_agrees = true,
            }
        }
        // The persisted runtime name is what a restart asks Docker about
        // (`runtime-name-reconcile`): running, exited, or absent.
        let inspection = if docker_available {
            self.supervisor.inspect(record)
        } else {
            RuntimeInspection::Undeterminable
        };
        match record.state() {
            AttemptState::Preparing => {
                let (cause, reason) = match inspection {
                    // Nothing was created: whether the start happened is
                    // uncertain, and it is never re-run.
                    RuntimeInspection::Absent => (
                        StopCause::StartUncertain,
                        "preparation interrupted by a daemon restart; no container with the \
                         attempt's runtime name exists, so the start is uncertain and is not \
                         re-run (a retry is a new attempt)",
                    ),
                    _ => (
                        StopCause::Interrupted,
                        "preparation interrupted by a daemon restart",
                    ),
                };
                self.stop(record, cause, Some(reason.into()), now)?;
            }
            AttemptState::Ready { .. } => {
                // Resumable only when nothing is unaccounted for: a runtime
                // the watchdog could not confirm gone keeps the slot.
                let next = if watchdog_degraded {
                    self.reconciling(now, false, Some(StopCause::Interrupted))
                } else {
                    self.reconciling(now, true, None)
                };
                self.advance(record, next, now)?;
            }
            AttemptState::Running { step } => {
                // The step is issued again under its attempt key and the port
                // adopts it by its runtime name: nothing is run a second time.
                // A log that does not agree with the record is not followed.
                if log_agrees {
                    self.reissue_gate_step(record, inspection, now);
                }
                self.settle_running_after_restart(record, step, inspection, now, docker_available)?;
            }
            AttemptState::Finalizing => {
                record.degraded = !docker_available;
                let next = self.reconciling(now, false, Some(StopCause::Interrupted));
                self.advance(record, next, now)?;
                if docker_available {
                    self.reconcile_uncertain(record, now)?;
                }
            }
            AttemptState::Stopping { cause } => {
                if docker_available {
                    self.stop(record, cause, None, now)?;
                }
            }
            AttemptState::Reconciling { .. } if docker_available => {
                self.reconcile_uncertain(record, now)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// One reaper pass at `now`: expired deadlines and leases leave through
    /// `Stopping`; `Stopping` and `Reconciling` attempts are re-driven. A
    /// step running in this process (its attempt lock held) is left alone.
    pub fn reap_once(&self, now: u64) -> ReapReport {
        let mut report = ReapReport::default();
        let Ok(attempts) = self.durable.list_attempts() else {
            return report;
        };
        for mut record in attempts {
            if record.state().is_terminal() && record.state() != AttemptState::Unknown {
                continue;
            }
            let lock = self.attempt_lock(record.execution_id);
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            let Ok(fresh) = self.load(record.execution_id) else {
                continue;
            };
            record = fresh;
            let outcome = match record.state() {
                AttemptState::Running { .. } => continue,
                // Later evidence may resolve it: the runtime is looked at, never touched, on every tick.
                AttemptState::Unknown => match self.resolve_unknown(&mut record, false, now) {
                    Ok(AttemptState::Unknown) => continue,
                    other => other,
                },
                AttemptState::Stopping { cause } => self.stop(&mut record, cause, None, now),
                AttemptState::Reconciling { resumable, .. } if !resumable => {
                    self.reconcile_uncertain(&mut record, now)
                }
                _ => {
                    if record.absolute_deadline.is_some_and(|d| now >= d) {
                        self.stop(
                            &mut record,
                            StopCause::DeadlineExceeded,
                            Some("attempt deadline exceeded".into()),
                            now,
                        )
                    } else if record.lease_until.is_some_and(|u| now > u) {
                        let until = record.lease_until.unwrap_or_default();
                        self.stop(
                            &mut record,
                            StopCause::LeaseExpired,
                            Some(format!(
                                "abandoned: lease expired at {until}; a retry must start a fresh complete attempt"
                            )),
                            now,
                        )
                    } else {
                        continue;
                    }
                }
            };
            match outcome {
                Ok(AttemptState::Unknown) => report.unknown.push(record.execution_id),
                Ok(AttemptState::Reconciling { .. }) => {
                    report.reconciling.push(record.execution_id)
                }
                Ok(state) if state.is_terminal() => report.settled.push(record.execution_id),
                _ => {}
            }
        }
        report
    }

    /// Spawn the background reaper thread ([`AttemptEngine::reap_once`]
    /// every `reaper_interval`).
    pub fn start_reaper(self: &Arc<Self>) {
        self.arm_background_cancel();
        let engine = Arc::clone(self);
        let interval = self.reaper_interval;
        std::thread::spawn(move || loop {
            std::thread::sleep(interval);
            let now = (engine.clock)();
            let _ = engine.reap_once(now);
        });
    }
}
