//! Earlier stream epochs, for shipping across a restart (ADR 0032).
//!
//! Each start of core opens a new stream epoch under a new audit key
//! (ADR 0011). The journal holds every epoch's signed records and the
//! `Started` event that names the epoch's key and its genesis binding. This
//! file reads them back, read-only, for two callers:
//!
//! * [`Runtime::audit_epochs`] lists the epochs of this incarnation with the
//!   key each was signed under, the record count and the head hash. The shipper
//!   (to learn what to ship) and the independent verifier (to learn each key)
//!   may ask. The verifier asks core's socket itself and checks the peer is
//!   core, so the key never passes through the shipper and no operator copies
//!   a file.
//! * [`Runtime::audit_history`] returns the records of one epoch above a
//!   sequence, for the shipper.
//!
//! Neither changes the current epoch's tracker or its deadline: a receipt is
//! still for the current epoch only (ADR 0021). The verifier refuses a
//! receipt for the current epoch until every earlier epoch is retained
//! (ADR 0032), so core stays denied rather than acknowledge a stream whose
//! history is missing.

use std::path::{Path, PathBuf};

use super::*;

/// One stream epoch of this incarnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEpoch {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub epoch: u64,
    pub audit_key: [u8; 65],
    pub prev_head: [u8; 32],
    pub records: u64,
    pub head_hash: [u8; 32],
}

/// Reads the journal once. `each` sees every audit record with its epoch.
fn scan(
    path: &Path,
    mut each: impl FnMut(&SignedAudit, &AuditRecord),
) -> Result<Vec<AuditEpoch>, Refusal> {
    let mut store_id = [0u8; 16];
    let mut incarnation = 0;
    let mut epochs: Vec<AuditEpoch> = Vec::new();
    journal::replay_readonly(path, |e, a| {
        match e {
            Event::Bootstrap {
                store_id: s,
                incarnation: i,
                ..
            } => {
                store_id = *s;
                incarnation = *i;
            }
            Event::Started {
                epoch,
                audit_key,
                prev_head,
                ..
            } => epochs.push(AuditEpoch {
                store_id,
                incarnation,
                epoch: *epoch,
                audit_key: *audit_key,
                prev_head: *prev_head,
                records: 0,
                head_hash: [0; 32],
            }),
            _ => {}
        }
        if let Some(sa) = a {
            if let (Ok(rec), Some(cur)) = (AuditRecord::decode(&sa.bytes), epochs.last_mut()) {
                cur.records = rec.sequence;
                cur.head_hash = sa.hash();
                each(sa, &rec);
            }
        }
        Ok(())
    })
    .map_err(|_| Refusal::Unavailable)?;
    Ok(epochs)
}

impl Runtime {
    fn history_caller(&self, uid: u32, verifier_too: bool) -> Result<PathBuf, Refusal> {
        let g = self.guard()?;
        let allowed = g.receipt_shipper(uid).is_ok()
            || (verifier_too
                && g.receipts
                    .as_ref()
                    .is_some_and(|r| r.verifiers.contains(&uid)));
        if !allowed {
            return Err(Refusal::Unauthorized);
        }
        Ok(g.cfg.journal_path())
    }

    /// The stream epochs of this incarnation, oldest first, with their keys.
    /// The shipper UID or a configured verifier UID may ask.
    pub fn audit_epochs(&self, uid: u32) -> Result<Vec<AuditEpoch>, Refusal> {
        let path = self.history_caller(uid, true)?;
        scan(&path, |_, _| {})
    }

    /// Records of stream epoch `epoch` above `after`, at most `max`. Only the
    /// shipper UID may ask.
    pub fn audit_history(
        &self,
        uid: u32,
        epoch: u64,
        after: u64,
        max: usize,
    ) -> Result<AuditBatch, Refusal> {
        let path = self.history_caller(uid, false)?;
        let max = max.min(receipt_ops::MAX_PULL);
        let mut records = Vec::new();
        let epochs = scan(&path, |sa, rec| {
            if rec.stream_epoch == epoch && rec.sequence > after && records.len() < max {
                records.push(sa.clone());
            }
        })?;
        let info = epochs
            .iter()
            .find(|e| e.epoch == epoch)
            .ok_or(Refusal::Unavailable)?;
        Ok(AuditBatch {
            store_id: info.store_id,
            incarnation: info.incarnation,
            epoch,
            head: info.records,
            acknowledged: info.records,
            records,
        })
    }
}
