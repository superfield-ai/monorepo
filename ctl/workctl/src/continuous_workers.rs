// --- `workctl run`: worker threads, their stop tokens and the interruptible wait ---

/// A worker thread this process started for one unit of work, and the stop
/// token its vendor runs read. The thread cannot be killed, so once the loop
/// gives up on it the feature stays out of selection until `finished` says
/// the worker really ended, and the run returns only after `await_stop`
/// confirms that.
struct AbandonedCall {
    /// Clears when the worker thread has ended.
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shared with the worker: `forge_agent::invoke` kills its vendor and
    /// confirms the container stopped once this is requested.
    cancel: std::sync::Arc<forge_agent::RuntimeCancel>,
}

impl AbandonedCall {
    fn finished(&self) -> bool {
        !self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `Ok` only when no vendor run under this worker is still live and every
    /// vendor stop it made was confirmed. Anything else means a writer may
    /// still be running.
    fn stop_confirmed(&self) -> Result<(), String> {
        if let Some(detail) = self.cancel.unconfirmed() {
            return Err(detail);
        }
        if self.cancel.has_live_run() {
            return Err("a vendor run is still live".to_string());
        }
        Ok(())
    }

    /// Why `stop_confirmed` refused, for the operator and the parking record.
    fn unconfirmed_reason(&self) -> String {
        self.stop_confirmed()
            .err()
            .unwrap_or_else(|| "its runtime was not confirmed stopped".to_string())
    }

    /// Wait up to `grace` for the worker thread itself to return.
    fn wait_finished(&self, grace: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + grace;
        while !self.finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(CONTINUOUS_POLL_INTERVAL);
        }
        self.finished()
    }

    /// Request a stop and wait up to `grace` for any live vendor run to
    /// return. A worker with no vendor run is not waited on: it may be stuck
    /// in non-vendor work, which must not hold the process open.
    fn await_stop(&self, grace: std::time::Duration) -> Result<(), String> {
        self.cancel.request();
        let deadline = std::time::Instant::now() + grace;
        while self.cancel.has_live_run() && std::time::Instant::now() < deadline {
            std::thread::sleep(CONTINUOUS_POLL_INTERVAL);
        }
        self.stop_confirmed()
    }
}

/// How long a stop request may take to be confirmed before the run returns
/// with the feature parked. A vendor container stops in seconds, so this is
/// generous without letting a wedged worker hold the process open forever.
const STOP_CONFIRM_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the drain waits, after a confirmed vendor stop, for the worker
/// thread to return before it leaves the claim to its lease.
const WORKER_UNWIND_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Start `f` on its own thread under a fresh stop token and hand its answer to
/// `deliver`. The returned call is the loop's only handle on the thread: it
/// says when the thread has ended and carries the token a stop is requested
/// through. Nothing is requested here.
fn spawn_cancellable<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
    deliver: impl FnOnce(T) + Send + 'static,
) -> AbandonedCall {
    let call = AbandonedCall {
        running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        cancel: std::sync::Arc::new(forge_agent::RuntimeCancel::default()),
    };
    let worker_running = std::sync::Arc::clone(&call.running);
    let worker_cancel = std::sync::Arc::clone(&call.cancel);
    std::thread::spawn(move || {
        struct Finished(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        // Dropped after `deliver` returns, so a unit that reads as finished
        // has already handed over its answer, if it had one.
        let _finished = Finished(worker_running);
        deliver(forge_agent::with_runtime_cancel(worker_cancel, f));
    });
    call
}

/// One unit of work this run started, kept until the run is done with it.
/// This is the run's live set: `deadline` is `Some` while the unit is within
/// its `--work-timeout` and its answer is still awaited, and `None` once the
/// unit was given up on (timed out, or stopped by a shutdown), when only its
/// thread ending and its vendor stop remain to be settled.
struct ActiveDispatch {
    call: AbandonedCall,
    /// Which spawn this is, so an answer that arrives late from an earlier
    /// unit on the same feature is never taken for this one's.
    seq: u64,
    deadline: Option<std::time::Instant>,
}

impl ActiveDispatch {
    fn is_live(&self) -> bool {
        self.deadline.is_some()
    }
}

/// An answer a unit sent: feature id, spawn sequence, outcome.
type UnitAnswer = (String, u64, DispatchOutcome);

/// Block until a unit has answered, a unit's deadline has passed, a unit's
/// thread has ended, `shutdown` is set, or `until` (when given) is reached.
/// Answers received on the way are left in `inbox`. Never reloads or decides
/// anything: the caller does, once per return, so the plan is read when
/// something happened rather than on every poll.
fn wait_for_unit_event(
    answers: &std::sync::mpsc::Receiver<UnitAnswer>,
    inbox: &mut Vec<UnitAnswer>,
    active: &HashMap<String, ActiveDispatch>,
    shutdown: &std::sync::atomic::AtomicBool,
    until: Option<std::time::Instant>,
) {
    loop {
        let now = std::time::Instant::now();
        let live = || active.values().filter(|a| a.is_live());
        if shutdown.load(std::sync::atomic::Ordering::SeqCst)
            || !inbox.is_empty()
            || until.is_some_and(|t| now >= t)
            || live().any(|a| a.deadline.is_some_and(|d| now >= d) || a.call.finished())
        {
            return;
        }
        if let Ok(answer) = answers.recv_timeout(CONTINUOUS_POLL_INTERVAL) {
            inbox.push(answer);
        }
    }
}

/// Sleep up to `duration`, polling `shutdown` the same way `wait_for_unit_event`
/// does, so the idle WAIT state (criterion 2) responds to SIGTERM within
/// `CONTINUOUS_POLL_INTERVAL` instead of sleeping the full idle timeout.
/// Returns whether the sleep ran to completion (`false` means interrupted).
fn interruptible_sleep(duration: std::time::Duration, shutdown: &std::sync::atomic::AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + duration;
    loop {
        if shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(CONTINUOUS_POLL_INTERVAL));
    }
}

