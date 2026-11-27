//! The durable half of leak monitoring on the runtime (ADR 0006, ADR 0010).
//!
//! The monitor worker of [`crate::monitor`] reads a privileged raw log source,
//! scans it and brings what it found here. This file is what core promises
//! about it:
//!
//! * An incident is durable before anything acknowledges the bytes it was
//!   found in. [`Runtime::record_incidents`] returns only after the journal
//!   record and its signed audit record are fsynced, and
//!   [`Runtime::acknowledge_cursor`] refuses a cursor that would pass an
//!   incident, or a recorded loss, that is not durable yet. A worker that dies
//!   between the two re-reads the same bytes, and the incident is deduplicated
//!   by source generation, offset and detector version, so replay repeats no
//!   action.
//! * An attributable incident — a hit on a known lease's fingerprint — stops
//!   that lease in memory at once and then takes a `durable_revocation`
//!   through the denial latch, so a denial issued while the journal is
//!   unavailable still survives a restart (AR-05). Provider revocation is
//!   queued separately and its status is reported separately; a local denial
//!   is never reported as provider revocation.
//! * A pattern or entropy hit with no attribution stores an incident and
//!   freezes its source. It revokes nothing: ADR 0006 refuses to "revoke
//!   arbitrary credentials based on guesswork". A freeze never lifts by
//!   itself, which is what makes it a different state from the resumable
//!   `source_paused` health pause.
//! * No record here holds matched material. The fingerprint is a keyed digest,
//!   and a reader that is not a monitor or a responder does not even see that:
//!   ADR 0006 restricts fingerprint material to the monitor.
//!
//! Not implemented here, and not claimed: a wire message for any of this
//! (the proposed shapes are in `ccsd-protocol::log_monitor`), signed
//! source registration, lifting the freeze of a stored incident (ADR 0004
//! unfreeze; only the block of a refused report is cleared), journal
//! compaction for the incident store, and any notifier that would turn a
//! rotation work item into an external ticket.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use super::*;
use crate::journal::{INCIDENT_ATTRIBUTED, INCIDENT_UNATTRIBUTED};
use crate::latch::source_scope;
use crate::log_source::{GapKind, Position};

/// Most incidents the store holds. The journal does not compact, so the
/// incident store is bounded like every other replayed table.
pub const MAX_INCIDENTS: usize = 4096;

/// Why a monitor call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorFault {
    /// No source with that id is registered as mandatory or optional.
    UnknownSource,
    /// The cursor would pass an incident or a loss that is not durable yet.
    NotDurable,
    /// The cursor is behind, or at, the durable one for that source.
    CursorRegressed,
    /// The cursor belongs to another capture generation than the durable one,
    /// and names an earlier position in it.
    StaleGeneration,
    /// The incident store is full. Nothing is dropped to make room.
    TooManyIncidents,
    /// A gap record over the wire names a loss kind this build does not know.
    /// Nothing is recorded. Code 62.
    UnknownGapKind,
}

fn mf(f: MonitorFault) -> Refusal {
    Refusal::Monitor(f)
}

/// What the monitor asks core to store about one hit. It carries the keyed
/// fingerprint and the position, never the bytes that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incident {
    pub source: String,
    pub generation: u64,
    pub at: Position,
    pub length: u64,
    pub fingerprint: [u8; 32],
    /// The lease the fingerprint named, or `None` for a pattern or entropy
    /// guess. `None` freezes the source and revokes nothing.
    pub lease: Option<[u8; 16]>,
    pub detector_version: u32,
}

impl Incident {
    pub(crate) fn key(&self) -> IncidentKey {
        (
            self.source.clone(),
            self.generation,
            self.at.segment,
            self.at.offset,
            self.detector_version,
        )
    }
}

/// Source, generation, segment, offset, detector version: the identity ADR
/// 0006 deduplicates an incident by.
pub(crate) type IncidentKey = (String, u64, u64, u64, u32);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredIncident {
    pub(crate) length: u64,
    pub(crate) fingerprint: [u8; 32],
    pub(crate) lease: Option<[u8; 16]>,
    pub(crate) time: u64,
}

/// What one call to [`Runtime::record_incidents`] stored and did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IncidentOutcome {
    pub stored: usize,
    pub duplicates: usize,
    /// The leases stopped and latched, with the acknowledgment each got. A
    /// `NotDurable` acknowledgment means the latch could not be written and
    /// the runtime is now `Stopped`.
    pub denials: Vec<([u8; 16], DenialAck)>,
    /// Sources an unattributed hit froze. A freeze never lifts by itself.
    pub frozen: Vec<String>,
}

/// The monitor's authoritative position in one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorRecord {
    pub source: String,
    pub generation: u64,
    pub at: Position,
    /// Incidents durably stored for the range this cursor closes.
    pub incidents: u64,
}

/// A recorded loss in a raw source. The cursor may not pass a loss this record
/// does not cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapRecord {
    pub source: String,
    pub generation: u64,
    pub at: Position,
    pub bytes_lost: u64,
    pub kind: GapKind,
}

/// What one clear lifted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClearedBlocks {
    /// Leases no longer blocked. Their sessions stay closed.
    pub leases: Vec<[u8; 16]>,
    /// Sources whose block is gone.
    pub sources: Vec<String>,
}

/// One row of the incident report. Local denial and provider revocation are
/// separate fields and are never merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentView {
    pub source: String,
    pub generation: u64,
    pub at: Position,
    pub length: u64,
    pub detector_version: u32,
    /// `None` for every reader that is not a configured monitor or a listed
    /// responder: ADR 0006 restricts fingerprint material to the monitor.
    pub fingerprint: Option<[u8; 32]>,
    pub lease: Option<[u8; 16]>,
    /// The lease is denied locally. This says nothing about the provider.
    pub local_denied: bool,
    /// Provider revocation state, on its own.
    pub provider: ProviderStatus,
    /// The latest a credential of the lease may still be honored by its
    /// provider. For an identity that cannot revoke one credential this is
    /// the whole exposure: `provider` is `Unsupported` until then.
    pub provider_expires_at: Option<u64>,
    pub time: u64,
}

/// A lease an attributable incident put on the rotation queue. Local durable
/// state; no external ticket is assumed to exist (ADR 0006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationItem {
    pub lease: [u8; 16],
    pub sources: BTreeSet<String>,
    pub incidents: usize,
    pub first_seen: u64,
    pub local_denied: bool,
    pub provider: ProviderStatus,
    /// See [`IncidentView::provider_expires_at`].
    pub provider_expires_at: Option<u64>,
    /// The newest manual rotation job that answers this lease (ADR 0007), if
    /// a human started one.
    pub job: Option<[u8; 16]>,
}

impl Replay {
    pub(super) fn apply_monitor(&mut self, event: &Event) -> Result<(), JournalError> {
        match event {
            Event::LeakIncident {
                time,
                source,
                generation,
                segment,
                offset,
                length,
                fingerprint,
                lease,
                detector_version,
                kind,
            } => {
                if self.incidents.len() >= MAX_INCIDENTS {
                    return Err(corrupt("too many incidents"));
                }
                let attributed = match *kind {
                    INCIDENT_ATTRIBUTED if *lease != [0; 16] => true,
                    INCIDENT_UNATTRIBUTED if *lease == [0; 16] => false,
                    _ => return Err(corrupt("incident kind disagrees with its lease")),
                };
                if !attributed {
                    self.frozen_sources.insert(source.clone());
                }
                self.incidents.insert(
                    (
                        source.clone(),
                        *generation,
                        *segment,
                        *offset,
                        *detector_version,
                    ),
                    StoredIncident {
                        length: *length,
                        fingerprint: *fingerprint,
                        lease: attributed.then_some(*lease),
                        time: *time,
                    },
                );
            }
            Event::MonitorGap {
                source,
                generation,
                segment,
                offset,
                bytes_lost,
                kind,
                ..
            } => {
                let kind = GapKind::from_code(*kind).ok_or(corrupt("bad gap kind"))?;
                self.gaps.push(GapRecord {
                    source: source.clone(),
                    generation: *generation,
                    at: Position {
                        segment: *segment,
                        offset: *offset,
                    },
                    bytes_lost: *bytes_lost,
                    kind,
                });
            }
            Event::MonitorCursor {
                source,
                generation,
                segment,
                offset,
                incidents,
                ..
            } => {
                let at = Position {
                    segment: *segment,
                    offset: *offset,
                };
                if let Some(prev) = self.cursors.get(source) {
                    if (*generation, at) <= (prev.generation, prev.at) {
                        return Err(corrupt("monitor cursor did not advance"));
                    }
                }
                self.cursors.insert(
                    source.clone(),
                    CursorRecord {
                        source: source.clone(),
                        generation: *generation,
                        at,
                        incidents: *incidents,
                    },
                );
            }
            _ => {}
        }
        Ok(())
    }
}

impl Inner {
    /// A source id operator configuration or policy registered. ADR 0006 says
    /// signed policy registers sources; this subset also accepts the operator's
    /// `Config::mandatory_sources`, as the proxy health gate already does.
    fn source_registered(&self, source: &str) -> bool {
        self.cfg.mandatory_sources.contains(source)
            || self
                .policy
                .as_ref()
                .is_some_and(|p| p.sources.contains_key(source))
    }

    fn mandatory_sources(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.cfg.mandatory_sources.clone();
        if let Some(p) = &self.policy {
            for (s, m) in &p.sources {
                if *m == crate::policy::SourceMode::Mandatory {
                    out.insert(s.clone());
                }
            }
        }
        out
    }

    /// The source gate every activation and every credential authorization
    /// passes. A freeze is reported before a pause, because a pause lifts by
    /// itself and a freeze never does, so answering `SourcePaused` for a frozen
    /// source would be a false promise.
    ///
    /// The block of a refused `TooManyIncidents` report refuses here whether its
    /// source is mandatory, optional or no longer named (ADR 0010). The freeze
    /// of a stored incident gates a mandatory source alone (ADR 0006).
    pub(super) fn source_gate(&self, now: u64) -> Result<(), Refusal> {
        if self.source_blocked()
            || self
                .mandatory_sources()
                .iter()
                .any(|s| self.source_frozen(s))
        {
            return Err(Refusal::SourceFrozen);
        }
        if !self.sources_ok(now) {
            return Err(Refusal::SourcePaused);
        }
        Ok(())
    }

    /// Whether any source holds a denial. Only a block ever denies one.
    fn source_blocked(&self) -> bool {
        #[cfg(test)]
        if self.cfg.defeat_optional_source_block {
            return false;
        }
        self.denied.iter().any(|s| matches!(s, Scope::Source(_)))
    }

    /// Latches what a report refused as `TooManyIncidents` names. A lease with
    /// a stored incident is denied for good, as every leak is. A lease the
    /// store has no incident of, and the source of an unattributed hit, take
    /// a block an administrator may clear. An unattributed hit revokes nothing
    /// (ADR 0006): its block freezes its source.
    fn block_refused_report(&mut self, monitor_uid: u32, report: &[Incident]) {
        let stored: BTreeSet<[u8; 16]> = self.incidents.values().filter_map(|v| v.lease).collect();
        let leases: BTreeSet<[u8; 16]> = report.iter().filter_map(|i| i.lease).collect();
        let sources: BTreeSet<&str> = report
            .iter()
            .filter(|i| i.lease.is_none() && !self.incidents.contains_key(&i.key()))
            .map(|i| i.source.as_str())
            .collect();
        for lease in leases {
            let block = !stored.contains(&lease);
            self.deny_scope_as(monitor_uid, Scope::Lease(lease), block);
        }
        for source in sources {
            self.deny_scope_as(monitor_uid, source_scope(source), true);
        }
    }

    /// The saved blocks an administrator may clear now, by latch sequence.
    pub(super) fn clearable_blocks(&self) -> Result<Vec<(u64, Scope)>, Refusal> {
        let contents = self
            .latch
            .as_ref()
            .and_then(|l| l.read().ok())
            .ok_or(Refusal::Unavailable)?;
        let blocks: Vec<(u64, Scope)> = contents
            .records
            .iter()
            .filter(|r| r.block && !self.cleared_blocks.contains(&r.seq))
            .map(|r| (r.seq, r.scope))
            .collect();
        if blocks.is_empty() {
            return Err(Refusal::NoIncidentBlock);
        }
        Ok(blocks)
    }

    /// Journals the clear of `blocks` with its audit record, marks the latch,
    /// then lifts what no other record holds. A latch that cannot be marked
    /// stops the runtime with nothing lifted: the journal holds the clear, and
    /// the next start marks the latch and lifts the blocks.
    pub(super) fn lift_blocks(
        &mut self,
        uid: u32,
        blocks: Vec<(u64, Scope)>,
        now: u64,
        outcome: u16,
    ) -> Result<ClearedBlocks, Refusal> {
        let mut h = Sha256::new();
        h.update(b"ccsd-incident-block-clear-v1\0");
        for (seq, scope) in &blocks {
            h.update(seq.to_le_bytes());
            h.update([scope.kind()]);
            h.update(scope.id_bytes());
        }
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::IncidentBlockClear,
            [0; 16],
            epoch,
            outcome,
        )
        .with_detail(h.finalize().into());
        self.commit(
            Event::IncidentBlocksCleared {
                time: now,
                uid,
                blocks: blocks.clone(),
            },
            Some(meta),
        )?;
        self.cleared_blocks
            .extend(blocks.iter().map(|(seq, _)| *seq));
        let Some(records) = self.latch.as_ref().and_then(|l| {
            l.mark_cleared(&self.cleared_blocks).ok()?;
            Some(l.read().ok()?.records)
        }) else {
            self.state = State::Stopped;
            return Err(Refusal::Unavailable);
        };
        // A scope another record or a stop still holds stays denied.
        let held: BTreeSet<Scope> = records
            .iter()
            .filter(|r| !(r.block && self.cleared_blocks.contains(&r.seq)))
            .map(|r| r.scope)
            .collect();
        let names = self.registered_sources();
        let mut out = ClearedBlocks::default();
        for (_, scope) in blocks {
            if !held.contains(&scope) && !self.stopped.contains(&scope) {
                self.denied.remove(&scope);
            }
            match scope {
                Scope::Source(_) => {
                    // A source configuration no longer names is shown by digest.
                    let name = names
                        .iter()
                        .find(|s| source_scope(s) == scope)
                        .cloned()
                        .unwrap_or_else(|| {
                            let id = scope.id_bytes();
                            id.iter().map(|b| format!("{b:02x}")).collect()
                        });
                    out.sources.push(name);
                }
                _ => out.leases.push(scope.id_bytes()),
            }
        }
        Ok(out)
    }

    /// Every source id configuration or policy registered.
    pub(super) fn registered_sources(&self) -> BTreeSet<String> {
        let mut out = self.cfg.mandatory_sources.clone();
        if let Some(p) = &self.policy {
            out.extend(p.sources.keys().cloned());
        }
        out
    }

    /// An unattributed incident froze the source, or the block of a refused
    /// report holds it.
    fn source_frozen(&self, source: &str) -> bool {
        self.frozen_sources.contains(source) || self.is_denied(&source_scope(source))
    }

    fn monitor_only(&self, uid: u32) -> Result<(), Refusal> {
        if self.cfg.monitors.contains(&uid) {
            Ok(())
        } else {
            Err(Refusal::Unauthorized)
        }
    }

    /// A monitor or a listed responder. Only these see fingerprint material.
    pub(super) fn may_see_fingerprints(&self, uid: u32) -> bool {
        self.cfg.monitors.contains(&uid) || self.cfg.responders.contains(&uid)
    }
}

impl Runtime {
    /// Stores `incidents` durably and answers every attributable one with a
    /// denial. Returns only after the journal records are fsynced.
    ///
    /// Authority: a configured monitor UID. A monitor can deny exactly the
    /// lease its own attributable incident names and nothing else; the general
    /// denial entry point stays responder-only.
    ///
    /// Order, which the acceptance case depends on: each incident is journaled
    /// with its signed audit record first; only then is the lease stopped and
    /// latched. The caller must not acknowledge the bytes to its source before
    /// this returns `Ok`, and [`Runtime::acknowledge_cursor`] enforces that
    /// from this side as well.
    pub fn record_incidents(
        &self,
        monitor_uid: u32,
        incidents: &[Incident],
    ) -> Result<IncidentOutcome, Refusal> {
        // A leak denies its lease even under a journal fault: the commit
        // below then refuses by name, with the stop in force.
        let mut g = self.guard_for_denial()?;
        g.monitor_only(monitor_uid)
            .map_err(|r| g.denial_refusal(r))?;
        for i in incidents {
            if !g.source_registered(&i.source) || i.source.len() > crate::journal::MAX_SOURCE_ID {
                return Err(g.denial_refusal(mf(MonitorFault::UnknownSource)));
            }
        }
        let mut out = IncidentOutcome::default();
        let mut attributed: Vec<[u8; 16]> = Vec::new();
        // Every attributed lease stops before anything is written.
        let named: BTreeSet<[u8; 16]> = incidents.iter().filter_map(|i| i.lease).collect();
        g.denied.extend(named.iter().map(|l| Scope::Lease(*l)));
        for i in incidents {
            let key = i.key();
            if g.incidents.contains_key(&key) {
                out.duplicates += 1;
                // A replayed scan must repeat the denial too: the lease stays
                // denied, and asking again is cheap and idempotent.
                if let Some(l) = i.lease {
                    if !attributed.contains(&l) {
                        attributed.push(l);
                    }
                }
                continue;
            }
            if g.incidents.len() >= MAX_INCIDENTS {
                // The stop of a refused report is latched, so a restart keeps
                // it (ADR 0010). An unwritable latch stops the runtime.
                g.block_refused_report(monitor_uid, incidents);
                return Err(g.denial_refusal(mf(MonitorFault::TooManyIncidents)));
            }
            if let Some(l) = i.lease {
                if !attributed.contains(&l) {
                    attributed.push(l);
                }
            }
            let now = (g.cfg.clock)().max(g.high_water);
            let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let meta = Meta::new(
                monitor_uid,
                AuditAction::LeakIncident,
                i.lease.unwrap_or([0; 16]),
                epoch,
                OUTCOME_ALLOWED,
            )
            .with_detail(i.fingerprint);
            let wrote = g.commit(
                Event::LeakIncident {
                    time: now,
                    source: i.source.clone(),
                    generation: i.generation,
                    segment: i.at.segment,
                    offset: i.at.offset,
                    length: i.length,
                    fingerprint: i.fingerprint,
                    lease: i.lease.unwrap_or([0; 16]),
                    detector_version: i.detector_version,
                    kind: if i.lease.is_some() {
                        INCIDENT_ATTRIBUTED
                    } else {
                        INCIDENT_UNATTRIBUTED
                    },
                },
                Some(meta),
            );
            if let Err(r) = wrote {
                // The latch takes every denial the journal cannot (ADR 0010).
                for lease in &named {
                    g.deny_scope(monitor_uid, Scope::Lease(*lease));
                }
                return Err(r);
            }
            g.incidents.insert(
                key,
                StoredIncident {
                    length: i.length,
                    fingerprint: i.fingerprint,
                    lease: i.lease,
                    time: now,
                },
            );
            out.stored += 1;
            if i.lease.is_none() && g.frozen_sources.insert(i.source.clone()) {
                out.frozen.push(i.source.clone());
            }
        }
        // The durable revocation follows the durable incident.
        for lease in attributed {
            let ack = g.deny_scope(monitor_uid, Scope::Lease(lease));
            out.denials.push((lease, ack));
        }
        // A close written for a denial may be what failed.
        g.unfaulted()?;
        Ok(out)
    }

    /// Records a loss in a raw source. Nothing may advance past unseen data
    /// before this record is durable.
    /// Refuses a UID that is not a configured monitor, storing nothing. The
    /// wire layer asks it before it names a malformed request, so a caller
    /// that is no monitor learns only `Unauthorized`.
    pub fn require_monitor(&self, monitor_uid: u32) -> Result<(), Refusal> {
        self.guard()?.monitor_only(monitor_uid)
    }

    pub fn record_gap(&self, monitor_uid: u32, gap: &GapRecord) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.monitor_only(monitor_uid)?;
        if !g.source_registered(&gap.source) || gap.source.len() > crate::journal::MAX_SOURCE_ID {
            return Err(mf(MonitorFault::UnknownSource));
        }
        if g.gaps.iter().any(|r| r == gap) {
            return Ok(());
        }
        let now = (g.cfg.clock)().max(g.high_water);
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            monitor_uid,
            AuditAction::MonitorGap,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(
            Event::MonitorGap {
                time: now,
                source: gap.source.clone(),
                generation: gap.generation,
                segment: gap.at.segment,
                offset: gap.at.offset,
                bytes_lost: gap.bytes_lost,
                kind: gap.kind.code(),
            },
            Some(meta),
        )?;
        g.gaps.push(gap.clone());
        Ok(())
    }

    /// Advances the durable cursor of one source. Refused when an incident or
    /// a recorded loss inside the range it closes is not durable, when it does
    /// not advance, or when it belongs to an earlier generation.
    pub fn acknowledge_cursor(
        &self,
        monitor_uid: u32,
        cursor: &CursorRecord,
        incidents: &[Incident],
    ) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.monitor_only(monitor_uid)?;
        if !g.source_registered(&cursor.source)
            || cursor.source.len() > crate::journal::MAX_SOURCE_ID
        {
            return Err(mf(MonitorFault::UnknownSource));
        }
        if let Some(prev) = g.cursors.get(&cursor.source) {
            if cursor.generation < prev.generation {
                return Err(mf(MonitorFault::StaleGeneration));
            }
            if (cursor.generation, cursor.at) <= (prev.generation, prev.at) {
                return Err(mf(MonitorFault::CursorRegressed));
            }
        }
        // Every incident of the range must already be in the durable store.
        // This is the check the defeat run removes.
        if incidents
            .iter()
            .any(|i| !g.incidents.contains_key(&i.key()))
        {
            return Err(mf(MonitorFault::NotDurable));
        }
        let now = (g.cfg.clock)().max(g.high_water);
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            monitor_uid,
            AuditAction::MonitorAck,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(
            Event::MonitorCursor {
                time: now,
                source: cursor.source.clone(),
                generation: cursor.generation,
                segment: cursor.at.segment,
                offset: cursor.at.offset,
                incidents: cursor.incidents,
            },
            Some(meta),
        )?;
        g.cursors.insert(cursor.source.clone(), cursor.clone());
        Ok(())
    }

    /// The authoritative cursor a restarting worker resumes from. A worker owns
    /// no durable cursor of its own (ADR 0006).
    pub fn monitor_cursor(
        &self,
        monitor_uid: u32,
        source: &str,
    ) -> Result<Option<CursorRecord>, Refusal> {
        let g = self.guard()?;
        g.monitor_only(monitor_uid)?;
        if !g.source_registered(source) {
            return Err(mf(MonitorFault::UnknownSource));
        }
        Ok(g.cursors.get(source).cloned())
    }

    /// Losses recorded for one source, in journal order. A gap record holds a
    /// position and a byte count, so every local reader may read it.
    pub fn monitor_gaps(&self, uid: u32, source: &str) -> Result<Vec<GapRecord>, Refusal> {
        let g = self.guard()?;
        let _ = uid;
        Ok(g.gaps
            .iter()
            .filter(|r| r.source == source)
            .cloned()
            .collect())
    }

    /// The incident report. Any local reader may ask; only a monitor or a
    /// listed responder is given the fingerprint.
    pub fn incident_report(&self, uid: u32) -> Result<Vec<IncidentView>, Refusal> {
        let g = self.guard()?;
        let now = g.revoke_now();
        let show = g.may_see_fingerprints(uid);
        let mut out: Vec<IncidentView> = g
            .incidents
            .iter()
            .map(|((source, generation, segment, offset, detector), v)| {
                let denied = v.lease.is_some_and(|l| {
                    g.is_denied(&Scope::Lease(l)) || g.is_denied(&Scope::Session(l))
                });
                IncidentView {
                    source: source.clone(),
                    generation: *generation,
                    at: Position {
                        segment: *segment,
                        offset: *offset,
                    },
                    length: v.length,
                    detector_version: *detector,
                    fingerprint: show.then_some(v.fingerprint),
                    lease: v.lease,
                    local_denied: denied,
                    provider: v
                        .lease
                        .map_or(ProviderStatus::Unsupported, |l| g.provider_status(&l, now)),
                    provider_expires_at: v.lease.and_then(|l| g.session_provider_expiry(&l)),
                    time: v.time,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.source, a.generation, a.at, a.length).cmp(&(
                &b.source,
                b.generation,
                b.at,
                b.length,
            ))
        });
        Ok(out)
    }

    /// Leases an attributable incident put on the rotation queue. Local
    /// durable state: no external ticket is created or assumed.
    pub fn rotation_work(&self, uid: u32) -> Result<Vec<RotationItem>, Refusal> {
        let g = self.guard()?;
        if !g.may_see_fingerprints(uid) && !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let now = g.revoke_now();
        let mut by_lease: BTreeMap<[u8; 16], RotationItem> = BTreeMap::new();
        for ((source, ..), v) in &g.incidents {
            let Some(lease) = v.lease else { continue };
            let item = by_lease.entry(lease).or_insert_with(|| RotationItem {
                lease,
                sources: BTreeSet::new(),
                incidents: 0,
                first_seen: v.time,
                local_denied: g.is_denied(&Scope::Lease(lease))
                    || g.is_denied(&Scope::Session(lease)),
                provider: g.provider_status(&lease, now),
                provider_expires_at: g.session_provider_expiry(&lease),
                job: Runtime::job_for_lease(&g, &lease),
            });
            item.sources.insert(source.clone());
            item.incidents += 1;
            item.first_seen = item.first_seen.min(v.time);
        }
        Ok(by_lease.into_values().collect())
    }

    /// Sources an unattributed incident froze, and sources the block of a
    /// refused report holds. Automatic unfreeze is prohibited (ADR 0006). Only
    /// a block is ever lifted, by [`Runtime::clear_incident_blocks`]: the
    /// freeze of a stored incident has no procedure.
    pub fn frozen_sources(&self) -> Result<BTreeSet<String>, Refusal> {
        let g = self.guard()?;
        let mut out = g.frozen_sources.clone();
        out.extend(
            g.registered_sources()
                .into_iter()
                .filter(|s| g.source_frozen(s)),
        );
        Ok(out)
    }

    /// Clears every saved `TooManyIncidents` block, after the operator checked
    /// what the refused reports named (ADR 0010). Administrators only. In team
    /// mode this is `QuorumRequired` (ADR 0004): use
    /// [`Runtime::clear_incident_blocks_approved`]. The clear is journaled with
    /// its audit record and marked in the latch before anything is lifted. It
    /// lifts no other denial, no stored freeze and no `emergency_stop`, and
    /// revives no session. Both an accepted and a refused clear are audited.
    pub fn clear_incident_blocks(&self, uid: u32) -> Result<ClearedBlocks, Refusal> {
        let mut g = self.guard()?;
        let checked = (|| {
            g.require_admin(uid)?;
            g.require_normal()?;
            if g.is_team() && !g.defeat_clear_quorum() {
                return Err(Refusal::QuorumRequired);
            }
            Ok((g.clearable_blocks()?, g.now()?))
        })();
        match checked {
            Ok((blocks, now)) => g.lift_blocks(uid, blocks, now, OUTCOME_ALLOWED),
            Err(r) => g.refuse(uid, AuditAction::IncidentBlockClear, [0; 16], r),
        }
    }
}

#[path = "incident_quorum.rs"]
pub(super) mod incident_quorum;

#[cfg(test)]
#[path = "monitor_tests.rs"]
mod monitor_tests;
