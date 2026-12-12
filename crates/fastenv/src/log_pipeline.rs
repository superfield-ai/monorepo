// log_pipeline.rs — bounded raw protected capture, the privileged monitor
// subscription with durable segment/cursor acknowledgment, and the separately
// addressed redacted public stream.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md ("Log capture,
//     detection, and public redaction") — the contract this file implements
//   - ccsd/docs/adr/0006-monitoring.md — the source contract, the bounds and
//     the mandatory-source threshold the monitor side keeps
//   - crates/fastenv/docs/service-seam.md ("The log pipeline, as implemented")
//
// What this is. A library: the capture spool, the monitor subscription and the
// public stream, on real files under the runtime's own uid, charged through
// `quota::admission`. No server calls it: the version 1 wire server still
// reports `events` and `logs` as `false` because no streaming transport exists
// (`fastenv-wire-event-log-streams` owns that, and `ScopedStreams` below is
// still its unimplemented scaffold). The optional Docker adapter's own `logs`
// is the engine's log tail, not this spool. The monitor that scans and stores
// incidents, the CCSD denial and the freeze are CCSD's
// (`ccsd-container-log-adapter`); this file is the protected source it reads
// and the acknowledgment it must earn.
//
// Rules this file keeps:
//   - A log byte has `(incarnation, segment, raw_offset)` identity, and a raw
//     offset is a byte offset in that segment's file. Segment numbers are
//     allocated monotonically and never reused, and every segment records the
//     capture generation that wrote it, so a restored cursor cannot mistake a
//     rotated or reused file for old content.
//   - Raw and redacted offsets are not interchangeable. The two streams have
//     disjoint segment number spaces (public segments start at
//     `PUBLIC_SEGMENT_BASE`), so a cursor of one stream names a segment the
//     other's index does not hold and is refused by name. A public cursor also
//     carries the redaction version its offsets belong to.
//   - No raw byte leaves through a public read. `read_public` only ever opens
//     the public stream's own files.
//   - The monitor's acknowledgment follows durable incident storage, and it
//     must present back the digest of exactly the raw bytes it was served. A
//     receipt computed over anything else -- redacted output, a replayed
//     range, bytes from another position -- is `scan-not-of-raw-bytes` and the
//     durable cursor does not move, so the incident is re-scanned instead of
//     lost.
//   - A gap inside the acknowledged range must be acknowledged by its record
//     id. Nothing silently advances past unseen data.
//   - In monitored mode a chunk is published only after acknowledgment, and a
//     raw segment is deleted only once both the acknowledged and the published
//     cursors are durably past it.
//   - Publication holds back the last `overlap_bytes` of its publishable range,
//     so a credential can never straddle the cut and be half published. A run
//     longer than one record without a boundary is cut anyway and declared as
//     incomplete coverage.
//   - A required-monitor profile never discards unscanned bytes: a full spool
//     backpressures, and nothing is written and nothing is lost. A profile that
//     declares the unmonitored gap may drop, with an explicit gap record, and
//     then never reports complete coverage.
//   - Cleanup headroom is reserved out of the admission headroom pool before
//     any work-class capacity is taken, and capture never draws on it. Closing
//     a capture, recording its gaps and releasing it take no work budget, so
//     termination stays possible with the work budget exhausted.
//   - A closed capture is charged only the bytes its spool still retains, at
//     close and again at every open. Closed captures are released after
//     `ended_retention_secs`, and the oldest go first when a new capture would
//     not fit. An open capture is never shrunk or released for room.
//
// Not implemented here, and not claimed: the signed source-registration policy
// (ADR 0006) is an operator-configured enrollment value here, not a signature;
// CCSD's incident store, provider revocation, denial latch and freeze; the wire
// transport for either stream; the collector exporter (`fastenv-runtime-telemetry`).

pub mod detect;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backend::{IncarnationId, LogCursor, Refusal, Scope};
use crate::journal::Clock;
use crate::quota::admission::{AdmissionError, Class, Kind, Ledger, ReserveRequest, Resources};
use crate::quota::durable::{Store, StoreError};
use detect::Redactor;

// ---- the shared wire vocabulary, unchanged -----------------------------------
//
// `melt_runtime::runtime_review` and the Platform example compare these, so
// their shape is the contract two other products already read.

/// Position in the protected raw stream. Only an enrolled monitor may hold one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMonitorCursor {
    pub incarnation: IncarnationId,
    pub position: LogCursor,
    pub policy_epoch: NonZeroU64,
}

/// Position in the redacted stream that clients may read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicLogCursor {
    pub incarnation: IncarnationId,
    pub position: LogCursor,
    pub redaction_version: String,
}

#[derive(Debug, Clone)]
pub struct StreamIntent<C> {
    /// Where to resume; `None` means from the start of the retained stream, never "from now".
    pub resume_from: Option<C>,
    pub max_bytes: NonZeroU64,
}

/// Why a stretch of a stream is not there. Every one of them is recorded with
/// its position and, where it is known, the number of bytes lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureGap {
    /// Retention removed a segment the monitor had not acknowledged. Only
    /// reachable in a profile that does not require monitoring.
    Rotation,
    /// The spool bound had no room and the profile permits dropping.
    SpoolFull,
    /// A restart: the writer's output did not survive it, or a segment file
    /// disagreed with its durable length.
    Restart,
    Unknown(String),
}

impl CaptureGap {
    pub fn name(&self) -> &str {
        match self {
            CaptureGap::Rotation => "rotation",
            CaptureGap::SpoolFull => "spool-full",
            CaptureGap::Restart => "restart",
            CaptureGap::Unknown(_) => "unknown",
        }
    }
}

/// One recorded loss in the raw stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapRecord {
    /// Record id. The monitor acknowledges a gap by this id.
    pub seq: u64,
    pub kind: CaptureGap,
    /// The raw position the loss is at: nothing is stored between the byte
    /// before it and the byte at it.
    pub at: LogCursor,
    /// Bytes known lost. 0 when the count is not knowable.
    pub bytes_lost: u64,
}

// ---- settings and policy -----------------------------------------------------

/// Public segment numbers start here, so a raw and a public cursor can never
/// name the same segment. This is what makes the two offset spaces
/// structurally non-interchangeable rather than non-interchangeable by
/// convention.
pub const PUBLIC_SEGMENT_BASE: u64 = 1 << 32;
/// One batch (ADR 0006).
pub const MAX_BATCH_BYTES: u64 = 1024 * 1024;
/// The mandatory-source lag threshold ADR 0006 proposes.
pub const DEFAULT_MONITOR_LAG_MS: u64 = 30_000;
/// Headroom one capture reserves for its own gap and terminal records.
pub const CLEANUP_RECORD_BYTES: u64 = 4096;
/// How long a closed capture of an ended job is kept by default: 7 days.
pub const DEFAULT_ENDED_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;
const STATE_VERSION: u32 = 1;
const SCAN_DOMAIN: &str = "fastenv-log-scan-1";

/// What the capture may do with output it cannot scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Monitoring {
    /// A required-monitor profile. Capture never discards unscanned bytes; a
    /// full spool backpressures. Monitoring loss stops activation of new
    /// credentialed work.
    Required,
    /// Monitored, but loss degrades health only (ADR 0006's optional source).
    /// A full spool drops with an explicit gap and coverage stops being
    /// complete.
    Optional,
    /// A profile that declares the unmonitored-output gap, for example
    /// `local-app`. It may drop and rotate with explicit gap records and never
    /// reports complete coverage.
    Declared,
}

impl Monitoring {
    pub fn name(self) -> &'static str {
        match self {
            Monitoring::Required => "required",
            Monitoring::Optional => "optional",
            Monitoring::Declared => "declared-gap",
        }
    }

    /// Whether unscanned bytes may be discarded.
    pub fn may_discard(self) -> bool {
        self != Monitoring::Required
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    /// The grant node capture is charged to. The spool's bound is reserved up
    /// front, so capture can never exceed the budget that admitted it.
    pub node: String,
    pub max_segment_bytes: u64,
    pub max_raw_bytes: u64,
    pub max_public_bytes: u64,
    pub max_batch_bytes: u64,
    /// How much of the end of a publishable range is held back, and how much
    /// already-seen raw the monitor is served before its cursor. Both are the
    /// declared maximum match length.
    pub overlap_bytes: u64,
    pub max_record_bytes: u64,
    pub monitor_lag_ms: u64,
    /// The policy epoch an enrolled monitor and its cursors must carry.
    pub policy_epoch: NonZeroU64,
    /// The enrollment value an adapter presents. ADR 0006's signed source
    /// registration is CCSD's and is not implemented here; this is the
    /// operator-configured stand-in, and it is named as such.
    pub monitor_authorization: String,
    /// How long a closed capture of an ended job is kept for its logs stream
    /// before a retention pass releases it. A new capture that would not fit
    /// the budget releases the oldest closed captures sooner.
    pub ended_retention_secs: u64,
}

impl Settings {
    pub fn new(node: &str) -> Settings {
        Settings {
            node: node.to_owned(),
            max_segment_bytes: 64 * 1024,
            max_raw_bytes: 4 * 1024 * 1024,
            max_public_bytes: 4 * 1024 * 1024,
            max_batch_bytes: MAX_BATCH_BYTES,
            overlap_bytes: detect::MAX_MATCH_BYTES as u64,
            max_record_bytes: detect::MAX_RECORD_BYTES as u64,
            monitor_lag_ms: DEFAULT_MONITOR_LAG_MS,
            policy_epoch: NonZeroU64::new(1).unwrap(),
            monitor_authorization: String::new(),
            ended_retention_secs: DEFAULT_ENDED_RETENTION_SECS,
        }
    }
}

/// What an adapter presents to be admitted as the monitor of this source.
#[derive(Debug, Clone)]
pub struct MonitorPolicy {
    pub monitor_id: String,
    pub policy_epoch: NonZeroU64,
    pub authorization: String,
}

/// Proof that the holder was admitted as the enrolled monitor. It has no
/// public constructor: the only way to hold one is [`Pipeline::enroll_monitor`],
/// so the raw subscription cannot be reached by a caller that was not admitted.
#[derive(Debug, Clone)]
pub struct MonitorEnrollment {
    monitor_id: String,
    policy_epoch: NonZeroU64,
}

impl MonitorEnrollment {
    pub fn monitor_id(&self) -> &str {
        &self.monitor_id
    }
    pub fn policy_epoch(&self) -> NonZeroU64 {
        self.policy_epoch
    }
}

// ---- the seams ---------------------------------------------------------------

/// The protected source contract. `Pipeline` implements it.
pub trait ProtectedCapture {
    /// Proof of monitor enrollment. The subscription is not reachable without it.
    type Monitor;
    type MonitorSubscription;
    type PersistedIncidents;
    type Error;
    fn subscribe_monitor(
        &self,
        who: &Self::Monitor,
        from: &RawMonitorCursor,
    ) -> Result<Self::MonitorSubscription, Self::Error>;
    /// Acknowledge only with a token for incidents that are already durable.
    fn acknowledge(
        &self,
        who: &Self::Monitor,
        through: &RawMonitorCursor,
        stored: Self::PersistedIncidents,
    ) -> Result<(), Self::Error>;
}

/// The seam a wire log stream is served through. `wire_streams::LogSource`
/// implements it over `Pipeline::read_public` and the journal's record of which
/// principal and scope an incarnation belongs to (feature
/// `fastenv-wire-event-log-streams`); `Pipeline` itself knows incarnations and
/// not principals, so the verified caller is the server's, never this file's.
pub trait ScopedStreams {
    type VerifiedCaller;
    type LogStream;
    type Error;
    fn open_public_logs(
        &self,
        caller: &Self::VerifiedCaller,
        intent: &StreamIntent<PublicLogCursor>,
    ) -> Result<Self::LogStream, Self::Error>;
}

// Plan: fastenv-runtime-telemetry
// Intent: enrolled principal/incarnation/tier attribution with bounded exporter queues and an explicitly
//         granted collector; a caller cannot replace the destination or block cleanup on an export.
// Approach: the collector is an operator-declared endpoint name from `NetworkSpec::egress`, never a URL;
//           dropped samples are counted.
// Status: proposed scaffold; no collector or exporter is configured.
#[derive(Debug, Clone)]
pub struct TelemetryIntent {
    pub scope: Scope,
    pub incarnation: IncarnationId,
    pub retention_version: String,
    pub collector_endpoint: String,
    pub max_queued_records: NonZeroU64,
    pub sampling_digest: [u8; 32],
}

// ---- refusals ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineError {
    UnknownIncarnation {
        incarnation: String,
    },
    AlreadyCapturing {
        incarnation: String,
    },
    CaptureClosed {
        incarnation: String,
    },
    CaptureReleased {
        incarnation: String,
    },
    MonitorNotAuthorized,
    PolicyEpochStale {
        configured: u64,
        presented: u64,
    },
    /// A cursor naming a segment the raw index does not hold. A public cursor
    /// presented as a raw one lands here.
    UnknownRawSegment {
        segment: u64,
    },
    /// A cursor naming a segment the public index does not hold. A raw cursor
    /// presented as a public one lands here.
    UnknownPublicSegment {
        segment: u64,
    },
    SegmentGenerationMismatch {
        segment: u64,
        held: u64,
        presented: u64,
    },
    OffsetOutOfRange {
        stream: &'static str,
        segment: u64,
        offset: u64,
        len: u64,
    },
    RawPruned {
        earliest: LogCursor,
    },
    PublicPruned {
        earliest: LogCursor,
    },
    RedactionVersionMismatch {
        held: String,
        presented: String,
    },
    AckBackwards {
        acked: LogCursor,
        presented: LogCursor,
    },
    AckPastFrontier {
        frontier: LogCursor,
        presented: LogCursor,
    },
    IncidentsNotDurable,
    /// The receipt was not computed over the raw bytes of the range it
    /// acknowledges.
    ScanNotOfRawBytes {
        expected: String,
        presented: String,
    },
    IncidentOutOfRange {
        at: LogCursor,
    },
    GapNotAcknowledged {
        seq: u64,
        kind: CaptureGap,
    },
    ReceiptChanged {
        through: LogCursor,
    },
    MonitorUnavailable {
        reason: String,
    },
    /// A budget on the chain from the grant to the domain lacks room for the
    /// spool's bound. Nothing is captured.
    Budget(AdmissionError),
    /// The cleanup headroom cannot hold this capture's own gap record, so the
    /// capture is refused: termination must stay recordable.
    CleanupHeadroom(AdmissionError),
    PersistenceFailed(String),
    Corrupt(String),
    Locked(String),
    Io(String),
}

impl PipelineError {
    /// The refusal a caller receives. Every variant is refused by field.
    pub fn refusal(&self) -> Refusal {
        use PipelineError as E;
        match self {
            E::UnknownIncarnation { incarnation } => Refusal::new(
                "incarnation",
                &format!("unknown-incarnation: no capture is open for {incarnation}"),
                None,
            ),
            E::AlreadyCapturing { incarnation } => Refusal::new(
                "incarnation",
                &format!("already-capturing: {incarnation} already has a capture spool"),
                None,
            ),
            E::CaptureClosed { incarnation } => Refusal::new(
                "incarnation",
                &format!("capture-closed: no more output can arrive for {incarnation}"),
                None,
            ),
            E::CaptureReleased { incarnation } => Refusal::new(
                "incarnation",
                &format!("capture-released: {incarnation}'s spool is gone"),
                None,
            ),
            E::MonitorNotAuthorized => Refusal::new(
                "monitor",
                "monitor-not-authorized: the enrollment value is not the configured one",
                Some("monitored-capture"),
            ),
            E::PolicyEpochStale {
                configured,
                presented,
            } => Refusal::new(
                "policy_epoch",
                &format!(
                    "policy-epoch-stale: the source is at {configured}, the request presented {presented}"
                ),
                None,
            ),
            E::UnknownRawSegment { segment } => Refusal::new(
                "position.segment",
                &format!(
                    "unknown-raw-segment: {segment} is not a raw segment of this incarnation; raw and public offsets are not interchangeable"
                ),
                None,
            ),
            E::UnknownPublicSegment { segment } => Refusal::new(
                "position.segment",
                &format!(
                    "unknown-public-segment: {segment} is not a public segment of this incarnation; raw and public offsets are not interchangeable"
                ),
                None,
            ),
            E::SegmentGenerationMismatch {
                segment,
                held,
                presented,
            } => Refusal::new(
                "position.segment",
                &format!(
                    "segment-generation-mismatch: segment {segment} was written by capture generation {held}, the cursor is from {presented}"
                ),
                None,
            ),
            E::OffsetOutOfRange {
                stream,
                segment,
                offset,
                len,
            } => Refusal::new(
                "position.offset",
                &format!(
                    "{stream}-offset-out-of-range: segment {segment} holds {len} bytes, the cursor is at {offset}"
                ),
                None,
            ),
            E::RawPruned { earliest } => Refusal::new(
                "position",
                &format!(
                    "raw-pruned: the retained raw stream starts at segment {} offset {}",
                    earliest.segment, earliest.offset
                ),
                None,
            ),
            E::PublicPruned { earliest } => Refusal::new(
                "position",
                &format!(
                    "public-pruned: the retained public stream starts at segment {} offset {}",
                    earliest.segment, earliest.offset
                ),
                None,
            ),
            E::RedactionVersionMismatch { held, presented } => Refusal::new(
                "redaction_version",
                &format!(
                    "redaction-version-mismatch: this stream is {held}, the cursor is from {presented}; its offsets do not carry over"
                ),
                None,
            ),
            E::AckBackwards { acked, presented } => Refusal::new(
                "through",
                &format!(
                    "ack-backwards: the durable cursor is at segment {} offset {}, the request presented segment {} offset {}",
                    acked.segment, acked.offset, presented.segment, presented.offset
                ),
                None,
            ),
            E::AckPastFrontier {
                frontier,
                presented,
            } => Refusal::new(
                "through",
                &format!(
                    "ack-past-frontier: capture has reached segment {} offset {}, the request presented segment {} offset {}",
                    frontier.segment, frontier.offset, presented.segment, presented.offset
                ),
                None,
            ),
            E::IncidentsNotDurable => Refusal::new(
                "stored",
                "incidents-not-durable: an acknowledgment follows durable incident storage",
                None,
            ),
            E::ScanNotOfRawBytes {
                expected,
                presented,
            } => Refusal::new(
                "stored.scan_digest",
                &format!(
                    "scan-not-of-raw-bytes: the raw range digests to {expected}, the receipt presented {presented}"
                ),
                None,
            ),
            E::IncidentOutOfRange { at } => Refusal::new(
                "stored.incidents",
                &format!(
                    "incident-out-of-range: segment {} offset {} is outside the acknowledged range",
                    at.segment, at.offset
                ),
                None,
            ),
            E::GapNotAcknowledged { seq, kind } => Refusal::new(
                "stored.gaps_acknowledged",
                &format!(
                    "gap-not-acknowledged: gap {seq} ({}) is inside the range and the receipt does not name it",
                    kind.name()
                ),
                None,
            ),
            E::ReceiptChanged { through } => Refusal::new(
                "stored",
                &format!(
                    "receipt-changed: segment {} offset {} was acknowledged with another receipt",
                    through.segment, through.offset
                ),
                None,
            ),
            E::MonitorUnavailable { reason } => {
                Refusal::new("profile", reason, Some("monitored-capture"))
            }
            E::Budget(e) => e.refusal(),
            E::CleanupHeadroom(e) => Refusal::new(
                "admission.records",
                &format!("cleanup-headroom: {}", e.refusal().reason),
                Some("cleanup-headroom"),
            ),
            E::PersistenceFailed(m) => Refusal::new(
                "spool",
                &format!("persistence-failed: {m}"),
                None,
            ),
            E::Corrupt(m) => Refusal::new("spool", &format!("corrupt: {m}"), None),
            E::Locked(m) => Refusal::new("spool", &format!("locked: {m}"), None),
            E::Io(m) => Refusal::new("spool", &format!("io: {m}"), None),
        }
    }
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.refusal())
    }
}

impl std::error::Error for PipelineError {}

impl From<io::Error> for PipelineError {
    fn from(e: io::Error) -> PipelineError {
        PipelineError::Io(e.to_string())
    }
}

fn from_store(e: StoreError) -> PipelineError {
    match e {
        StoreError::Locked(p) => PipelineError::Locked(p.display().to_string()),
        StoreError::Corrupt(m) => PipelineError::Corrupt(m),
        StoreError::Io(e) => PipelineError::PersistenceFailed(e.to_string()),
    }
}

// ---- durable state -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Segment {
    number: u64,
    /// The capture generation that wrote it. A cursor from another generation
    /// is refused, so a rotated or reused file is never read as old content.
    generation: u64,
    /// The durable byte length. Bytes in the file past it were never
    /// acknowledged and are truncated at the next open.
    len: u64,
    pruned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AckRecord {
    through: LogCursor,
    scan_digest: String,
    detector_version: String,
}

/// One stored incident. It carries the keyed fingerprint, never an excerpt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentRecord {
    pub at: LogCursor,
    pub length: u64,
    pub fingerprint: String,
    pub lease: Option<String>,
    pub detector_version: String,
}

/// One incident the monitor reports back with its acknowledgment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    pub at: LogCursor,
    pub length: u64,
    /// The keyed fingerprint. Never the matched material.
    pub fingerprint: String,
    pub lease: Option<String>,
}

/// The acknowledgment token: what the monitor durably stored, and the digest of
/// exactly the raw bytes it scanned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Hex of the digest the batch carried for `[acked, through)`.
    pub scan_digest: String,
    pub detector_version: String,
    pub incidents: Vec<Incident>,
    /// Record ids of every gap inside the range. A gap the receipt does not
    /// name refuses the acknowledgment.
    pub gaps_acknowledged: Vec<u64>,
    /// True only when the incidents reached durable storage before this call.
    pub incidents_durable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IncState {
    monitoring: Monitoring,
    redaction_version: String,
    opened_ms: u64,
    raw: Vec<Segment>,
    next_raw: u64,
    public: Vec<Segment>,
    next_public: u64,
    acked: LogCursor,
    ack_receipt: Option<AckRecord>,
    last_ack_ms: u64,
    published_raw: LogCursor,
    public_at: LogCursor,
    gaps: Vec<GapRecord>,
    next_gap: u64,
    published_gaps: BTreeSet<u64>,
    incidents: Vec<IncidentRecord>,
    closed: bool,
    /// Set when capture cannot continue for a reason that is monitoring loss.
    capture_lost: Option<String>,
    dropped_bytes: u64,
    scanned_bytes: u64,
    /// Every reason this incarnation's coverage is not complete.
    incomplete: Vec<String>,
    released: bool,
    /// When the capture closed, on the pipeline's clock. Zero for a capture
    /// that is open, or that a state written before this field closed: the
    /// next open stamps that one with its own time.
    #[serde(default)]
    closed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    /// Bumped at every open. A segment records the generation that wrote it.
    capture_generation: u64,
    incarnations: BTreeMap<String, IncState>,
}

impl IncState {
    fn seg(&self, n: u64) -> Option<&Segment> {
        self.raw.iter().find(|s| s.number == n)
    }
    fn pub_seg(&self, n: u64) -> Option<&Segment> {
        self.public.iter().find(|s| s.number == n)
    }
    fn frontier(&self) -> LogCursor {
        match self.raw.last() {
            Some(s) => LogCursor {
                segment: s.number,
                offset: s.len,
            },
            None => LogCursor {
                segment: self.next_raw,
                offset: 0,
            },
        }
    }
    fn public_frontier(&self) -> LogCursor {
        match self.public.last() {
            Some(s) => LogCursor {
                segment: s.number,
                offset: s.len,
            },
            None => LogCursor {
                segment: self.next_public,
                offset: 0,
            },
        }
    }
    fn earliest_raw(&self) -> LogCursor {
        match self.raw.iter().find(|s| !s.pruned) {
            Some(s) => LogCursor {
                segment: s.number,
                offset: 0,
            },
            None => self.frontier(),
        }
    }
    fn earliest_public(&self) -> LogCursor {
        match self.public.iter().find(|s| !s.pruned) {
            Some(s) => LogCursor {
                segment: s.number,
                offset: 0,
            },
            None => self.public_frontier(),
        }
    }
    fn retained_raw_bytes(&self) -> u64 {
        self.raw.iter().filter(|s| !s.pruned).map(|s| s.len).sum()
    }
    fn retained_public_bytes(&self) -> u64 {
        self.public
            .iter()
            .filter(|s| !s.pruned)
            .map(|s| s.len)
            .sum()
    }
    /// The canonical form of `c`: at the end of a segment that has a successor,
    /// the position is the start of the successor.
    fn norm(&self, c: LogCursor) -> LogCursor {
        let mut c = c;
        for _ in 0..self.raw.len() + 1 {
            let Some(s) = self.seg(c.segment) else {
                return c;
            };
            if c.offset >= s.len {
                if let Some(next) = self.raw.iter().find(|x| x.number > c.segment) {
                    c = LogCursor {
                        segment: next.number,
                        offset: 0,
                    };
                    continue;
                }
            }
            return c;
        }
        c
    }
    /// Bytes between two raw positions, over retained segments.
    fn bytes_between(&self, from: LogCursor, to: LogCursor) -> u64 {
        let mut n = 0u64;
        for s in &self.raw {
            if s.number < from.segment || s.number > to.segment {
                continue;
            }
            let lo = if s.number == from.segment {
                from.offset.min(s.len)
            } else {
                0
            };
            let hi = if s.number == to.segment {
                to.offset.min(s.len)
            } else {
                s.len
            };
            n += hi.saturating_sub(lo);
        }
        n
    }
    /// `n` bytes before `pos`, clamped to the start of the retained stream.
    fn step_back(&self, pos: LogCursor, mut n: u64) -> LogCursor {
        let mut cur = pos;
        for _ in 0..self.raw.len() + 1 {
            if n == 0 {
                return cur;
            }
            if cur.offset >= n {
                return LogCursor {
                    segment: cur.segment,
                    offset: cur.offset - n,
                };
            }
            n -= cur.offset;
            match self
                .raw
                .iter()
                .rev()
                .find(|s| s.number < cur.segment && !s.pruned)
            {
                Some(prev) => {
                    cur = LogCursor {
                        segment: prev.number,
                        offset: prev.len,
                    }
                }
                None => {
                    return LogCursor {
                        segment: cur.segment,
                        offset: 0,
                    }
                }
            }
        }
        cur
    }
    /// Every recorded loss at or before `to`, for publication. Inclusive of
    /// `to`, so a loss at the end of what has been captured still gets its
    /// marker in the public stream instead of waiting for bytes that may never
    /// arrive.
    fn gaps_in(&self, from: LogCursor, to: LogCursor) -> Vec<GapRecord> {
        self.gaps
            .iter()
            .filter(|g| g.at >= from && g.at <= to)
            .cloned()
            .collect()
    }
    /// True when `g` still needs its marker in the public stream. A rotation gap before the published
    /// position is a segment that left the raw spool after publication had read all of it: no output is
    /// missing there.
    fn needs_marker(&self, g: &GapRecord) -> bool {
        !self.published_gaps.contains(&g.seq)
            && !(g.kind == CaptureGap::Rotation && g.at < self.norm(self.published_raw))
    }
    /// True when a publication has nothing left to do: every captured byte and every loss marker that a
    /// publication can still reach is in the public stream. A closed capture ends its public stream only then.
    fn fully_published(&self) -> bool {
        self.norm(self.published_raw) >= self.norm(self.frontier())
            && !self
                .gaps
                .iter()
                .any(|g| g.at >= self.published_raw && self.needs_marker(g))
    }
    /// Every loss inside the half-open range `[from, to)`, which is what a
    /// monitor scanning that range has reached. A loss at `to` is not in it:
    /// the monitor has not got there, and requiring it would make an
    /// acknowledgment of an empty range -- which can never advance the cursor
    /// -- the only way to name a loss at the frontier. It is required by the
    /// next range, before the cursor passes it, so nothing is skipped.
    fn gaps_scanned(&self, from: LogCursor, to: LogCursor) -> Vec<GapRecord> {
        self.gaps
            .iter()
            .filter(|g| g.at >= from && g.at < to)
            .cloned()
            .collect()
    }
}

// ---- what the caller sees ----------------------------------------------------

/// What one append did. Every outcome is explicit: nothing is both discarded
/// and reported as captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    Written {
        from: LogCursor,
        to: LogCursor,
        bytes: u64,
    },
    /// The spool bound had no room and the profile may not discard unscanned
    /// bytes. Nothing was written and nothing was lost; the caller must stop
    /// the workload or wait for the monitor.
    Backpressure { held_bytes: u64, limit: u64 },
    /// The spool bound had no room for the whole chunk and the profile declares
    /// the gap. The part that fits may have been written. The `gap.bytes_lost`
    /// bytes after it were dropped and the gap recorded.
    Dropped { gap: GapRecord },
}

/// What one `pump` pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pumped {
    pub bytes: u64,
    pub chunks: u64,
    pub dropped_bytes: u64,
    pub gaps: Vec<GapRecord>,
    /// The spool is full in a required-monitor profile. Nothing was read, so
    /// the writer's pipe backpressures it.
    pub backpressured: bool,
    pub eof: bool,
}

/// One bounded read of the protected raw stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorBatch {
    pub incarnation: IncarnationId,
    /// The position the acknowledgeable range starts at.
    pub from: LogCursor,
    /// One past the last byte of the acknowledgeable range.
    pub through: LogCursor,
    /// `overlap` bytes already seen, then the bytes of `[from, through)`.
    pub bytes: Vec<u8>,
    pub overlap: usize,
    pub overlap_from: LogCursor,
    /// Which segment each stretch of `bytes` came from, in order. The monitor
    /// turns a match index into a raw position with
    /// [`MonitorBatch::position_of`] and needs to know nothing else about the
    /// segment layout.
    pub layout: Vec<SegmentSpan>,
    /// Explicit losses inside the range. The acknowledgment must name each.
    pub gaps: Vec<GapRecord>,
    /// Hex digest of exactly the bytes of `[from, through)`. The receipt
    /// presents it back.
    pub scan_digest: String,
    pub policy_epoch: NonZeroU64,
    /// The capture generation of the segment `from` is in.
    pub segment_generation: u64,
    pub end_of_stream: bool,
    /// Raw bytes held and not yet acknowledged, after this batch.
    pub held_bytes: u64,
}

impl MonitorBatch {
    /// The raw position of byte `i` of `bytes`. Index 0 is the first overlap
    /// byte, so a match that starts inside the overlap maps to the position it
    /// really has, before `from`.
    pub fn position_of(&self, i: usize) -> LogCursor {
        let mut left = i as u64;
        for (segment, lo, count) in &self.layout {
            if left < *count {
                return LogCursor {
                    segment: *segment,
                    offset: lo + left,
                };
            }
            left -= count;
        }
        self.through
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acked {
    pub through: LogCursor,
    pub new_incidents: usize,
    pub duplicate_incidents: usize,
    pub stored_incidents: usize,
    /// The same range with the same receipt, answered from the record.
    pub replayed: bool,
}

/// One stretch of one segment inside a batch: `(segment, first offset, byte
/// count)`. The spans of a batch are in stream order and cover its bytes
/// exactly, so an index into them maps to a position without the holder
/// knowing anything about how capture rotated.
pub type SegmentSpan = (u64, u64, u64);

/// A read of one stream: the bytes, the position it reached, and the spans
/// they came from.
type StreamRead = (Vec<u8>, LogCursor, Vec<SegmentSpan>);

/// Segment 0 is never allocated, so this is a position no stream holds. It is
/// what an empty [`Published`] reports.
const NO_POSITION: LogCursor = LogCursor {
    segment: 0,
    offset: 0,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub from_raw: LogCursor,
    pub through_raw: LogCursor,
    pub at: LogCursor,
    pub through: LogCursor,
    pub public_bytes: u64,
    pub redacted_spans: usize,
    pub gap_markers: usize,
    pub forced_cut: bool,
    pub incomplete: Vec<String>,
}

impl Default for Published {
    fn default() -> Published {
        Published {
            from_raw: NO_POSITION,
            through_raw: NO_POSITION,
            at: NO_POSITION,
            through: NO_POSITION,
            public_bytes: 0,
            redacted_spans: 0,
            gap_markers: 0,
            forced_cut: false,
            incomplete: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicBatch {
    pub incarnation: IncarnationId,
    pub at: LogCursor,
    pub through: LogCursor,
    pub text: String,
    pub redaction_version: String,
    pub end_of_stream: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorHealth {
    Healthy {
        lag_bytes: u64,
        lag_ms: u64,
    },
    /// Over the mandatory-source threshold. Resumable, and distinct from an
    /// incident freeze, which never lifts (ADR 0006).
    Paused {
        lag_bytes: u64,
        lag_ms: u64,
    },
    Lost {
        reason: String,
    },
}

impl MonitorHealth {
    pub fn is_healthy(&self) -> bool {
        matches!(self, MonitorHealth::Healthy { .. })
    }
}

/// What this source can honestly say about its own scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub monitoring: Monitoring,
    pub complete: bool,
    pub scanned_bytes: u64,
    pub dropped_bytes: u64,
    pub gaps: usize,
    pub incidents: usize,
    pub reasons: Vec<String>,
}

/// One segment, as an inspector sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentView {
    pub number: u64,
    /// The capture generation that wrote it.
    pub generation: u64,
    pub len: u64,
    /// Deleted from disk because both cursors are durably past it.
    pub pruned: bool,
}

/// What one capture is, without reading a byte of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureView {
    pub monitoring: Monitoring,
    pub closed: bool,
    /// Set when capture cannot continue, which is monitoring loss.
    pub lost: Option<String>,
    pub frontier: LogCursor,
    pub acknowledged: LogCursor,
    pub published_raw: LogCursor,
    pub public_at: LogCursor,
    pub retained_raw_bytes: u64,
    pub retained_public_bytes: u64,
    pub raw_segments: Vec<SegmentView>,
    pub public_segments: Vec<SegmentView>,
    pub redaction_version: String,
}

/// What opening found and fixed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Restored {
    pub capture_generation: u64,
    /// `(incarnation, gap)` for every loss this open recorded.
    pub gaps: Vec<(String, GapRecord)>,
    /// Incarnations whose segment files were cut back to their durable length.
    pub truncated: Vec<String>,
    /// Incarnations whose capture did not survive the restart. A
    /// required-monitor profile fails closed for each of them.
    pub lost_capture: Vec<String>,
}

/// The exit status a process that stopped at a [`CrashPoint`] leaves.
pub const CRASH_EXIT: i32 = 70;

/// A deterministic point at which the process stops dead, for a crash test.
/// Nothing in a served configuration sets one: only a test that builds a
/// [`Pipeline`] does, and it names the boundary it is proving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// Raw bytes are fsynced to their segment file and the durable length has
    /// not been recorded. The bytes past it were never acknowledged.
    AfterRawWrite,
    /// The redacted bytes are fsynced to the public segment and the publication
    /// cursor has not been recorded. Republication is deterministic.
    AfterPublicWrite,
    /// The acknowledgment is durable and nothing has been published from it.
    AfterAckRecord,
}

/// Test-only: remove one enforcement mechanism so a defeat run can show the
/// disclosure or the lost incident it prevents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defeat {
    None,
    /// Serve the monitor the redacted public bytes instead of the raw spool,
    /// the way a pipeline that reused the ordinary `logs` API would.
    MonitorReadsPublic,
    /// Let a cursor address either stream, the way one shared offset space
    /// would.
    SharedOffsetSpace,
    /// Take an acknowledgment whose incidents are not durable yet.
    AckBeforeIncidentsDurable,
    /// Publish up to the capture frontier instead of the acknowledged cursor.
    PublishBeforeAck,
    /// Keep a closed capture's whole spool bound charged until it is removed,
    /// the way the pipeline did before a capture gave its unused bound back:
    /// no shrink at close or at a restart, and no capture released to make
    /// room for a new one.
    ClosedCaptureKeepsItsBound,
}

// ---- the pipeline ------------------------------------------------------------

pub struct Pipeline {
    dir: PathBuf,
    store: Store,
    state: Mutex<State>,
    ledger: Arc<Ledger>,
    clock: Arc<dyn Clock>,
    redactor: Redactor,
    settings: Settings,
    monitor_enrolled: AtomicBool,
    backpressure_events: AtomicU64,
    crash_at: Mutex<Option<CrashPoint>>,
    #[cfg(debug_assertions)]
    defeat: Mutex<Defeat>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline")
            .field("dir", &self.dir)
            .field("redaction_version", &self.redactor.version())
            .finish()
    }
}

fn work_holder(inc: &str) -> String {
    format!("log:{inc}")
}

fn cleanup_holder(inc: &str) -> String {
    format!("log-cleanup:{inc}")
}

fn owner_only_dir(p: &Path) -> io::Result<()> {
    fs::create_dir_all(p)?;
    fs::set_permissions(p, fs::Permissions::from_mode(0o700))
}

fn create_owner_only(p: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(p)
}

fn read_at(path: &Path, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut out = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut out)?;
    Ok(out)
}

impl Pipeline {
    /// Open the pipeline in `dir`. Every segment file is reconciled against
    /// its durable length before anything is served, and every incarnation
    /// whose capture did not survive is marked as monitoring loss.
    pub fn open(
        dir: &Path,
        ledger: Arc<Ledger>,
        clock: Arc<dyn Clock>,
        redactor: Redactor,
        settings: Settings,
    ) -> Result<(Pipeline, Restored), PipelineError> {
        owner_only_dir(dir)?;
        let (store, stored) = Store::open::<State>(dir, "log_pipeline").map_err(from_store)?;
        let mut state = match stored {
            Some(s) => {
                if s.version != STATE_VERSION {
                    return Err(PipelineError::Corrupt(format!(
                        "unknown state version {}",
                        s.version
                    )));
                }
                s
            }
            None => State {
                version: STATE_VERSION,
                capture_generation: 0,
                incarnations: BTreeMap::new(),
            },
        };
        state.capture_generation += 1;
        let now = clock.now_ms();
        let mut restored = Restored {
            capture_generation: state.capture_generation,
            ..Restored::default()
        };
        let keys: Vec<String> = state.incarnations.keys().cloned().collect();
        for inc in keys {
            let gen = state.capture_generation;
            let st = state.incarnations.get_mut(&inc).expect("the key is there");
            if st.released {
                continue;
            }
            let mut truncated = false;
            for i in 0..st.raw.len() {
                if st.raw[i].pruned {
                    continue;
                }
                let number = st.raw[i].number;
                let path = dir
                    .join("raw")
                    .join(&inc)
                    .join(format!("s{number:020}.log"));
                let actual = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let durable = st.raw[i].len;
                if actual < durable {
                    st.raw[i].len = actual;
                    let seq = st.next_gap;
                    st.next_gap += 1;
                    let g = GapRecord {
                        seq,
                        kind: CaptureGap::Restart,
                        at: LogCursor {
                            segment: number,
                            offset: actual,
                        },
                        bytes_lost: durable - actual,
                    };
                    st.gaps.push(g.clone());
                    restored.gaps.push((inc.clone(), g));
                } else if actual > durable {
                    // Bytes past the durable length were written and never
                    // acknowledged. Cutting them back loses unscanned data, so
                    // the loss is recorded, not hidden.
                    if let Ok(f) = OpenOptions::new().write(true).open(&path) {
                        let _ = f.set_len(durable);
                        let _ = f.sync_all();
                    }
                    truncated = true;
                    let seq = st.next_gap;
                    st.next_gap += 1;
                    let g = GapRecord {
                        seq,
                        kind: CaptureGap::Restart,
                        at: LogCursor {
                            segment: number,
                            offset: durable,
                        },
                        bytes_lost: actual - durable,
                    };
                    st.gaps.push(g.clone());
                    restored.gaps.push((inc.clone(), g));
                }
            }
            let frontier = st.frontier();
            if st.acked > frontier {
                st.acked = frontier;
            }
            if st.published_raw > frontier {
                st.published_raw = frontier;
            }
            for i in 0..st.public.len() {
                if st.public[i].pruned {
                    continue;
                }
                let number = st.public[i].number;
                let path = dir
                    .join("public")
                    .join(&inc)
                    .join(format!("p{number:020}.log"));
                let actual = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let durable = st.public[i].len;
                if actual > durable {
                    // A publication that fsynced and then did not record its
                    // cursor. Republication is deterministic, so cutting back
                    // to the durable length loses nothing.
                    if let Ok(f) = OpenOptions::new().write(true).open(&path) {
                        let _ = f.set_len(durable);
                        let _ = f.sync_all();
                    }
                    truncated = true;
                } else if actual < durable {
                    st.public[i].len = actual;
                    st.incomplete.push(format!(
                        "public-truncated: {} bytes of published output are gone from segment {number}",
                        durable - actual
                    ));
                }
            }
            let pf = st.public_frontier();
            if st.public_at > pf {
                st.public_at = pf;
            }
            if truncated {
                restored.truncated.push(inc.clone());
            }
            if !st.closed {
                // The writer's output was a pipe the previous process held. It
                // did not survive, so this is monitoring loss, not a quiet
                // continuation of the same stream.
                st.closed = true;
                st.capture_lost = Some(
                    "capture-restart: the writer's output did not survive the restart".to_owned(),
                );
                let seq = st.next_gap;
                st.next_gap += 1;
                let g = GapRecord {
                    seq,
                    kind: CaptureGap::Restart,
                    at: st.frontier(),
                    bytes_lost: 0,
                };
                st.gaps.push(g.clone());
                st.incomplete.push(
                    "capture-restart: output after the restart was never captured".to_owned(),
                );
                restored.gaps.push((inc.clone(), g));
                restored.lost_capture.push(inc.clone());
            }
            if st.closed_ms == 0 {
                st.closed_ms = now;
            }
            let _ = gen;
        }
        store.write(&state).map_err(from_store)?;
        let p = Pipeline {
            dir: dir.to_path_buf(),
            store,
            state: Mutex::new(state),
            ledger,
            clock,
            redactor,
            settings,
            monitor_enrolled: AtomicBool::new(false),
            backpressure_events: AtomicU64::new(0),
            crash_at: Mutex::new(None),
            #[cfg(debug_assertions)]
            defeat: Mutex::new(Defeat::None),
        };
        // Every capture left is closed now. Its charge drops to the bytes its
        // spool still holds on disk, so a restart never carries a whole spool
        // bound for a job that has ended.
        for (inc, st) in &p.lock().incarnations {
            if !st.released {
                p.settle_charge(inc, st);
            }
        }
        Ok((p, restored))
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn redaction_version(&self) -> &str {
        self.redactor.version()
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// Spool bounds that were refused rather than discarded.
    pub fn backpressure_events(&self) -> u64 {
        self.backpressure_events.load(Ordering::SeqCst)
    }

    /// Test-only: stop the whole process dead at `at`. A served pipeline never
    /// sets one.
    pub fn set_crash_at(&self, at: Option<CrashPoint>) {
        *self.crash_at.lock().unwrap_or_else(|p| p.into_inner()) = at;
    }

    fn crash_if(&self, at: CrashPoint) {
        if *self.crash_at.lock().unwrap_or_else(|p| p.into_inner()) == Some(at) {
            // The process stops here with nothing flushed and no destructor
            // run: what a SIGKILL leaves behind. Anything past the durable
            // record is reconciled by the next open.
            // SAFETY: `_exit` makes no allocation and runs no destructor.
            unsafe { libc::_exit(CRASH_EXIT) };
        }
    }

    #[cfg(debug_assertions)]
    pub fn set_defeat(&self, d: Defeat) {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner()) = d;
    }

    #[cfg(debug_assertions)]
    fn defeat(&self) -> Defeat {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(not(debug_assertions))]
    fn defeat(&self) -> Defeat {
        Defeat::None
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn commit(&self, guard: &mut State, next: State) -> Result<(), PipelineError> {
        self.store.write(&next).map_err(from_store)?;
        *guard = next;
        Ok(())
    }

    fn raw_dir(&self, inc: &str) -> PathBuf {
        self.dir.join("raw").join(inc)
    }
    fn raw_path(&self, inc: &str, n: u64) -> PathBuf {
        self.raw_dir(inc).join(format!("s{n:020}.log"))
    }
    fn public_dir(&self, inc: &str) -> PathBuf {
        self.dir.join("public").join(inc)
    }
    fn public_path(&self, inc: &str, n: u64) -> PathBuf {
        self.public_dir(inc).join(format!("p{n:020}.log"))
    }

    /// Where the spool lives. Owner-only, and no path under it is ever served
    /// through a public read.
    pub fn spool_dir(&self) -> &Path {
        &self.dir
    }

    // ---- capture ------------------------------------------------------------

    /// Open a bounded capture spool for one incarnation. The whole spool bound
    /// is reserved up front, so capture can never grow past the budget that
    /// admitted it, and the cleanup record is taken out of the headroom pool
    /// first, so termination stays recordable with the work budget exhausted.
    pub fn open_capture(
        &self,
        inc: &IncarnationId,
        monitoring: Monitoring,
    ) -> Result<(), PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        if let Some(st) = g.incarnations.get(&id) {
            if !st.released {
                return Err(PipelineError::AlreadyCapturing { incarnation: id });
            }
        }
        self.retain_locked(&mut g)?;
        self.reserve_reclaiming(
            &mut g,
            ReserveRequest {
                holder: cleanup_holder(&id),
                node: self.settings.node.clone(),
                kind: Kind::Log,
                class: Class::Cleanup,
                amount: Resources {
                    records: 1,
                    log_bytes: CLEANUP_RECORD_BYTES,
                    ..Resources::default()
                },
            },
        )
        .map_err(PipelineError::CleanupHeadroom)?;
        let work = self.reserve_reclaiming(
            &mut g,
            ReserveRequest {
                holder: work_holder(&id),
                node: self.settings.node.clone(),
                kind: Kind::Log,
                class: Class::Work,
                amount: Resources {
                    records: 1,
                    log_bytes: self
                        .settings
                        .max_raw_bytes
                        .saturating_add(self.settings.max_public_bytes),
                    ..Resources::default()
                },
            },
        );
        if let Err(e) = work {
            let _ = self.ledger.release_uncgrouped(&cleanup_holder(&id));
            return Err(PipelineError::Budget(e));
        }
        let now = self.clock.now_ms();
        let generation = g.capture_generation;
        let first_raw = 1u64;
        let first_public = PUBLIC_SEGMENT_BASE;
        owner_only_dir(&self.raw_dir(&id))?;
        owner_only_dir(&self.public_dir(&id))?;
        create_owner_only(&self.raw_path(&id, first_raw))?;
        create_owner_only(&self.public_path(&id, first_public))?;
        let st = IncState {
            monitoring,
            redaction_version: self.redactor.version().to_owned(),
            opened_ms: now,
            raw: vec![Segment {
                number: first_raw,
                generation,
                len: 0,
                pruned: false,
            }],
            next_raw: first_raw + 1,
            public: vec![Segment {
                number: first_public,
                generation,
                len: 0,
                pruned: false,
            }],
            next_public: first_public + 1,
            acked: LogCursor {
                segment: first_raw,
                offset: 0,
            },
            ack_receipt: None,
            last_ack_ms: now,
            published_raw: LogCursor {
                segment: first_raw,
                offset: 0,
            },
            public_at: LogCursor {
                segment: first_public,
                offset: 0,
            },
            gaps: Vec::new(),
            next_gap: 1,
            published_gaps: BTreeSet::new(),
            incidents: Vec::new(),
            closed: false,
            capture_lost: None,
            dropped_bytes: 0,
            scanned_bytes: 0,
            incomplete: Vec::new(),
            released: false,
            closed_ms: 0,
        };
        let mut next = g.clone();
        next.incarnations.insert(id.clone(), st);
        if let Err(e) = self.commit(&mut g, next) {
            let _ = self.ledger.release_uncgrouped(&work_holder(&id));
            let _ = self.ledger.release_uncgrouped(&cleanup_holder(&id));
            return Err(e);
        }
        Ok(())
    }

    /// Append one chunk of the workload's output.
    pub fn append(
        &self,
        inc: &IncarnationId,
        bytes: &[u8],
    ) -> Result<CaptureOutcome, PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        let st = g
            .incarnations
            .get(&id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.clone(),
            })?;
        if st.released {
            return Err(PipelineError::CaptureReleased { incarnation: id });
        }
        if st.closed {
            return Err(PipelineError::CaptureClosed { incarnation: id });
        }
        if bytes.is_empty() {
            let at = st.frontier();
            return Ok(CaptureOutcome::Written {
                from: at,
                to: at,
                bytes: 0,
            });
        }
        let held = st.retained_raw_bytes();
        let room = self.settings.max_raw_bytes.saturating_sub(held);
        let mut keep = bytes.len();
        if (bytes.len() as u64) > room {
            if !st.monitoring.may_discard() {
                // Nothing is written and nothing is lost. The caller stops the
                // workload or waits for the monitor; it never gets to report
                // coverage it does not have.
                self.backpressure_events.fetch_add(1, Ordering::SeqCst);
                return Ok(CaptureOutcome::Backpressure {
                    held_bytes: held,
                    limit: self.settings.max_raw_bytes,
                });
            }
            // A capture that is already dropping at this position takes no
            // fragment of a later chunk. An empty spool always takes one.
            let dropping = st
                .gaps
                .last()
                .is_some_and(|g| g.kind == CaptureGap::SpoolFull && g.at == st.frontier());
            keep = if dropping && held > 0 {
                0
            } else {
                let fits = self.fitting(bytes, room as usize, held);
                self.before_a_secret(bytes, fits)
            };
        }
        let lost = (bytes.len() - keep) as u64;

        let from = st.norm(st.frontier());
        let mut next = g.clone();
        let generation = next.capture_generation;
        let mut remaining = &bytes[..keep];
        let mut to = from;
        while !remaining.is_empty() {
            let st = next.incarnations.get_mut(&id).expect("checked above");
            let (number, len) = {
                let last = st.raw.last().expect("a capture always has a segment");
                (last.number, last.len)
            };
            let (number, len) = if len >= self.settings.max_segment_bytes {
                let n = st.next_raw;
                st.next_raw += 1;
                create_owner_only(&self.raw_path(&id, n))?;
                st.raw.push(Segment {
                    number: n,
                    generation,
                    len: 0,
                    pruned: false,
                });
                (n, 0)
            } else {
                (number, len)
            };
            let can = self.settings.max_segment_bytes - len;
            let n = (can as usize).min(remaining.len());
            {
                // Seek to the durable length, never append blindly: a previous
                // write whose state record failed left bytes past it that this
                // write overwrites.
                let mut f = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(self.raw_path(&id, number))?;
                f.seek(SeekFrom::Start(len))?;
                f.write_all(&remaining[..n])?;
                f.sync_all()?;
            }
            self.crash_if(CrashPoint::AfterRawWrite);
            let st = next.incarnations.get_mut(&id).expect("checked above");
            if let Some(s) = st.raw.iter_mut().find(|s| s.number == number) {
                s.len = len + n as u64;
            }
            to = LogCursor {
                segment: number,
                offset: len + n as u64,
            };
            remaining = &remaining[n..];
        }
        let mut dropped = None;
        if lost > 0 {
            let st = next.incarnations.get_mut(&id).expect("checked above");
            // The loss is recorded at the exact frontier position, so a reader
            // and the monitor both order it against the bytes around it.
            // Capture continues in the same segment: a gap is a recorded
            // discontinuity in the stream, not a hole in a file.
            let seq = st.next_gap;
            st.next_gap += 1;
            let gap = GapRecord {
                seq,
                kind: CaptureGap::SpoolFull,
                at: st.frontier(),
                bytes_lost: lost,
            };
            st.gaps.push(gap.clone());
            st.dropped_bytes += lost;
            st.incomplete.push(format!(
                "spool-full: {lost} bytes were never captured at segment {} offset {}",
                gap.at.segment, gap.at.offset
            ));
            dropped = Some(gap);
        }
        self.commit(&mut g, next)?;
        Ok(match dropped {
            Some(gap) => CaptureOutcome::Dropped { gap },
            None => CaptureOutcome::Written {
                from,
                to,
                bytes: keep as u64,
            },
        })
    }

    /// `keep`, moved back so the cut splits no secret the redactor finds in the
    /// whole chunk: publication sees only the kept part, and could not match half.
    fn before_a_secret(&self, bytes: &[u8], mut keep: usize) -> usize {
        if keep == 0 || keep >= bytes.len() {
            return keep;
        }
        let found = self.redactor.scan(bytes).matches;
        while let Some(m) = found.iter().find(|m| m.start < keep && keep < m.end) {
            keep = m.start;
        }
        keep
    }

    /// How much of a chunk that is over the bound is kept: what fits, cut back to
    /// its last line end when one lies within the declared match length of the
    /// cut, so a line is not left half published. Without one, the exact prefix
    /// is kept when the spool is empty or has more than that length of room.
    fn fitting(&self, bytes: &[u8], room: usize, held: u64) -> usize {
        let room = room.min(bytes.len());
        let window = usize::try_from(self.settings.overlap_bytes).unwrap_or(usize::MAX);
        let from = room.saturating_sub(window);
        match bytes[from..room].iter().rposition(|b| *b == b'\n') {
            Some(p) => from + p + 1,
            None if held == 0 || room > window => room,
            None => 0,
        }
    }

    /// Read the workload's output until EOF, the spool bound, or a read error.
    /// The room is checked before each read, so a required-monitor profile
    /// never takes a byte off the pipe that it cannot store.
    pub fn pump(&self, inc: &IncarnationId, r: &mut impl Read) -> Result<Pumped, PipelineError> {
        let mut out = Pumped::default();
        loop {
            let (monitoring, room, closed) = {
                let g = self.lock();
                let st = g.incarnations.get(&inc.to_string()).ok_or_else(|| {
                    PipelineError::UnknownIncarnation {
                        incarnation: inc.to_string(),
                    }
                })?;
                (
                    st.monitoring,
                    self.settings
                        .max_raw_bytes
                        .saturating_sub(st.retained_raw_bytes()),
                    st.closed,
                )
            };
            if closed {
                return Err(PipelineError::CaptureClosed {
                    incarnation: inc.to_string(),
                });
            }
            if room == 0 && !monitoring.may_discard() {
                self.backpressure_events.fetch_add(1, Ordering::SeqCst);
                out.backpressured = true;
                return Ok(out);
            }
            let want = if monitoring.may_discard() {
                self.settings.max_record_bytes
            } else {
                room.min(self.settings.max_record_bytes)
            };
            let mut buf = vec![0u8; want.max(1) as usize];
            let n = match r.read(&mut buf) {
                Ok(0) => {
                    out.eof = true;
                    self.close_capture(inc)?;
                    return Ok(out);
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let g = self.record_gap(inc, CaptureGap::Unknown(e.to_string()), 0)?;
                    out.gaps.push(g);
                    self.close_capture(inc)?;
                    return Ok(out);
                }
            };
            match self.append(inc, &buf[..n])? {
                CaptureOutcome::Written { bytes, .. } => {
                    out.bytes += bytes;
                    out.chunks += 1;
                }
                CaptureOutcome::Backpressure { .. } => {
                    out.backpressured = true;
                    return Ok(out);
                }
                CaptureOutcome::Dropped { gap } => {
                    let kept = (n as u64).saturating_sub(gap.bytes_lost);
                    out.bytes += kept;
                    out.chunks += u64::from(kept > 0);
                    out.dropped_bytes += gap.bytes_lost;
                    out.gaps.push(gap);
                }
            }
        }
    }

    /// Record an explicit loss. Drawn from the cleanup headroom, so it is
    /// possible with the work budget exhausted.
    pub fn record_gap(
        &self,
        inc: &IncarnationId,
        kind: CaptureGap,
        bytes_lost: u64,
    ) -> Result<GapRecord, PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        if !g.incarnations.contains_key(&id) {
            return Err(PipelineError::UnknownIncarnation { incarnation: id });
        }
        let mut next = g.clone();
        let st = next.incarnations.get_mut(&id).expect("checked above");
        let seq = st.next_gap;
        st.next_gap += 1;
        let gap = GapRecord {
            seq,
            kind: kind.clone(),
            at: st.frontier(),
            bytes_lost,
        };
        st.gaps.push(gap.clone());
        st.incomplete
            .push(format!("{}: {bytes_lost} bytes", kind.name()));
        self.commit(&mut g, next)?;
        Ok(gap)
    }

    /// No more output will arrive. Never refused by a budget: cleanup and
    /// termination always remain possible.
    pub fn close_capture(&self, inc: &IncarnationId) -> Result<(), PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        if !g.incarnations.contains_key(&id) {
            return Err(PipelineError::UnknownIncarnation { incarnation: id });
        }
        if g.incarnations[&id].closed {
            return Ok(());
        }
        let now = self.clock.now_ms();
        let mut next = g.clone();
        let st = next.incarnations.get_mut(&id).expect("checked above");
        st.closed = true;
        st.closed_ms = now;
        self.commit(&mut g, next)?;
        // No more bytes can arrive, so the unused rest of the spool bound goes
        // back to the budget now, not when the job is removed. A job that is
        // never removed would otherwise hold its whole bound for ever.
        self.settle_charge(&id, &g.incarnations[&id]);
        Ok(())
    }

    /// Lower a closed capture's work charge to the raw and public bytes its
    /// spool still holds. Only ever lowers it: a closed capture takes no new
    /// budget. A failed shrink keeps the higher charge, which frees nothing on
    /// an outcome that is not stored.
    fn settle_charge(&self, id: &str, st: &IncState) {
        if !st.closed || st.released || self.defeat() == Defeat::ClosedCaptureKeepsItsBound {
            return;
        }
        let held = st
            .retained_raw_bytes()
            .saturating_add(st.retained_public_bytes());
        let Some(r) = self.ledger.reservation(&work_holder(id)) else {
            return;
        };
        if held < r.amount.log_bytes {
            let _ = self.ledger.shrink(
                &work_holder(id),
                Resources {
                    log_bytes: held,
                    ..r.amount
                },
            );
        }
    }

    /// Release every closed capture that closed `ended_retention_secs` ago or
    /// earlier. A capture still open is never touched. Returns the captures it
    /// released. `open_capture` runs it before it charges a new spool.
    pub fn retain(&self) -> Result<Vec<IncarnationId>, PipelineError> {
        let mut g = self.lock();
        self.retain_locked(&mut g)
    }

    fn retain_locked(
        &self,
        g: &mut std::sync::MutexGuard<'_, State>,
    ) -> Result<Vec<IncarnationId>, PipelineError> {
        let now = self.clock.now_ms();
        let keep_ms = self.settings.ended_retention_secs.saturating_mul(1000);
        let expired: Vec<String> = g
            .incarnations
            .iter()
            .filter(|(_, st)| {
                st.closed && !st.released && now.saturating_sub(st.closed_ms) >= keep_ms
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::new();
        for id in expired {
            self.release_locked(g, &id)?;
            if let Ok(i) = IncarnationId::parse(&id) {
                out.push(i);
            }
        }
        Ok(out)
    }

    /// The closed capture that closed first, the one budget pressure releases
    /// next. Ties go to the lower id, so the choice is deterministic.
    fn oldest_closed(&self, g: &State) -> Option<String> {
        g.incarnations
            .iter()
            .filter(|(_, st)| st.closed && !st.released)
            .min_by_key(|(id, st)| (st.closed_ms, (*id).clone()))
            .map(|(id, _)| id.clone())
    }

    /// Reserve, and when the budget or the cleanup headroom is full, release
    /// the oldest closed capture and try again, until the reservation fits or
    /// no closed capture is left. A live capture is never released for room.
    fn reserve_reclaiming(
        &self,
        g: &mut std::sync::MutexGuard<'_, State>,
        req: ReserveRequest,
    ) -> Result<(), AdmissionError> {
        loop {
            let e = match self.ledger.reserve(req.clone()) {
                Ok(_) => return Ok(()),
                Err(e) => e,
            };
            let pressure = matches!(
                e,
                AdmissionError::Exhausted { .. } | AdmissionError::HeadroomExhausted { .. }
            );
            if !pressure || self.defeat() == Defeat::ClosedCaptureKeepsItsBound {
                return Err(e);
            }
            let Some(oldest) = self.oldest_closed(g) else {
                return Err(e);
            };
            if self.release_locked(g, &oldest).is_err() {
                return Err(e);
            }
        }
    }

    /// Give the spool back: both reservations released, every file removed.
    /// Cleanup, so it takes no work budget.
    pub fn release_capture(&self, inc: &IncarnationId) -> Result<(), PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        if !g.incarnations.contains_key(&id) {
            return Err(PipelineError::UnknownIncarnation { incarnation: id });
        }
        self.release_locked(&mut g, &id)
    }

    fn release_locked(
        &self,
        g: &mut std::sync::MutexGuard<'_, State>,
        id: &str,
    ) -> Result<(), PipelineError> {
        let now = self.clock.now_ms();
        let mut next = (**g).clone();
        let st = next.incarnations.get_mut(id).expect("the caller checked");
        st.released = true;
        st.closed = true;
        if st.closed_ms == 0 {
            st.closed_ms = now;
        }
        self.commit(g, next)?;
        let _ = fs::remove_dir_all(self.raw_dir(id));
        let _ = fs::remove_dir_all(self.public_dir(id));
        self.ledger
            .release_uncgrouped(&work_holder(id))
            .map_err(PipelineError::Budget)?;
        self.ledger
            .release_uncgrouped(&cleanup_holder(id))
            .map_err(PipelineError::CleanupHeadroom)?;
        Ok(())
    }

    /// Every admission holder this pipeline still charges, so a daemon that
    /// reconciles the ledger at restart counts the spools it is holding
    /// instead of freeing their capacity under itself.
    pub fn holders(&self) -> BTreeSet<String> {
        let g = self.lock();
        let mut out = BTreeSet::new();
        for (id, st) in &g.incarnations {
            if st.released {
                continue;
            }
            out.insert(work_holder(id));
            out.insert(cleanup_holder(id));
        }
        out
    }

    /// Every incarnation with a capture that has not been released.
    pub fn captures(&self) -> Vec<IncarnationId> {
        let g = self.lock();
        g.incarnations
            .iter()
            .filter(|(_, st)| !st.released)
            .filter_map(|(id, _)| IncarnationId::parse(id).ok())
            .collect()
    }

    /// Where capture has reached, in raw space.
    pub fn frontier(&self, inc: &IncarnationId) -> Option<LogCursor> {
        let g = self.lock();
        g.incarnations.get(&inc.to_string()).map(|s| s.frontier())
    }

    /// The durable acknowledged position, as the cursor a monitor resumes from.
    pub fn acknowledged(&self, inc: &IncarnationId) -> Option<RawMonitorCursor> {
        let g = self.lock();
        g.incarnations
            .get(&inc.to_string())
            .map(|s| RawMonitorCursor {
                incarnation: inc.clone(),
                position: s.acked,
                policy_epoch: self.settings.policy_epoch,
            })
    }

    /// The start of the retained public stream, as a cursor a client resumes from.
    pub fn public_start(&self, inc: &IncarnationId) -> Option<PublicLogCursor> {
        let g = self.lock();
        g.incarnations
            .get(&inc.to_string())
            .map(|s| PublicLogCursor {
                incarnation: inc.clone(),
                position: s.earliest_public(),
                redaction_version: s.redaction_version.clone(),
            })
    }

    pub fn public_frontier(&self, inc: &IncarnationId) -> Option<PublicLogCursor> {
        let g = self.lock();
        g.incarnations
            .get(&inc.to_string())
            .map(|s| PublicLogCursor {
                incarnation: inc.clone(),
                position: s.public_at,
                redaction_version: s.redaction_version.clone(),
            })
    }

    /// What one capture is. `None` when nothing is captured for it.
    pub fn capture(&self, inc: &IncarnationId) -> Option<CaptureView> {
        let g = self.lock();
        let st = g.incarnations.get(&inc.to_string())?;
        if st.released {
            return None;
        }
        let view = |s: &Segment| SegmentView {
            number: s.number,
            generation: s.generation,
            len: s.len,
            pruned: s.pruned,
        };
        Some(CaptureView {
            monitoring: st.monitoring,
            closed: st.closed,
            lost: st.capture_lost.clone(),
            frontier: st.frontier(),
            acknowledged: st.norm(st.acked),
            published_raw: st.norm(st.published_raw),
            public_at: st.public_at,
            retained_raw_bytes: st.retained_raw_bytes(),
            retained_public_bytes: st.retained_public_bytes(),
            raw_segments: st.raw.iter().map(view).collect(),
            public_segments: st.public.iter().map(view).collect(),
            redaction_version: st.redaction_version.clone(),
        })
    }

    pub fn gaps(&self, inc: &IncarnationId) -> Vec<GapRecord> {
        let g = self.lock();
        g.incarnations
            .get(&inc.to_string())
            .map(|s| s.gaps.clone())
            .unwrap_or_default()
    }

    pub fn incidents(&self, inc: &IncarnationId) -> Vec<IncidentRecord> {
        let g = self.lock();
        g.incarnations
            .get(&inc.to_string())
            .map(|s| s.incidents.clone())
            .unwrap_or_default()
    }

    // ---- the privileged monitor --------------------------------------------

    /// Admit the enrolled monitor. The returned proof is the only way to reach
    /// the raw stream.
    pub fn enroll_monitor(
        &self,
        policy: &MonitorPolicy,
    ) -> Result<MonitorEnrollment, PipelineError> {
        if policy.policy_epoch != self.settings.policy_epoch {
            return Err(PipelineError::PolicyEpochStale {
                configured: self.settings.policy_epoch.get(),
                presented: policy.policy_epoch.get(),
            });
        }
        if policy.authorization != self.settings.monitor_authorization {
            return Err(PipelineError::MonitorNotAuthorized);
        }
        self.monitor_enrolled.store(true, Ordering::SeqCst);
        Ok(MonitorEnrollment {
            monitor_id: policy.monitor_id.clone(),
            policy_epoch: policy.policy_epoch,
        })
    }

    fn check_enrollment(&self, who: &MonitorEnrollment) -> Result<(), PipelineError> {
        if who.policy_epoch != self.settings.policy_epoch {
            return Err(PipelineError::PolicyEpochStale {
                configured: self.settings.policy_epoch.get(),
                presented: who.policy_epoch.get(),
            });
        }
        Ok(())
    }

    /// Validate a raw cursor against the index: the segment must be one this
    /// incarnation's raw stream holds, written by the generation the cursor
    /// came from, and the offset must be inside its durable length.
    fn check_raw(&self, st: &IncState, c: &LogCursor) -> Result<u64, PipelineError> {
        let shared = self.defeat() == Defeat::SharedOffsetSpace;
        let Some(seg) = st.seg(c.segment) else {
            if shared {
                // The defeated pipeline looks the segment up in the other
                // stream's index, the way one shared offset space would.
                if let Some(p) = st.pub_seg(c.segment) {
                    return Ok(p.generation);
                }
            }
            return Err(PipelineError::UnknownRawSegment { segment: c.segment });
        };
        if c.offset > seg.len {
            return Err(PipelineError::OffsetOutOfRange {
                stream: "raw",
                segment: c.segment,
                offset: c.offset,
                len: seg.len,
            });
        }
        Ok(seg.generation)
    }

    fn scan_digest(inc: &str, from: LogCursor, to: LogCursor, bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(SCAN_DOMAIN.as_bytes());
        h.update([0u8]);
        h.update(inc.as_bytes());
        h.update([0u8]);
        h.update(from.segment.to_be_bytes());
        h.update(from.offset.to_be_bytes());
        h.update(to.segment.to_be_bytes());
        h.update(to.offset.to_be_bytes());
        h.update([0u8]);
        h.update(bytes);
        hex::encode(h.finalize())
    }

    /// Read `[from, through)` of one stream's files.
    fn read_stream(
        &self,
        id: &str,
        segs: &[Segment],
        public: bool,
        from: LogCursor,
        to: LogCursor,
        cap: u64,
    ) -> Result<StreamRead, PipelineError> {
        let mut out = Vec::new();
        let mut layout: Vec<SegmentSpan> = Vec::new();
        let mut reached = from;
        for s in segs {
            if s.pruned || s.number < from.segment || s.number > to.segment {
                continue;
            }
            let lo = if s.number == from.segment {
                from.offset.min(s.len)
            } else {
                0
            };
            let hi = if s.number == to.segment {
                to.offset.min(s.len)
            } else {
                s.len
            };
            if hi <= lo {
                if s.number >= from.segment {
                    reached = LogCursor {
                        segment: s.number,
                        offset: hi.max(lo),
                    };
                }
                continue;
            }
            let left = cap.saturating_sub(out.len() as u64);
            if left == 0 {
                break;
            }
            let take = (hi - lo).min(left);
            let path = if public {
                self.public_path(id, s.number)
            } else {
                self.raw_path(id, s.number)
            };
            let chunk = read_at(&path, lo, take)?;
            let got = chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if got > 0 {
                layout.push((s.number, lo, got));
            }
            reached = LogCursor {
                segment: s.number,
                offset: lo + got,
            };
            if got < take {
                break;
            }
        }
        Ok((out, reached, layout))
    }

    /// One bounded read of the protected raw stream.
    pub fn monitor_batch(
        &self,
        who: &MonitorEnrollment,
        from: &RawMonitorCursor,
    ) -> Result<MonitorBatch, PipelineError> {
        self.check_enrollment(who)?;
        if from.policy_epoch != self.settings.policy_epoch {
            return Err(PipelineError::PolicyEpochStale {
                configured: self.settings.policy_epoch.get(),
                presented: from.policy_epoch.get(),
            });
        }
        let id = from.incarnation.to_string();
        let g = self.lock();
        let st = g
            .incarnations
            .get(&id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.clone(),
            })?;
        if st.released {
            return Err(PipelineError::CaptureReleased { incarnation: id });
        }
        let generation = self.check_raw(st, &from.position)?;
        let earliest = st.earliest_raw();
        if from.position < earliest {
            return Err(PipelineError::RawPruned { earliest });
        }
        let start = st.norm(from.position);
        let frontier = st.frontier();

        if self.defeat() == Defeat::MonitorReadsPublic {
            // The defeated pipeline serves the redacted public stream. The
            // monitor then scans output a credential has already been removed
            // from, so the incident is never found.
            let pub_from = st.earliest_public();
            let (bytes, reached, layout) = self.read_stream(
                &id,
                &st.public,
                true,
                pub_from,
                st.public_at,
                self.settings.max_batch_bytes,
            )?;
            let digest = Self::scan_digest(&id, start, frontier, &bytes);
            let _ = reached;
            return Ok(MonitorBatch {
                incarnation: from.incarnation.clone(),
                from: start,
                through: frontier,
                bytes,
                overlap: 0,
                overlap_from: start,
                layout,
                gaps: st.gaps_scanned(start, frontier),
                scan_digest: digest,
                policy_epoch: self.settings.policy_epoch,
                segment_generation: generation,
                end_of_stream: st.closed,
                held_bytes: st.bytes_between(frontier, frontier),
            });
        }

        let (bytes, through, range_layout) = self.read_stream(
            &id,
            &st.raw,
            false,
            start,
            frontier,
            self.settings.max_batch_bytes,
        )?;
        let overlap_from = st.step_back(start, self.settings.overlap_bytes);
        let (mut buf, _, mut layout) = self.read_stream(
            &id,
            &st.raw,
            false,
            overlap_from,
            start,
            self.settings.overlap_bytes,
        )?;
        let overlap = buf.len();
        buf.extend_from_slice(&bytes);
        layout.extend(range_layout);
        let scan_digest = Self::scan_digest(&id, start, through, &bytes);
        Ok(MonitorBatch {
            incarnation: from.incarnation.clone(),
            from: start,
            through,
            bytes: buf,
            overlap,
            overlap_from,
            layout,
            gaps: st.gaps_scanned(start, through),
            scan_digest,
            policy_epoch: self.settings.policy_epoch,
            segment_generation: generation,
            end_of_stream: st.closed && through == frontier,
            held_bytes: st.bytes_between(through, frontier),
        })
    }

    /// Acknowledge the raw stream through `through`, presenting the receipt for
    /// incidents that are already durable.
    pub fn acknowledge_through(
        &self,
        who: &MonitorEnrollment,
        through: &RawMonitorCursor,
        receipt: Receipt,
    ) -> Result<Acked, PipelineError> {
        self.check_enrollment(who)?;
        if through.policy_epoch != self.settings.policy_epoch {
            return Err(PipelineError::PolicyEpochStale {
                configured: self.settings.policy_epoch.get(),
                presented: through.policy_epoch.get(),
            });
        }
        let id = through.incarnation.to_string();
        let mut g = self.lock();
        let st = g
            .incarnations
            .get(&id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.clone(),
            })?;
        if st.released {
            return Err(PipelineError::CaptureReleased { incarnation: id });
        }
        self.check_raw(st, &through.position)?;
        let acked = st.norm(st.acked);
        let want = st.norm(through.position);
        let frontier = st.frontier();
        if want < acked {
            return Err(PipelineError::AckBackwards {
                acked,
                presented: want,
            });
        }
        if want > frontier {
            return Err(PipelineError::AckPastFrontier {
                frontier,
                presented: want,
            });
        }
        if want == acked {
            // A retry of an acknowledgment whose reply was lost. The record
            // answers it; nothing is stored twice.
            return match &st.ack_receipt {
                Some(prev)
                    if prev.scan_digest == receipt.scan_digest
                        && prev.detector_version == receipt.detector_version =>
                {
                    Ok(Acked {
                        through: want,
                        new_incidents: 0,
                        duplicate_incidents: receipt.incidents.len(),
                        stored_incidents: st.incidents.len(),
                        replayed: true,
                    })
                }
                Some(_) => Err(PipelineError::ReceiptChanged { through: want }),
                None => {
                    if let Some(i) = receipt.incidents.first() {
                        Err(PipelineError::IncidentOutOfRange { at: i.at })
                    } else {
                        Ok(Acked {
                            through: want,
                            new_incidents: 0,
                            duplicate_incidents: 0,
                            stored_incidents: st.incidents.len(),
                            replayed: true,
                        })
                    }
                }
            };
        }
        if !receipt.incidents_durable && self.defeat() != Defeat::AckBeforeIncidentsDurable {
            return Err(PipelineError::IncidentsNotDurable);
        }
        // The receipt must be of the raw bytes of exactly this range. A digest
        // of redacted output, or of another range, is refused and the durable
        // cursor does not move, so the incident is re-scanned, never lost.
        let (bytes, _, _) = self.read_stream(
            &id,
            &st.raw,
            false,
            acked,
            want,
            self.settings.max_batch_bytes,
        )?;
        let expected = Self::scan_digest(&id, acked, want, &bytes);
        if expected != receipt.scan_digest {
            return Err(PipelineError::ScanNotOfRawBytes {
                expected,
                presented: receipt.scan_digest,
            });
        }
        // Every gap inside the range must be named. Nothing advances past
        // unseen data silently.
        let named: BTreeSet<u64> = receipt.gaps_acknowledged.iter().copied().collect();
        for gap in st.gaps_scanned(acked, want) {
            if !named.contains(&gap.seq) {
                return Err(PipelineError::GapNotAcknowledged {
                    seq: gap.seq,
                    kind: gap.kind.clone(),
                });
            }
        }
        // An incident may be reported anywhere the batch covered: the range
        // itself, or the overlap the monitor was served before it.
        let floor = st.step_back(acked, self.settings.overlap_bytes);
        for i in &receipt.incidents {
            if i.at < floor || i.at >= want {
                return Err(PipelineError::IncidentOutOfRange { at: i.at });
            }
        }
        let scanned = st.bytes_between(acked, want);
        let now = self.clock.now_ms();
        let mut next = g.clone();
        let st = next.incarnations.get_mut(&id).expect("checked above");
        let mut new = 0usize;
        let mut dup = 0usize;
        for i in receipt.incidents {
            let key = (i.at, receipt.detector_version.clone());
            if st
                .incidents
                .iter()
                .any(|r| (r.at, r.detector_version.clone()) == key)
            {
                dup += 1;
                continue;
            }
            new += 1;
            st.incidents.push(IncidentRecord {
                at: i.at,
                length: i.length,
                fingerprint: i.fingerprint,
                lease: i.lease,
                detector_version: receipt.detector_version.clone(),
            });
        }
        st.acked = want;
        st.scanned_bytes += scanned;
        st.last_ack_ms = now;
        st.ack_receipt = Some(AckRecord {
            through: want,
            scan_digest: receipt.scan_digest,
            detector_version: receipt.detector_version,
        });
        let stored = st.incidents.len();
        self.commit(&mut g, next)?;
        self.crash_if(CrashPoint::AfterAckRecord);
        Ok(Acked {
            through: want,
            new_incidents: new,
            duplicate_incidents: dup,
            stored_incidents: stored,
            replayed: false,
        })
    }

    // ---- publication --------------------------------------------------------

    /// Where publication may read to: the acknowledged cursor in a monitored
    /// profile, the capture frontier in one that declares the gap.
    fn publishable(&self, st: &IncState) -> LogCursor {
        if self.defeat() == Defeat::PublishBeforeAck {
            return st.frontier();
        }
        match st.monitoring {
            Monitoring::Required | Monitoring::Optional => st.norm(st.acked),
            Monitoring::Declared => st.frontier(),
        }
    }

    /// The publication cut: the last record boundary inside the publishable
    /// range, with the last `overlap_bytes` always held back so a credential
    /// cannot straddle it. `closed` publishes everything.
    fn cut(&self, raw: &[u8], closed: bool) -> (usize, bool) {
        if closed {
            return (raw.len(), false);
        }
        let hold = self.settings.overlap_bytes as usize;
        let limit = raw.len().saturating_sub(hold);
        match raw[..limit].iter().rposition(|b| *b == b'\n') {
            Some(p) => (p + 1, false),
            None => {
                if raw.len() as u64 > self.settings.max_record_bytes {
                    (limit, true)
                } else {
                    (0, false)
                }
            }
        }
    }

    /// Redact and publish everything that may be published, then prune the raw
    /// segments both cursors are durably past.
    pub fn publish(&self, inc: &IncarnationId) -> Result<Published, PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        let st = g
            .incarnations
            .get(&id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.clone(),
            })?;
        if st.released {
            return Err(PipelineError::CaptureReleased { incarnation: id });
        }
        let from_raw = st.norm(st.published_raw);
        let to_raw = self.publishable(st);
        // Markers are looked for from the stored cursor, not its canonical form: a
        // loss recorded at the end of a segment after publication reached it must
        // still be published once a later segment exists.
        let marked = st.published_raw;
        if to_raw <= from_raw && st.gaps_in(marked, to_raw).is_empty() {
            return Ok(Published {
                from_raw,
                through_raw: from_raw,
                at: st.public_at,
                through: st.public_at,
                ..Published::default()
            });
        }
        let (raw, reached, _) = self.read_stream(
            &id,
            &st.raw,
            false,
            from_raw,
            to_raw,
            self.settings.max_batch_bytes,
        )?;
        let final_chunk = st.closed && reached == st.frontier();
        let (cut, forced) = self.cut(&raw, final_chunk);
        let redacted = self.redactor.redact(&raw[..cut]);
        let through_raw = if cut == raw.len() {
            reached
        } else {
            // The cut is inside what was read: advance exactly `cut` bytes.
            let mut pos = from_raw;
            let mut left = cut as u64;
            for s in &st.raw {
                if s.pruned || s.number < from_raw.segment {
                    continue;
                }
                let lo = if s.number == from_raw.segment {
                    from_raw.offset
                } else {
                    0
                };
                let avail = s.len.saturating_sub(lo);
                if left <= avail {
                    pos = LogCursor {
                        segment: s.number,
                        offset: lo + left,
                    };
                    left = 0;
                    break;
                }
                left -= avail;
                pos = LogCursor {
                    segment: s.number,
                    offset: s.len,
                };
            }
            debug_assert_eq!(left, 0);
            pos
        };

        let mut payload = redacted.text.into_bytes();
        let mut markers = 0usize;
        let mut new_gaps = Vec::new();
        // Spool-full losses at one position share one marker that counts them all,
        // so a job that keeps printing into a full spool cannot fill the public
        // stream with markers.
        let mut losses: Vec<GapRecord> = Vec::new();
        for gap in st.gaps_in(marked, through_raw) {
            if !st.needs_marker(&gap) {
                continue;
            }
            new_gaps.push(gap.seq);
            match losses.last_mut() {
                Some(last)
                    if last.kind == CaptureGap::SpoolFull
                        && gap.kind == CaptureGap::SpoolFull
                        && last.at == gap.at =>
                {
                    last.bytes_lost += gap.bytes_lost;
                }
                _ => losses.push(gap),
            }
        }
        for gap in losses {
            // A marker, never the bytes. It names the raw position so a reader
            // can order it exactly.
            payload.extend_from_slice(
                format!(
                    "[fastenv: gap {} at segment {} offset {}, {} bytes not captured]\n",
                    gap.kind.name(),
                    gap.at.segment,
                    gap.at.offset,
                    gap.bytes_lost
                )
                .as_bytes(),
            );
            markers += 1;
        }
        if payload.is_empty() {
            return Ok(Published {
                from_raw,
                through_raw: from_raw,
                at: st.public_at,
                through: st.public_at,
                forced_cut: forced,
                incomplete: redacted.incomplete,
                ..Published::default()
            });
        }

        let public_from = st.public_at;
        let mut next = g.clone();
        let generation = next.capture_generation;
        let mut remaining = &payload[..];
        let mut public_to = public_from;
        while !remaining.is_empty() {
            let st = next.incarnations.get_mut(&id).expect("checked above");
            let (number, len) = {
                let last = st.public.last().expect("a capture always has a segment");
                (last.number, last.len)
            };
            let (number, len) = if len >= self.settings.max_segment_bytes {
                let n = st.next_public;
                st.next_public += 1;
                create_owner_only(&self.public_path(&id, n))?;
                st.public.push(Segment {
                    number: n,
                    generation,
                    len: 0,
                    pruned: false,
                });
                (n, 0)
            } else {
                (number, len)
            };
            let can = self.settings.max_segment_bytes - len;
            let n = (can as usize).min(remaining.len());
            {
                let mut f = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(self.public_path(&id, number))?;
                f.seek(SeekFrom::Start(len))?;
                f.write_all(&remaining[..n])?;
                f.sync_all()?;
            }
            self.crash_if(CrashPoint::AfterPublicWrite);
            let st = next.incarnations.get_mut(&id).expect("checked above");
            if let Some(s) = st.public.iter_mut().find(|s| s.number == number) {
                s.len = len + n as u64;
            }
            public_to = LogCursor {
                segment: number,
                offset: len + n as u64,
            };
            remaining = &remaining[n..];
        }
        {
            let st = next.incarnations.get_mut(&id).expect("checked above");
            st.published_raw = through_raw;
            st.public_at = public_to;
            for seq in new_gaps {
                st.published_gaps.insert(seq);
            }
            for r in &redacted.incomplete {
                if !st.incomplete.contains(r) {
                    st.incomplete.push(r.clone());
                }
            }
            if forced {
                let r = format!(
                    "record-unbounded: a run over {} bytes was cut without a boundary at segment {} offset {}",
                    self.settings.max_record_bytes, through_raw.segment, through_raw.offset
                );
                if !st.incomplete.contains(&r) {
                    st.incomplete.push(r);
                }
            }
            // The public stream is bounded too. Pruning the oldest segment is
            // explicit: a reader behind it is refused by name, never served
            // other bytes.
            while st.retained_public_bytes() > self.settings.max_public_bytes {
                let Some(i) = st.public.iter().position(|s| !s.pruned) else {
                    break;
                };
                if st.public[i].number == public_to.segment {
                    break;
                }
                let number = st.public[i].number;
                st.public[i].pruned = true;
                let _ = fs::remove_file(self.public_path(&id, number));
            }
        }
        self.commit(&mut g, next)?;
        let pruned = self.prune_locked(&mut g, &id)?;
        let _ = pruned;
        // Publication after the close moves bytes from raw to public and
        // prunes raw. Settle again, so the charge follows what is retained.
        self.settle_charge(&id, &g.incarnations[&id]);
        Ok(Published {
            from_raw,
            through_raw,
            at: public_from,
            through: public_to,
            public_bytes: payload.len() as u64,
            redacted_spans: redacted.matches.len(),
            gap_markers: markers,
            forced_cut: forced,
            incomplete: redacted.incomplete,
        })
    }

    /// Remove raw segments both the acknowledged and the published cursors are
    /// durably past. Deletion never runs ahead of a durable cursor.
    pub fn prune(&self, inc: &IncarnationId) -> Result<Vec<u64>, PipelineError> {
        let id = inc.to_string();
        let mut g = self.lock();
        self.prune_locked(&mut g, &id)
    }

    fn prune_locked(
        &self,
        g: &mut std::sync::MutexGuard<'_, State>,
        id: &str,
    ) -> Result<Vec<u64>, PipelineError> {
        let st = g
            .incarnations
            .get(id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.to_owned(),
            })?;
        let acked = st.norm(st.acked);
        let published = st.norm(st.published_raw);
        // A monitor that is subscribed always gates retention, whatever the
        // profile. Only a profile that declares the unmonitored gap, with no
        // monitor on it at all, retains by publication alone -- and then the
        // bytes that go are recorded as a loss, not quietly dropped.
        let gated =
            st.monitoring != Monitoring::Declared || self.monitor_enrolled.load(Ordering::SeqCst);
        let floor = if gated {
            acked.min(published)
        } else {
            published
        };
        let mut gone = Vec::new();
        let mut unacked = Vec::new();
        for s in &st.raw {
            if s.pruned || s.number >= floor.segment {
                continue;
            }
            gone.push(s.number);
            if s.number >= acked.segment {
                unacked.push((s.number, s.len));
            }
        }
        if gone.is_empty() {
            return Ok(gone);
        }
        let mut next = g.clone();
        let st = next.incarnations.get_mut(id).expect("checked above");
        for n in &gone {
            if let Some(s) = st.raw.iter_mut().find(|s| s.number == *n) {
                s.pruned = true;
            }
        }
        for (number, len) in unacked {
            let seq = st.next_gap;
            st.next_gap += 1;
            st.gaps.push(GapRecord {
                seq,
                kind: CaptureGap::Rotation,
                at: LogCursor {
                    segment: number,
                    offset: len,
                },
                bytes_lost: len,
            });
            st.incomplete.push(format!(
                "rotation: segment {number} was retained out before it was scanned"
            ));
        }
        self.commit(g, next)?;
        for n in &gone {
            let _ = fs::remove_file(self.raw_path(id, *n));
        }
        Ok(gone)
    }

    /// Read the redacted public stream. It opens only the public stream's own
    /// files, so no raw byte can leave here.
    pub fn read_public(
        &self,
        from: &PublicLogCursor,
        max_bytes: u64,
    ) -> Result<PublicBatch, PipelineError> {
        let id = from.incarnation.to_string();
        let g = self.lock();
        let st = g
            .incarnations
            .get(&id)
            .ok_or_else(|| PipelineError::UnknownIncarnation {
                incarnation: id.clone(),
            })?;
        if st.released {
            return Err(PipelineError::CaptureReleased { incarnation: id });
        }
        if from.redaction_version != st.redaction_version {
            return Err(PipelineError::RedactionVersionMismatch {
                held: st.redaction_version.clone(),
                presented: from.redaction_version.clone(),
            });
        }
        let shared = self.defeat() == Defeat::SharedOffsetSpace;
        let seg = match st.pub_seg(from.position.segment) {
            Some(s) => s,
            None if shared => {
                // One shared offset space: the raw segment number is accepted
                // and the read lands wherever that offset happens to be.
                match st.public.iter().find(|s| !s.pruned) {
                    Some(s) => s,
                    None => {
                        return Err(PipelineError::UnknownPublicSegment {
                            segment: from.position.segment,
                        })
                    }
                }
            }
            None => {
                return Err(PipelineError::UnknownPublicSegment {
                    segment: from.position.segment,
                })
            }
        };
        if seg.pruned {
            return Err(PipelineError::PublicPruned {
                earliest: st.earliest_public(),
            });
        }
        if from.position.offset > seg.len {
            return Err(PipelineError::OffsetOutOfRange {
                stream: "public",
                segment: seg.number,
                offset: from.position.offset,
                len: seg.len,
            });
        }
        let earliest = st.earliest_public();
        let start = LogCursor {
            segment: seg.number,
            offset: from.position.offset,
        };
        if start < earliest {
            return Err(PipelineError::PublicPruned { earliest });
        }
        let (bytes, through, _) = self.read_stream(
            &id,
            &st.public,
            true,
            start,
            st.public_at,
            max_bytes.min(self.settings.max_batch_bytes),
        )?;
        Ok(PublicBatch {
            incarnation: from.incarnation.clone(),
            at: start,
            through,
            text: String::from_utf8_lossy(&bytes).into_owned(),
            redaction_version: st.redaction_version.clone(),
            // Reading to the end of what is published is not the end while
            // captured output still waits to be published: a capture can close
            // between a reader's publication and its read.
            end_of_stream: st.closed && through == st.public_at && st.fully_published(),
        })
    }

    // ---- health, coverage, admission ---------------------------------------

    pub fn monitor_health(&self, inc: &IncarnationId) -> MonitorHealth {
        let g = self.lock();
        let Some(st) = g.incarnations.get(&inc.to_string()) else {
            return MonitorHealth::Lost {
                reason: "no-capture: nothing is captured for this incarnation".to_owned(),
            };
        };
        if let Some(reason) = &st.capture_lost {
            return MonitorHealth::Lost {
                reason: reason.clone(),
            };
        }
        if st.monitoring == Monitoring::Declared {
            return MonitorHealth::Lost {
                reason: "unmonitored-output-declared: this profile declares the gap".to_owned(),
            };
        }
        if !self.monitor_enrolled.load(Ordering::SeqCst) {
            return MonitorHealth::Lost {
                reason: "monitor-not-enrolled: no monitor is subscribed to this source".to_owned(),
            };
        }
        let lag_bytes = st.bytes_between(st.norm(st.acked), st.frontier());
        let since = st.last_ack_ms.max(st.opened_ms);
        let lag_ms = self.clock.now_ms().saturating_sub(since);
        if lag_bytes > 0 && lag_ms >= self.settings.monitor_lag_ms {
            MonitorHealth::Paused { lag_bytes, lag_ms }
        } else {
            MonitorHealth::Healthy { lag_bytes, lag_ms }
        }
    }

    /// Whether new credentialed work may be activated against this source. A
    /// required-monitor profile fails closed on monitoring loss, which is the
    /// fastenv half of chapter 8; denying credential use that is already
    /// running is CCSD's monitored-source policy.
    pub fn admit_activation(
        &self,
        inc: &IncarnationId,
        credentialed: bool,
    ) -> Result<(), PipelineError> {
        let monitoring = {
            let g = self.lock();
            let Some(st) = g.incarnations.get(&inc.to_string()) else {
                return Err(PipelineError::UnknownIncarnation {
                    incarnation: inc.to_string(),
                });
            };
            st.monitoring
        };
        if !credentialed {
            return Ok(());
        }
        match monitoring {
            Monitoring::Required => match self.monitor_health(inc) {
                MonitorHealth::Healthy { .. } => Ok(()),
                MonitorHealth::Paused { lag_bytes, lag_ms } => {
                    Err(PipelineError::MonitorUnavailable {
                        reason: format!(
                            "source-paused: the monitor is {lag_ms} ms and {lag_bytes} bytes behind, over the {} ms threshold; this is resumable and is not an incident freeze",
                            self.settings.monitor_lag_ms
                        ),
                    })
                }
                MonitorHealth::Lost { reason } => {
                    Err(PipelineError::MonitorUnavailable { reason })
                }
            },
            // A profile that declares unmonitored output cannot carry
            // credentialed work without claiming coverage it does not have.
            // The conservative direction, and this unit's own choice: which
            // profiles may run credentialed work at all is profile policy
            // (`fastenv-seam-services`).
            Monitoring::Declared => Err(PipelineError::MonitorUnavailable {
                reason: "unmonitored-output-declared: this profile declares the unmonitored-output gap, so it does not take credentialed work".to_owned(),
            }),
            Monitoring::Optional => Ok(()),
        }
    }

    pub fn coverage(&self, inc: &IncarnationId) -> Coverage {
        let g = self.lock();
        let Some(st) = g.incarnations.get(&inc.to_string()) else {
            return Coverage {
                monitoring: Monitoring::Declared,
                complete: false,
                scanned_bytes: 0,
                dropped_bytes: 0,
                gaps: 0,
                incidents: 0,
                reasons: vec!["no-capture: nothing is captured for this incarnation".to_owned()],
            };
        };
        let mut reasons = st.incomplete.clone();
        if st.monitoring == Monitoring::Declared {
            reasons.push(
                "unmonitored-output-declared: this profile permits output no monitor scans"
                    .to_owned(),
            );
        }
        let unscanned = st.bytes_between(st.norm(st.acked), st.frontier());
        if st.monitoring != Monitoring::Declared && unscanned > 0 {
            reasons.push(format!("unscanned: {unscanned} bytes are not acknowledged"));
        }
        for r in self.redactor.fingerprints().declared_gaps() {
            reasons.push(r.clone());
        }
        Coverage {
            monitoring: st.monitoring,
            complete: reasons.is_empty() && st.dropped_bytes == 0 && st.gaps.is_empty(),
            scanned_bytes: st.scanned_bytes,
            dropped_bytes: st.dropped_bytes,
            gaps: st.gaps.len(),
            incidents: st.incidents.len(),
            reasons,
        }
    }
}

impl ProtectedCapture for Pipeline {
    type Monitor = MonitorEnrollment;
    type MonitorSubscription = MonitorBatch;
    type PersistedIncidents = Receipt;
    type Error = PipelineError;

    fn subscribe_monitor(
        &self,
        who: &MonitorEnrollment,
        from: &RawMonitorCursor,
    ) -> Result<MonitorBatch, PipelineError> {
        self.monitor_batch(who, from)
    }

    fn acknowledge(
        &self,
        who: &MonitorEnrollment,
        through: &RawMonitorCursor,
        stored: Receipt,
    ) -> Result<(), PipelineError> {
        self.acknowledge_through(who, through, stored).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::admission::{DomainConfig, DOMAIN};
    use detect::Fingerprints;
    use std::sync::atomic::AtomicU64;

    const KEY: [u8; 32] = [11u8; 32];
    const SECRET: &str = "sk-live-7f3a9c21d4e6b8a05c1f2e3d4b5a6978";
    const NODE: &str = "grant-root";
    const AUTH: &str = "operator-configured-monitor-enrollment";

    struct Manual(AtomicU64);
    impl Clock for Manual {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }
    impl Manual {
        fn new() -> Arc<Manual> {
            Arc::new(Manual(AtomicU64::new(1_000)))
        }
        fn advance(&self, ms: u64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }
    }

    fn capacity() -> Resources {
        Resources {
            memory_bytes: 8 << 30,
            cpu_millis: 8_000,
            pids: 4_096,
            containers: 32,
            pulls: 4,
            expanded_bytes: 1 << 34,
            writable_bytes: 1 << 34,
            log_bytes: 1 << 24,
            records: 1 << 16,
            streams: 16,
            connections: 64,
            network_buffer_bytes: 1 << 24,
        }
    }

    fn small() -> Resources {
        Resources {
            memory_bytes: 1 << 28,
            cpu_millis: 500,
            pids: 64,
            containers: 1,
            pulls: 1,
            expanded_bytes: 1 << 28,
            writable_bytes: 1 << 28,
            log_bytes: 1 << 16,
            records: 256,
            streams: 2,
            connections: 4,
            network_buffer_bytes: 1 << 16,
        }
    }

    fn redactor() -> Redactor {
        let mut f = Fingerprints::new(KEY);
        f.register("lease-1", SECRET.as_bytes()).expect("register");
        Redactor::new(f)
    }

    fn settings() -> Settings {
        let mut s = Settings::new(NODE);
        s.max_segment_bytes = 256;
        s.max_raw_bytes = 1024;
        s.max_public_bytes = 4096;
        s.overlap_bytes = 64;
        s.max_record_bytes = 512;
        s.monitor_lag_ms = 1_000;
        s.monitor_authorization = AUTH.to_owned();
        s
    }

    fn inc(n: u64) -> IncarnationId {
        IncarnationId::parse(&format!("00000000-0000-4000-8000-{n:012x}")).unwrap()
    }

    struct Fx {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        clock: Arc<Manual>,
        ledger: Arc<Ledger>,
    }

    impl Fx {
        fn new() -> Fx {
            let tmp = tempfile::tempdir().expect("a temporary directory");
            let dir = tmp.path().to_path_buf();
            let config = DomainConfig {
                capacity: capacity(),
                control_plane: small(),
                headroom: small(),
            };
            let l = Ledger::open(&dir.join("admission"), config).expect("open the ledger");
            l.add_grant(DOMAIN, NODE, config.work_budget().expect("a budget"))
                .expect("the grant");
            Fx {
                _tmp: tmp,
                dir,
                clock: Manual::new(),
                ledger: Arc::new(l),
            }
        }

        fn open(&self) -> (Pipeline, Restored) {
            self.open_with(settings())
        }

        fn open_with(&self, s: Settings) -> (Pipeline, Restored) {
            Pipeline::open(
                &self.dir.join("logs"),
                Arc::clone(&self.ledger),
                Arc::clone(&self.clock) as Arc<dyn Clock>,
                redactor(),
                s,
            )
            .expect("open the pipeline")
        }
    }

    fn monitor(p: &Pipeline) -> MonitorEnrollment {
        p.enroll_monitor(&MonitorPolicy {
            monitor_id: "ccsd-monitor".to_owned(),
            policy_epoch: NonZeroU64::new(1).unwrap(),
            authorization: AUTH.to_owned(),
        })
        .expect("enrol the monitor")
    }

    /// One pass of the monitor: read, scan, store durably, acknowledge.
    fn drain(p: &Pipeline, who: &MonitorEnrollment, id: &IncarnationId) -> Acked {
        let from = p.acknowledged(id).expect("a cursor");
        let batch = p.monitor_batch(who, &from).expect("a batch");
        let scan = p.redactor().scan(&batch.bytes);
        let base = batch.overlap_from;
        let incidents = scan
            .matches
            .iter()
            .map(|m| Incident {
                at: offset_in(p, id, base, m.start as u64),
                length: (m.end - m.start) as u64,
                fingerprint: m.fingerprint.clone(),
                lease: Some(m.lease.clone()),
            })
            .filter(|i| i.at >= batch.from || i.at < batch.from)
            .collect::<Vec<_>>();
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };
        p.acknowledge_through(
            who,
            &through,
            Receipt {
                scan_digest: batch.scan_digest.clone(),
                detector_version: "test-detector-1".to_owned(),
                incidents,
                gaps_acknowledged: batch.gaps.iter().map(|g| g.seq).collect(),
                incidents_durable: true,
            },
        )
        .expect("acknowledge")
    }

    /// `n` bytes after `base`, in raw space. The monitor does this itself in
    /// the real adapter; the test needs it to place an incident.
    fn offset_in(p: &Pipeline, id: &IncarnationId, base: LogCursor, n: u64) -> LogCursor {
        let g = p.lock();
        let st = &g.incarnations[&id.to_string()];
        let mut left = n;
        let mut pos = base;
        for s in &st.raw {
            if s.pruned || s.number < base.segment {
                continue;
            }
            let lo = if s.number == base.segment {
                base.offset
            } else {
                0
            };
            let avail = s.len.saturating_sub(lo);
            if left < avail {
                return LogCursor {
                    segment: s.number,
                    offset: lo + left,
                };
            }
            left -= avail;
            pos = LogCursor {
                segment: s.number,
                offset: s.len,
            };
        }
        pos
    }

    fn public_text(p: &Pipeline, id: &IncarnationId) -> String {
        let from = p.public_start(id).expect("a public cursor");
        p.read_public(&from, 1 << 20).expect("read public").text
    }

    // ---- capture ------------------------------------------------------------

    #[test]
    fn the_spool_bound_and_the_cleanup_record_are_both_charged_before_a_byte_is_captured() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        let work = f
            .ledger
            .reservation(&format!("log:{id}"))
            .expect("the work charge");
        assert_eq!(work.class, Class::Work);
        assert_eq!(work.kind, Kind::Log);
        assert_eq!(work.amount.log_bytes, 1024 + 4096);
        let cleanup = f
            .ledger
            .reservation(&format!("log-cleanup:{id}"))
            .expect("the cleanup charge");
        assert_eq!(cleanup.class, Class::Cleanup);
        assert_eq!(cleanup.amount.records, 1);
        // The cleanup charge is in the headroom pool, which work can never
        // reach, so recording the gap and closing the capture stay possible.
        assert_eq!(f.ledger.cleanup_usage().records, 1);
        assert!(f.ledger.audit().is_empty(), "{:?}", f.ledger.audit());
    }

    #[test]
    fn a_spool_bound_the_budget_cannot_hold_refuses_the_capture_and_charges_nothing() {
        let f = Fx::new();
        let mut s = settings();
        s.max_raw_bytes = 1 << 40;
        let (p, _) = f.open_with(s);
        let id = inc(1);
        let e = p
            .open_capture(&id, Monitoring::Required)
            .expect_err("the budget cannot hold it");
        assert!(matches!(e, PipelineError::Budget(_)), "{e:?}");
        assert!(f.ledger.reservation(&format!("log:{id}")).is_none());
        assert!(
            f.ledger.reservation(&format!("log-cleanup:{id}")).is_none(),
            "a refused capture leaves no cleanup charge either"
        );
    }

    #[test]
    fn capture_rotates_at_the_segment_bound_and_never_reuses_a_segment_number() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        for i in 0..4 {
            let line = format!("line {i} {}\n", "x".repeat(100));
            assert!(matches!(
                p.append(&id, line.as_bytes()).expect("append"),
                CaptureOutcome::Written { .. }
            ));
        }
        let g = p.lock();
        let st = &g.incarnations[&id.to_string()];
        assert!(st.raw.len() >= 2, "it rotated: {:?}", st.raw);
        let numbers: Vec<u64> = st.raw.iter().map(|s| s.number).collect();
        let mut sorted = numbers.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(numbers, sorted, "segment numbers are strictly increasing");
        assert!(st.raw.iter().all(|s| s.generation == 1));
    }

    #[test]
    fn a_required_monitor_profile_backpressures_instead_of_discarding_unscanned_bytes() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        let chunk = vec![b'a'; 200];
        let mut written = 0u64;
        let mut refused = 0;
        for _ in 0..20 {
            match p.append(&id, &chunk).expect("append") {
                CaptureOutcome::Written { bytes, .. } => written += bytes,
                CaptureOutcome::Backpressure { held_bytes, limit } => {
                    assert_eq!(limit, 1024);
                    assert!(held_bytes + 200 > limit);
                    refused += 1;
                }
                CaptureOutcome::Dropped { .. } => panic!("a required profile never drops"),
            }
        }
        assert!(refused > 0, "the bound was reached");
        assert_eq!(written, 1000, "five chunks fit the 1024 byte bound");
        let c = p.coverage(&id);
        assert_eq!(c.dropped_bytes, 0, "nothing was discarded");
        assert_eq!(c.gaps, 0, "a refusal is not a gap: no byte was lost");
        assert!(p.backpressure_events() >= refused);
    }

    #[test]
    fn a_declared_gap_profile_drops_with_an_explicit_record_and_never_claims_complete_coverage() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        let chunk = vec![b'a'; 200];
        let mut dropped = 0u64;
        for _ in 0..10 {
            if let CaptureOutcome::Dropped { gap } = p.append(&id, &chunk).expect("append") {
                assert_eq!(gap.kind, CaptureGap::SpoolFull);
                assert_eq!(gap.bytes_lost, 200);
                dropped += gap.bytes_lost;
            }
        }
        assert!(dropped > 0);
        let c = p.coverage(&id);
        assert!(!c.complete);
        assert_eq!(c.dropped_bytes, dropped);
        assert!(c.reasons.iter().any(|r| r.starts_with("spool-full")));
    }

    // ---- the monitor --------------------------------------------------------

    #[test]
    fn only_an_enrolled_monitor_at_the_current_policy_epoch_reaches_the_raw_stream() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, b"hello\n").expect("append");
        assert_eq!(
            p.enroll_monitor(&MonitorPolicy {
                monitor_id: "impostor".to_owned(),
                policy_epoch: NonZeroU64::new(1).unwrap(),
                authorization: "guessed".to_owned(),
            })
            .expect_err("not the configured value"),
            PipelineError::MonitorNotAuthorized
        );
        assert_eq!(
            p.enroll_monitor(&MonitorPolicy {
                monitor_id: "stale".to_owned(),
                policy_epoch: NonZeroU64::new(2).unwrap(),
                authorization: AUTH.to_owned(),
            })
            .expect_err("another epoch"),
            PipelineError::PolicyEpochStale {
                configured: 1,
                presented: 2
            }
        );
        // The subscription takes proof of enrollment, which has no public
        // constructor, so an unadmitted caller cannot build one at all.
        let who = monitor(&p);
        assert_eq!(who.monitor_id(), "ccsd-monitor");
        let batch = p
            .monitor_batch(&who, &p.acknowledged(&id).unwrap())
            .expect("a batch");
        assert_eq!(batch.bytes, b"hello\n");
    }

    #[test]
    fn a_cursor_from_another_capture_generation_is_refused_by_name() {
        let f = Fx::new();
        let id = inc(1);
        {
            let (p, r) = f.open();
            assert_eq!(r.capture_generation, 1);
            p.open_capture(&id, Monitoring::Required).expect("open");
            p.append(&id, b"first daemon\n").expect("append");
        }
        let (p, r) = f.open();
        assert_eq!(r.capture_generation, 2);
        assert_eq!(r.lost_capture, vec![id.to_string()]);
        let who = monitor(&p);
        // Segment 1 was written by generation 1 and the index says so, so the
        // batch reports the generation a restored cursor must match.
        let batch = p
            .monitor_batch(&who, &p.acknowledged(&id).unwrap())
            .expect("a batch");
        assert_eq!(batch.segment_generation, 1);
        assert_eq!(batch.bytes, b"first daemon\n");
    }

    #[test]
    fn an_acknowledgment_before_the_incidents_are_durable_is_refused_and_moves_nothing() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, b"step one\n").expect("append");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &from).expect("a batch");
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };
        let e = p
            .acknowledge_through(
                &who,
                &through,
                Receipt {
                    scan_digest: batch.scan_digest.clone(),
                    detector_version: "d1".to_owned(),
                    incidents: vec![],
                    gaps_acknowledged: vec![],
                    incidents_durable: false,
                },
            )
            .expect_err("the incidents are not durable");
        assert_eq!(e, PipelineError::IncidentsNotDurable);
        assert_eq!(p.acknowledged(&id).unwrap().position, from.position);
    }

    #[test]
    fn a_receipt_over_anything_but_the_raw_range_does_not_move_the_cursor() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, format!("key={SECRET}\n").as_bytes())
            .expect("append");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &from).expect("a batch");
        // What a monitor that scanned the redacted output would present: the
        // digest of the published bytes, not of the raw range.
        let redacted = p.redactor().redact(&batch.bytes).text;
        let forged = Pipeline::scan_digest(
            &id.to_string(),
            batch.from,
            batch.through,
            redacted.as_bytes(),
        );
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };
        let e = p
            .acknowledge_through(
                &who,
                &through,
                Receipt {
                    scan_digest: forged,
                    detector_version: "d1".to_owned(),
                    incidents: vec![],
                    gaps_acknowledged: vec![],
                    incidents_durable: true,
                },
            )
            .expect_err("not the raw bytes");
        assert!(
            matches!(e, PipelineError::ScanNotOfRawBytes { .. }),
            "{e:?}"
        );
        assert_eq!(
            e.refusal().reason.split(':').next().unwrap(),
            "scan-not-of-raw-bytes"
        );
        // The cursor did not move, so the range is scanned again rather than
        // being lost.
        assert_eq!(p.acknowledged(&id).unwrap().position, from.position);
        let acked = drain(&p, &who, &id);
        assert_eq!(acked.new_incidents, 1, "the planted credential is found");
    }

    #[test]
    fn a_gap_at_the_frontier_is_named_by_the_range_that_passes_it_and_not_before() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Optional).expect("open");
        p.append(&id, b"before\n").expect("append");
        // The loss is at the frontier: no byte has been captured past it.
        let gap = p
            .record_gap(&id, CaptureGap::Unknown("read failed".to_owned()), 9)
            .expect("record the gap");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();

        // The monitor acknowledges everything up to it. The loss is at the end
        // of that range, not inside it, so it is not named yet: the monitor has
        // not reached it.
        let first = p.monitor_batch(&who, &from).expect("a batch");
        assert_eq!(first.through, gap.at);
        assert!(first.gaps.is_empty(), "{:?}", first.gaps);
        p.acknowledge_through(
            &who,
            &RawMonitorCursor {
                incarnation: id.clone(),
                position: first.through,
                policy_epoch: first.policy_epoch,
            },
            Receipt {
                scan_digest: first.scan_digest,
                detector_version: "d1".to_owned(),
                incidents: vec![],
                gaps_acknowledged: vec![],
                incidents_durable: true,
            },
        )
        .expect("the bytes before the loss are acknowledged");

        // With the cursor now at the loss and nothing captured past it, there
        // is no range to acknowledge. An acknowledgment cannot advance over an
        // empty one, so the loss cannot be required here: requiring it would
        // leave the monitor with no legal call to make.
        let at_gap = p.acknowledged(&id).unwrap();
        let empty = p.monitor_batch(&who, &at_gap).expect("a batch");
        assert_eq!(empty.through, at_gap.position);
        assert!(empty.bytes.is_empty() || empty.overlap == empty.bytes.len());
        assert!(empty.gaps.is_empty(), "{:?}", empty.gaps);

        // The next bytes make a range that really does pass the loss, and now
        // it must be named. Nothing advanced past it unseen.
        p.append(&id, b"after\n").expect("append");
        let next = p.monitor_batch(&who, &at_gap).expect("a batch");
        assert_eq!(next.gaps, vec![gap.clone()]);
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: next.through,
            policy_epoch: next.policy_epoch,
        };
        let e = p
            .acknowledge_through(
                &who,
                &through,
                Receipt {
                    scan_digest: next.scan_digest.clone(),
                    detector_version: "d1".to_owned(),
                    incidents: vec![],
                    gaps_acknowledged: vec![],
                    incidents_durable: true,
                },
            )
            .expect_err("the loss the range passes must be named");
        assert_eq!(
            e,
            PipelineError::GapNotAcknowledged {
                seq: gap.seq,
                kind: CaptureGap::Unknown("read failed".to_owned())
            }
        );
        assert_eq!(p.acknowledged(&id).unwrap().position, at_gap.position);
        p.acknowledge_through(
            &who,
            &through,
            Receipt {
                scan_digest: next.scan_digest,
                detector_version: "d1".to_owned(),
                incidents: vec![],
                gaps_acknowledged: vec![gap.seq],
                incidents_durable: true,
            },
        )
        .expect("named, so the cursor moves");
        assert_eq!(p.acknowledged(&id).unwrap().position, next.through);
        // The loss is still an explicit record and coverage still says so.
        assert!(!p.coverage(&id).complete);
        assert_eq!(p.gaps(&id).len(), 1);
    }

    #[test]
    fn a_gap_inside_the_range_must_be_acknowledged_by_its_record_id() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Optional).expect("open");
        p.append(&id, b"before\n").expect("append");
        let gap = p
            .record_gap(&id, CaptureGap::Unknown("read failed".to_owned()), 17)
            .expect("record the gap");
        p.append(&id, b"after\n").expect("append");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &from).expect("a batch");
        assert_eq!(batch.gaps.len(), 1);
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };
        let e = p
            .acknowledge_through(
                &who,
                &through,
                Receipt {
                    scan_digest: batch.scan_digest.clone(),
                    detector_version: "d1".to_owned(),
                    incidents: vec![],
                    gaps_acknowledged: vec![],
                    incidents_durable: true,
                },
            )
            .expect_err("the gap is not named");
        assert_eq!(
            e,
            PipelineError::GapNotAcknowledged {
                seq: gap.seq,
                kind: CaptureGap::Unknown("read failed".to_owned())
            }
        );
        assert_eq!(p.acknowledged(&id).unwrap().position, from.position);
        // Naming it is what advances the cursor.
        p.acknowledge_through(
            &who,
            &through,
            Receipt {
                scan_digest: batch.scan_digest,
                detector_version: "d1".to_owned(),
                incidents: vec![],
                gaps_acknowledged: vec![gap.seq],
                incidents_durable: true,
            },
        )
        .expect("acknowledged with the gap named");
        assert_eq!(p.acknowledged(&id).unwrap().position, batch.through);
    }

    #[test]
    fn a_lost_reply_is_answered_from_the_record_and_a_changed_receipt_is_refused() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, format!("key={SECRET}\n").as_bytes())
            .expect("append");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &from).expect("a batch");
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };
        let receipt = Receipt {
            scan_digest: batch.scan_digest.clone(),
            detector_version: "d1".to_owned(),
            incidents: vec![Incident {
                at: batch.from,
                length: 40,
                fingerprint: "fp".to_owned(),
                lease: Some("lease-1".to_owned()),
            }],
            gaps_acknowledged: vec![],
            incidents_durable: true,
        };
        let first = p
            .acknowledge_through(&who, &through, receipt.clone())
            .expect("acknowledge");
        assert_eq!(first.new_incidents, 1);
        assert!(!first.replayed);
        // The reply was lost; the monitor sends exactly the same thing again.
        let again = p
            .acknowledge_through(&who, &through, receipt.clone())
            .expect("the retry is answered from the record");
        assert!(again.replayed);
        assert_eq!(again.new_incidents, 0);
        assert_eq!(p.incidents(&id).len(), 1, "one incident, not two");
        // The same position with another receipt is refused.
        let mut other = receipt;
        other.scan_digest = "0".repeat(64);
        assert_eq!(
            p.acknowledge_through(&who, &through, other)
                .expect_err("another receipt"),
            PipelineError::ReceiptChanged {
                through: batch.through
            }
        );
    }

    #[test]
    fn a_crash_before_the_acknowledgment_rescans_and_deduplicates_its_incident() {
        let f = Fx::new();
        let id = inc(1);
        {
            let (p, _) = f.open();
            p.open_capture(&id, Monitoring::Required).expect("open");
            p.append(&id, format!("a={SECRET}\n").as_bytes())
                .expect("append");
            let who = monitor(&p);
            let from = p.acknowledged(&id).unwrap();
            let batch = p.monitor_batch(&who, &from).expect("a batch");
            assert_eq!(p.redactor().scan(&batch.bytes).matches.len(), 1);
            // The monitor stored the incident durably and died before it
            // acknowledged, so the durable cursor is still at the start.
            assert_eq!(p.acknowledged(&id).unwrap().position, from.position);
        }
        let (p, _) = f.open();
        let who = monitor(&p);
        // The successor re-scans the same range from the durable cursor and
        // finds the same incident: replay at least once, never a loss.
        let a = drain(&p, &who, &id);
        assert_eq!(a.new_incidents, 1);
        assert_eq!(p.incidents(&id).len(), 1);
    }

    #[test]
    fn an_incident_the_overlap_shows_twice_is_stored_once() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, format!("a={SECRET}\n").as_bytes())
            .expect("append");
        let who = monitor(&p);
        assert_eq!(drain(&p, &who, &id).new_incidents, 1);
        // Further output. Its batch carries the overlap, so the monitor sees
        // the credential a second time and reports it again. The record
        // deduplicates it by position and detector version.
        p.append(&id, b"more\n").expect("append");
        let before = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &before).expect("a batch");
        assert!(batch.overlap > 0, "the overlap is served");
        let repeat = p.incidents(&id)[0].clone();
        let again = p
            .acknowledge_through(
                &who,
                &RawMonitorCursor {
                    incarnation: id.clone(),
                    position: batch.through,
                    policy_epoch: batch.policy_epoch,
                },
                Receipt {
                    scan_digest: batch.scan_digest.clone(),
                    detector_version: repeat.detector_version.clone(),
                    incidents: vec![Incident {
                        at: repeat.at,
                        length: repeat.length,
                        fingerprint: repeat.fingerprint.clone(),
                        lease: repeat.lease.clone(),
                    }],
                    gaps_acknowledged: vec![],
                    incidents_durable: true,
                },
            )
            .expect("the overlap's incident again");
        assert_eq!(again.new_incidents, 0);
        assert_eq!(again.duplicate_incidents, 1);
        assert_eq!(p.incidents(&id).len(), 1, "one incident, not two");
    }

    // ---- the public stream --------------------------------------------------

    #[test]
    fn publication_waits_for_the_acknowledgment_in_a_monitored_profile() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, b"unscanned output\n").expect("append");
        let out = p.publish(&id).expect("publish");
        assert_eq!(out.public_bytes, 0, "nothing is published before the ack");
        assert_eq!(public_text(&p, &id), "");
        let who = monitor(&p);
        drain(&p, &who, &id);
        p.close_capture(&id).expect("close");
        let out = p.publish(&id).expect("publish");
        assert!(out.public_bytes > 0);
        assert_eq!(public_text(&p, &id), "unscanned output\n");
    }

    #[test]
    fn a_credential_split_over_two_chunks_never_reaches_the_public_stream() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        let who = monitor(&p);
        // Three writes, the secret split across all three, with a newline
        // inside it. Each is its own chunk and its own monitor pass.
        p.append(&id, format!("token={}", &SECRET[..9]).as_bytes())
            .expect("append");
        drain(&p, &who, &id);
        p.publish(&id).expect("publish");
        p.append(&id, format!("\n{}", &SECRET[9..25]).as_bytes())
            .expect("append");
        drain(&p, &who, &id);
        p.publish(&id).expect("publish");
        p.append(&id, format!("{} done\n", &SECRET[25..]).as_bytes())
            .expect("append");
        drain(&p, &who, &id);
        p.close_capture(&id).expect("close");
        let out = p.publish(&id).expect("publish");
        assert!(out.redacted_spans >= 1, "the split secret was redacted");
        let text = public_text(&p, &id);
        assert!(!text.contains(SECRET), "{text:?}");
        assert!(
            !text.contains(&SECRET[..9]),
            "not even the first chunk: {text:?}"
        );
        assert!(text.contains("token="), "{text:?}");
        assert!(text.contains("done"), "{text:?}");
    }

    #[test]
    fn publication_holds_back_the_declared_match_length_so_nothing_half_publishes() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        // A complete line, then the first half of the secret with no newline
        // after it. The line is inside the hold-back window, so nothing is
        // published yet.
        p.append(&id, format!("ready\nkey={}", &SECRET[..20]).as_bytes())
            .expect("append");
        let out = p.publish(&id).expect("publish");
        assert_eq!(
            out.public_bytes, 0,
            "the whole range is inside the 64 byte hold-back"
        );
        // Enough further output pushes the first line out of the hold-back
        // window, and the half secret stays inside it.
        p.append(
            &id,
            format!("{} more\n{}\n", &SECRET[20..], "y".repeat(80)).as_bytes(),
        )
        .expect("append");
        let out = p.publish(&id).expect("publish");
        assert!(out.public_bytes > 0);
        let text = public_text(&p, &id);
        assert!(!text.contains(SECRET), "{text:?}");
        assert!(!text.contains(&SECRET[..20]), "{text:?}");
    }

    #[test]
    fn raw_and_public_cursors_are_not_interchangeable() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        p.append(&id, b"one\ntwo\nthree\n").expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let who = monitor(&p);
        let public = p.public_frontier(&id).expect("a public cursor");
        assert!(public.position.segment >= PUBLIC_SEGMENT_BASE);

        // A public position handed to the monitor names no raw segment.
        let e = p
            .monitor_batch(
                &who,
                &RawMonitorCursor {
                    incarnation: id.clone(),
                    position: public.position,
                    policy_epoch: NonZeroU64::new(1).unwrap(),
                },
            )
            .expect_err("a public cursor is not a raw cursor");
        assert_eq!(
            e,
            PipelineError::UnknownRawSegment {
                segment: public.position.segment
            }
        );

        // A raw position handed to the public reader names no public segment.
        let raw = p.frontier(&id).expect("a raw frontier");
        let e = p
            .read_public(
                &PublicLogCursor {
                    incarnation: id.clone(),
                    position: raw,
                    redaction_version: p.redaction_version().to_owned(),
                },
                1 << 20,
            )
            .expect_err("a raw cursor is not a public cursor");
        assert_eq!(
            e,
            PipelineError::UnknownPublicSegment {
                segment: raw.segment
            }
        );

        // And a public cursor from another redaction version is refused: those
        // offsets do not carry over, because redaction changes lengths.
        let e = p
            .read_public(
                &PublicLogCursor {
                    incarnation: id.clone(),
                    position: public.position,
                    redaction_version: "fastenv-redact-0".to_owned(),
                },
                1 << 20,
            )
            .expect_err("another redaction version");
        assert!(
            matches!(e, PipelineError::RedactionVersionMismatch { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn a_gap_reaches_the_public_stream_as_a_marker_and_never_as_raw_bytes() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        p.append(&id, b"before the loss\n").expect("append");
        // 16 bytes are held, so 1008 of the 1200 fit and 192 are lost.
        let big = vec![b'z'; 1200];
        let out = p.append(&id, &big).expect("append");
        assert!(matches!(out, CaptureOutcome::Dropped { .. }), "{out:?}");
        // The spool is full now, so the next chunk is lost whole.
        p.append(&id, b"after the loss\n").expect("append");
        p.close_capture(&id).expect("close");
        let out = p.publish(&id).expect("publish");
        assert_eq!(out.gap_markers, 1);
        let text = public_text(&p, &id);
        assert!(
            text.contains("[fastenv: gap spool-full at segment"),
            "{text:?}"
        );
        // Both losses are at one position, so one marker counts them.
        assert!(text.contains("207 bytes not captured"), "{text:?}");
        assert_eq!(
            text.matches('z').count(),
            1008,
            "the kept part and no dropped byte is in there: {text:?}"
        );
    }

    /// The output a public stream carries, with every loss marker taken out, and
    /// the bytes the markers count.
    fn kept_and_lost(text: &str) -> (String, u64) {
        let (mut kept, mut lost) = (String::new(), 0);
        for line in text.split_inclusive('\n') {
            match line.find("[fastenv: gap ") {
                Some(at) => {
                    kept.push_str(&line[..at]);
                    let tail = line.rsplit(", ").next().expect("a count");
                    lost += tail
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .expect("a count");
                }
                None => kept.push_str(line),
            }
        }
        (kept, lost)
    }

    #[test]
    fn one_read_larger_than_the_bound_keeps_the_output_up_to_the_bound() {
        let f = Fx::new();
        let mut s = settings();
        s.max_record_bytes = 4096;
        let (p, _) = f.open_with(s);
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        // The whole output is waiting in the pipe when it is first read.
        let out: String = (0..200).map(|i| format!("line {i:04}\n")).collect();
        let pumped = p.pump(&id, &mut out.as_bytes()).expect("pump");
        // 102 whole lines of 10 bytes are the most that fit 1024 bytes.
        assert_eq!(pumped.bytes, 1020);
        assert_eq!(pumped.dropped_bytes, 980);
        p.publish(&id).expect("publish");
        let (kept, lost) = kept_and_lost(&public_text(&p, &id));
        assert_eq!(kept, out[..1020]);
        assert_eq!(lost, 980);
    }

    #[test]
    fn a_line_longer_than_the_bound_keeps_the_exact_prefix() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        p.append(&id, &[b'q'; 1500]).expect("append");
        // A capture already dropping takes no fragment of a later chunk.
        p.append(&id, &[b'r'; 40]).expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let (kept, lost) = kept_and_lost(&public_text(&p, &id));
        assert_eq!(kept, "q".repeat(1024));
        assert_eq!(lost, 1500 - 1024 + 40);
    }

    /// A reader publishes and then reads. The capture can take its last bytes and
    /// close between the two, and that read must not end the stream.
    #[test]
    fn the_public_stream_does_not_end_while_captured_output_waits_to_be_published() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        let read = || {
            p.read_public(&p.public_start(&id).expect("a cursor"), 1 << 20)
                .expect("read public")
        };
        p.publish(&id).expect("publish an empty capture");
        p.append(&id, b"the last words\n").expect("append");
        p.close_capture(&id).expect("close");
        let batch = read();
        assert_eq!(batch.text, "");
        assert!(!batch.end_of_stream, "ended with output unpublished");
        p.publish(&id).expect("publish");
        let batch = read();
        assert_eq!(batch.text, "the last words\n");
        assert!(batch.end_of_stream);

        // A loss alone is output too: its count must reach the reader.
        let id = inc(2);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        p.append(&id, b"all published\n").expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        p.record_gap(&id, CaptureGap::SpoolFull, 5).expect("a loss");
        assert!(
            !p.read_public(&p.public_start(&id).expect("a cursor"), 1 << 20)
                .expect("read public")
                .end_of_stream,
            "ended with a loss count unpublished"
        );
        p.publish(&id).expect("publish the marker");
        let (_, lost) = kept_and_lost(&public_text(&p, &id));
        assert_eq!(lost, 5);
    }

    #[test]
    fn a_loss_at_the_end_of_a_published_segment_is_still_marked() {
        let f = Fx::new();
        let mut s = settings();
        s.overlap_bytes = 0;
        let (p, _) = f.open_with(s);
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        // One whole 256 byte segment, published, then a loss at its end.
        let mut first = vec![b'a'; 255];
        first.push(b'\n');
        p.append(&id, &first).expect("append");
        p.publish(&id).expect("publish");
        p.record_gap(&id, CaptureGap::SpoolFull, 77)
            .expect("a loss");
        p.append(&id, b"next segment\n").expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let (_, lost) = kept_and_lost(&public_text(&p, &id));
        assert_eq!(lost, 77);
    }

    /// With no monitor, a publication that stops at the end of a segment lets that segment leave the raw spool,
    /// which records a rotation gap at the same position. Every byte of it was published, so no marker says
    /// otherwise.
    #[test]
    fn a_published_segment_that_leaves_the_raw_spool_gets_no_loss_marker() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        // Five 64 byte lines: one whole 256 byte segment and one line of the next.
        let out: String = (0..5).map(|i| format!("{i:063}\n")).collect();
        p.append(&id, out.as_bytes()).expect("append");
        // The open capture holds back 64 bytes, so this stops at the segment end.
        let first = p.publish(&id).expect("publish while open");
        assert_eq!(
            (first.through_raw.segment, first.through_raw.offset),
            (1, 256)
        );
        let rotated = p.gaps(&id);
        assert_eq!(rotated.len(), 1, "{rotated:?}");
        assert_eq!(rotated[0].kind, CaptureGap::Rotation);
        p.close_capture(&id).expect("close");
        assert_eq!(p.publish(&id).expect("publish the rest").gap_markers, 0);
        let batch = p
            .read_public(&p.public_start(&id).expect("a cursor"), 1 << 20)
            .expect("read public");
        assert_eq!(batch.text, out);
        assert!(batch.end_of_stream);
    }

    #[test]
    fn many_dropped_reads_share_one_marker_and_the_first_output_stays() {
        let f = Fx::new();
        let mut s = settings();
        s.max_public_bytes = s.max_raw_bytes + s.max_segment_bytes;
        let bound = s.max_public_bytes;
        let (p, _) = f.open_with(s);
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        let out: String = (0..2000).map(|i| format!("line {i:04}\n")).collect();
        // Many small reads, so many losses, all before a reader comes.
        for chunk in out.as_bytes().chunks(100) {
            p.append(&id, chunk).expect("append");
        }
        p.close_capture(&id).expect("close");
        assert_eq!(p.publish(&id).expect("publish").gap_markers, 1);
        let text = public_text(&p, &id);
        assert!(text.starts_with("line 0000\n"), "{text:?}");
        let (kept, lost) = kept_and_lost(&text);
        assert_eq!(kept.len() as u64 + lost, out.len() as u64);
        let c = p.capture(&id).expect("a capture");
        assert!(c.retained_public_bytes <= bound, "{c:?}");
    }

    /// A job that keeps printing into a full spool while a reader publishes after
    /// every read: publication holds back the end of an open capture, so the
    /// losses there share one marker and the first output stays.
    #[test]
    fn a_reader_that_publishes_after_every_loss_gets_one_marker_and_the_first_output() {
        let f = Fx::new();
        // One segment holds the whole bound, so publication frees no room.
        let mut s = settings();
        s.max_segment_bytes = 4096;
        let (p, _) = f.open_with(s);
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        let out: String = (0..200).map(|i| format!("line {i:04}\n")).collect();
        p.append(&id, out.as_bytes()).expect("fill");
        let mut markers = p.publish(&id).expect("publish").gap_markers;
        for _ in 0..200 {
            p.append(&id, &[b'z'; 64]).expect("a loss");
            markers += p.publish(&id).expect("publish").gap_markers;
        }
        p.close_capture(&id).expect("close");
        markers += p.publish(&id).expect("publish the rest").gap_markers;
        assert_eq!(markers, 1);
        let text = public_text(&p, &id);
        assert!(text.starts_with("line 0000\n"), "{text:?}");
        let (kept, lost) = kept_and_lost(&text);
        assert_eq!(kept.len() as u64 + lost, out.len() as u64 + 200 * 64);
    }

    /// A reader that comes after the end publishes a large backlog at once.
    #[test]
    fn a_backlog_over_the_record_bound_is_published_as_it_was_printed() {
        let f = Fx::new();
        let mut s = Settings::new(NODE);
        s.max_raw_bytes = 256 * 1024;
        s.max_public_bytes = s.max_raw_bytes + s.max_segment_bytes;
        s.max_record_bytes = 4096;
        let config = DomainConfig {
            capacity: Resources {
                log_bytes: 1 << 24,
                ..capacity()
            },
            control_plane: small(),
            headroom: small(),
        };
        let ledger = Ledger::open(&f.dir.join("admission-big"), config).expect("a ledger");
        ledger
            .add_grant(DOMAIN, NODE, config.work_budget().expect("a budget"))
            .expect("the grant");
        let (p, _) = Pipeline::open(
            &f.dir.join("logs-big"),
            Arc::new(ledger),
            Arc::clone(&f.clock) as Arc<dyn Clock>,
            redactor(),
            s,
        )
        .expect("open the pipeline");
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        let out: String = (0..25_000).map(|i| format!("line {i:05}\n")).collect();
        p.pump(&id, &mut out.as_bytes()).expect("pump");
        while {
            let done = p.publish(&id).expect("publish");
            done.through_raw > done.from_raw
        } {}
        let (kept, lost) = kept_and_lost(&public_text(&p, &id));
        assert!(kept.len() > 256 * 1024 - 11, "{}", kept.len());
        assert_eq!(kept, out[..kept.len()]);
        assert_eq!(kept.len() as u64 + lost, out.len() as u64);
    }

    #[test]
    fn the_spool_bound_never_cuts_a_registered_secret_in_half() {
        // On one line, and wrapped over two.
        let (head, tail) = SECRET.split_at(12);
        for secret in [SECRET.to_owned(), format!("{head}\n{tail}")] {
            let f = Fx::new();
            let mut s = settings();
            s.overlap_bytes = 8;
            let (p, _) = f.open_with(s);
            let id = inc(1);
            p.open_capture(&id, Monitoring::Declared).expect("open");
            // The bound falls 16 bytes into the secret.
            let chunk = format!("{}{secret} and more\n", "p".repeat(1024 - 16));
            p.append(&id, chunk.as_bytes()).expect("append");
            p.close_capture(&id).expect("close");
            p.publish(&id).expect("publish");
            let (kept, lost) = kept_and_lost(&public_text(&p, &id));
            assert_eq!(kept, "p".repeat(1024 - 16), "{secret:?}");
            assert_eq!(kept.len() as u64 + lost, chunk.len() as u64);
        }
    }

    #[test]
    fn a_raw_segment_is_deleted_only_once_both_cursors_are_durably_past_it() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        for i in 0..3 {
            p.append(&id, format!("{}\n", "x".repeat(120)).as_bytes())
                .expect("append");
            let _ = i;
        }
        let who = monitor(&p);
        drain(&p, &who, &id);
        // The monitor is past segment 1, but publication is not, so nothing
        // may be deleted yet.
        assert_eq!(p.prune(&id).expect("prune"), Vec::<u64>::new());
        p.publish(&id).expect("publish");
        assert_eq!(
            p.prune(&id).expect("prune"),
            Vec::<u64>::new(),
            "publication is still inside segment 1: the hold-back keeps its tail"
        );
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let g = p.lock();
        let st = &g.incarnations[&id.to_string()];
        let pruned: Vec<u64> = st
            .raw
            .iter()
            .filter(|s| s.pruned)
            .map(|s| s.number)
            .collect();
        drop(g);
        assert!(!pruned.is_empty(), "the passed segment is gone");
        for n in pruned {
            assert!(
                !p.raw_path(&id.to_string(), n).exists(),
                "segment {n} is deleted from disk"
            );
        }
    }

    // ---- health and fail-closed --------------------------------------------

    #[test]
    fn a_required_monitor_profile_fails_closed_when_the_monitor_falls_behind() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        // No monitor is subscribed at all: that is loss, not health.
        assert!(matches!(p.monitor_health(&id), MonitorHealth::Lost { .. }));
        assert!(p.admit_activation(&id, true).is_err());
        assert!(
            p.admit_activation(&id, false).is_ok(),
            "work with no credential is not stopped by this"
        );
        let who = monitor(&p);
        drain(&p, &who, &id);
        assert!(p.monitor_health(&id).is_healthy());
        p.admit_activation(&id, true).expect("healthy admits");
        // Output arrives and the monitor stops acknowledging.
        p.append(&id, b"unscanned\n").expect("append");
        f.clock.advance(1_500);
        match p.monitor_health(&id) {
            MonitorHealth::Paused { lag_bytes, lag_ms } => {
                assert_eq!(lag_bytes, 10);
                assert!(lag_ms >= 1_000);
            }
            other => panic!("expected a paused source, got {other:?}"),
        }
        let e = p
            .admit_activation(&id, true)
            .expect_err("a paused required source takes no new credentialed work");
        assert!(e.refusal().reason.starts_with("source-paused"), "{e:?}");
        assert_eq!(
            e.refusal().missing_capability.as_deref(),
            Some("monitored-capture")
        );
        // And cleanup is still possible.
        p.close_capture(&id).expect("closing is never refused");
        p.release_capture(&id).expect("releasing is never refused");
    }

    #[test]
    fn a_capture_that_did_not_survive_the_restart_is_monitoring_loss() {
        let f = Fx::new();
        let id = inc(1);
        {
            let (p, _) = f.open();
            p.open_capture(&id, Monitoring::Required).expect("open");
            p.append(&id, b"before the crash\n").expect("append");
        }
        let (p, r) = f.open();
        assert_eq!(r.lost_capture, vec![id.to_string()]);
        assert!(r
            .gaps
            .iter()
            .any(|(i, g)| i == &id.to_string() && g.kind == CaptureGap::Restart));
        let who = monitor(&p);
        match p.monitor_health(&id) {
            MonitorHealth::Lost { reason } => {
                assert!(reason.starts_with("capture-restart"), "{reason}")
            }
            other => panic!("expected loss, got {other:?}"),
        }
        assert!(p.admit_activation(&id, true).is_err());
        // The durable bytes are still scannable and publishable: cleanup and
        // the record of what happened are never blocked by the loss.
        drain(&p, &who, &id);
        p.publish(&id).expect("publish");
        let text = public_text(&p, &id);
        assert!(text.starts_with("before the crash\n"), "{text:?}");
        assert!(
            text.contains("[fastenv: gap restart at segment"),
            "the restart is a marker in the public stream too: {text:?}"
        );
        let c = p.coverage(&id);
        assert!(!c.complete);
        assert!(c.reasons.iter().any(|x| x.starts_with("capture-restart")));
    }

    #[test]
    fn a_segment_file_longer_than_its_durable_length_is_cut_back_with_a_recorded_loss() {
        let f = Fx::new();
        let id = inc(1);
        let path;
        {
            let (p, _) = f.open();
            p.open_capture(&id, Monitoring::Required).expect("open");
            p.append(&id, b"durable\n").expect("append");
            path = p.raw_path(&id.to_string(), 1);
            // A write that reached the file and whose state record never did.
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"never recorded\n").unwrap();
            file.sync_all().unwrap();
        }
        let (p, r) = f.open();
        assert!(r.truncated.contains(&id.to_string()));
        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
        // The reopened pipeline serves the loss as its own record, and never
        // reports coverage over the bytes it cut back.
        assert_eq!(p.frontier(&id).unwrap().offset, 8);
        assert!(p.gaps(&id).iter().any(|g| g.bytes_lost == 15));
        assert!(!p.coverage(&id).complete);
        let lost: Vec<&GapRecord> = r
            .gaps
            .iter()
            .filter(|(i, g)| i == &id.to_string() && g.bytes_lost == 15)
            .map(|(_, g)| g)
            .collect();
        assert_eq!(lost.len(), 1, "the cut back bytes are a recorded gap");
        assert_eq!(lost[0].kind, CaptureGap::Restart);
    }

    // ---- defeat runs --------------------------------------------------------

    #[test]
    fn defeat_run_feeding_the_monitor_redacted_output_loses_the_planted_incident() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        p.append(&id, format!("key={SECRET}\n").as_bytes())
            .expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let who = monitor(&p);
        let text = public_text(&p, &id);
        assert!(
            !text.contains(SECRET),
            "the public stream is clean: {text:?}"
        );

        // Undefeated: the monitor reads the raw spool and finds it.
        let batch = p
            .monitor_batch(&who, &p.acknowledged(&id).unwrap())
            .expect("a batch");
        assert_eq!(
            p.redactor().scan(&batch.bytes).matches.len(),
            1,
            "the raw stream still carries the credential"
        );

        // Defeated: the monitor is served the redacted public stream, which is
        // exactly what the ordinary `logs` API would give it. The incident is
        // gone.
        p.set_defeat(Defeat::MonitorReadsPublic);
        let batch = p
            .monitor_batch(&who, &p.acknowledged(&id).unwrap())
            .expect("a batch");
        assert!(
            String::from_utf8_lossy(&batch.bytes).contains("[redacted]"),
            "it really is the public output"
        );
        assert_eq!(
            p.redactor().scan(&batch.bytes).matches.len(),
            0,
            "the defeated pipeline loses the incident"
        );
        // And the receipt it would produce does not match the raw range, so
        // even the defeated monitor's acknowledgment is refused once the
        // mechanism is back.
        p.set_defeat(Defeat::None);
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: p.frontier(&id).unwrap(),
            policy_epoch: NonZeroU64::new(1).unwrap(),
        };
        let e = p
            .acknowledge_through(
                &who,
                &through,
                Receipt {
                    scan_digest: batch.scan_digest,
                    detector_version: "d1".to_owned(),
                    incidents: vec![],
                    gaps_acknowledged: vec![],
                    incidents_durable: true,
                },
            )
            .expect_err("the receipt is of redacted bytes");
        assert!(
            matches!(e, PipelineError::ScanNotOfRawBytes { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn defeat_run_with_one_offset_space_replays_the_wrong_bytes() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Declared).expect("open");
        // Raw and public differ in length here, which is the whole point:
        // redaction removes bytes, so the same offset is a different place.
        p.append(&id, format!("one\nkey={SECRET}\nthree\n").as_bytes())
            .expect("append");
        p.close_capture(&id).expect("close");
        p.publish(&id).expect("publish");
        let raw_frontier = p.frontier(&id).unwrap();
        let public_frontier = p.public_frontier(&id).unwrap().position;
        assert_ne!(
            raw_frontier.offset, public_frontier.offset,
            "redaction changed the length"
        );
        // A raw position just after the first line. In raw space the bytes
        // from here start with the credential; in public space they do not.
        let raw_pos = LogCursor {
            segment: raw_frontier.segment,
            offset: 4,
        };
        let who = monitor(&p);
        let raw_tail = String::from_utf8_lossy(
            &p.monitor_batch(
                &who,
                &RawMonitorCursor {
                    incarnation: id.clone(),
                    position: raw_pos,
                    policy_epoch: NonZeroU64::new(1).unwrap(),
                },
            )
            .expect("a batch")
            .bytes[..],
        )
        .into_owned();
        assert!(raw_tail.contains(SECRET), "the raw tail is what it is");
        let as_public = PublicLogCursor {
            incarnation: id.clone(),
            position: raw_pos,
            redaction_version: p.redaction_version().to_owned(),
        };
        // Undefeated: refused by name, so a client cannot replay from a
        // position that means nothing in this stream.
        assert_eq!(
            p.read_public(&as_public, 1 << 20).expect_err("refused"),
            PipelineError::UnknownPublicSegment {
                segment: raw_pos.segment
            }
        );
        // Defeated: one shared offset space. The read is accepted and lands at
        // that offset inside the public segment, so the replay returns bytes
        // from the wrong place.
        p.set_defeat(Defeat::SharedOffsetSpace);
        let wrong = p.read_public(&as_public, 1 << 20).expect("accepted");
        assert_eq!(wrong.at.offset, 4);
        assert_ne!(
            wrong.text, raw_tail,
            "the defeated replay reads another stream's bytes at the same offset"
        );
        assert!(
            wrong.text.contains("[redacted]"),
            "it is the public stream, read at a raw offset: {:?}",
            wrong.text
        );
    }

    #[test]
    fn defeat_run_publishing_before_the_acknowledgment_discloses_unscanned_output() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, "unscanned line\n".repeat(20).as_bytes())
            .expect("append");
        // Undefeated, nothing is published before the monitor has seen it.
        assert_eq!(p.publish(&id).expect("publish").public_bytes, 0);
        p.set_defeat(Defeat::PublishBeforeAck);
        let out = p.publish(&id).expect("publish");
        assert!(
            out.public_bytes > 0,
            "the defeated pipeline publishes output the monitor never saw"
        );
        assert_eq!(p.acknowledged(&id).unwrap().position.offset, 0);
    }

    #[test]
    fn defeat_run_acknowledging_before_the_incidents_are_durable_loses_the_incident() {
        let f = Fx::new();
        let (p, _) = f.open();
        let id = inc(1);
        p.open_capture(&id, Monitoring::Required).expect("open");
        p.append(&id, format!("key={SECRET}\n").as_bytes())
            .expect("append");
        p.close_capture(&id).expect("close");
        let who = monitor(&p);
        let from = p.acknowledged(&id).unwrap();
        let batch = p.monitor_batch(&who, &from).expect("a batch");
        assert_eq!(
            p.redactor().scan(&batch.bytes).matches.len(),
            1,
            "the credential is in the range the monitor was served"
        );
        // The monitor scanned it and died before its own store was durable, so
        // it reports no incident and says so.
        let receipt = || Receipt {
            scan_digest: batch.scan_digest.clone(),
            detector_version: "d1".to_owned(),
            incidents: vec![],
            gaps_acknowledged: vec![],
            incidents_durable: false,
        };
        let through = RawMonitorCursor {
            incarnation: id.clone(),
            position: batch.through,
            policy_epoch: batch.policy_epoch,
        };

        // Undefeated: refused, the cursor does not move, and the next scan of
        // the same range finds the incident again.
        let e = p
            .acknowledge_through(&who, &through, receipt())
            .expect_err("an acknowledgment follows durable incident storage");
        assert_eq!(e, PipelineError::IncidentsNotDurable);
        assert_eq!(p.acknowledged(&id).unwrap().position, from.position);
        let again = p.monitor_batch(&who, &from).expect("a batch");
        assert_eq!(p.redactor().scan(&again.bytes).matches.len(), 1);

        // Defeated: taken anyway. The durable cursor is now past the
        // credential, the source holds no incident for it, and no re-scan will
        // ever reach it: the only copy of that knowledge died with the monitor.
        p.set_defeat(Defeat::AckBeforeIncidentsDurable);
        let acked = p
            .acknowledge_through(&who, &through, receipt())
            .expect("the defeated pipeline takes it");
        assert_eq!(acked.new_incidents, 0);
        assert!(p.incidents(&id).is_empty(), "nothing was ever stored");
        p.set_defeat(Defeat::None);
        let after = p
            .monitor_batch(&who, &p.acknowledged(&id).unwrap())
            .expect("a batch");
        let unseen: Vec<u8> = after.bytes[after.overlap..].to_vec();
        assert!(
            unseen.is_empty(),
            "the cursor is past it, so nothing is served again"
        );
        assert_eq!(
            p.coverage(&id).incidents,
            0,
            "and the source reports a complete scan with no incident"
        );
        assert!(p.coverage(&id).complete, "{:?}", p.coverage(&id));
    }

    // ---- the budget an ended job gives back -----------------------------------

    /// The grant the tight fixtures charge capture to.
    const TIGHT: &str = "grant-tight";
    /// One spool bound under `settings()`: raw plus public.
    const SPOOL: u64 = 1024 + 4096;

    /// A ledger whose `TIGHT` grant holds exactly `spools` spool bounds, and a
    /// headroom that holds far more cleanup records than that, so the work
    /// budget is the one that runs out.
    fn tight(spools: u64) -> (Fx, Settings) {
        let tmp = tempfile::tempdir().expect("a temporary directory");
        let dir = tmp.path().to_path_buf();
        let mut headroom = small();
        headroom.log_bytes = 1 << 20;
        let config = DomainConfig {
            capacity: capacity(),
            control_plane: small(),
            headroom,
        };
        let l = Ledger::open(&dir.join("admission"), config).expect("open the ledger");
        let budget = config.work_budget().expect("a budget");
        l.add_grant(DOMAIN, NODE, budget).expect("the grant");
        let mut limits = budget;
        limits.log_bytes = spools * SPOOL;
        l.add_grant(NODE, TIGHT, limits).expect("the tight grant");
        let mut s = settings();
        s.node = TIGHT.to_owned();
        (
            Fx {
                _tmp: tmp,
                dir,
                clock: Manual::new(),
                ledger: Arc::new(l),
            },
            s,
        )
    }

    fn charge(f: &Fx, id: &IncarnationId) -> u64 {
        f.ledger
            .reservation(&work_holder(&id.to_string()))
            .map(|r| r.amount.log_bytes)
            .unwrap_or(0)
    }

    fn retained(p: &Pipeline, id: &IncarnationId) -> u64 {
        let g = p.lock();
        let st = &g.incarnations[&id.to_string()];
        st.retained_raw_bytes() + st.retained_public_bytes()
    }

    /// Bytes the capture's raw and public files hold on disk.
    fn on_disk(p: &Pipeline, id: &IncarnationId) -> u64 {
        let mut n = 0;
        for d in [p.raw_dir(&id.to_string()), p.public_dir(&id.to_string())] {
            for e in fs::read_dir(d).expect("the capture's dir") {
                n += e.expect("an entry").metadata().expect("its size").len();
            }
        }
        n
    }

    /// Open, write to and close `n` captures in turn. Returns each one's
    /// charge and retained bytes right after its close, or the first refusal.
    fn open_write_close(f: &Fx, p: &Pipeline, n: u64) -> Result<Vec<(u64, u64)>, PipelineError> {
        let mut out = Vec::new();
        for i in 1..=n {
            let id = inc(i);
            p.open_capture(&id, Monitoring::Declared)?;
            p.append(&id, format!("job {i} printed this line\n").as_bytes())?;
            p.close_capture(&id)?;
            out.push((charge(f, &id), retained(p, &id)));
        }
        Ok(out)
    }

    #[test]
    fn closed_captures_never_exhaust_the_log_budget() {
        let (f, s) = tight(4);
        let (p, _) = f.open_with(s);
        let seen = open_write_close(&f, &p, 20).expect("the 20th open_capture succeeds");
        assert_eq!(seen.len(), 20);
        for (i, (charged, held)) in seen.iter().enumerate() {
            assert!(*held > 0, "capture {} kept its line", i + 1);
            assert_eq!(
                charged,
                held,
                "capture {} is charged its retained bytes after close",
                i + 1
            );
        }
        // Nothing was released to make room: the shrink at close alone kept
        // the budget open, and every ended job's output is still readable.
        assert_eq!(p.captures().len(), 20);
        let total: u64 = seen.iter().map(|(_, h)| h).sum();
        assert_eq!(f.ledger.usage(TIGHT).unwrap().log_bytes, total);
        // An ended job's output stays readable after its charge shrank.
        while p.publish(&inc(1)).expect("publish").public_bytes > 0 {}
        assert!(public_text(&p, &inc(1)).contains("job 1 printed this line"));
        assert!(f.ledger.audit().is_empty(), "{:?}", f.ledger.audit());
    }

    #[test]
    fn defeat_run_a_closed_capture_that_keeps_its_bound_exhausts_the_log_budget() {
        let (f, s) = tight(4);
        let (p, _) = f.open_with(s);
        p.set_defeat(Defeat::ClosedCaptureKeepsItsBound);
        let e = open_write_close(&f, &p, 20)
            .expect_err("with the bound kept after close, the budget runs out");
        assert!(
            matches!(
                e,
                PipelineError::Budget(AdmissionError::Exhausted {
                    dim: crate::quota::admission::Dim::LogBytes,
                    ..
                })
            ),
            "{e:?}"
        );
        // Four ended jobs hold the whole budget, the staging failure exactly.
        assert_eq!(f.ledger.usage(TIGHT).unwrap().log_bytes, 4 * SPOOL);
    }

    #[test]
    fn a_restart_charges_closed_captures_by_their_retained_bytes() {
        let (f, s) = tight(8);
        let ids: Vec<IncarnationId> = (1..=4).map(inc).collect();
        {
            // The previous daemon kept every bound, as the pipeline did before
            // this fix, and died with the fourth capture still open.
            let (p, _) = f.open_with(s.clone());
            p.set_defeat(Defeat::ClosedCaptureKeepsItsBound);
            for (n, id) in ids.iter().enumerate() {
                p.open_capture(id, Monitoring::Declared).expect("open");
                let line = format!("{}\n", "x".repeat(100 * (n + 1)));
                p.append(id, line.as_bytes()).expect("append");
            }
            p.publish(&ids[0]).expect("publish");
            for id in &ids[..3] {
                p.close_capture(id).expect("close");
            }
            for id in &ids {
                assert_eq!(charge(&f, id), SPOOL, "the old charge is the whole bound");
            }
        }
        let (p, restored) = f.open_with(s);
        assert_eq!(restored.lost_capture, vec![ids[3].to_string()]);
        let mut sum = 0;
        for id in &ids {
            let held = retained(&p, id);
            assert_eq!(held, on_disk(&p, id), "the record matches the files");
            assert_eq!(charge(&f, id), held, "{id} is charged what it retains");
            sum += held;
        }
        assert!(retained(&p, &ids[0]) > 0 && sum < SPOOL);
        assert_eq!(f.ledger.usage(TIGHT).unwrap().log_bytes, sum);
        let cleanup = f.ledger.cleanup_usage();
        assert_eq!(cleanup.records, 4);
        assert_eq!(cleanup.log_bytes, 4 * CLEANUP_RECORD_BYTES);
        // The holders a restart reconciles against still name every capture.
        assert_eq!(p.holders().len(), 8);
    }

    #[test]
    fn retention_reclaims_the_oldest_ended_capture_for_a_new_one() {
        let (f, mut s) = tight(3);
        s.ended_retention_secs = 3600;
        let (p, _) = f.open_with(s);
        let full_line = format!("{}\n", "y".repeat(1023));

        // A live capture holds one whole bound and is never closed here.
        let live = inc(100);
        p.open_capture(&live, Monitoring::Declared)
            .expect("the live capture");
        p.append(&live, b"still running\n").expect("append");

        // Five ended jobs each keep a full 1024-byte raw spool. With the live
        // bound that leaves exactly one more bound of room, so the sixth fits.
        for i in 1..=6 {
            let id = inc(i);
            p.open_capture(&id, Monitoring::Declared).expect("fits");
            p.append(&id, full_line.as_bytes()).expect("append");
            p.close_capture(&id).expect("close");
            assert_eq!(charge(&f, &id), 1024);
            f.clock.advance(1_000);
        }
        assert_eq!(p.captures().len(), 7);
        let c1_raw = p.raw_dir(&inc(1).to_string());
        assert!(c1_raw.exists());

        // The seventh does not fit beside them: the oldest ended capture goes.
        let c7 = inc(7);
        p.open_capture(&c7, Monitoring::Declared)
            .expect("room is made by releasing the oldest ended capture");
        assert!(p.capture(&inc(1)).is_none(), "the oldest is released");
        assert!(!c1_raw.exists(), "its raw dir is deleted");
        assert!(
            !p.public_dir(&inc(1).to_string()).exists(),
            "and its public dir"
        );
        assert_eq!(charge(&f, &inc(1)), 0);
        for i in 2..=6 {
            assert!(p.capture(&inc(i)).is_some(), "capture {i} is kept");
        }
        // The live capture is never shrunk or reclaimed for room.
        assert!(p.capture(&live).is_some_and(|c| !c.closed));
        assert_eq!(charge(&f, &live), SPOOL);
        p.append(&c7, b"seventh\n").expect("append");
        p.close_capture(&c7).expect("close");

        // Age: captures 2 to 4 closed an hour ago or more, 5 to 7 did not.
        let closed_at = |i: u64| p.lock().incarnations[&inc(i).to_string()].closed_ms;
        let now = f.clock.now_ms();
        f.clock.advance(closed_at(4) + 3_600_000 - now);
        let released = p.retain().expect("a retention pass");
        assert_eq!(released, vec![inc(2), inc(3), inc(4)]);
        for i in 2..=4 {
            assert!(p.capture(&inc(i)).is_none(), "capture {i} aged out");
            assert!(!p.raw_dir(&inc(i).to_string()).exists());
        }
        for i in 5..=7 {
            assert!(
                p.capture(&inc(i)).is_some(),
                "capture {i} is younger and kept"
            );
        }
        // Still running, so retention leaves it alone however old it is.
        f.clock.advance(10 * 3_600_000);
        let released = p.retain().expect("a retention pass");
        assert_eq!(released, vec![inc(5), inc(6), inc(7)]);
        assert!(p.capture(&live).is_some_and(|c| !c.closed));
        assert_eq!(charge(&f, &live), SPOOL);
        assert!(f.ledger.audit().is_empty(), "{:?}", f.ledger.audit());
    }
}
