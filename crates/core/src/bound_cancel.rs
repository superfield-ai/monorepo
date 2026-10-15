//! `forgectl-ci-cancel-command`'s client half of the `cancel_run` request.

use super::{request_write_error, response_read_error, unreachable_message, wire, BoundError};
use std::path::Path;

/// Ask flowd on `socket_path` to cancel `run_id` of `project`. `Ok(None)`
/// means the daemon answered but does not know the request kind: it is too
/// old to cancel a run, and the caller must say so by name. `Err` is
/// unreachable or a protocol failure.
pub fn cancel_run(
    socket_path: &Path,
    project: &str,
    run_id: &str,
    caller_command: &str,
) -> Result<Option<wire::CancelRunResponse>, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::CancelRunRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::CANCEL_RUN_KIND.to_string(),
        project: project.to_string(),
        run_id: run_id.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(answer) = serde_json::from_slice::<wire::CancelRunResponse>(&response_bytes) {
        return Ok(Some(answer));
    }
    match serde_json::from_slice::<wire::RunStepResponse>(&response_bytes) {
        Ok(wire::RunStepResponse::Error { message, .. })
            if message.contains("unknown request kind") =>
        {
            Ok(None)
        }
        Ok(wire::RunStepResponse::Error {
            error_kind,
            message,
        }) => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        Ok(other) => Err(BoundError::Protocol(format!(
            "unexpected answer to cancel_run: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode cancel_run response: {e}"
        ))),
    }
}
