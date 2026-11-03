//! How `forge-agent` stops workctl's native agent turn wrapper (`ctl-native-agent-turn-run`). The wrapper owns a
//! fastenv job and two volumes, so it is asked to stop with SIGTERM before it is killed, and a cleanup it could not
//! confirm is recorded on the run's stop token like an unconfirmed Docker stop.

use super::RuntimeCancel;
use super::{Command, Duration, Instant, POLL_INTERVAL};

/// Whether the wrapper is workctl's native agent turn (`ctl-native-agent-turn-run`): it runs the vendor in a
/// fastenv job and owns that job and its volumes.
pub(super) fn is_native_wrapper(argv: &[String]) -> bool {
    argv.first().map(String::as_str)
        == Some(forge_sandbox::native_agent_turn::NATIVE_TURN_SUBCOMMAND)
}

/// How long a native wrapper gets to stop its job and remove its volumes after SIGTERM.
const NATIVE_STOP_WAIT: Duration = Duration::from_secs(90);

/// End the child. A native wrapper gets SIGTERM and a bounded wait first, because killing it would orphan its job
/// and its volumes. Anything else, and a wrapper that does not exit in time, is killed.
pub(super) fn end_child(
    child: &mut std::process::Child,
    native: bool,
) -> Result<std::process::ExitStatus, String> {
    if native {
        let sent = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if sent {
            let until = Instant::now() + NATIVE_STOP_WAIT;
            while Instant::now() < until {
                if let Some(status) = child
                    .try_wait()
                    .map_err(|e| format!("failed to poll vendor: {}", e))?
                {
                    return Ok(status);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }
    let _ = child.kill();
    child
        .wait()
        .map_err(|e| format!("failed to reap vendor: {}", e))
}

/// A native wrapper that exits with the unconfirmed-cleanup code left a job or a volume it could not show gone.
/// Recorded on the run's stop token like an unconfirmed Docker stop. A wrapper that was killed is unconfirmed too.
pub(super) fn confirm_native_stopped(
    argv: &[String],
    status: &std::process::ExitStatus,
    cancel: Option<&RuntimeCancel>,
) -> Result<(), String> {
    use std::os::unix::process::ExitStatusExt;
    if !is_native_wrapper(argv) {
        return Ok(());
    }
    let why = if status.code() == Some(forge_sandbox::native_agent_turn::EXIT_CLEANUP_UNCONFIRMED) {
        "the native agent turn could not show its job and volumes removed"
    } else if status.signal().is_some() {
        "the native agent turn was killed before it removed its job and volumes"
    } else {
        return Ok(());
    };
    let detail = format!("{why}; the next native turn reaps them");
    if let Some(cancel) = cancel {
        cancel.mark_unconfirmed(detail.clone());
    }
    Err(detail)
}
