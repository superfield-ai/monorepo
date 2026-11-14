// service.rs — the service seam's sockets: the version 1 lifecycle server's bind, and the version 0
// seam (fork, exec, diff, and du over a unix socket) in `v0`, behind the `redesign-pending` feature.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md (the wire protocol)
//   - crates/fastenv/docs/redesign-architecture.md sections 4 and 5
//
// The version 0 contract (one JSON request per line, the four task limits, the agent CLI image
// catalog) is described in `v0`.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

// The version 0 seam calls fork, exec, diff, du and registry, the `redesign-pending` modules, so it is
// a gated child module. Nothing in this file imports a gated module.
#[cfg(feature = "redesign-pending")]
mod v0;
#[cfg(feature = "redesign-pending")]
pub use v0::*;

/// Bind the seam's socket, readable and writable by its owner only.
pub fn bind(socket: &Path) -> Result<UnixListener> {
    if socket.exists() {
        std::fs::remove_file(socket)
            .with_context(|| format!("cannot replace the stale socket {}", socket.display()))?;
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .context("cannot restrict the socket to its owner")?;
    Ok(listener)
}

// SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: once `fastenv serve` binds the
// version 0 socket only on an explicit `--socket`, this default has no caller (main.rs Serve arm).
/// The path of the socket under a data root, when the caller names none.
pub fn default_socket(root: &Path) -> PathBuf {
    root.join("service").join("fastenv.sock")
}

// ---- the version 1 lifecycle server (feature `fastenv-wire-lifecycle-server`) ---
//
// Kept apart from the version 0 code in `v0`, as the contract is: a connection
// negotiates a major version before any operation, and version 0's
// unversioned `fork`, `exec`, `diff` and `du` keep their meaning. A version 1
// connection speaks `wire_server`, which carries its own gate, journal,
// admission ledger and launcher.

/// Bind `socket` and serve version 1 on it, behind the socket grant. The
/// server reconciled the host before this returns its first reply: `Server::open`
/// runs restart recovery, expires every controller lease the previous daemon
/// held while preserving its replica reservations, and the token authority
/// refuses every request until it completes.
pub fn serve_v1(socket: &Path, server: &Arc<crate::wire_server::Server>) -> Result<()> {
    let listener = bind(socket)?;
    server.serve(listener).context("serve version 1")
}
