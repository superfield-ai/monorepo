//! Inert design seams for the Hero Pass. No daemon, grant, profile or wire opcode
//! is registered here. These values describe obligations, never authority.
use crate::backend::{Generation, ImageRef, IncarnationId, RequestId, Scope, ServiceSpec};
use std::num::NonZeroU64;

// Plan: fastenv-wire-lifecycle-server, fastenv-launcher-from-melt, fastenv-seam-services
// Intent: connect admission, a trusted prepare barrier and durable lifecycle recovery.
// Approach: correlate existing wire identities before selecting any real adapter.
// Status: proposal only; no process is launched and no capability is advertised.
#[derive(Debug, Clone)]
pub struct WorkloadIntent {
    pub request: RequestId,
    pub scope: Scope,
    pub generation: Generation,
    pub spec: ServiceSpec,
}
// Phase 2: one execution observation is shared by preparation and sender review.
// It remains an unverified observation; it is never a transferable bearer grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionIdentity {
    pub scope: Scope,
    pub generation: Generation,
    pub incarnation: IncarnationId,
    pub boot_id: String,
    pub process_start: u64,
    pub cgroup_identity: String,
}
#[derive(Debug, Clone)]
pub struct PreparedIdentity {
    pub execution: ExecutionIdentity,
    pub image: ImageRef,
    pub activation_nonce: [u8; 32],
}

// Plan: fastenv-socket-sender-binding, fastenv-registry-live-source
// Intent: bind every operation and image authorization to the actual sender.
// Approach: require separately enrolled per-message evidence, including cache hits.
// Status: unimplemented contract; SO_PEERCRED alone is explicitly insufficient.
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

// Plan: fastenv-controller-reservations, fastenv-runtime-watchdog
// Intent: retain capacity for uncertain starts and enforce deadlines independently.
// Approach: service-owned epochs/reservations and watchdog acknowledgment precede activation.
// Status: contract only; counters and deadlines are not enforced here.
pub struct ReservationIntent {
    pub scope: Scope,
    pub generation: Generation,
    pub controller_epoch: NonZeroU64,
    pub worker_type: String,
    pub max_replicas: NonZeroU64,
    pub deadline_unix_ms: Option<NonZeroU64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacityState { Prepared, Starting, Running, Draining, Stopping, Unknown, Cleaned }
impl CapacityState {
    /// A planning rule, not the authoritative reservation store.
    pub fn retains_reservation(self) -> bool { self != Self::Cleaned }
}

// Plan: fastenv-network-relay, fastenv-network-datagrams
// Intent: name bounded, revocable endpoints without ambient networking.
// Approach: TCP and datagrams have distinct grant requirements and generation binding.
// Status: no sockets or host network configuration; datagram feasibility remains open.
pub struct NetworkIntent {
    pub incarnation: IncarnationId,
    pub generation: Generation,
    pub endpoints: Vec<EndpointIntent>,
}
#[derive(Debug, Clone)]
pub enum EndpointIntent {
    Tcp { grant: String, destination: String, max_connections: NonZeroU64 },
    Datagram { grant: String, destination: String, max_packet_bytes: NonZeroU64,
        max_packets: NonZeroU64, expires_unix_ms: NonZeroU64 },
}

// Plan: fastenv-native-containment-prototype, fastenv-recursive-containment,
//       fastenv-policy-tightening-transaction
// Intent: child authority must remain inside independently enforced ancestry bounds.
// Approach: distinguish proposed policy, persistent fencing, enforcement and committed policy.
// Status: proposal; a parent label is not containment and no payload namespace right is added.
pub struct DescendantIntent {
    pub parent: IncarnationId,
    pub parent_policy_digest: [u8; 32],
    pub requested_policy_digest: [u8; 32],
    pub ancestry_budget_digest: [u8; 32],
    pub expected_parent_epoch: NonZeroU64,
}
#[derive(Debug, Clone, Copy)]
pub enum TighteningPhase { Requested, Fenced, Enforcing, Verifying, Committed, Unknown }
pub trait DescendantBoundary {
    type Fence;
    type IndependentlyEnforcedBoundary;
    type Error;
    fn fence(&self, intent: &DescendantIntent) -> Result<Self::Fence, Self::Error>;
    fn enforce(&self, fence: &Self::Fence) -> Result<Self::IndependentlyEnforcedBoundary, Self::Error>;
    fn commit(&self, fence: Self::Fence, boundary: Self::IndependentlyEnforcedBoundary)
        -> Result<(), Self::Error>;
}

// Plan: fastenv-runtime-log-pipeline, fastenv-wire-event-log-streams,
//       fastenv-runtime-telemetry
// Intent: preserve raw-monitor and redacted-public separation and immutable attribution.
// Approach: distinct cursor types and bounded replay requirements; gaps require snapshots.
// Status: no capture/exporter/stream implementation; never feeds public bytes to a monitor.
#[derive(Debug, Clone)]
pub struct RawMonitorCursor { pub segment: [u8; 16], pub offset: u64 }
#[derive(Debug, Clone)]
pub struct PublicLogCursor { pub stream: [u8; 16], pub offset: u64 }
#[derive(Debug, Clone)]
pub enum Replay<T> { From(T), SnapshotRequired { reason: String } }
pub struct StreamIntent<C> {
    pub incarnation: IncarnationId,
    pub cursor: Replay<C>,
    pub max_buffer_bytes: NonZeroU64,
    pub deadline_unix_ms: NonZeroU64,
    pub policy_epoch: NonZeroU64,
}
pub struct TelemetryIntent {
    pub incarnation: IncarnationId,
    pub collector_grant: String,
    pub max_queue_samples: NonZeroU64,
}

// Plan: fastenv-credential-activation
// Intent: never release the static entry barrier before durable receipt consumption.
// Approach: the service validates CCSD evidence, then journals consumption, then releases.
// Status: trait only; implementations must independently verify every receipt binding.
pub trait ActivationBarrier {
    type Receipt;
    type ConsumedReceipt;
    type Error;
    fn consume(&self, identity: &PreparedIdentity, receipt: Self::Receipt)
        -> Result<Self::ConsumedReceipt, Self::Error>;
    fn release(&self, identity: &PreparedIdentity, receipt: Self::ConsumedReceipt)
        -> Result<(), Self::Error>;
}

// Plan: fastenv-docker-app-profile-completion, fastenv-ext-vm-per-org
// Intent: keep optional provider compatibility and per-org VM authority explicit.
// Approach: describe missing admission evidence without publishing profile support.
// Status: proposal; Docker remains explicit and optional, VM remains unavailable.
#[derive(Debug, Clone)]
pub enum PlacementIntent {
    NativeSingleOrg { domain: String },
    DockerLocalApp { retained_volume: String, approved_file_objects: Vec<String> },
    OrgVm { org: String, guest_trust_digest: [u8; 32], kernel_digest: [u8; 32] },
}

/// Review-only dependency graph vocabulary. These are requirements, not capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Obligation {
    SenderBinding, CurrentImageAuthorization, TrustedPrepareBarrier, DurableLifecycle,
    FencedReservations, IndependentDeadline, BoundedTcp, BoundedDatagrams,
    RecursiveContainment, TighteningFence, RawLogMonitor, PublicReplay,
    EnrolledTelemetry, DurableActivation, DockerAppParity, OrgVmIsolation,
}
pub fn lifecycle_obligations() -> Vec<Obligation> {
    vec![Obligation::SenderBinding, Obligation::CurrentImageAuthorization,
        Obligation::TrustedPrepareBarrier, Obligation::DurableLifecycle,
        Obligation::FencedReservations, Obligation::IndependentDeadline,
        Obligation::BoundedTcp, Obligation::BoundedDatagrams,
        Obligation::RecursiveContainment, Obligation::TighteningFence,
        Obligation::RawLogMonitor, Obligation::PublicReplay,
        Obligation::EnrolledTelemetry, Obligation::DurableActivation,
        Obligation::DockerAppParity, Obligation::OrgVmIsolation]
}
