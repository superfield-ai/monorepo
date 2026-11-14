// Cancelling an attempt whose step is running (`clean-vm-install-test`).
//
// Submission and cancellation of one attempt are serialized by its lock
// (`AttemptEngine::attempt_lock`), so a cancel that merely waited for the
// lock would wait for the whole step — minutes, for a step that sleeps or
// hangs — and the control deadline would expire first. Instead, a cancel
// that finds the attempt `Running` records the request and terminates the
// runtime through the supervisor; the owning submission returns promptly,
// sees the request, and ends the attempt as `Cancelled` whatever the step
// reported. The cancel does not wait for that: when the lock is held by
// the running submission it answers `RunningStep` (wire: `STOPPING`) at
// once. Waiting there coupled the control RPC to the step's teardown —
// container kill, removal and workspace cleanup — which on a loaded host
// (load 17-22 on 16 cpus) overran the 5 s `control_rpc_deadline_secs` and
// surfaced as tonic's bare `Timeout expired`
// (`flowd-cancel-rpc-times-out-under-load`).
// The ordering guarantee stands: nothing frees the slot or deletes the
// workspace while the step's own code path is still running.
//
// A prepared attempt (not running a step) gets the same treatment
// (`forge-flowd-execution-probe-cancel-tests-fail`): its cancel persists
// `Stopping(Cancelled)` and answers `RunningStep` (wire: `STOPPING`), and a
// background thread takes the attempt lock and runs the idempotent `stop`,
// which removes the workspace, settles `Cancelled` and frees the slot only
// once removal is confirmed. Cancellation never waits on workspace
// teardown inside the control RPC. Without a handle to the engine
// (`arm_background_cancel` not called) the cancel settles synchronously.
//
// Included from `execution.rs` with `include!`: same module, same
// visibility, split out for the 2000-line ceiling.

impl AttemptEngine {
    /// Let cancels hand workspace teardown to a background thread.
    /// `start_reaper` calls this.
    pub fn arm_background_cancel(self: &Arc<Self>) {
        let _ = self.self_ref.set(Arc::downgrade(self));
    }

    /// True when background cancel is armed and the attempt is already
    /// `Stopping`: its teardown is under way, so answer without waiting.
    fn cancel_already_stopping(&self, execution_id: OperationId) -> bool {
        if self.self_ref.get().is_none() {
            return false;
        }
        self.load(execution_id)
            .is_ok_and(|r| matches!(r.state(), AttemptState::Stopping { .. }))
    }

    /// Persist `Stopping(Cancelled)` for a non-running attempt and finish
    /// the teardown on a background thread. Returns false (nothing done)
    /// when background cancel is not armed or the step is running.
    fn defer_cancel_teardown(
        &self,
        record: &mut AttemptRecord,
        now: u64,
    ) -> Result<bool, ProtocolError> {
        let Some(engine) = self.self_ref.get().and_then(Weak::upgrade) else {
            return Ok(false);
        };
        if matches!(record.state(), AttemptState::Running { .. }) {
            return Ok(false);
        }
        let cause = StopCause::Cancelled;
        if record.state() != (AttemptState::Stopping { cause }) {
            self.advance(record, AttemptState::Stopping { cause }, now)?;
        }
        record.failure_reason = Some(crate::profile_limits::terminal_reason(
            "cancelled by CancelExecution; invalidated for passing evidence",
        ));
        record.stop_cause = Some(cause);
        self.save(record)?;
        let execution_id = record.execution_id;
        std::thread::spawn(move || {
            let lock = engine.attempt_lock(execution_id);
            let _guard = lock.lock().unwrap();
            let Ok(mut record) = engine.load(execution_id) else {
                return;
            };
            if record.state().is_terminal() {
                return;
            }
            let now = (engine.clock)();
            // Not settled (cleanup unconfirmed): the attempt is left
            // `Reconciling` and the reaper re-drives it.
            let _ = engine.stop(&mut record, cause, None, now);
        });
        Ok(true)
    }

    /// Note a cancel for `execution_id` and stop its runtime if a step is
    /// running right now, returning whether it did. A no-op for any other
    /// state: the lock-ordered path handles those.
    pub(crate) fn request_cancel_of_running(&self, execution_id: OperationId) -> bool {
        let Ok(record) = self.load(execution_id) else {
            return false;
        };
        if !matches!(record.state(), AttemptState::Running { .. }) {
            return false;
        }
        self.cancel_requested
            .lock()
            .unwrap()
            .insert(execution_id);
        // Terminate the runtime so the submission's runner returns. The
        // probe result is not acted on here: the submission reconciles.
        let _ = self.supervisor.terminate(&record);
        true
    }

    /// Whether a cancel was requested for `execution_id` while its step
    /// ran; clears the note.
    pub(crate) fn take_cancel_request(&self, execution_id: OperationId) -> bool {
        self.cancel_requested
            .lock()
            .unwrap()
            .remove(&execution_id)
    }

    /// End the attempt as `Cancelled` after its running step returned
    /// under a cancel request. The step's own result is discarded: a
    /// cancelled attempt is invalidated for passing evidence.
    pub(crate) fn finish_cancelled_step(
        &self,
        record: &mut AttemptRecord,
        step_index: usize,
        step_id: &str,
        now: u64,
    ) -> Result<StepSubmissionOutcome, ProtocolError> {
        record.steps[step_index].finished_at = Some(now);
        record.steps[step_index].status = AttemptStepStatus::Failed;
        self.stop(
            record,
            StopCause::Cancelled,
            Some("cancelled by CancelExecution; invalidated for passing evidence".to_string()),
            now,
        )?;
        Ok(StepSubmissionOutcome {
            step_id: step_id.to_string(),
            exit_code: record.steps[step_index].exit_code,
            step_status: AttemptStepStatus::Failed,
            attempt_status: record.status,
            remaining_step_ids: Vec::new(),
        })
    }
}
