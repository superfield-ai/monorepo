//! `ci-scheduled-and-tag-triggered-runs`: the client half of the
//! `triggered_runs` request.

use super::{request_write_error, response_read_error, unreachable_message, wire, BoundError};
use std::path::Path;

/// Name `repo` (trunk `trunk`) to flowd's trigger scheduler as `project` and
/// read back the runs it fired, missed or could not start for it. `Ok(None)`
/// means the daemon answered but does not know the request kind: it is too
/// old to run triggered profiles. `Err` is unreachable or a protocol failure.
pub fn triggered_runs(
    socket_path: &Path,
    project: &str,
    repo: &str,
    trunk: &str,
    caller_command: &str,
) -> Result<Option<wire::TriggeredRunsResponse>, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::TriggeredRunsRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::TRIGGERED_RUNS_KIND.to_string(),
        project: project.to_string(),
        repo: repo.to_string(),
        trunk: trunk.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(answer) = serde_json::from_slice::<wire::TriggeredRunsResponse>(&response_bytes) {
        if answer.kind == wire::TRIGGERED_RUNS_KIND {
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
            "unexpected answer to triggered_runs: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode triggered_runs response: {e}"
        ))),
    }
}
