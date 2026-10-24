// `workctl-clean-stop-and-cleanup`: SIGTERM for `workctl work`, so stopping it
// stops the agent it started instead of orphaning it. `workctl run` has its
// own drain in continuous.rs; this is the single-feature path.

/// What a stoppable run found out about how it ended.
struct StopReport {
    /// SIGTERM arrived while the run was live.
    signalled: bool,
    /// Why a vendor stop could not be confirmed, if any. The agent may still
    /// be writing, so the caller must keep the claim held.
    unconfirmed: Option<String>,
}

/// Run `f` on this thread with a stop token its vendor runs read, and a
/// watcher that requests that stop the moment `shutdown` is set. `f` returns
/// after the vendor and its sandbox container are stopped, never before.
fn run_stoppable<T>(shutdown: &std::sync::atomic::AtomicBool, f: impl FnOnce() -> T) -> (T, StopReport) {
    use std::sync::atomic::Ordering::SeqCst;
    let cancel = std::sync::Arc::new(forge_agent::RuntimeCancel::default());
    let done = std::sync::atomic::AtomicBool::new(false);
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(SeqCst) {
                if shutdown.load(SeqCst) {
                    cancel.request();
                    return;
                }
                std::thread::sleep(CONTINUOUS_POLL_INTERVAL);
            }
        });
        let out = forge_agent::with_runtime_cancel(std::sync::Arc::clone(&cancel), f);
        done.store(true, SeqCst);
        out
    });
    let report = StopReport {
        signalled: shutdown.load(SeqCst),
        unconfirmed: cancel
            .unconfirmed()
            .or_else(|| cancel.has_live_run().then(|| "a vendor run is still live".to_string())),
    };
    (out, report)
}

/// What `workctl work` does once SIGTERM has stopped its agent: give the claim
/// and the execution reservation back, unless a stop could not be confirmed.
/// Then the run ends failed, so a supervisor does not read it as finished.
fn stopped_by_sigterm(
    db: &mut Database,
    db_path: &Path,
    execs: &ExecutionStore,
    feature_id: &str,
    stop: StopReport,
) -> CommandOutcome {
    match stop.unconfirmed {
        Some(detail) => eprintln!("Stopped by SIGTERM; {} stays claimed: {}", feature_id, detail),
        None => {
            println!("Stopped by SIGTERM; released the claim on {}.", feature_id);
            release_claim_and_save(db, db_path, feature_id);
            let _ = execs.release(feature_id);
        }
    }
    CommandOutcome::failed()
}
