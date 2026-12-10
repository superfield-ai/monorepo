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
            Event::Compacted { epochs: sealed, .. } => {
                epochs.extend(sealed.iter().map(|e| AuditEpoch {
                    store_id,
                    incarnation,
                    epoch: e.epoch,
                    audit_key: e.audit_key,
                    prev_head: e.prev_head,
                    records: e.records,
                    head_hash: e.head_hash,
                }));
            }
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

impl Inner {
    /// Starts the next stream epoch under a new key, while core runs
    /// (ADR 0036). The same record a start journals (`Started`), so the
    /// verifier's chain rules, the journal replay and the epoch listing need
    /// no new case.
    ///
    /// 1. The old epoch ends with one audit record signed by the old key.
    /// 2. The new key and the new epoch's tracker are built before anything is
    ///    journaled, so a failure leaves the old epoch in place.
    /// 3. `Started { epoch + 1, new key, prev_head }` is journaled and synced.
    ///    This is the publication of the key: `audit_epochs` reads it from the
    ///    journal.
    /// 4. The signer, the sequence, the chain head and the receipt tracker
    ///    switch in memory.
    ///
    /// A kill before step 3 leaves the old epoch and a record that names the
    /// rotation. A kill after it leaves a journal a restart replays like any
    /// other, and the restart opens the epoch after that.
    pub(super) fn rotate_audit_epoch(&mut self, uid: u32) -> Result<(), Refusal> {
        let policy_epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let now = (self.cfg.clock)().max(self.high_water);
        let meta = Meta::new(
            uid,
            AuditAction::AuditKeyRotate,
            [0; 16],
            policy_epoch,
            OUTCOME_ALLOWED,
        );
        self.commit(Event::AuditOnly { time: now }, Some(meta))?;
        let signer = AuditSigner::generate().map_err(|_| Refusal::Unavailable)?;
        let epoch = self.audit.epoch + 1;
        let prev_head = self.audit.head;
        let now = (self.cfg.clock)().max(self.high_water);
        let receipts = self
            .cfg
            .receipts
            .as_ref()
            .map(|r| receipt_ops::Receipts::new(r, self.cfg.store_id, self.incarnation, epoch, now))
            .transpose()?;
        #[cfg(any(test, feature = "test-defeat-audit-rotation"))]
        let publish = !self.cfg.defeat_skip_epoch_publication;
        #[cfg(not(any(test, feature = "test-defeat-audit-rotation")))]
        let publish = true;
        if publish {
            self.append_unsigned(&Event::Started {
                time: now,
                epoch,
                audit_key: signer.public_key(),
                prev_head,
            })?;
        }
        if publish {
            self.epoch_log.push(AuditEpoch {
                store_id: self.cfg.store_id,
                incarnation: self.incarnation,
                epoch,
                audit_key: signer.public_key(),
                prev_head,
                records: 0,
                head_hash: [0; 32],
            });
        }
        self.audit = AuditState {
            head: genesis_hash(&self.cfg.store_id, self.incarnation, epoch, &prev_head),
            signer,
            epoch,
            seq: 0,
        };
        if receipts.is_some() {
            self.receipts = receipts;
        }
        self.high_water = self.high_water.max(now);
        Ok(())
    }
}

impl Runtime {
    /// Rotates the audit signing key while core runs. Administrators only.
    /// Returns the epochs, the new one last (ADR 0036). It is not gated by the
    /// receipt deadline: it grants nothing, and a denied core must be able to
    /// start an epoch (ADR 0032).
    pub fn rotate_audit_key(&self, uid: u32) -> Result<Vec<AuditEpoch>, Refusal> {
        let mut g = self.guard()?;
        let r = (|| {
            g.require_admin(uid)?;
            g.rotate_audit_epoch(uid)
        })();
        if let Err(e) = r {
            return g.refuse(uid, AuditAction::AuditKeyRotate, [0; 16], e);
        }
        Ok(g.epoch_log.clone())
    }

    fn history_caller(
        &self,
        uid: u32,
        verifier_too: bool,
    ) -> Result<(PathBuf, Vec<AuditEpoch>), Refusal> {
        // The epochs' record counts and head hashes leave core only once the
        // records are durable (group commit).
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            let allowed = g.receipt_shipper(uid).is_ok()
                || (verifier_too
                    && g.receipts
                        .as_ref()
                        .is_some_and(|r| r.verifiers.contains(&uid)));
            if !allowed {
                return Err(Refusal::Unauthorized);
            }
            Ok((g.cfg.journal_path(), g.epoch_log.clone()))
        })
    }

    /// The stream epochs of this incarnation, oldest first, with their keys.
    /// The shipper UID or a configured verifier UID may ask.
    pub fn audit_epochs(&self, uid: u32) -> Result<Vec<AuditEpoch>, Refusal> {
        let (_, epochs) = self.history_caller(uid, true)?;
        Ok(epochs)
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
        let (path, epochs) = self.history_caller(uid, false)?;
        let max = max.min(receipt_ops::MAX_PULL);
        let info = epochs
            .iter()
            .find(|e| e.epoch == epoch)
            .ok_or(Refusal::Unavailable)?
            .clone();
        let newest = epochs.iter().map(|e| e.epoch).max().unwrap_or(0);
        // By sequence, not by place: a compacted journal no longer holds the
        // records the sink retained (ADR 0024), so the first it holds of an
        // epoch need not be the first the epoch wrote.
        let take = |all: &[SignedAudit]| -> Vec<SignedAudit> {
            all.iter()
                .filter(|sa| AuditRecord::decode(&sa.bytes).is_ok_and(|r| r.sequence > after))
                .take(max)
                .cloned()
                .collect()
        };
        let records = if epoch < newest {
            let mut cache = self.history_cache.lock().unwrap_or_else(|p| p.into_inner());
            let all = match cache.as_ref() {
                Some((e, all)) if *e == epoch => Arc::clone(all),
                _ => {
                    let mut all = Vec::new();
                    scan(&path, |sa, rec| {
                        if rec.stream_epoch == epoch {
                            all.push(sa.clone());
                        }
                    })?;
                    let all = Arc::new(all);
                    *cache = Some((epoch, Arc::clone(&all)));
                    all
                }
            };
            let out = take(&all);
            if out.len() < max {
                *cache = None;
            }
            out
        } else {
            let mut all = Vec::new();
            scan(&path, |sa, rec| {
                // The file may already hold records written after the epochs
                // answer, which are not known durable.
                if rec.stream_epoch == epoch && rec.sequence <= info.records {
                    all.push(sa.clone());
                }
            })?;
            take(&all)
        };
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
