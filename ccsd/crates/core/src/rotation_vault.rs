//! The vault side of a rotation step: the one place a rotation changes the
//! vault (ADR 0007, ADR 0005).
//!
//! Four steps change it, and each does so in the SAME fsynced journal record
//! as the job transition and its signed audit record (journal type 25, a
//! `RotationStep` that carries the vault's commit counter and manifest hash):
//!
//! | job step | vault change |
//! | --- | --- |
//! | stage report (`staged`) | seals the broker's bytes as version old+1, state `Candidate` |
//! | activate (`active`) | candidate -> `Active`, old `Active` -> `Retiring` |
//! | retire confirmed (`complete`) | the `Retiring` old version is crypto-erased |
//! | failed, aborted or failed canary, before activation | the `Candidate` is crypto-erased |
//!
//! The new vault file is written and fsynced next to the old one first, the
//! record is journaled, and then the file is renamed over the old one. A crash
//! before the record leaves the old state, with the leftover file removed at
//! restart. A crash after it rolls the leftover file forward at restart. So a
//! restart shows exactly the old vault with the old job or exactly the new
//! vault with the new job (`custody::load_vault`). Replay checks the vault
//! counter of every such record is the previous one plus one.
//!
//! Nothing here writes the candidate's bytes anywhere but the sealed vault
//! entry: not the journal, an audit record, a log or a report.

use std::fs;

use super::*;
use crate::journal::{VAULT_ROTATION_ACTIVATE, VAULT_ROTATION_ERASE, VAULT_ROTATION_STAGE};
use crate::vault::{self, EntryState, VAULT_FILE, VAULT_NEW_FILE};

fn vf(f: VaultFault) -> Refusal {
    Refusal::Vault(f)
}

impl Inner {
    /// Test-only: the defeat run of `tests/rotation_process.rs` makes core log
    /// the candidate, to show the secret scan sees a leak.
    #[cfg(feature = "test-defeat-rotation-log")]
    pub(super) fn log_candidate_for_defeat(&self, secret: Option<&SecretBytes>) {
        if let (true, Some(s)) = (self.cfg.defeat_rotation_log, secret) {
            eprintln!("rotation candidate {}", String::from_utf8_lossy(s.expose()));
        }
    }

    #[cfg(not(feature = "test-defeat-rotation-log"))]
    pub(super) fn log_candidate_for_defeat(&self, _secret: Option<&SecretBytes>) {}

    /// Test-only: activation skips the vault flip (the job still goes
    /// `active`), to show issuance tests see the old bytes still served.
    #[cfg(any(test, feature = "test-defeat-rotation-vault-flip"))]
    fn defeat_vault_flip(&self) -> bool {
        self.cfg.defeat_rotation_vault_flip
    }

    #[cfg(not(any(test, feature = "test-defeat-rotation-vault-flip")))]
    fn defeat_vault_flip(&self) -> bool {
        false
    }

    /// The vault state and kind this step needs, or none.
    fn plan_vault(
        &self,
        prev: Option<&Job>,
        rec: &StepRec,
        next: &Job,
        secret: Option<&SecretBytes>,
    ) -> Result<Option<(Vault, u8)>, Refusal> {
        let Some(prev) = prev else { return Ok(None) };
        let to = next.state;
        let (path, old, new) = (&next.path, next.old_version, next.new_version);
        let erase_candidate = to == RotationState::Failed
            && prev.state != RotationState::Failed
            && !prev.activated
            && self
                .vault
                .as_ref()
                .is_some_and(|v| v.has(path, new, EntryState::Candidate));
        let want = match to {
            // An inspect that returns a canary to `staged` seals nothing: the
            // vault already holds the candidate.
            RotationState::Staged if rec.intent == 0 => !self
                .vault
                .as_ref()
                .is_some_and(|v| v.has(path, new, EntryState::Candidate)),
            RotationState::Active if prev.state == RotationState::CanaryPassed => true,
            RotationState::Complete => self
                .vault
                .as_ref()
                .is_some_and(|v| v.has(path, old, EntryState::Retiring)),
            _ => erase_candidate,
        };
        if !want {
            return Ok(None);
        }
        if to == RotationState::Active && self.defeat_vault_flip() {
            return Ok(None);
        }
        self.vault_ready()?;
        let v = self.vault.as_ref().expect("checked");
        match to {
            RotationState::Staged => {
                let secret = secret
                    .filter(|s| !s.is_empty())
                    .ok_or(rf(RotationFault::NoCandidate))?;
                let seal = self.seal.as_ref().expect("checked");
                // A Tier 2 candidate is sealed to the quorum key, never to
                // the software KEK, and labelled with its approver tier.
                let quorum = match v.latest_active(path).map(|e| e.tier) {
                    Some(t) if t >= 2 => Some(self.candidate_quorum_key(&rec.job_id)?),
                    _ => None,
                };
                v.candidate_with(
                    seal,
                    path,
                    old,
                    new,
                    secret.expose(),
                    rec.time,
                    quorum.as_ref(),
                )
                .map(|n| Some((n, VAULT_ROTATION_STAGE)))
                .map_err(vf)
            }
            RotationState::Active => {
                if !v.has(path, new, EntryState::Candidate) {
                    return Err(rf(RotationFault::CandidateMissing));
                }
                v.with_activate(path, old, new)
                    .map(|n| Some((n, VAULT_ROTATION_ACTIVATE)))
                    .map_err(vf)
            }
            RotationState::Complete => v
                .with_erase(path, old, EntryState::Retiring)
                .map(|n| Some((n, VAULT_ROTATION_ERASE)))
                .map_err(vf),
            _ => v
                .with_erase(path, new, EntryState::Candidate)
                .map(|n| Some((n, VAULT_ROTATION_ERASE)))
                .map_err(vf),
        }
    }

    /// Validates `rec` against `job`, journals it with its audit record and
    /// any vault change it needs, and only then changes memory. `secret` is
    /// the candidate's bytes of a stage report, else none.
    pub(super) fn commit_rotation_with(
        &mut self,
        uid: u32,
        mut rec: StepRec,
        job: Option<Job>,
        secret: Option<&SecretBytes>,
    ) -> Result<Job, Refusal> {
        let next = match &job {
            Some(j) => {
                let mut n = j.clone();
                n.apply(&rec).map_err(|_| rf(RotationFault::BadState))?;
                n
            }
            None => new_job(&rec),
        };
        if self.defeat_rotation_journal() {
            self.rotations.insert(rec.job_id, next.clone());
            return Ok(next);
        }
        let plan = self.plan_vault(job.as_ref(), &rec, &next, secret)?;
        let epoch = rec.policy_epoch;
        let Some((vnext, kind)) = plan else {
            let meta = Meta::new(
                uid,
                AuditAction::RotationStep,
                rec.job_id,
                epoch,
                OUTCOME_ALLOWED,
            )
            .with_detail(rec.detail());
            self.commit(rec.event(), Some(meta))?;
            self.rotations.insert(rec.job_id, next.clone());
            return Ok(next);
        };
        let seal = self.seal.as_ref().ok_or(vf(VaultFault::NotInitialized))?;
        let (bytes, hash) = vnext.encode(seal).map_err(vf)?;
        rec.vault = Some((kind, vnext.counter, hash));
        let newp = self.cfg.dir.join(VAULT_NEW_FILE);
        let path = self.cfg.dir.join(VAULT_FILE);
        vault::write_new(&newp, &bytes).map_err(vf)?;
        let meta = Meta::new(
            uid,
            AuditAction::RotationStep,
            rec.job_id,
            epoch,
            OUTCOME_ALLOWED,
        )
        .with_detail(rec.detail());
        if let Err(e) = self.commit(rec.event(), Some(meta)) {
            // Nothing was journaled: the old vault and the old job stand.
            let _ = fs::remove_file(&newp);
            return Err(e);
        }
        // The journal is ahead of the file from here. A failed install is
        // rolled forward at the next start, and no vault call is served until.
        if vault::install(&newp, &path).is_err() {
            self.vault_poisoned = true;
            self.rotations.insert(rec.job_id, next);
            return Err(Refusal::Unavailable);
        }
        self.vault = Some(vnext);
        self.rotations.insert(rec.job_id, next.clone());
        Ok(next)
    }
}
