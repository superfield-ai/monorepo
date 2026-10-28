//! Per-request sender binding seam. Unimplemented contract.
//! `socket_grant::StreamPeer` pins the connection creator; that alone is explicitly insufficient.
use crate::lifecycle::ExecutionIdentity;
use crate::socket_grant::{Enrollment, Peer};

// Plan: fastenv-socket-sender-binding
// Intent: authenticate the process that sends each request, bound to its enrolled incarnation, cgroup,
//         boot and token, so a transferred descriptor plus token cannot act for another process.
// Approach: extend the existing `socket_grant::PeerProof`/`Enrollment` check from the connection to the
//           frame. `peer_now` is what the host reports for this frame's sender, compared with the
//           enrollment, never with the connection creator.
// Status: unimplemented contract. Image authorization moved to `registry_source` (Phase 2 refactor),
//         where it routes through the existing `layer_cache::DescriptorSource` seam.
#[derive(Debug, Clone)]
pub struct SenderObservation {
    pub claimed: ExecutionIdentity,
    pub peer_now: Peer,
    pub policy_epoch: u64,
}
pub trait RequestSenderAuthority {
    type VerifiedSender;
    type Error;
    fn verify_sender(
        &self,
        enrolled: &Enrollment,
        observed: &SenderObservation,
        frame: &[u8],
    ) -> Result<Self::VerifiedSender, Self::Error>;
}
