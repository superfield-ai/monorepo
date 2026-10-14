//! `ci-run-outlives-submitter`'s client half of the `ledger_verdict` request.

use super::{request_write_error, response_read_error, unreachable_message, wire, BoundError};
use std::path::Path;

/// `ci-run-outlives-submitter`: ask flowd on `socket_path` for its newest
/// run-ledger lines for `project`/`sha`/`workflow_hash`. `Ok(None)` means the
/// daemon answered but does not know the request kind: it is too old for
/// ledger adoption, and the caller must say so by name. `Err` is unreachable
/// or a protocol failure. The ledger file itself is flowd's (mode 0600) and is
/// never read from here.
pub fn ledger_verdict(
    socket_path: &Path,
    project: &str,
    sha: &str,
    workflow_hash: &str,
    caller_command: &str,
) -> Result<Option<wire::LedgerVerdictResponse>, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::LedgerVerdictRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::LEDGER_VERDICT_KIND.to_string(),
        project: project.to_string(),
        sha: sha.to_string(),
        workflow_hash: workflow_hash.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(answer) = serde_json::from_slice::<wire::LedgerVerdictResponse>(&response_bytes) {
        if answer.kind == wire::LEDGER_VERDICT_KIND {
            return Ok(Some(answer));
        }
    }
    match serde_json::from_slice::<wire::RunStepResponse>(&response_bytes) {
        Ok(wire::RunStepResponse::Error { message, .. })
            if message.contains("unknown request kind") =>
        {
            Ok(None)
        }
        Ok(other) => Err(BoundError::Protocol(format!(
            "unexpected answer to ledger_verdict: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode ledger_verdict response: {e}"
        ))),
    }
}
