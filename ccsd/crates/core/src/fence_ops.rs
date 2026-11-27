//! Writer fencing on the runtime (ADR 0010, ADR 0025, ADR 0027): the state
//! machine of [`crate::fencing`] held by the daemon, so a restored store does
//! not serve until fencing evidence activates it.
//!
//! A child of [`crate::runtime`], so it shares the runtime's mutex and journal.
//!
//! * Restore into a new incarnation, when `Config::fencing` is set, writes
//!   `fence.log` in the store directory in the state `fenced` (see `custody.rs`).
//! * A store with that log opens held: [`Inner::require_unfenced`] refuses
//!   every call `require_normal` guards, and every call on an existing session,
//!   until the log says `activated`. There is no timeout.
//! * An administrator reads the fence and submits evidence ([`Runtime::fence_view`]
//!   and [`Runtime::fence_submit`]). Each accepted or refused piece of evidence
//!   is an audit record (actions 60 to 63).
//! * After activation [`Inner::admit_incarnation`] rejects an approval, lease,
//!   share envelope, connection or audit record that names another incarnation
//!   than the new one, and audits it as action 63.
//! * A store directory that holds `fence.log` never opens without
//!   `Config::fencing`, so dropping the flag does not skip the fence.
//!
//! Planned shard migration keeps the cooperative fence of ADR 0019. Its
//! receipts are its evidence, and it does not use this machine.

use std::path::Path;

use super::*;
use crate::fencing::{
    Admit, Blocker, Carrier, EvidenceKind, Fence, FenceConfig, FenceError, FenceEvent, FenceState,
    Item1Backend, Item1Part, LocalItem1, Request, SignedAttestation, SignedException,
    SignedTermination, LOG_FILE,
};

/// What the daemon needs to hold a recovery fenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FencingSetup {
    pub config: FenceConfig,
    /// How item 1 is performed: the seal service and the provider and gateway
    /// interfaces.
    pub item1: LocalItem1,
    /// The writer being fenced out.
    pub old_instance: [u8; 16],
    /// This store's instance, registered at the new incarnation.
    pub new_instance: [u8; 16],
}

/// Why a fence call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceFault {
    /// The store is not activated: it serves nothing.
    Fenced,
    /// The carrier names an incarnation other than the current one.
    OldIncarnation,
    /// Evidence is missing. [`Runtime::fence_view`] names the parts.
    Blocked,
    /// A piece of evidence was refused. See [`crate::fencing::EvidenceRefusal`].
    Evidence(crate::fencing::EvidenceRefusal),
    /// `unfenced_activation` in the hardened profile.
    HardenedRefusesUnfenced,
    /// An item 1 part failed at its backend.
    Backend,
    /// The log is damaged, or it does not match this store.
    Corrupt,
    /// No fencing is configured, or the store holds a fence log and none is.
    NotConfigured,
    /// The evidence bytes do not decode.
    BadEvidence,
}

impl FenceFault {
    /// The number of refusal codes the family owns.
    pub const COUNT: u16 = 9;

    pub(crate) fn index(self) -> u16 {
        match self {
            Self::Fenced => 0,
            Self::OldIncarnation => 1,
            Self::Blocked => 2,
            Self::Evidence(_) => 3,
            Self::HardenedRefusesUnfenced => 4,
            Self::Backend => 5,
            Self::Corrupt => 6,
            Self::NotConfigured => 7,
            Self::BadEvidence => 8,
        }
    }
}

fn fault(f: FenceFault) -> Refusal {
    Refusal::Fence(f)
}

fn from_fence_error(e: FenceError) -> Refusal {
    match e {
        FenceError::Io | FenceError::Corrupt | FenceError::Exists | FenceError::NoRequest => {
            fault(FenceFault::Corrupt)
        }
        FenceError::Config => fault(FenceFault::NotConfigured),
        FenceError::ClockRegressed => Refusal::ClockRollback,
        FenceError::Blocked(_) => fault(FenceFault::Blocked),
        FenceError::Evidence(why) => fault(FenceFault::Evidence(why)),
        FenceError::Backend(_) => fault(FenceFault::Backend),
        FenceError::HardenedRefusesUnfenced => fault(FenceFault::HardenedRefusesUnfenced),
    }
}

/// Opens the fence of a store directory for a runtime at `incarnation`.
/// A directory with a log and no configuration is refused, so the fence cannot
/// be skipped by leaving the flag out.
pub(super) fn open_fence(cfg: &Config, incarnation: u64) -> Result<Option<Fence>, Refusal> {
    let has_log = Path::new(&cfg.dir).join(LOG_FILE).exists();
    let Some(setup) = &cfg.fencing else {
        return if has_log {
            Err(fault(FenceFault::NotConfigured))
        } else {
            Ok(None)
        };
    };
    match Fence::open(&cfg.dir, setup.config.clone()).map_err(from_fence_error)? {
        None => Ok(None),
        Some(f) => {
            let r = f.request_info();
            if r.store_id != cfg.store_id || r.new_incarnation != incarnation {
                return Err(fault(FenceFault::Corrupt));
            }
            Ok(Some(f))
        }
    }
}

/// What an administrator sees of the fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceView {
    pub state: FenceState,
    /// What still blocks activation: item 1 parts, item 2, or the state.
    pub missing: Vec<Blocker>,
    pub item1: Vec<(Item1Part, bool)>,
    pub item2: Option<EvidenceKind>,
    pub request: Request,
    pub unfenced_end_condition: Option<String>,
}

/// One step an administrator submits.
pub enum FenceStep<'a> {
    /// Perform item 1 through the configured backend.
    Item1,
    Infrastructure(&'a SignedTermination),
    Manual(&'a SignedAttestation),
    ExpiryWait,
    Unfenced(&'a SignedException),
    /// Perform item 1 through an embedder's own backend, not the configured one.
    Item1With(&'a dyn Item1Backend),
    /// Verify, then activate.
    Activate,
}

impl Inner {
    /// Refuses while a configured fence has not activated.
    pub(super) fn require_unfenced(&self) -> Result<(), Refusal> {
        #[cfg(any(test, feature = "test-defeat-fence-gate"))]
        if self.cfg.defeat_fence_gate {
            return Ok(());
        }
        match &self.fence {
            Some(f) if f.state() != FenceState::Activated => Err(fault(FenceFault::Fenced)),
            _ => Ok(()),
        }
    }

    /// Journals the events the machine raised as audit records.
    fn flush_fence_events(&mut self, uid: u32) -> Result<(), Refusal> {
        let Some(f) = self.fence.as_mut() else {
            return Ok(());
        };
        let events: Vec<FenceEvent> = f.take_events();
        let mut wrote = Ok(());
        for e in events {
            let (action, outcome, detail) = e.audit_parts();
            let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let t = (self.cfg.clock)().max(self.high_water);
            let meta = Meta::new(uid, action, [0; 16], epoch, outcome).with_detail(detail);
            // `fence.log` holds the event already, unless its own append
            // failed: the record is kept until written.
            wrote = wrote.and(self.audit_effect(Event::AuditOnly { time: t }, meta));
        }
        wrote
    }

    /// At start: writes the record of every step, refused piece of evidence and
    /// rejected old incarnation `fence.log` holds that the journal lacks (ADR
    /// 0025 decision 7), as principal 0. `journaled` is the action, outcome and
    /// detail of each fence record of the journal.
    pub(super) fn record_logged_fence_steps(
        &mut self,
        mut journaled: Vec<(u8, u16, [u8; 32])>,
    ) -> Result<(), Refusal> {
        let Some(f) = self.fence.as_ref() else {
            return Ok(());
        };
        #[cfg(feature = "test-journal-group-hooks")]
        if crate::journal_hooks::fence_replay_off() {
            return Ok(());
        }
        for e in f.logged_events().to_vec() {
            let (action, outcome, detail) = e.audit_parts();
            let wanted = (action as u8, outcome, detail);
            if let Some(i) = journaled.iter().position(|r| *r == wanted) {
                journaled.swap_remove(i);
                continue;
            }
            let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let t = (self.cfg.clock)().max(self.high_water);
            let meta = Meta::new(0, action, [0; 16], epoch, outcome).with_detail(detail);
            self.audit(Event::AuditOnly { time: t }, meta)?;
        }
        Ok(())
    }

    /// Whether the store may take something that carries `incarnation`.
    /// Without a fence, every incarnation check stays where it was.
    pub(super) fn admit_incarnation(
        &mut self,
        uid: u32,
        carrier: Carrier,
        incarnation: u64,
    ) -> Result<(), Refusal> {
        let Some(f) = self.fence.as_mut() else {
            return Ok(());
        };
        let r = match f.admit(carrier, incarnation) {
            Ok(()) => Ok(()),
            Err(Admit::StillFenced) => Err(fault(FenceFault::Fenced)),
            Err(Admit::OldIncarnation) => Err(fault(FenceFault::OldIncarnation)),
        };
        self.flush_fence_events(uid)?;
        r
    }

    fn fence_view_now(&self) -> Result<FenceView, Refusal> {
        let f = self
            .fence
            .as_ref()
            .ok_or(fault(FenceFault::NotConfigured))?;
        let r = f.report();
        // An activated fence is missing nothing.
        let missing = if r.state == FenceState::Activated {
            Vec::new()
        } else {
            r.blocked
        };
        Ok(FenceView {
            state: r.state,
            missing,
            item1: r.item1,
            item2: r.item2,
            request: f.request_info(),
            unfenced_end_condition: r.unfenced_end_condition,
        })
    }
}

impl Runtime {
    /// The fence, for an administrator.
    pub fn fence_view(&self, uid: u32) -> Result<FenceView, Refusal> {
        let g = self.guard()?;
        if !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        g.fence_view_now()
    }

    /// Submits one step or one piece of evidence. Returns the fence after it.
    /// Accepted and refused evidence are both audited.
    pub fn fence_submit(&self, uid: u32, step: FenceStep<'_>) -> Result<FenceView, Refusal> {
        let mut g = self.guard()?;
        if !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let now = g.now()?;
        let item1 = g.cfg.fencing.as_ref().map(|s| s.item1.clone());
        let result = {
            let f = g.fence.as_mut().ok_or(fault(FenceFault::NotConfigured))?;
            match step {
                FenceStep::Item1 => match &item1 {
                    Some(b) => f.run_item1(b, now),
                    None => Err(FenceError::Config),
                },
                FenceStep::Item1With(b) => f.run_item1(b, now),
                FenceStep::Infrastructure(r) => f.record_infrastructure(r, now),
                FenceStep::Manual(a) => f.record_manual_attestation(a, now),
                FenceStep::ExpiryWait => f.record_expiry_wait(now),
                FenceStep::Unfenced(e) => f.activate_unfenced(e, now).map(|_| ()),
                FenceStep::Activate => f.verify(now).and_then(|()| f.activate(now).map(|_| ())),
            }
        };
        g.flush_fence_events(uid)?;
        result.map_err(from_fence_error)?;
        g.fence_view_now()
    }

    /// Whether the store may take something that carries `incarnation`: the one
    /// check an approval, share envelope, lease, connection or audit record
    /// passes after a recovery. Rejections are audited as action 63.
    pub fn admit_incarnation(
        &self,
        uid: u32,
        carrier: Carrier,
        incarnation: u64,
    ) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.admit_incarnation(uid, carrier, incarnation)
    }
}

/// The request a restore writes for itself.
pub(super) fn restore_request(
    cfg: &Config,
    setup: &FencingSetup,
    new_incarnation: u64,
    nonce: [u8; 16],
) -> Request {
    Request {
        store_id: cfg.store_id,
        old_instance: setup.old_instance,
        new_instance: setup.new_instance,
        new_incarnation,
        nonce,
    }
}

#[cfg(test)]
#[path = "fence_ops_tests.rs"]
mod tests;
