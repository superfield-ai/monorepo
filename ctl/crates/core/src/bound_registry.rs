//! `oci-registry-sync-command`'s client half of the `registry_sync` request.

use super::{request_write_error, response_read_error, unreachable_message, wire, BoundError};
use std::path::Path;

/// Ask flowd on `socket_path` to fill every configured pin now. `Ok(None)`
/// means the daemon answered but does not know the request kind: it is too
/// old to sync a registry, and the caller must say so by name. `Err` is
/// unreachable or a protocol failure.
pub fn registry_sync(
    socket_path: &Path,
    caller_command: &str,
) -> Result<Option<wire::RegistrySyncResponse>, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::RegistrySyncRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::REGISTRY_SYNC_KIND.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(answer) = serde_json::from_slice::<wire::RegistrySyncResponse>(&response_bytes) {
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
            "unexpected answer to registry_sync: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode registry_sync response: {e}"
        ))),
    }
}
