//! The runtime side of audit shipping (ADR 0024, on ADR 0011 and ADR 0021).
//!
//! The shipper process reads core's signed audit records of the current stream
//! epoch ([`Runtime::audit_pull`]) and returns what proves retention. Core
//! trusts no shipper claim of its own:
//!
//! * A signed receipt ([`Runtime::submit_receipt`]) goes to the library's
//!   [`ReceiptTracker`], which checks the pinned issuer key, the stream and
//!   core's own record hash at that sequence.
//! * The shipper's own acknowledgement ([`Runtime::shipper_ack`]) advances the
//!   sequence only under [`Trust::DevelopmentShipperAck`], declared in the audit
//!   stream at start. Under [`Trust::Receipts`] it is refused and audited.
//! * New grants and proxy use are refused once the tracker says `Deny`
//!   (60 s without a valid receipt while records are unacknowledged). The 10 s
//!   alert and the start of the denial are each audited once per episode by
//!   [`Runtime::receipt_tick`], which the daemon calls every second.
//!
//! Core keeps the unacknowledged signed records in memory, at most
//! [`MAX_PENDING_RECORDS`]. Past that it stops keeping them: a record the
//! shipper can never read is a gap the verifier will not sign across, so core
//! stays denied. Records of earlier stream epochs are not shipped: each start
//! begins a new epoch and a new sink stream, and the journal still holds the
//! old ones. Audit records about receipts are rate limited, so a hostile
//! shipper cannot grow the journal without bound.

use std::collections::VecDeque;

use sha2::{Digest, Sha256};

use super::*;
use crate::receipt::{
    Health, PinnedKey, ReceiptConfig, ReceiptEvent, ReceiptTracker, RecordLog, SignedReceipt, Trust,
};

/// Most unacknowledged signed records core keeps for the shipper.
pub const MAX_PENDING_RECORDS: usize = 65_536;
/// Most records one pull returns.
pub const MAX_PULL: usize = 256;
/// Seconds between two audit records of an advance.
pub const ADVANCE_AUDIT_EVERY_SECS: u64 = 60;
/// Receipt rejections audited per window, and the window's length in seconds.
pub const REJECTION_AUDIT_BURST: u32 = 32;
pub const REJECTION_AUDIT_WINDOW_SECS: u64 = 60;

/// How core verifies retention. Absent from [`Config`], core ships nothing and
/// gates nothing.
#[derive(Debug, Clone)]
pub struct ReceiptSetup {
    /// The issuer keys core pins (key id and public key).
    pub pinned: Vec<PinnedKey>,
    pub trust: Trust,
    pub profile: crate::platform::Profile,
    /// UIDs that may pull records and return receipts.
    pub shippers: BTreeSet<u32>,
    /// UIDs that may read the stream epochs and their keys (ADR 0032): the
    /// independent verifier, which learns each epoch's audit key from core's
    /// socket and so from core's kernel peer identity, not from a file.
    pub verifiers: BTreeSet<u32>,
    /// Test-only: believe an unsigned or shipper-only acknowledgement.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_trust_unsigned_ack: bool,
    /// Test-only: core does not compare a receipt's hash with its own record.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_skip_hash_match: bool,
    /// Test-only: retired issuer keys core still honors.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_keep_pins: Vec<PinnedKey>,
}

impl ReceiptSetup {
    /// A setup with every test-only switch off.
    pub fn new(
        pinned: Vec<PinnedKey>,
        trust: Trust,
        profile: crate::platform::Profile,
        shippers: BTreeSet<u32>,
    ) -> Self {
        Self {
            pinned,
            trust,
            profile,
            shippers,
            verifiers: BTreeSet::new(),
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: Vec::new(),
        }
    }
}

/// What a pull returns.
#[derive(Debug, Clone)]
pub struct AuditBatch {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub epoch: u64,
    pub head: u64,
    pub acknowledged: u64,
    pub records: Vec<SignedAudit>,
}

/// Core's account of retention, for the operator and the shipper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditStatus {
    /// How full the journal is (ADR 0024).
    pub journal: crate::runtime::JournalFill,
    pub acknowledged: u64,
    pub head: u64,
    pub health: Health,
    pub trust: Trust,
}

/// Core's own unacknowledged records, by sequence.
struct Pending {
    /// The sequence of the front record.
    base: u64,
    records: VecDeque<SignedAudit>,
    /// A record could not be kept. The stream has a gap from here on.
    overflowed: bool,
}

impl RecordLog for Pending {
    fn record_hash(&self, sequence: u64) -> Option<[u8; 32]> {
        let i = usize::try_from(sequence.checked_sub(self.base)?).ok()?;
        self.records.get(i).map(SignedAudit::hash)
    }
}

pub(super) struct Receipts {
    tracker: ReceiptTracker,
    shippers: BTreeSet<u32>,
    pub(super) verifiers: BTreeSet<u32>,
    pending: Pending,
    head: u64,
    alerted: bool,
    denied: bool,
    last_advance_audit: Option<u64>,
    reject_window: (u64, u32),
}

impl Receipts {
    pub(super) fn new(
        setup: &ReceiptSetup,
        store_id: [u8; 16],
        incarnation: u64,
        epoch: u64,
        now: u64,
    ) -> Result<Self, Refusal> {
        let mut cfg = ReceiptConfig::new(
            store_id,
            incarnation,
            epoch,
            setup.pinned.clone(),
            setup.profile,
        );
        cfg.trust = setup.trust;
        #[cfg(feature = "test-defeat-receipt-trust")]
        {
            cfg.defeat_trust_unsigned_ack = setup.defeat_trust_unsigned_ack;
            cfg.defeat_skip_hash_match = setup.defeat_skip_hash_match;
            cfg.defeat_keep_pins = setup.defeat_keep_pins.clone();
        }
        let tracker = ReceiptTracker::new(cfg, now).map_err(|_| Refusal::Unavailable)?;
        Ok(Self {
            tracker,
            shippers: setup.shippers.clone(),
            verifiers: setup.verifiers.clone(),
            pending: Pending {
                base: 1,
                records: VecDeque::new(),
                overflowed: false,
            },
            head: 0,
            alerted: false,
            denied: false,
            last_advance_audit: None,
            reject_window: (0, 0),
        })
    }

    /// The sequence a verified receipt acknowledged, or zero. Zero too under
    /// the development trust, where the shipper's own word is no proof that
    /// the sink holds the records (ADR 0024, "Journal compaction and
    /// sizing").
    pub(super) fn verified_acknowledged(&self) -> u64 {
        if self.tracker.trust() == Trust::Receipts {
            self.tracker.acknowledged()
        } else {
            0
        }
    }

    /// Core signed record `sequence`.
    pub(super) fn note(&mut self, signed: &SignedAudit, sequence: u64, now: u64) {
        self.head = sequence;
        if self.pending.records.is_empty() {
            self.pending.base = sequence;
        }
        let next = self.pending.base + self.pending.records.len() as u64;
        if !self.pending.overflowed
            && next == sequence
            && self.pending.records.len() < MAX_PENDING_RECORDS
        {
            self.pending.records.push_back(signed.clone());
        } else {
            self.pending.overflowed = true;
        }
        self.tracker.note_head(sequence, now);
    }

    fn trim(&mut self) {
        let ack = self.tracker.acknowledged();
        while self.pending.base <= ack && !self.pending.records.is_empty() {
            self.pending.records.pop_front();
            self.pending.base += 1;
        }
        if self.pending.records.is_empty() {
            self.pending.base = self.head + 1;
        }
    }

    /// Whether an event of this kind earns an audit record now.
    fn audit_allowed(&mut self, ev: &ReceiptEvent, now: u64) -> bool {
        match ev {
            ReceiptEvent::TrustDeclared { .. } => true,
            ReceiptEvent::Advanced { .. } => {
                let due = self
                    .last_advance_audit
                    .is_none_or(|t| now.saturating_sub(t) >= ADVANCE_AUDIT_EVERY_SECS);
                if due {
                    self.last_advance_audit = Some(now);
                }
                due
            }
            ReceiptEvent::Rejected { .. } => {
                let (start, n) = &mut self.reject_window;
                if now.saturating_sub(*start) >= REJECTION_AUDIT_WINDOW_SECS {
                    *start = now;
                    *n = 0;
                }
                *n += 1;
                *n <= REJECTION_AUDIT_BURST
            }
        }
    }
}

fn watch_detail(tag: u8, head: u64, acknowledged: u64) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"ccsd-receipt-watch-v1\0");
    h.update([tag]);
    h.update(head.to_le_bytes());
    h.update(acknowledged.to_le_bytes());
    h.finalize().into()
}

impl Inner {
    /// The clock, never behind what the journal holds.
    fn receipt_now(&self) -> u64 {
        (self.cfg.clock)().max(self.high_water)
    }

    /// Journals the audit records the tracker queued. `uid` is the caller,
    /// who gets no answer when one cannot be written.
    pub(super) fn flush_receipt_events(&mut self, uid: u32) -> Result<(), Refusal> {
        let now = self.receipt_now();
        let Some(r) = self.receipts.as_mut() else {
            return Ok(());
        };
        let events = r.tracker.take_events();
        let mut journal = Vec::new();
        for ev in events {
            if r.audit_allowed(&ev, now) {
                journal.push(ev.audit_parts());
            }
        }
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let mut wrote = Ok(());
        for (action, outcome, detail) in journal {
            let meta = Meta::new(uid, action, [0; 16], epoch, outcome).with_detail(detail);
            // The tracker has moved: every event is kept until it is written.
            wrote = wrote.and(self.audit_effect(Event::AuditOnly { time: now }, meta));
        }
        wrote
    }

    /// Refuses new grants and proxy use once the deadline has passed.
    pub(super) fn audit_gate(&mut self) -> Result<(), Refusal> {
        let now = self.receipt_now();
        match self.receipts.as_mut() {
            Some(r) => r.tracker.gate(now).map_err(|_| Refusal::AuditDeadline),
            None => Ok(()),
        }
    }

    pub(super) fn receipt_shipper(&self, uid: u32) -> Result<(), Refusal> {
        match &self.receipts {
            Some(r) if r.shippers.contains(&uid) => Ok(()),
            _ => Err(Refusal::Unauthorized),
        }
    }

    /// Audits the 10 s alert and the start of the denial, each once.
    fn receipt_watch(&mut self) -> Result<(), Refusal> {
        let now = self.receipt_now();
        let Some(r) = self.receipts.as_mut() else {
            return Ok(());
        };
        let before = (r.alerted, r.denied);
        let health = r.tracker.health(now);
        let (head, ack) = (r.head, r.tracker.acknowledged());
        let record = match health {
            Health::Ok => {
                r.alerted = false;
                r.denied = false;
                None
            }
            Health::Alert if !r.alerted => {
                r.alerted = true;
                Some((OUTCOME_ALLOWED, watch_detail(1, head, ack)))
            }
            Health::Deny if !r.denied => {
                r.alerted = true;
                r.denied = true;
                Some((
                    OUTCOME_DENIED_BASE + Refusal::AuditDeadline.code(),
                    watch_detail(2, head, ack),
                ))
            }
            _ => None,
        };
        if let Some((outcome, detail)) = record {
            let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let meta = Meta::new(0, AuditAction::ReceiptAlert, [0; 16], epoch, outcome)
                .with_detail(detail);
            if let Err(e) = self.audit(Event::AuditOnly { time: now }, meta) {
                // Not recorded: the next tick records it.
                if let Some(r) = self.receipts.as_mut() {
                    (r.alerted, r.denied) = before;
                }
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Runtime {
    /// Signed records above `after`, at most `max`, for the shipper.
    pub fn audit_pull(&self, uid: u32, after: u64, max: usize) -> Result<AuditBatch, Refusal> {
        // Records leave core only once durable: a group-commit call returns
        // after everything it saw is fsynced.
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            g.receipt_shipper(uid)?;
            let r = g.receipts.as_ref().ok_or(Refusal::Unauthorized)?;
            let start = after.max(r.pending.base.saturating_sub(1));
            // Checked: `after` comes from the shipper and may be u64::MAX.
            let skip = start
                .checked_add(1)
                .and_then(|n| n.checked_sub(r.pending.base))
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(usize::MAX);
            let records = r
                .pending
                .records
                .iter()
                .skip(skip)
                .take(max.min(MAX_PULL))
                .cloned()
                .collect();
            Ok(AuditBatch {
                store_id: g.cfg.store_id,
                incarnation: g.incarnation,
                epoch: g.audit.epoch,
                head: r.head,
                acknowledged: r.tracker.acknowledged(),
                records,
            })
        })
    }

    /// A signed receipt from the shipper. Returns the acknowledged sequence.
    pub fn submit_receipt(
        &self,
        uid: u32,
        receipt: &[u8],
        signature: [u8; 64],
    ) -> Result<u64, Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            g.receipt_shipper(uid)?;
            let now = g.receipt_now();
            let signed = SignedReceipt {
                bytes: receipt.to_vec(),
                signature,
            };
            let r = g.receipts.as_mut().ok_or(Refusal::Unauthorized)?;
            let out = r.tracker.accept(&signed, &r.pending, now);
            if out.is_ok() {
                r.trim();
            }
            g.flush_receipt_events(uid)?;
            out.map_err(Refusal::Receipt)
        })
    }

    /// The shipper's own acknowledgement. Refused and audited unless core
    /// was started with the development trust.
    pub fn shipper_ack(&self, uid: u32, sequence: u64) -> Result<u64, Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            g.receipt_shipper(uid)?;
            let now = g.receipt_now();
            let r = g.receipts.as_mut().ok_or(Refusal::Unauthorized)?;
            let out = r.tracker.accept_shipper_ack(sequence, now);
            if out.is_ok() {
                r.trim();
            }
            g.flush_receipt_events(uid)?;
            out.map_err(Refusal::Receipt)
        })
    }

    /// Retention state, for the shipper, an administrator or a responder.
    pub fn audit_status(&self, uid: u32) -> Result<AuditStatus, Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            if !g.cfg.admins.contains(&uid) && !g.cfg.responders.contains(&uid) {
                g.receipt_shipper(uid)?;
            }
            let now = g.receipt_now();
            let journal = g.journal_fill();
            let r = g.receipts.as_mut().ok_or(Refusal::Unauthorized)?;
            let rep = r.tracker.report(now);
            Ok(AuditStatus {
                journal,
                acknowledged: rep.acknowledged,
                head: rep.head,
                health: rep.health,
                trust: rep.trust,
            })
        })
    }

    /// Audits the alert and the denial. The daemon calls it every second.
    pub fn receipt_tick(&self) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let watched = g.receipt_watch();
        g.compact_journal_if_due();
        watched
    }

    /// The deadline gate for an operation the daemon runs outside the
    /// runtime (key signing, typed signing). Refuses with code 22 once 60 s
    /// pass without a valid receipt, and audits the refusal as `action`
    /// (ADR 0032).
    pub fn audit_gate_for(&self, uid: u32, action: AuditAction) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        match g.audit_gate() {
            Ok(()) => Ok(()),
            Err(r) => g.refuse(uid, action, [0; 16], r),
        }
    }

    /// Whether this runtime verifies retention at all.
    pub fn ships_audit(&self) -> bool {
        self.lock_state().is_ok_and(|g| g.receipts.is_some())
    }
}
