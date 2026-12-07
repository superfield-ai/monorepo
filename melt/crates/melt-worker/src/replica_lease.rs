//! The worker side of replica credentials (feature `melt-worker-replica-identity-from-lease`).
//!
//! Canonical: `melt/docs/design/deploy.md` ("Replica credentials"). The scheduler serves each scaled replica its
//! queue API certificate, its key and the API server's CA on the replica's own melt-cred lease socket, and names
//! that socket, the scope and the tenant in the replica's environment (`melt-cli`'s `replica_credentials`, which
//! uses the names below). This module is how a replica reads them back. Any worker binary links it, not only
//! `melt worker`.
//!
//! Each read takes one lease, reads it once and revokes it. Nothing is written to disk. The client is
//! `melt-lease`, not melt-cred, so a worker links no store, no keys and no vault (WORKER-P-001).

use std::path::{Path, PathBuf};
use std::time::Duration;

use melt_lease::{ClientError, LeaseClient, LeaseError, Secret};
use serde_json::Value;
use zeroize::Zeroizing;

/// The replica's lease socket.
pub const ENV_CRED_SOCKET: &str = "MELT_CRED_SOCKET";
/// The scope the replica leases on that socket.
pub const ENV_CRED_SCOPE: &str = "MELT_WORKER_CRED_SCOPE";
/// The tenant the replica's certificate is enrolled under.
pub const ENV_TENANT: &str = "MELT_WORKER_TENANT";
/// The scope that holds the replica's queue API credential.
pub const CRED_SCOPE: &str = "queue-worker";
/// The ttl a read asks for. The read follows at once and the lease is revoked after it.
const READ_TTL: Duration = Duration::from_secs(30);

/// Read one named secret scope from a lease socket: one lease, read once, revoked. Nothing is written to disk.
pub fn read_scope(socket: &Path, scope: &str) -> Result<Secret, String> {
    let mut c = LeaseClient::connect(socket)
        .map_err(|e| format!("{ENV_CRED_SOCKET} {}: {e:?}", socket.display()))?;
    let grant = c.issue(scope, READ_TTL).map_err(|e| match e {
        // The socket forwards why it could not check this replica, such as `grant-expired`. Named first, so the log
        // line says what was refused and whose call it was.
        ClientError::Refused(LeaseError::UpstreamRefused { field, reason }) => format!(
            "lease on {scope}: {reason}: the provider refused the scheduler's check of this replica's process, made with the scheduler's job token (refused field: {field})"
        ),
        e => format!("lease on {scope}: {e:?}"),
    })?;
    let secret = c
        .read(&grant.id)
        .map_err(|e| format!("lease read on {scope}: {e:?}"));
    // Revoked whether or not the read succeeded. A failed revoke leaves a lease that expires within READ_TTL.
    let _ = c.revoke(&grant.id);
    secret
}

/// What a replica reads from its lease socket: its client identity and the CA it trusts for the API server.
/// One lease, read once and revoked. Nothing is written to disk.
pub fn identity_from_lease(
    socket: &Path,
    scope: &str,
) -> Result<(melt_quic::Identity, melt_quic::Trust), String> {
    let secret = read_scope(socket, scope)?;
    let v: Value = serde_json::from_slice(secret.expose())
        .map_err(|_| format!("the {scope} credential is not the expected bundle"))?;
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(|s| Zeroizing::new(s.to_owned()))
            .ok_or_else(|| format!("the {scope} credential has no {k}"))
    };
    let identity =
        melt_quic::Identity::from_pem(field("cert_pem")?.as_bytes(), field("key_pem")?.as_bytes())
            .map_err(|e| format!("the leased certificate does not load: {e}"))?;
    let trust = melt_quic::Trust::from_ca_pem(field("ca_pem")?.as_bytes())
        .map_err(|e| format!("the leased CA does not load: {e}"))?;
    Ok((identity, trust))
}

/// The lease socket and credential scope a replica's environment names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaLease {
    pub socket: PathBuf,
    /// The scope of the queue API credential. [`CRED_SCOPE`] when the environment names none.
    pub scope: String,
}

impl ReplicaLease {
    /// From this process's environment. `None` when it names no lease socket: the worker is not a scaled replica.
    pub fn from_env() -> Option<ReplicaLease> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// From any key lookup, such as a parsed config. `None` when it names no lease socket.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Option<ReplicaLease> {
        let socket = get(ENV_CRED_SOCKET).filter(|s| !s.is_empty())?;
        Some(ReplicaLease {
            socket: PathBuf::from(socket),
            scope: get(ENV_CRED_SCOPE)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| CRED_SCOPE.to_owned()),
        })
    }

    /// The replica's queue API identity and the CA it trusts.
    pub fn identity(&self) -> Result<(melt_quic::Identity, melt_quic::Trust), String> {
        identity_from_lease(&self.socket, &self.scope)
    }

    /// One named secret scope served on the same socket.
    pub fn read_secret(&self, scope: &str) -> Result<Secret, String> {
        read_scope(&self.socket, scope)
    }
}
