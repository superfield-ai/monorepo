//! Inert design seams for lifecycle preparation and activation. No daemon, grant, profile or wire opcode
//! is registered here. The wire contract itself is `backend::{Envelope, Mutation, Backend}`; these seams
//! only name the server-side and launcher-side obligations that contract still lacks.
use std::num::NonZeroU32;

use crate::backend::{Envelope, Generation, ImageRef, IncarnationId, Operation, Scope};
use crate::journal::ProcessIdentity;

// Plan: fastenv-wire-lifecycle-server
// Intent: serve the v1 mutations of `backend::Mutation` over the real Unix server, credential-free first.
// Approach: the server side of the existing `Backend`/`WireBackend` client contract. Journal the envelope
//           before any side effect, admit it with `Capabilities::admit`, and answer an unknown outcome by
//           querying the same request id. The caller is a principal verified by `socket_grant`, never a field.
// Status: proposed scaffold; nothing implements this trait, and the existing `service.rs` fork/exec seam
//         is unchanged. No capability is advertised.
pub trait LifecycleServer {
    /// A caller the socket grant authority already verified for this request.
    type VerifiedCaller;
    type Error;
    fn accept(
        &self,
        caller: &Self::VerifiedCaller,
        envelope: &Envelope,
    ) -> Result<Operation, Self::Error>;
    /// Reconcile accepted and unknown operations and the process inventory after a restart.
    fn recover(&self) -> Result<Vec<Operation>, Self::Error>;
}

// Plan: fastenv-socket-sender-binding, fastenv-credential-activation, ccsd-bind-session-to-container
// Intent: one execution identity shared by preparation, sender binding and credential binding.
// Approach: reuse the journal's pinned `ProcessIdentity` (boot id, pid, start time, cgroup) rather than a
//           second copy of those fields. An unverified observation, never a bearer grant.
// Status: proposed scaffold (Phase 2 refactor); nothing verifies any field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionIdentity {
    pub scope: Scope,
    pub generation: Generation,
    pub incarnation: IncarnationId,
    pub process: ProcessIdentity,
}

// Plan: fastenv-credential-activation, ccsd-bind-session-to-container
// Intent: a prepared-but-not-running identity that a credential binding can name before release.
// Approach: the activation nonce is single-use proposal data; consumption must be durable and happen
//           before the entry barrier is released.
// Status: proposed scaffold; no barrier, consumption or process start is implemented.
#[derive(Debug, Clone)]
pub struct PreparedIdentity {
    pub execution: ExecutionIdentity,
    pub image: ImageRef,
    pub activation_nonce: [u8; 32],
}

// Plan: fastenv-launcher-from-melt
// Intent: a trusted static prepare barrier, and an explicit nonzero image/host user mapping.
// Approach: `prepare_held` stops before any image or pre-start code runs. An image needing root or several
//           users is refused by field, never remapped silently. Melt's launcher stays the working path.
// Status: proposed scaffold; no launcher code is moved, no process is created, nothing implements it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserMapping {
    SingleNonzero {
        image_uid: NonZeroU32,
        image_gid: NonZeroU32,
        host_uid: NonZeroU32,
    },
    Refused {
        field: &'static str,
        reason: String,
    },
}
/// What releases a held barrier. A credential mode other than `none` needs a consumed activation.
#[derive(Debug)]
pub enum ReleaseAuthority<C> {
    CredentialFree,
    ConsumedActivation(C),
}
pub trait PrepareBarrier {
    /// A prepared process that has not executed image code.
    type Held;
    type Error;
    fn prepare_held(
        &self,
        envelope: &Envelope,
        mapping: &UserMapping,
    ) -> Result<(PreparedIdentity, Self::Held), Self::Error>;
    fn release<C>(
        &self,
        held: Self::Held,
        authority: ReleaseAuthority<C>,
    ) -> Result<(), Self::Error>;
}

// Plan: fastenv-credential-activation
// Intent: validate an activation receipt's issuer, epoch, audience, incarnation, nonce and expiry, and
//         consume it durably before the barrier is released.
// Approach: the gate returns a consumed token only a `PrepareBarrier::release` accepts; an unknown
//           outcome is retained for reconciliation, never retried as a fresh activation.
// Status: proposed scaffold; no receipt format, verifier or consumption store exists.
pub trait ActivationGate {
    type Consumed;
    type Error;
    fn consume(
        &self,
        prepared: &PreparedIdentity,
        receipt: &[u8],
    ) -> Result<Self::Consumed, Self::Error>;
}
