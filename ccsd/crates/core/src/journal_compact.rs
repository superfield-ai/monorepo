//! Journal compaction and the warning before the bound (ADR 0024, "Journal
//! compaction and sizing"; ADR 0032 for the restart history).
//!
//! The journal is bounded ([`journal::MAX_BYTES`], [`journal::MAX_RECORDS`]).
//! Three things take the bound back:
//!
//! * **Compaction while core runs.** Once the audit records up to the
//!   acknowledged sequence are verified by a receipt and the journal passed
//!   [`journal::COMPACT_PERCENT`] of a bound, core rewrites the journal
//!   ([`plan`]) and switches to the new file ([`Journal::rotate`]). A store with
//!   no receipt tracker ships nothing, so it compacts nothing and relies on
//!   the warning.
//! * **A warning** at [`journal::WARN_PERCENT`] of either bound: one audit
//!   record per episode ([`AuditAction::JournalNearBound`]), one log line, and
//!   the fill level in [`Runtime::journal_fill`] and `audit_status`.
//! * **An operator path** ([`compact_store`], `ccsd-ctl journal compact`) for a
//!   stopped store whose journal is already full.
//!
//! What a compaction keeps. Every record that changes state a replay rebuilds
//! stays, in order, without its signed audit record: the bootstrap, the
//! vault commits, the policy, the roster, the sessions, the denials, the
//! leases, the rotation jobs, the monitor state and the migration. What goes:
//! the signed audit records of the shipped prefix (the sink holds them), the
//! records with no state of their own (`ProxyIntent`, `AuditOnly`,
//! `SecretReleased`, `VaultBackedUp`, `CleanShutdown`), the `Started` events
//! (replaced by [`Event::Compacted`], which keeps each epoch's key, count and
//! head), and the bind and renewal records of sessions already closed. The
//! renewals of a session still open are folded into one
//! [`Event::SessionRenewalsFolded`] at the place of the newest one, which
//! replays to the same expiry and the same time of the last extension, so a
//! session kept for days costs one record, not one each 20 seconds. The
//! state the removed audit records fed (the newest hash, the fence step
//! records, the signing refusal summaries) is carried by
//! [`Event::Compacted`], so a restart, the audit verifier and the epochs
//! answer see the same chain. The records after the cut stay as they are, so
//! the shipper still reads them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::*;
use crate::journal::{Item, SealedEpoch, COMPACTED_CHUNK};

/// Where a compaction cuts the journal.
#[derive(Debug, Clone, Copy)]
pub enum Cut {
    /// Everything up to and including audit record `seq` of stream epoch
    /// `epoch`, which a verified receipt covers.
    Through { epoch: u64, seq: u64 },
    /// The whole journal. Only the operator path takes this, with the old
    /// journal kept.
    Whole,
}

/// How full a journal is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalFill {
    pub bytes: u64,
    pub records: u64,
    pub max_bytes: u64,
    pub max_records: u64,
    /// The larger of the two shares, in whole percent.
    pub percent: u64,
    /// Core already warned in this episode.
    pub warned: bool,
}

impl JournalFill {
    pub(super) fn of(bytes: u64, records: u64, warned: bool) -> JournalFill {
        let share = |n: u64, max: u64| n.saturating_mul(100) / max;
        JournalFill {
            bytes,
            records,
            max_bytes: journal::max_bytes(),
            max_records: journal::max_records(),
            percent: share(bytes, journal::max_bytes()).max(share(records, journal::max_records())),
            warned,
        }
    }
}

fn is_fence_action(action: u8) -> bool {
    [
        AuditAction::FenceStep,
        AuditAction::FenceRefused,
        AuditAction::UnfencedActivation,
        AuditAction::OldIncarnationRejected,
    ]
    .iter()
    .any(|a| action == *a as u8)
}

#[cfg(test)]
thread_local! {
    /// Test-only: the calling thread's compactions keep every renewal.
    pub(crate) static TEST_NO_FOLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(feature = "test-journal-bounds")]
static PROCESS_NO_FOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Test-only: every compaction of this process keeps every renewal, the
/// defeat run of the renewal fold (`ccsd --test-no-renewal-fold`).
#[cfg(feature = "test-journal-bounds")]
pub fn set_test_no_renewal_fold() {
    PROCESS_NO_FOLD.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a compaction folds the renewals of an open session. Always, but
/// for the defeat runs.
fn fold_renewals() -> bool {
    #[cfg(test)]
    if TEST_NO_FOLD.with(|f| f.get()) {
        return false;
    }
    #[cfg(feature = "test-journal-bounds")]
    if PROCESS_NO_FOLD.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    true
}

/// The renewals of one open session in the prefix a compaction rewrites.
struct Renewals {
    /// How many records: renewals and earlier folds.
    count: usize,
    /// Where the newest one is in the prefix.
    last: usize,
    expiry: u64,
    time: u64,
}

/// The records of the compacted journal, from the records of the journal.
pub fn plan(items: Vec<Item>, cut: Cut) -> Result<Vec<Item>, JournalError> {
    let end = match cut {
        Cut::Whole => items.len(),
        Cut::Through { epoch, seq } => items
            .iter()
            .position(|(_, a)| {
                a.as_ref()
                    .and_then(|a| AuditRecord::decode(&a.bytes).ok())
                    .is_some_and(|r| r.stream_epoch == epoch && r.sequence == seq)
            })
            .map(|i| i + 1)
            .ok_or(JournalError::Corrupt(
                "the acknowledged record is not in the journal",
            ))?,
    };
    if !matches!(items.first(), Some((Event::Bootstrap { .. }, _))) {
        return Err(JournalError::Corrupt(
            "journal does not begin with bootstrap",
        ));
    }
    let (prefix, suffix) = items.split_at(end);

    let mut epochs: Vec<SealedEpoch> = Vec::new();
    let mut audit_head = [0u8; 32];
    let mut fence: Vec<(u8, u16, [u8; 32])> = Vec::new();
    let mut summaries: Vec<(u32, u64, u64)> = Vec::new();
    let mut time = 0u64;
    let mut closed: HashSet<[u8; 16]> = HashSet::new();
    let mut renewals: HashMap<[u8; 16], Renewals> = HashMap::new();
    for (i, (event, audit)) in prefix.iter().enumerate() {
        time = time.max(event.time());
        match event {
            Event::Compacted {
                audit_head: h,
                epochs: e,
                fence_records,
                summaries: s,
                ..
            } => {
                audit_head = *h;
                epochs.extend(e.iter().cloned());
                fence.extend(fence_records.iter().copied());
                summaries.extend(s.iter().copied());
            }
            Event::Started {
                epoch,
                audit_key,
                prev_head,
                ..
            } => epochs.push(SealedEpoch {
                epoch: *epoch,
                audit_key: *audit_key,
                prev_head: *prev_head,
                records: 0,
                head_hash: [0; 32],
            }),
            Event::SessionClosed { id, .. } => {
                closed.insert(*id);
            }
            Event::SessionRenewed { id, expiry, time }
            | Event::SessionRenewalsFolded { id, expiry, time } => {
                let r = renewals.entry(*id).or_insert(Renewals {
                    count: 0,
                    last: i,
                    expiry: *expiry,
                    time: *time,
                });
                (r.count, r.last, r.expiry, r.time) = (r.count + 1, i, *expiry, *time);
            }
            _ => {}
        }
        if let Some(a) = audit {
            let rec = AuditRecord::decode(&a.bytes)
                .map_err(|_| JournalError::Corrupt("undecodable audit"))?;
            audit_head = a.hash();
            if let Some(cur) = epochs.last_mut() {
                cur.records = rec.sequence;
                cur.head_hash = a.hash();
                if is_fence_action(rec.action) {
                    fence.push((rec.action, rec.outcome, rec.detail));
                }
                if let Some(s) = signing_key_ops::Summary::of(&rec) {
                    summaries.push(s.parts());
                }
            }
        }
    }

    let mut out: Vec<Item> = Vec::new();
    let chunks = epochs
        .len()
        .max(fence.len())
        .max(summaries.len())
        .div_ceil(COMPACTED_CHUNK)
        .max(1);
    let part =
        |n: usize, len: usize| (n * COMPACTED_CHUNK).min(len)..((n + 1) * COMPACTED_CHUNK).min(len);
    let fold = fold_renewals();
    for (i, (event, _)) in prefix.iter().enumerate() {
        match event {
            Event::Bootstrap { .. } => {
                out.push((event.clone(), None));
                for n in 0..chunks {
                    out.push((
                        Event::Compacted {
                            time,
                            audit_head,
                            epochs: epochs[part(n, epochs.len())].to_vec(),
                            fence_records: fence[part(n, fence.len())].to_vec(),
                            summaries: summaries[part(n, summaries.len())].to_vec(),
                        },
                        None,
                    ));
                }
            }
            Event::Started { .. }
            | Event::Compacted { .. }
            | Event::AuditOnly { .. }
            | Event::ProxyIntent { .. }
            | Event::SecretReleased { .. }
            | Event::VaultBackedUp { .. }
            | Event::CleanShutdown { .. } => {}
            Event::SessionBound { id, .. }
            | Event::SessionRenewed { id, .. }
            | Event::SessionRenewalsFolded { id, .. }
                if closed.contains(id) => {}
            Event::SessionRenewed { id, .. } | Event::SessionRenewalsFolded { id, .. }
                if fold && renewals[id].count > 1 =>
            {
                let r = &renewals[id];
                if r.last == i {
                    out.push((
                        Event::SessionRenewalsFolded {
                            id: *id,
                            expiry: r.expiry,
                            time: r.time,
                        },
                        None,
                    ));
                }
            }
            _ => out.push((event.clone(), None)),
        }
    }
    if matches!(cut, Cut::Whole) {
        if let Some((Event::CleanShutdown { time }, _)) = prefix.last() {
            out.push((Event::CleanShutdown { time: *time }, None));
        }
    }
    out.extend(suffix.iter().cloned());
    Ok(out)
}

/// The report of [`compact_store`].
#[derive(Debug, PartialEq, Eq)]
pub struct CompactReport {
    pub old_bytes: u64,
    pub new_bytes: u64,
    pub old_journal: PathBuf,
}

/// `ccsd-ctl journal compact`: compacts the journal of the stopped store in
/// `dir`, which may be at or over the bound (ADR 0024). The vault, the
/// roster, the policy and the first-admin hash are not in the journal's way:
/// the vault commits, the policy and the roster stay in it, and the other
/// files of the store are not touched. The old journal is kept as
/// `journal.log.old`.
pub fn compact_store(dir: &Path) -> Result<CompactReport, String> {
    let path = dir.join("journal.log");
    let (old_bytes, new_bytes) = journal::rewrite_offline(&path, |items| plan(items, Cut::Whole))
        .map_err(|e| match e {
        JournalError::Locked => {
            "the store is running: stop ccsd, then compact its journal".to_string()
        }
        JournalError::Io(e) => format!("cannot compact {}: {e}", path.display()),
        JournalError::Corrupt(why) => format!("cannot compact {}: {why}", path.display()),
        other => format!("cannot compact {}: {other:?}", path.display()),
    })?;
    Ok(CompactReport {
        old_bytes,
        new_bytes,
        old_journal: dir.join("journal.log.old"),
    })
}

/// The log line of the warning (ADR 0024).
pub(super) fn warning_line(fill: &JournalFill) -> String {
    format!(
        "ccsd: the journal is {} percent full ({} of {} bytes, {} of {} records): \
         it refuses every request at 100 percent. Ship its audit records so that core compacts it, \
         or stop ccsd and run `ccsd-ctl journal compact`",
        fill.percent, fill.bytes, fill.max_bytes, fill.records, fill.max_records
    )
}

fn pair(a: u64, b: u64) -> [u8; 16] {
    let mut d = [0u8; 16];
    d[..8].copy_from_slice(&a.to_be_bytes());
    d[8..].copy_from_slice(&b.to_be_bytes());
    d
}

impl Inner {
    pub(super) fn journal_fill(&self) -> JournalFill {
        let (bytes, records) = self.journal.fill();
        JournalFill::of(bytes, records, self.journal_warned)
    }

    /// After a record is written: the one warning of an episode, once the
    /// journal passes the warning share of a bound (ADR 0024). It costs a
    /// comparison of two counters per record and writes once.
    pub(super) fn note_journal_fill(&mut self) {
        if self.journal_warned {
            return;
        }
        let fill = self.journal_fill();
        if fill.percent < journal::WARN_PERCENT {
            return;
        }
        self.journal_warned = true;
        eprintln!("{}", warning_line(&fill));
        let mut detail = [0u8; 32];
        detail[..16].copy_from_slice(&pair(fill.bytes, fill.records));
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let now = (self.cfg.clock)().max(self.high_water);
        let meta = Meta::new(
            0,
            AuditAction::JournalNearBound,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        )
        .with_detail(detail);
        // A record that cannot be written is the journal fault's to report.
        let _ = self.commit(Event::AuditOnly { time: now }, Some(meta));
    }

    /// Compacts the journal when it passed the compaction share of a bound and
    /// a verified receipt covers audit records of this epoch. Called by
    /// [`Runtime::receipt_tick`]. A failure leaves the journal as it was.
    pub(super) fn compact_journal_if_due(&mut self) {
        if self.journal_fault || self.defer_sync || self.state == State::Stopped {
            return;
        }
        let fill = self.journal_fill();
        let share = |n: u64, max: u64| n.saturating_mul(100) / max;
        if share(fill.bytes, fill.max_bytes) < journal::COMPACT_PERCENT
            && share(fill.records, fill.max_records) < journal::COMPACT_PERCENT
        {
            return;
        }
        let Some(r) = self.receipts.as_ref() else {
            return;
        };
        let acknowledged = r.verified_acknowledged();
        // One try per acknowledgement: nothing new could be removed since.
        if acknowledged == 0 || (self.audit.epoch, acknowledged) == self.compact_tried {
            return;
        }
        self.compact_tried = (self.audit.epoch, acknowledged);
        let path = self.cfg.journal_path();
        let epoch = self.audit.epoch;
        let planned = self.journal.items().and_then(|items| {
            plan(
                items,
                Cut::Through {
                    epoch,
                    seq: acknowledged,
                },
            )
        });
        let planned = match planned {
            Ok(p) => p,
            Err(e) => {
                eprintln!("ccsd: the journal was not compacted: {e:?}");
                return;
            }
        };
        let before = self.journal.fill();
        if let Err(e) = self.journal.rotate(&path, &planned) {
            eprintln!("ccsd: the journal was not compacted: {e:?}");
            if matches!(e, JournalError::Broken | JournalError::Io(_)) {
                self.fail_closed();
            }
            return;
        }
        let after = self.journal.fill();
        eprintln!(
            "ccsd: compacted the journal from {} to {} bytes and from {} to {} records, \
             audit records up to {} of epoch {} are kept by the sink",
            before.0, after.0, before.1, after.1, acknowledged, epoch
        );
        if self.journal_fill().percent < journal::WARN_PERCENT {
            self.journal_warned = false;
        }
        let mut detail = [0u8; 32];
        detail[..16].copy_from_slice(&pair(before.0, before.1));
        detail[16..].copy_from_slice(&pair(after.0, after.1));
        let policy_epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let now = (self.cfg.clock)().max(self.high_water);
        let meta = Meta::new(
            0,
            AuditAction::JournalCompacted,
            [0; 16],
            policy_epoch,
            OUTCOME_ALLOWED,
        )
        .with_detail(detail);
        let _ = self.audit(Event::AuditOnly { time: now }, meta);
    }
}

impl Runtime {
    /// How full the journal is, for an administrator, a responder or the
    /// shipper.
    pub fn journal_fill(&self, uid: u32) -> Result<JournalFill, Refusal> {
        let g = self.lock_state()?;
        if !g.cfg.admins.contains(&uid) && !g.cfg.responders.contains(&uid) {
            g.receipt_shipper(uid)?;
        }
        Ok(g.journal_fill())
    }
}
