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
// Included from `execution.rs` with `include!`: same module, same
// visibility, split out for the 2000-line ceiling.

impl AttemptEngine {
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
