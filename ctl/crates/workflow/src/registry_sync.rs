//! `oci-registry-sync-command`: `forgectl registry sync`, the client of
//! flowd's `registry_sync` request.

use forge_core::bound::wire::RegistrySyncResponse;
use forge_core::Database;

/// The per-pin lines flowd answered with, and whether every pin ended held in
/// full. `Err` is a refusal, an old daemon, or flowd unreachable.
pub fn sync_registry(db: &Database) -> Result<(Vec<String>, bool), String> {
    let config = db.config();
    if !config.is_flowd_v1() {
        return Err(
            "registry sync: refused: syncing the registry asks flowd's v1 socket \
             (flowd.socket); this node names flowd.endpoint, which has no registry_sync request"
                .to_string(),
        );
    }
    let socket = config.flowd_socket.value.clone();
    let spawned = forge_ci::lazy_spawn::ensure_flowd_reachable(&socket);
    match forge_core::bound::registry_sync(&socket, "forgectl registry sync") {
        Ok(Some(RegistrySyncResponse::Synced { lines, unstocked })) => Ok((lines, unstocked == 0)),
        Ok(Some(RegistrySyncResponse::Refused { reason })) => {
            Err(format!("registry sync: refused: {reason}"))
        }
        Ok(None) => Err(format!(
            "registry sync: refused: the flowd at {} is too old to sync a registry (it does \
             not know the registry_sync request); restart it onto a current build",
            socket.display()
        )),
        Err(e) => Err(forge_ci::lazy_spawn::with_spawn_note(
            format!("registry sync: {e}"),
            &spawned,
            &socket,
        )),
    }
}
