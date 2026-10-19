//! Durable support-challenge operations in flowd (`ctx-support-profile`,
//! `docs/contextctl/architecture.md` §11.3).
//!
//! [`SupportOperations`] owns a [`ChallengeBook`] and turns what its
//! challenges need into flowd work. Each [`SupportOperations::tick`]:
//! - admits every queued investigation and refresh into the bounded
//!   maintenance ledger, under an operation id derived from the challenge and
//!   its generation, so a replay is a duplicate and a reopened challenge is
//!   new work. An operation the ledger refuses as busy stays queued.
//! - escalates every challenge whose deadline has passed, once per deadline,
//!   to its target authority, and keeps the escalation log.
//!
//! [`SupportOperations::save`] and [`SupportOperations::restore`] carry the
//! book, its unadmitted operations and the escalation log across a restart,
//! next to [`Maintenance::save`].

use crate::context_maintenance::Maintenance;
use contextctl::propagation::{Admission, OpKind};
use contextctl::support::challenge::{ChallengeBook, Escalation, SupportOpKind};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// What one tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupportTick {
    pub admitted: usize,
    /// Operations left queued because the ledger was busy.
    pub deferred: usize,
    pub escalated: Vec<Escalation>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportOperations {
    book: ChallengeBook,
    escalations: Vec<Escalation>,
}

impl SupportOperations {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn book(&self) -> &ChallengeBook {
        &self.book
    }

    pub fn book_mut(&mut self) -> &mut ChallengeBook {
        &mut self.book
    }

    /// Every escalation raised so far, oldest first.
    pub fn escalations(&self) -> &[Escalation] {
        &self.escalations
    }

    /// Admit queued operations at commit `frontier` and escalate what is due.
    pub fn tick(&mut self, maintenance: &mut Maintenance, frontier: u64, now: u64) -> SupportTick {
        let mut admitted = 0;
        let mut deferred = Vec::new();
        for op in self.book.take_operations() {
            let kind = match op.kind {
                SupportOpKind::Investigate => OpKind::Investigate,
                SupportOpKind::Refresh => OpKind::Refresh,
            };
            let admission = maintenance.rule_revised(
                &format!("challenge:{}", op.challenge),
                &format!("g{}", op.generation),
                kind,
                &[op.target.as_str()],
                frontier,
            );
            match admission.first() {
                Some(Admission::Busy) | None => deferred.push(op),
                Some(_) => admitted += 1,
            }
        }
        let deferred_count = deferred.len();
        self.book.requeue(deferred);
        let escalated = self.book.escalate_due(now);
        self.escalations.extend(escalated.iter().cloned());
        SupportTick {
            admitted,
            deferred: deferred_count,
            escalated,
        }
    }

    /// Persist, replacing `path` atomically.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)
    }

    pub fn restore(path: &Path) -> std::io::Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}
