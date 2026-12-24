// The gate lane on the shared flow driver (`flowd-gate-lane-on-the-flow-driver`,
// design step 14 of `docs/technical/control-flow-design.md`).
//
// ## What moved, and what did not
//
// The sequencing of an attempt's steps is the shared reducer's. [`AttemptEngine`]
// no longer picks the next gate step, ends the attempt on a failed step, or
// decides that the last step starts finalization. It builds the attempt's flow
// from its manifest ([`gate_flow`]), asks the driver (`forge_flow::Driver`) for
// the one command in flight, performs it through [`GateRunPort`], and reads what
// the reducer concluded. The attempt's event log ([`GateLog`]) is the record of
// that sequence. The `AttemptRecord` is written beside it as a projection.
//
// Everything that is authority stays in flowd and runs inside the port or
// around the driver call: the session check, the deadline and the lease, the
// slot, the lifecycle states, grants and secret delivery, the confined spawn,
// the watchdog, output scrubbing, the audit events, receipts. The port is the
// old body of `submit_step`, lifted whole. It reports through a
// [`GateStepResult`] what the driver's reply cannot carry.
//
// ## The two directions the driver can return
//
// * The gate attempt is client paced and synchronous. A step blocks the
//   `SubmitStep` call until it ends, so the port never answers `Pending`. A
//   `Waiting` return is not reachable, and if it were it is treated as a lost
//   outcome: the attempt goes to `Reconciling`, never forward.
// * A port that could not attempt a step, or could not take its reply, answers
//   `Aborted`. Nothing is logged, the step stays in flight, and the attempt goes
//   to `Reconciling` with its slot held.
//
// ## Reissue is adoption, never a second spawn
//
// After a restart the log has a command in flight for the step that was
// running. The reconcile pass issues it again under the same attempt key. The
// port finds the step's lifecycle is already `Running(step)`, so the step was
// started under that key. It inspects the runtime by its persisted name and
// reports what it finds as the step's outcome. It never starts the step again.
// A runtime that is gone, or that exited with nobody watching, is a failed step.
// A runtime that cannot be told is `Aborted`. No answer from the port can pass
// the attempt.
//
// Included from `execution.rs` with `include!`: the port reaches the engine's
// private fields, as `execution_cancel.rs` does.

use forge_flow::{
    Current, Driver, DriverError, Ended, FileLog, LogStore, NoPrompt, PortCall, PortReply,
    RunPort, Start,
};
use forge_flow_model::event_log::LogRecord;
use forge_flow_model::reduce::ExecState;
use forge_flow_model::spend::Spend;
use forge_flow_model::types::{Flow, FlowStep, StepConclusion};

use crate::runtime_identity::RuntimeInspection;

/// The attempt's event log: `attempts/<execution_id>.events.jsonl` in the
/// durable store, appended and fsynced a record at a time, replayed in order.
pub(crate) struct GateLog {
    inner: FileLog,
}

impl GateLog {
    pub(crate) fn open(
        durable: &DurableStore,
        execution_id: OperationId,
    ) -> Result<Self, ProtocolError> {
        let path = durable
            .attempt_log_path(&execution_id)
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {e}")))?;
        Ok(GateLog {
            inner: FileLog::new(path),
        })
    }
}

impl LogStore for GateLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.inner.replay()
    }

    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        self.inner.append(records)
    }
}

/// The flow of one attempt: its manifest's steps chained, each leading to the
/// next, with a failed step ending the flow. The steps come from the manifest
/// the attempt recorded when it began, which flowd resolved from the gate file
/// pinned by path and digest. A candidate supplies none of it.
///
/// Refused by name: a manifest with no step, a duplicated step id, and a step
/// whose id is the id the chain ends at.
pub(crate) fn gate_flow(record: &AttemptRecord) -> Result<Flow, String> {
    if record.manifest.steps.is_empty() {
        return Err("the manifest has no step".to_string());
    }
    let mut seen = HashSet::new();
    let mut steps = Vec::new();
    for s in &record.manifest.steps {
        if !seen.insert(s.id.clone()) {
            return Err(format!("the manifest names step {} twice", s.id));
        }
        steps.push(FlowStep {
            id: s.id.clone(),
            // One command line per step, as the pinned file's parser joined it.
            // The list is never empty, so the step is a `run` step.
            run: vec![s.command.clone()],
            ..FlowStep::default()
        });
    }
    let flow = forge_flow_model::fan_out::command_flow(&record.manifest.workflow, &steps, true);
    let end = flow.steps.last().and_then(|s| s.default.clone());
    if flow.steps.iter().any(|s| Some(&s.id) == end.as_ref()) {
        return Err("a manifest step has the id the chain ends at".to_string());
    }
    Ok(flow)
}

/// What a step's port call established that the driver's reply does not carry.
/// The engine reads it back after the driver returns.
pub(crate) enum GateStepResult {
    /// The step was refused before anything ran (the secret or identity check).
    Refused(String),
    /// No independent bound would cover the step, so it was not started.
    NotStarted(String),
    /// A cancel was requested while the step ran.
    Cancelled,
    /// The runner could not report. The step may or may not have run.
    Lost(String),
    /// The step's retained output went over the profile's budget.
    OutputLimit(String),
    /// The step ran. Its output is scrubbed.
    Ran(StepRun),
    /// The port adopted a step that was already started, and did not run it.
    Adopted,
    /// The port could not do its authority work. The error goes to the caller.
    Errored(ProtocolError),
}

/// The log's reply for a step that ended. Output is never in it.
fn step_reply(exit_code: Option<i32>, failed_command: Option<&str>, cause: Option<&str>) -> String {
    serde_json::json!({
        "exit_code": exit_code,
        "failed_command": failed_command,
        "cause": cause,
    })
    .to_string()
}

/// flowd's [`RunPort`]: the confined spawn, the sandbox, secret delivery, the
/// watchdog and output scrubbing of one gate step.
pub(crate) struct GateRunPort<'a> {
    engine: &'a AttemptEngine,
    record: &'a mut AttemptRecord,
    project: &'a RegisteredProject,
    operation_id: Option<OperationId>,
    now: u64,
    /// What a restart already learned about the runtime. `None` asks the
    /// supervisor when the port needs to know.
    inspection: Option<RuntimeInspection>,
    result: Option<GateStepResult>,
}

impl<'a> GateRunPort<'a> {
    pub(crate) fn new(
        engine: &'a AttemptEngine,
        record: &'a mut AttemptRecord,
        project: &'a RegisteredProject,
        now: u64,
    ) -> Self {
        GateRunPort {
            engine,
            record,
            project,
            operation_id: None,
            now,
            inspection: None,
            result: None,
        }
    }

    pub(crate) fn with_operation(mut self, operation_id: Option<OperationId>) -> Self {
        self.operation_id = operation_id;
        self
    }

    pub(crate) fn with_inspection(mut self, inspection: RuntimeInspection) -> Self {
        self.inspection = Some(inspection);
        self
    }

    pub(crate) fn take_result(&mut self) -> Option<GateStepResult> {
        self.result.take()
    }

    fn step_index(&self, call: &PortCall<'_>) -> Option<usize> {
        self.record
            .steps
            .iter()
            .position(|s| s.step_id == call.key.step_id)
    }

    fn errored(&mut self, error: ProtocolError) -> PortReply {
        let reason = error.to_string();
        self.result = Some(GateStepResult::Errored(error));
        PortReply::Aborted { reason }
    }

    /// The step was started under this key already: its lifecycle is
    /// `Running(step)`, made durable before the runtime was touched. Answer
    /// from the runtime's persisted name and run nothing. `None` when the step
    /// was not started, so it is to be spawned.
    fn adopt(&mut self, call: &PortCall<'_>) -> Option<PortReply> {
        let idx = self.step_index(call)?;
        // defeat-anchor: gate-adoption
        if self.record.state() != (AttemptState::Running { step: idx }) {
            return None;
        }
        let inspection = match self.inspection {
            Some(known) => known,
            None => self.engine.supervisor.inspect(self.record),
        };
        self.result = Some(GateStepResult::Adopted);
        Some(match inspection {
            RuntimeInspection::Exited(code) => PortReply::Failed {
                reason: step_reply(code, None, Some("exited_while_daemon_down")),
            },
            RuntimeInspection::Absent => PortReply::Failed {
                reason: step_reply(None, None, Some("runtime_lost")),
            },
            RuntimeInspection::Running | RuntimeInspection::Undeterminable => PortReply::Aborted {
                reason: format!(
                    "step {} may have started and its runtime cannot be told apart from running; \
                     it is not run again",
                    call.key.step_id
                ),
            },
        })
    }

    /// Run the step: the body `submit_step` had, lifted whole.
    fn spawn(&mut self, call: &PortCall<'_>) -> PortReply {
        let engine = self.engine;
        let now = self.now;
        let project = self.project;
        let Some(idx) = self.step_index(call) else {
            let why = format!("step {} is not in the manifest", call.key.step_id);
            self.result = Some(GateStepResult::Refused(why.clone()));
            return PortReply::Refused { reason: why };
        };
        // A step is never spawned while the lifecycle says another is running.
        if let AttemptState::Running { step } = self.record.state() {
            if step != idx {
                return self.errored(ProtocolError::StalePrecondition(format!(
                    "step {} is running, so step {} is not started",
                    step, call.key.step_id
                )));
            }
        }
        let step_id = self.record.steps[idx].step_id.clone();
        let command = self.record.steps[idx].command.clone();
        self.record.steps[idx].operation_id = self.operation_id;

        let profile = engine.profile_for(&self.record.execution_profile);
        let output_budget = crate::profile_limits::output_budget(&profile, engine.max_output_bytes);
        let mut sandbox = engine.step_sandbox(project, &self.record.manifest);
        // `ci-cache-target-sweep`: the step's holder files live in this guard,
        // which is dropped when this function returns, on every exit path. A
        // finished step leaves its cargo targets sweepable at once.
        let _step_custody = match engine.cache_root.as_deref() {
            Some(root) => {
                let (mounts, warnings, custody) = crate::secret_delivery::cache_mount_args(
                    root,
                    &project.project_id,
                    &crate::workflow_versions::cache_partition(self.record),
                    !self.record.manifest.environment.is_empty(),
                    &step_id,
                    &self.record.manifest.mounts,
                    Path::new(&self.record.workspace),
                );
                sandbox.docker_args.extend(mounts);
                for warning in warnings {
                    eprintln!("flowd: warning: {warning}");
                }
                custody
            }
            None => forge_core::cache::EphemeralDirs::default(),
        };
        // The owner's store of compiled crates, read-only, and a store of the attempt's own (prototype step runtime
        // only, `build_store_mounts`). A store that cannot be bound costs a compile and never fails the step.
        let asked_command = command.clone();
        let step_store = match engine.build_store.as_ref().map(|s| s.for_step(project, self.record)) {
            Some(Ok(store)) => store,
            Some(Err(why)) => {
                eprintln!("flowd: warning: step {step_id} runs with no build store: {why}");
                None
            }
            None => None,
        };
        let command = match &step_store {
            Some(store) => {
                sandbox.docker_args.extend(store.mounts.iter().cloned());
                format!("{}{command}", store.exports)
            }
            None => command,
        };
        // The container is created `--name <persisted runtime name>` with the
        // attempt labels; a record from before names existed gets its name
        // now, durable (with Running below) before the runtime is touched
        // (`runtime-name-reconcile`).
        let execution_id = self.record.execution_id;
        let runtime_name = self
            .record
            .runtime_name
            .get_or_insert_with(|| crate::runtime_identity::runtime_name_here(execution_id))
            .clone();
        sandbox
            .docker_args
            .extend(crate::runtime_identity::docker_args(
                &runtime_name,
                execution_id,
            ));
        // `secret-identity-delivery`: resolve, then check identity, ownership
        // and the network+secrets permission before anything is delivered.
        let prepared = engine
            .step_secrets(project, self.record, &step_id)
            .and_then(|(secrets, scrub)| {
                crate::secret_delivery::prepare_step(
                    &profile,
                    &engine.run_root,
                    execution_id,
                    Path::new(&self.record.workspace),
                    &mut sandbox,
                    secrets,
                    crate::secret_delivery::authority_identity(),
                )
                .map(|prepared| (prepared.env, scrub))
            });
        let (env, secret_values) = match prepared {
            Ok(prepared) => prepared,
            Err(why) => {
                engine.remove_secret_dir(execution_id);
                self.result = Some(GateStepResult::Refused(why.clone()));
                return PortReply::Refused { reason: why };
            }
        };
        let label = format!("flowd.execution={execution_id}");

        let step_timeout = self
            .record
            .manifest
            .steps
            .get(idx)
            .and_then(|s| s.timeout_seconds)
            .unwrap_or(self.record.manifest.defaults.max_runtime_seconds);
        let step_deadline = now
            .saturating_add(step_timeout)
            .min(self.record.absolute_deadline.unwrap_or(u64::MAX));

        // `execution-watchdog`: the lease is renewed to the step deadline
        // (within the armed horizon) before the container exists. A refusal
        // (expired, unknown, unreachable) means no independent bound would
        // cover this step, so it is not started.
        if let Err(why) = engine
            .attempt_watchdog
            .renew(&execution_id.to_string(), step_deadline)
        {
            let why = format!("step {step_id} not started: {why}");
            self.result = Some(GateStepResult::NotStarted(why.clone()));
            return PortReply::Refused { reason: why };
        }

        // Running(step) is durable before the runtime is touched.
        self.record.steps[idx].status = AttemptStepStatus::Running;
        self.record.steps[idx].started_at = Some(now);
        if self.record.state() != (AttemptState::Running { step: idx }) {
            if let Err(e) = engine.advance(self.record, AttemptState::Running { step: idx }, now) {
                return self.errored(e);
            }
        }
        let wd = match engine.watchdog_manager.arm(
            execution_id,
            crate::watchdog::WatchdogRuntimeKind::DockerContainer,
            label.clone(),
            step_deadline,
            now,
        ) {
            Ok(wd) => wd,
            Err(e) => return self.errored(ProtocolError::ExecutionFailed(e)),
        };
        self.record.active_watchdog_id = Some(wd.watchdog_id.clone());
        if let Err(e) = engine.save(self.record) {
            return self.errored(e);
        }

        // Sharp's trace of the run's change, once, before the attempt's first step runs. Then this step's part of
        // it: run as written, run with the selected tests, or not run at all (`crate::sharp_selection`).
        if self
            .record
            .selection
            .as_ref()
            .is_some_and(|s| s.trace_json.is_empty())
        {
            let (trace_json, millis) = engine.selection_trace(project, self.record, &label, output_budget);
            if let Some(state) = self.record.selection.as_mut() {
                state.trace_json = trace_json;
                state.millis = millis;
            }
            if let Err(e) = engine.save(self.record) {
                let _ = engine.watchdog_manager.disarm(&wd.watchdog_id);
                self.record.active_watchdog_id = None;
                return self.errored(e);
            }
        }
        let decision = match &self.record.selection {
            Some(state) => serde_json::from_str::<serde_json::Value>(&state.trace_json)
                .map(|trace| crate::sharp_selection::decision(&trace, &step_id))
                // A trace nobody can read selects nothing: the step runs as written.
                .unwrap_or(crate::sharp_selection::StepDecision::Plain),
            None => crate::sharp_selection::StepDecision::Plain,
        };
        let not_reached = matches!(decision, crate::sharp_selection::StepDecision::NotReached(_));
        let run = match decision {
            crate::sharp_selection::StepDecision::NotReached(reason) => Ok(StepRun {
                exit_code: Some(0),
                stdout: format!(
                    "flowd: step {step_id} did not run: Sharp's trace says no check of it is reached by this \
                     change ({reason}). Send the run again with force_full_run to run it.\n"
                ),
                stderr: String::new(),
                failed_command: None,
                output_exhausted: false,
            }),
            crate::sharp_selection::StepDecision::With(settings) => engine.step_runner.run(
                &format!("{settings}{command}"),
                Path::new(&self.record.workspace),
                &sandbox,
                &env,
                &label,
                output_budget,
            ),
            crate::sharp_selection::StepDecision::Plain => engine.step_runner.run(
                &command,
                Path::new(&self.record.workspace),
                &sandbox,
                &env,
                &label,
                output_budget,
            ),
        };

        let _ = engine.watchdog_manager.disarm(&wd.watchdog_id);
        self.record.active_watchdog_id = None;
        if engine.take_cancel_request(execution_id) {
            self.result = Some(GateStepResult::Cancelled);
            return PortReply::Failed {
                reason: step_reply(None, None, Some("cancelled")),
            };
        }
        // Secret files go only once the runtime is confirmed gone; otherwise
        // they stay until the confirmed-terminal release removes them.
        if engine.supervisor.probe(self.record) == crate::attempt_state::RuntimeProbe::Absent {
            engine.remove_secret_dir(execution_id);
        }

        // A runner that could not report is an uncertain runtime: the step may
        // or may not have run. Nothing is logged for it; the engine reconciles.
        if let Some(store) = &step_store {
            store.step_ended();
        }
        // The agent reads the command it wrote, without the store's settings in front.
        let run = run.map(|mut run| {
            if run.failed_command.is_some() {
                run.failed_command = Some(asked_command.clone());
            }
            run
        });
        let run = match run {
            Ok(r) => r,
            Err(why) => {
                self.result = Some(GateStepResult::Lost(why.clone()));
                return PortReply::Aborted { reason: why };
            }
        };

        // Continuous scrubbing of output.
        let secret_values: Vec<String> = secret_values
            .into_iter()
            .filter(|v| !v.is_empty())
            .collect();
        let mut scrubber = crate::output::SecretScrubber::from_strings(&secret_values);
        let run = {
            let mut r = run;
            let s_out = scrubber.scrub_chunk(r.stdout.as_bytes());
            let s_err = scrubber.scrub_chunk(r.stderr.as_bytes());
            let rem = scrubber.finish();
            let mut all_scrubbed = s_out;
            all_scrubbed.extend_from_slice(&s_err);
            all_scrubbed.extend_from_slice(&rem);
            r.stdout = String::from_utf8_lossy(&all_scrubbed).to_string();
            r
        };

        let step_bytes = (run.stdout.len() + run.stderr.len()) as u64;
        self.record.output_bytes = self.record.output_bytes.saturating_add(step_bytes);
        // What really ran the step, what it used and the end of what it printed, for whoever may read the attempt.
        // After the scrub `stdout` holds both streams, and `stderr` is still as the step wrote it, so only
        // `stdout` is kept.
        self.record.step_runs.retain(|f| f.step_id != step_id);
        self.record.step_runs.push(forge_flowd_protocol::StepRunFacts {
            step_id: step_id.clone(),
            // A step a selection left out names no runtime: nothing ran it.
            runtime: if not_reached {
                crate::sharp_selection::NOT_REACHED.to_string()
            } else {
                engine.step_runner.kind().to_string()
            },
            account_json: if not_reached {
                String::new()
            } else {
                engine.step_runner.take_account(&label).unwrap_or_default()
            },
            output_tail: forge_flowd_protocol::StepRunFacts::tail_of(&run.stdout),
            // The size of the text the tail is cut from. `step_bytes` above counts `stderr` a second time.
            output_bytes: run.stdout.len() as u64,
        });
        self.record.steps[idx].finished_at = Some(now);
        self.record.steps[idx].exit_code = run.exit_code;
        self.record.steps[idx].failed_command = run.failed_command.clone();

        // Output exhaustion: execution was stopped; the explicit
        // `output_limit_exceeded` failure is recorded only once termination is
        // confirmed (`stop`), and the terminal reason is bounded on its own
        // (`terminal_reason`), separately from the output budget.
        if run.output_exhausted || self.record.output_bytes > output_budget {
            let msg = format!(
                "{}: exceeded profile {} retained output limit of {} bytes",
                crate::output::OUTPUT_LIMIT_EXCEEDED,
                profile.name,
                output_budget
            );
            self.result = Some(GateStepResult::OutputLimit(msg));
            return PortReply::Failed {
                reason: step_reply(
                    run.exit_code,
                    run.failed_command.as_deref(),
                    Some("output_limit_exceeded"),
                ),
            };
        }

        let reply = if run.exit_code == Some(0) {
            PortReply::Finished {
                reply: step_reply(Some(0), None, None),
                spend: Spend::default(),
                node: None,
            }
        } else {
            PortReply::Failed {
                reason: step_reply(
                    run.exit_code,
                    run.failed_command.as_deref(),
                    Some("step_failed"),
                ),
            }
        };
        self.result = Some(GateStepResult::Ran(run));
        reply
    }
}

impl RunPort for GateRunPort<'_> {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        #[cfg(test)]
        self.engine
            .gate_port_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.adopt(call) {
            Some(reply) => reply,
            None => self.spawn(call),
        }
    }
}

/// The port for a call that only reads the flow's state. It performs nothing.
struct NeverRun;

impl RunPort for NeverRun {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        PortReply::Aborted {
            reason: format!(
                "step {} is performed through the gate run port only",
                call.step.id
            ),
        }
    }
}

/// What one driver call returned, with the state the driver held afterwards.
pub(crate) struct Driven {
    pub(crate) ended: Result<Option<Ended>, DriverError>,
    pub(crate) state: ExecState,
    pub(crate) next: Option<Current>,
}

fn run_driver(
    flow: &Flow,
    execution_id: OperationId,
    port: &mut dyn RunPort,
    log: &mut dyn LogStore,
) -> Driven {
    let mut prompt = NoPrompt;
    let mut driver = Driver::new(flow, &mut prompt, Some(port), log);
    let start = Start {
        exec_id: execution_id.to_string(),
        ..Start::default()
    };
    let ended = match driver.begin(&start) {
        Ok(None) => driver.step(),
        other => other,
    };
    Driven {
        ended,
        state: driver.state().clone(),
        next: driver.current(),
    }
}

/// What a replay of the log says about a live attempt, against its record.
pub(crate) enum LogView {
    /// There is no log: the record was written before the gate lane ran on the
    /// driver.
    Missing,
    /// The log and the record agree on the step in flight.
    Agrees,
    /// They do not, or the log could not be read.
    Disagrees(String),
}

/// Test hooks that take one defense away, so a test can show it is the defense
/// that fails the attempt and not something else.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct GateHooks {
    /// The port spawns a step whose lifecycle says it was already started.
    pub(crate) drop_adoption: bool,
    /// The log drops the append that holds a step's result.
    pub(crate) drop_result_append: bool,
}

#[cfg(test)]
struct DropAdoption<'p, 'a> {
    inner: &'p mut GateRunPort<'a>,
    enabled: bool,
}

#[cfg(test)]
impl RunPort for DropAdoption<'_, '_> {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        if !self.enabled {
            return self.inner.run(call);
        }
        self.inner
            .engine
            .gate_port_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.spawn(call)
    }
}

#[cfg(test)]
struct DropResultAppend {
    inner: GateLog,
    enabled: bool,
}

#[cfg(test)]
impl LogStore for DropResultAppend {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.inner.replay()
    }

    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        let holds_result = records.iter().any(|r| {
            matches!(
                &r.entry,
                forge_flow_model::event_log::Entry::Event(
                    forge_flow_model::reduce::Event::StepFinished { .. }
                )
            )
        });
        if self.enabled && holds_result {
            return Ok(());
        }
        self.inner.append(records)
    }
}

impl AttemptEngine {
    pub(crate) fn gate_log(&self, execution_id: OperationId) -> Result<GateLog, ProtocolError> {
        GateLog::open(&self.durable, execution_id)
    }

    /// A step whose outcome the attempt cannot establish: the runner could not
    /// report, or the driver could not record the result. The step may or may
    /// not have run. The attempt goes to `Reconciling` with its slot held and
    /// can never pass; nothing guesses.
    pub(crate) fn step_outcome_lost(
        &self,
        record: &mut AttemptRecord,
        step_id: &str,
        why: &str,
        now: u64,
    ) -> Result<StepSubmissionOutcome, ProtocolError> {
        record.failure_reason = Some(format!("step {step_id} outcome lost: {why}"));
        let next = AttemptState::Reconciling {
            since: now,
            budget_seconds: self.reconcile_budget_seconds,
            resumable: false,
            cause: Some(StopCause::Interrupted),
        };
        self.advance(record, next, now)?;
        self.reconcile_uncertain(record, now)?;
        Err(ProtocolError::UnknownOutcome(format!(
            "step {step_id} outcome could not be established: {why}; attempt is {}",
            record.state()
        )))
    }

    /// Write the attempt's first event. The reducer issues the first step.
    pub(crate) fn start_gate_log(&self, record: &AttemptRecord) -> Result<(), ProtocolError> {
        let flow = gate_flow(record).map_err(ProtocolError::InvalidRequest)?;
        let mut log = self.gate_log(record.execution_id)?;
        let mut prompt = NoPrompt;
        let mut never = NeverRun;
        let mut driver = Driver::new(&flow, &mut prompt, Some(&mut never), &mut log);
        driver
            .begin(&Start {
                exec_id: record.execution_id.to_string(),
                ..Start::default()
            })
            .map_err(|e| ProtocolError::Unavailable(format!("attempt event log: {e}")))?;
        Ok(())
    }

    /// The step the reducer says is next, from a replay of the log. Appends
    /// nothing. `None` when no step is left.
    pub(crate) fn gate_next_step(
        &self,
        flow: &Flow,
        execution_id: OperationId,
    ) -> Result<Option<String>, ProtocolError> {
        let mut log = self.gate_log(execution_id)?;
        let records = log
            .replay()
            .map_err(|e| ProtocolError::Unavailable(format!("attempt event log: {e}")))?;
        if records.is_empty() {
            return Err(ProtocolError::ExecutionFailed(format!(
                "attempt {execution_id} has no event log: it was recorded before the gate lane \
                 ran on the flow driver, and cannot continue"
            )));
        }
        let mut prompt = NoPrompt;
        let mut never = NeverRun;
        let mut driver = Driver::new(flow, &mut prompt, Some(&mut never), &mut log);
        driver
            .begin(&Start {
                exec_id: execution_id.to_string(),
                ..Start::default()
            })
            .map_err(|e| ProtocolError::Unavailable(format!("attempt event log: {e}")))?;
        Ok(driver.current().map(|c| c.key.step_id))
    }

    /// Perform the one command in flight through `port`, and record what came
    /// back. This is the only call that advances an attempt's steps.
    pub(crate) fn drive_gate_step(
        &self,
        flow: &Flow,
        execution_id: OperationId,
        port: &mut GateRunPort<'_>,
    ) -> Driven {
        let mut log = match self.gate_log(execution_id) {
            Ok(log) => log,
            Err(e) => {
                return Driven {
                    ended: Err(DriverError::Log(e.to_string())),
                    state: ExecState::new(),
                    next: None,
                }
            }
        };
        #[cfg(test)]
        {
            let hooks = self.gate_hooks.lock().unwrap().clone();
            if hooks.drop_adoption || hooks.drop_result_append {
                let mut wrapped_log = DropResultAppend {
                    inner: log,
                    enabled: hooks.drop_result_append,
                };
                let mut wrapped_port = DropAdoption {
                    inner: port,
                    enabled: hooks.drop_adoption,
                };
                return run_driver(flow, execution_id, &mut wrapped_port, &mut wrapped_log);
            }
        }
        run_driver(flow, execution_id, port, &mut log)
    }

    /// Compare a live attempt's record with a replay of its log, at reconcile.
    pub(crate) fn gate_log_view(&self, record: &AttemptRecord) -> LogView {
        let flow = match gate_flow(record) {
            Ok(flow) => flow,
            Err(why) => return LogView::Disagrees(why),
        };
        let mut log = match self.gate_log(record.execution_id) {
            Ok(log) => log,
            Err(e) => return LogView::Disagrees(e.to_string()),
        };
        let records = match log.replay() {
            Ok(records) => records,
            Err(why) => return LogView::Disagrees(format!("the event log is unreadable: {why}")),
        };
        if records.is_empty() {
            return LogView::Missing;
        }
        let state = forge_flow_model::event_log::fold(&flow, &records);
        let in_flight = state.in_flight.first().map(|k| k.step_id.as_str());
        let at = |n: usize| record.steps.get(n).map(|s| s.step_id.as_str());
        let expected = match record.state() {
            AttemptState::Ready { next_step } => at(next_step),
            AttemptState::Running { step } => at(step),
            AttemptState::Reconciling {
                resumable: true, ..
            } => record
                .steps
                .iter()
                .find(|s| !s.status.is_terminal())
                .map(|s| s.step_id.as_str()),
            AttemptState::Finalizing => {
                let passed = state.closed
                    && state.flow.executed.len() == record.steps.len()
                    && state
                        .flow
                        .executed
                        .iter()
                        .all(|e| e.conclusion == StepConclusion::Success);
                return if passed {
                    LogView::Agrees
                } else {
                    LogView::Disagrees(
                        "the record is finalizing, and the event log does not show every step passed"
                            .to_string(),
                    )
                };
            }
            _ => return LogView::Agrees,
        };
        if in_flight == expected && in_flight.is_some() {
            LogView::Agrees
        } else {
            LogView::Disagrees(format!(
                "the record expects step {} in flight, and the event log has {}",
                expected.unwrap_or("none"),
                in_flight.unwrap_or("none")
            ))
        }
    }

    /// Issue the step the log has in flight again under its attempt key, and
    /// record what the port found. The port adopts: it runs nothing.
    pub(crate) fn reissue_gate_step(
        &self,
        record: &mut AttemptRecord,
        inspection: RuntimeInspection,
        now: u64,
    ) {
        let Ok(flow) = gate_flow(record) else {
            return;
        };
        let Ok(project) = self.project(&record.project_id) else {
            return;
        };
        let execution_id = record.execution_id;
        let mut port = GateRunPort::new(self, record, project, now).with_inspection(inspection);
        // The driver's answer is not used: the lifecycle effects that follow
        // come from the runtime inspection, as they always did. What the driver
        // adds is the step's conclusion in the log, and the guarantee that the
        // port, not a second spawn, answered the reissue.
        let _ = self.drive_gate_step(&flow, execution_id, &mut port);
    }
}
