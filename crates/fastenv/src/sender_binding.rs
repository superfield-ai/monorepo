//! The data shape of an observed request sender.
//! The enforcement is in `socket_grant`, not here: `service::serve_gated_connection` reads the
//! kernel's `SCM_CREDENTIALS` for every request line (`FramedStreamReader`), pins that sender
//! (`SenderPeer`), and `Conn::admit_sender` checks it against the enrollment. The connection
//! creator (`StreamPeer`) alone never authorizes a request.
use crate::lifecycle::ExecutionIdentity;
use crate::socket_grant::Peer;

// Plan: fastenv-socket-sender-binding
// Intent: let a reviewer compare what the host reported for one frame's sender with the prepared
//         execution identity, without taking either as authority.
// Approach: a plain observation. `melt_runtime::runtime_review` compares `peer_now` with the pinned
//           process. The gate does not use this type: it works on `socket_grant::Peer` directly.
// Status: data shape only. A match here is not evidence of sender authentication; the executed
//         evidence is `crates/fastenv/tests/socket_grant.rs`.
#[derive(Debug, Clone)]
pub struct SenderObservation {
    pub claimed: ExecutionIdentity,
    pub peer_now: Peer,
    pub policy_epoch: u64,
}
