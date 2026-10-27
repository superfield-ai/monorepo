//! Sender binding and image authority seams. Unimplemented contract.
//! SO_PEERCRED alone is explicitly insufficient.
use crate::backend::ImageRef;
use crate::lifecycle::ExecutionIdentity;

// Plan: fastenv-socket-sender-binding, fastenv-registry-live-source,
//       fastenv-launcher-from-melt, fastenv-wire-lifecycle-server
// Intent: bind every operation and image authorization to the actual sender.
// Approach: require separately enrolled per-message evidence, including cache hits.
// Status: unimplemented contract; SO_PEERCRED alone is explicitly insufficient.
#[derive(Debug, Clone)]
pub struct SenderObservation {
    pub execution: ExecutionIdentity,
    pub pid: u32,
    pub policy_epoch: u64,
}
pub trait SenderAndImageAuthority {
    type VerifiedSender;
    type AuthorizedImage;
    type Error;
    fn verify_sender(&self, observed: &SenderObservation, frame: &[u8])
        -> Result<Self::VerifiedSender, Self::Error>;
    fn authorize_image(&self, sender: &Self::VerifiedSender, image: &ImageRef)
        -> Result<Self::AuthorizedImage, Self::Error>;
}
