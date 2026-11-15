//! The leak monitor: the worker loop that reads a privileged raw log source,
//! scans it, stores what it found durably in core, and only then acknowledges
//! the bytes.
//!
//! Canonical documents: [ADR 0006](../../../docs/adr/0006-monitoring.md) and
//! [ADR 0010](../../../docs/adr/0010-denial-durability-and-fencing.md), and
//! chapter 7 ("Audit and log monitoring") and chapter 8 ("Log capture,
//! detection, and public redaction") of the runtime architecture.
//!
//! What runs here, and what does not. ADR 0006 puts the adapters in a separate
//! monitor process; this type is what that process runs. The `ccsd-monitor`
//! binary runs it over a [`MonitorCore`] that is core's socket
//! ([`crate::monitor_core::MonitorWire`], message types 92 to 97), and the
//! daemon starts and supervises that process
//! ([`crate::monitor_supervisor`]). The library and its tests run it over a
//! `Runtime` in the same process. Source registration is operator
//! configuration (`Config::monitors` and `Config::mandatory_sources`), not the
//! signed policy the ADR asks for.
//!
//! The order of one pass is the whole point, and nothing may reorder it:
//!
//! 1. `read_batch` serves the bytes from core's durable cursor, with the
//!    detector's declared overlap in front of them, so a credential cut by a
//!    chunk boundary or a rotation is still seen whole.
//! 2. Every recorded loss inside the range is journaled, so no cursor can pass
//!    unseen data.
//! 3. The batch is scanned. Findings become positions through the batch's own
//!    segment layout.
//! 4. The incidents are journaled with their signed audit records and fsynced.
//!    Each attributable one stops its lease in memory and then takes a durable
//!    revocation through the denial latch.
//! 5. The cursor is journaled, which core refuses unless step 4 already
//!    happened.
//! 6. Only now is the source acknowledged, with the digest of exactly the raw
//!    bytes it served.
//!
//! A worker that dies anywhere before step 5 re-reads the same bytes, finds
//! the same findings, and core deduplicates them, so the incident is re-scanned
//! instead of lost. A worker that dies between step 5 and step 6 finds the
//! source's own acknowledgment already earned on the next open, because the
//! cursor it opens from is core's.
//!
//! Health: every pass reports the source's health to core. A source over the
//! lag threshold, with an unacknowledged loss, or unreadable, is reported
//! unhealthy, and core then refuses to activate a new session or authorize a
//! credential that needs it. That pause lifts by itself on the next healthy
//! report. A freeze from an unattributed incident does not.

use std::process;

use ccsd_scanner::{Attribution, Detector, Finding};

use crate::log_source::{
    Acked, Batch, Cursor, LogSource, Position, Receipt, SourceFault, SourceHealth, MAX_BATCH_BYTES,
};
pub use crate::monitor_core::MonitorCore;
use crate::runtime::{CursorRecord, DenialAck, GapRecord, Incident, IncidentOutcome, Refusal};

pub use crate::log_source::Defeat;

/// The exit code a worker told to crash uses. It is not a normal exit, and no
/// destructor runs.
pub const CRASH_EXIT: i32 = 70;

/// A durable boundary a worker can be told to die at, so a test can prove what
/// survives it. Test-only: no shipped path sets one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// After the incidents are fsynced and before the cursor is journaled.
    /// This is the acceptance case: the incident must survive and the cursor
    /// must not have moved.
    AfterIncidentsBeforeCursor,
    /// After the cursor is journaled and before the source is acknowledged.
    AfterCursorBeforeSourceAck,
    /// After the source is acknowledged. Only a defeated worker can reach this
    /// with its incidents still unstored, which is what the defeat run shows.
    AfterSourceAck,
}

/// Why a pass failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorError {
    /// The source refused. The cursor did not move.
    Source(SourceFault),
    /// Core refused. Nothing was acknowledged.
    Core(Refusal),
    /// Core's socket refused or could not be reached. Nothing was
    /// acknowledged. The text is core's own refusal, or "transport".
    Wire(String),
}

impl std::fmt::Display for MonitorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MonitorError::Source(s) => write!(f, "source: {s}"),
            MonitorError::Core(r) => write!(f, "core: {r:?}"),
            MonitorError::Wire(r) => write!(f, "core socket: {r}"),
        }
    }
}

impl std::error::Error for MonitorError {}

impl From<SourceFault> for MonitorError {
    fn from(f: SourceFault) -> MonitorError {
        MonitorError::Source(f)
    }
}

impl From<Refusal> for MonitorError {
    fn from(r: Refusal) -> MonitorError {
        MonitorError::Core(r)
    }
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    pub source: String,
    pub generation: u64,
    pub from: Position,
    pub through: Position,
    /// Bytes of the acknowledgeable range.
    pub bytes: u64,
    pub findings: usize,
    pub stored: usize,
    pub duplicates: usize,
    /// Leases stopped and latched by this pass.
    pub denied: Vec<([u8; 16], DenialAck)>,
    pub frozen: Vec<String>,
    /// Losses journaled by this pass.
    pub gaps: Vec<GapRecord>,
    /// The position the source acknowledged, or `None` when nothing was.
    pub acknowledged: Option<Acked>,
    /// Coverage this pass did not have, in the detector's words.
    pub incomplete: Vec<String>,
    pub held_bytes: u64,
    pub end_of_stream: bool,
    pub health: SourceHealth,
}

/// The monitor worker over one source.
pub struct Monitor<'a, S: LogSource> {
    runtime: &'a dyn MonitorCore,
    detector: Detector,
    source: S,
    uid: u32,
    cursor: Option<Cursor>,
    crash_at: Option<CrashPoint>,
    defeat: Defeat,
}

impl<'a, S: LogSource> Monitor<'a, S> {
    pub fn new(
        runtime: &'a dyn MonitorCore,
        detector: Detector,
        source: S,
        monitor_uid: u32,
    ) -> Self {
        Monitor {
            runtime,
            detector,
            source,
            uid: monitor_uid,
            cursor: None,
            crash_at: None,
            defeat: Defeat::None,
        }
    }

    /// Test-only: die at a named durable boundary with `_exit`, nothing
    /// flushed and no destructor run. No shipped path calls this.
    pub fn set_crash_at(&mut self, at: Option<CrashPoint>) {
        self.crash_at = at;
    }

    /// Test-only: switch off one safeguard to show what it prevents. No
    /// shipped path calls this.
    pub fn set_defeat(&mut self, d: Defeat) {
        self.defeat = d;
        self.source.set_defeat(d);
    }

    /// Where this worker stands, as it was opened.
    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    pub fn detector_mut(&mut self) -> &mut Detector {
        &mut self.detector
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Opens the source at core's durable cursor. A worker owns no cursor of
    /// its own, so this is the only resume point there is.
    pub fn open(&mut self) -> Result<Cursor, MonitorError> {
        let stored = self
            .runtime
            .monitor_cursor(self.uid, self.source.source_id())?;
        let from = stored.map(|c| Cursor {
            source: c.source,
            generation: c.generation,
            at: c.at,
        });
        let at = self.source.open(from.as_ref())?;
        self.cursor = Some(at.clone());
        Ok(at)
    }

    /// One pass of the loop. See the module documentation for the order, which
    /// is what the acceptance case depends on.
    pub fn poll(&mut self, now: u64) -> Result<Pass, MonitorError> {
        let batch = self.source.read_batch(MAX_BATCH_BYTES)?;
        let gaps = self.record_gaps(&batch)?;
        let scan = self.detector.scan(&batch.bytes);
        let incidents = incidents_of(&batch, &scan.findings);
        let mut outcome = IncidentOutcome::default();
        let defeated = self.defeat == Defeat::AckBeforeDurableIncidents;
        if !defeated {
            outcome = self.runtime.record_incidents(self.uid, &incidents)?;
            if self.crash_at == Some(CrashPoint::AfterIncidentsBeforeCursor) {
                // Nothing flushed, no destructor: exactly a power cut between
                // the incident record and the cursor record.
                process::exit(CRASH_EXIT);
            }
        }
        // read_batch keeps overlap plus range inside the scanner's cut, so `through` is fully scanned.
        let cursor = CursorRecord {
            source: batch.source.clone(),
            generation: batch.generation,
            at: batch.through,
            incidents: incidents.len() as u64,
        };
        // A loss at the frontier is owed by the first range that passes it,
        // never by an empty range that could not advance the cursor anyway.
        let moved = batch.through > batch.from;
        if moved {
            // The defeat run claims an empty incident set, which is what
            // "acknowledge before durable incident storage" looks like from
            // core's side: the worker says it stored what it has not stored.
            let claimed: &[Incident] = if defeated { &[] } else { &incidents };
            self.runtime
                .acknowledge_cursor(self.uid, &cursor, claimed)?;
        }
        if self.crash_at == Some(CrashPoint::AfterCursorBeforeSourceAck) {
            process::exit(CRASH_EXIT);
        }
        let acknowledged = if moved {
            let receipt = Receipt {
                through: batch.through,
                generation: batch.generation,
                scan_digest: batch.scan_digest,
                detector_version: ccsd_scanner::DETECTOR_VERSION,
                incidents: incidents.len(),
                incidents_durable: !defeated,
                gaps_acknowledged: batch.gaps.iter().map(|g| g.seq).collect(),
            };
            let acked = self.source.ack(&receipt)?;
            self.source.note_progress(now);
            Some(acked)
        } else {
            None
        };
        if self.crash_at == Some(CrashPoint::AfterSourceAck) {
            process::exit(CRASH_EXIT);
        }
        if defeated {
            outcome = self.runtime.record_incidents(self.uid, &incidents)?;
        }
        let health = self.source.health(now);
        self.report(&health)?;
        Ok(Pass {
            source: batch.source,
            generation: batch.generation,
            from: batch.from,
            through: batch.through,
            bytes: batch.bytes.len().saturating_sub(batch.overlap) as u64,
            findings: scan.findings.len(),
            stored: outcome.stored,
            duplicates: outcome.duplicates,
            denied: outcome.denials,
            frozen: outcome.frozen,
            gaps,
            acknowledged,
            incomplete: scan.incomplete.iter().map(|i| i.to_string()).collect(),
            held_bytes: batch.held_bytes,
            end_of_stream: batch.end_of_stream,
            health,
        })
    }

    /// Journals every loss inside the batch's range, before any cursor can
    /// pass it.
    fn record_gaps(&mut self, batch: &Batch) -> Result<Vec<GapRecord>, MonitorError> {
        let mut out = Vec::new();
        for g in &batch.gaps {
            let rec = GapRecord {
                source: batch.source.clone(),
                generation: g.generation,
                at: g.at,
                bytes_lost: g.bytes_lost,
                kind: g.kind,
            };
            self.runtime.record_gap(self.uid, &rec)?;
            out.push(rec);
        }
        Ok(out)
    }

    /// Reports health to core, which is what gates activation and ongoing
    /// credential authorization.
    pub fn report(&self, health: &SourceHealth) -> Result<(), MonitorError> {
        self.runtime
            .report_source_health(self.uid, self.source.source_id(), health.is_healthy())
    }

    /// Reads the source's health and reports it without reading any bytes.
    pub fn report_health(&mut self, now: u64) -> Result<SourceHealth, MonitorError> {
        let h = self.source.health(now);
        self.report(&h)?;
        Ok(h)
    }

    pub fn close(&mut self) {
        self.source.close();
        self.cursor = None;
    }
}

/// Turns findings into incidents at their real positions in the stream. A
/// finding that starts in the overlap maps to the position it really has,
/// before the batch's `from`, and core deduplicates it against the incident
/// the earlier pass already stored.
fn incidents_of(batch: &Batch, findings: &[Finding]) -> Vec<Incident> {
    let overlap = batch.overlap as u64;
    let mut out: Vec<Incident> = findings
        .iter()
        // A hit that both starts and ends inside the overlap was already
        // stored by the pass that acknowledged those bytes. A hit that
        // straddles the boundary reaches into this range and is kept.
        .filter(|f| f.at + f.len.max(1) > overlap)
        .map(|f| {
            let at = batch.position_of(f.at as usize);
            Incident {
                source: batch.source.clone(),
                generation: batch.generation,
                at,
                length: f.len,
                fingerprint: f.fingerprint,
                lease: match f.attribution {
                    Attribution::KnownLease(l) => Some(l),
                    Attribution::Unattributed(_) => None,
                },
                detector_version: ccsd_scanner::DETECTOR_VERSION,
            }
        })
        .collect();
    out.sort_by_key(|a| (a.at, a.length));
    out.dedup_by(|a, b| a.key() == b.key());
    out
}
