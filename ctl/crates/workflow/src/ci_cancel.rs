//! `forgectl-ci-cancel-command`: `forgectl ci cancel <run-id>`, the client of
//! flowd's `cancel_run` request.

use forge_core::bound::wire::CancelRunResponse;
use forge_core::Database;

/// How a cancel ended, for the exit status: `Ok` is stopping or already
/// finished; `Err` is an unknown run, a refusal, or flowd unreachable.
pub fn cancel_ci_run(db: &Database, run_id: &str) -> Result<String, String> {
    let config = db.config();
    if !config.is_flowd_v1() {
        return Err(format!(
            "ci cancel {run_id}: refused: cancelling a run asks flowd's v1 socket \
             (flowd.socket); this node names flowd.endpoint, which has no cancel_run request"
        ));
    }
    let socket = config.flowd_socket.value.clone();
    let project = crate::ledger_adopt::ledger_project(db);
    let spawned = forge_ci::lazy_spawn::ensure_flowd_reachable(&socket);
    match forge_core::bound::cancel_run(&socket, &project, run_id, "forgectl ci cancel") {
        Ok(Some(CancelRunResponse::Stopping { run_ids })) => Ok(format!(
            "ci cancel {run_id}: stopping {}; flowd removes the container, frees the slot and \
             records the run as cancelled",
            run_ids.join(", ")
        )),
        Ok(Some(CancelRunResponse::Finished {
            run_id: finished,
            exit_code,
            stopped_by,
        })) => Ok(format!(
            "ci cancel {run_id}: already finished: run {finished} exited {}{}",
            exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "with no code".to_string()),
            stopped_by
                .map(|s| format!(", stopped by {s}"))
                .unwrap_or_default()
        )),
        Ok(Some(CancelRunResponse::Unknown)) => Err(format!(
            "ci cancel {run_id}: unknown run: flowd has no live run and no ledger line for it"
        )),
        Ok(Some(CancelRunResponse::Refused { reason })) => {
            Err(format!("ci cancel {run_id}: {reason}"))
        }
        Ok(None) => Err(format!(
            "ci cancel {run_id}: refused: the flowd at {} is too old to cancel a run (it does \
             not know the cancel_run request); restart it onto a current build",
            socket.display()
        )),
        Err(e) => Err(forge_ci::lazy_spawn::with_spawn_note(
            format!("ci cancel {run_id}: {e}"),
            &spawned,
            &socket,
        )),
    }
}
