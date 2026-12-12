//! Seal migration and KEK rotation on the runtime (ADR 0026, ADR 0005).
//!
//! Two calls move the vault to other sealing material, both through one
//! path: [`SealTarget::RotateKek`] gives the software seal a new KEK of the
//! next epoch, and [`SealTarget::Operator`] moves a software-sealed vault to
//! the operator seal service (ADR 0022). The steps, in order:
//!
//! 1. Create the new key (a staged `software.kek.next`, or the operator
//!    instance registered for this store and incarnation).
//! 2. Rewrap every backend-sealed data key under the new backend inside
//!    [`Vault::resealed`]. No plaintext leaves the vault code. Tier 2 keys are
//!    sealed to the quorum key and are not touched.
//! 3. Verify: decode the new file under the new backend and decrypt every
//!    entry ([`Vault::verify_opens`]).
//! 4. Activate: one journal record (`VaultCommit`, kind 9, audit action 70)
//!    carrying the new manifest hash, with the new file written and synced
//!    first and renamed in after the record. This is the only point where
//!    "old" becomes "new".
//! 5. Promote the staged KEK (rotation only). The old KEK is kept as
//!    `software.kek.retired`, or, for a migration, stays as `software.kek`.
//! 6. Erase the old material later with [`Runtime::erase_retired_seal`],
//!    which first runs a restore drill (the committed file opens under the new
//!    seal, every entry decrypts, and the old material opens nothing).
//!
//! Crash rule: at every step a restart finds the old vault or the new vault,
//! decided by the journal's manifest hash (`custody::load_vault`). The old
//! backend cannot open the new file and the new backend cannot open the old
//! file, because every blob is bound to the backend's configuration digest and
//! epoch. A start names its backend by configuration (`seal_service`, or the
//! KEK directory), so exactly one configuration opens the vault and the other
//! refuses to start with its files intact. Nothing falls back.
//!
//! Team mode: a plain administrator call is `QuorumRequired`. The migration
//! needs one approval bundle ([`ApprovalAction::SealMigrate`]) of the roster's
//! M-of-N approvers, bound to the target, the current seal and the current
//! vault manifest. A bundle executes once and is journaled before the step.
//!
//! ADR 0029 adds the wire message (types 180 to 183), the `ccsd-ctl seal`
//! commands, a quorum for the erase of the retired seal in team mode, and the
//! restore path under the operator seal.
//!
//! Not built: migration away from the operator seal (refused by name,
//! [`VaultFault::OperatorSealMigration`]), a KEK rotation of the operator
//! service itself, a hardware or real two-host backend, and an off-host
//! checkpoint acknowledgement before erase.

#[cfg(test)]
use std::cell::Cell;
use std::path::PathBuf;

use super::*;
use crate::approval::{
    self, ApprovalAction, ApprovalFault, ApprovalRequest, Bundle, VerifyOptions, MAX_VALIDITY_SECS,
};
use crate::audit::OUTCOME_ALLOWED_SOFTWARE_APPROVERS;
use crate::codec::{self, array, bytes, text, uint};
use crate::journal::VAULT_SEAL_MIGRATE;
use crate::operator_seal::{self, OperatorSeal, SealPeer};
use crate::runtime::team_ops::{requester_of, Consumed, Pending, PendingRequest};
use crate::seal::{DynSeal, SealBackend, SealError, SoftwareSeal};
use crate::vault::{self, VAULT_FILE, VAULT_NEW_FILE};

const PAYLOAD_DOMAIN: &str = "ccsd-seal-migration-v1";
const TARGET_NAME: &str = "seal-migration";
const RETIRE_TARGET_NAME: &str = "seal-retire";

/// Where the vault's keys go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealTarget {
    /// A new KEK of the next epoch for the software seal.
    RotateKek,
    /// The operator seal service listening on `socket`. After the call the
    /// store's configuration must name this socket (`Config::seal_service`).
    Operator { socket: PathBuf },
}

impl SealTarget {
    fn code(&self) -> u64 {
        match self {
            SealTarget::RotateKek => 1,
            SealTarget::Operator { .. } => 2,
        }
    }

    fn digest(&self) -> [u8; 32] {
        match self {
            SealTarget::RotateKek => [0; 32],
            SealTarget::Operator { socket } => {
                use std::os::unix::ffi::OsStrExt;
                approval::hash(socket.as_os_str().as_bytes())
            }
        }
    }
}

/// What the approvers sign for: a migration, or the erase of the retired seal.
#[derive(Debug, Clone, Copy)]
enum SealStep<'a> {
    Migrate(&'a SealTarget),
    Retire,
}

impl SealStep<'_> {
    fn code(&self) -> u64 {
        match self {
            SealStep::Migrate(t) => t.code(),
            SealStep::Retire => 3,
        }
    }

    fn digest(&self) -> [u8; 32] {
        match self {
            SealStep::Migrate(t) => t.digest(),
            SealStep::Retire => [0; 32],
        }
    }

    fn action(&self) -> ApprovalAction {
        match self {
            SealStep::Migrate(_) => ApprovalAction::SealMigrate,
            SealStep::Retire => ApprovalAction::SealRetire,
        }
    }

    fn target_name(&self) -> &'static str {
        match self {
            SealStep::Migrate(_) => TARGET_NAME,
            SealStep::Retire => RETIRE_TARGET_NAME,
        }
    }
}

/// What an approver reads of a seal step's payload (ADR 0029): the step, the
/// target digest, the seal it moves from, and the exact vault state. A payload
/// that is not core's schema is `BadPayload`, so an approver key is never put
/// to bytes the approver cannot read.
pub fn describe_seal_payload(payload: &[u8]) -> Result<String, ApprovalFault> {
    let bad = |_| ApprovalFault::BadPayload;
    let value = codec::decode_canonical(payload, MAX_SEAL_PAYLOAD).map_err(bad)?;
    let mut f = codec::Fields::new(&value).map_err(bad)?;
    if f.text(64).map_err(bad)? != PAYLOAD_DOMAIN {
        return Err(ApprovalFault::BadPayload);
    }
    let code = f.u64().map_err(bad)?;
    let target: [u8; 32] = f.fixed().map_err(bad)?;
    let seal: [u8; 32] = f.fixed().map_err(bad)?;
    let epoch = f.u64().map_err(bad)?;
    let counter = f.u64().map_err(bad)?;
    let hash: [u8; 32] = f.fixed().map_err(bad)?;
    f.finish().map_err(bad)?;
    let step = match code {
        1 => "rotate the software KEK",
        2 => "migrate to the operator seal service",
        3 => "erase the retired seal material",
        _ => return Err(ApprovalFault::BadPayload),
    };
    Ok(format!(
        "seal step: {step}\ntarget_digest {}\ncurrent_seal_digest {}\ncurrent_epoch {epoch}\nvault_counter {counter}\nmanifest_hash {}\n",
        hex::encode(target),
        hex::encode(seal),
        hex::encode(hash)
    ))
}

const MAX_SEAL_PAYLOAD: usize = 1024;

/// What a finished migration did. No key or secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealMigrationReport {
    pub entries_rewrapped: usize,
    pub from_profile: &'static str,
    pub to_profile: &'static str,
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub vault_counter: u64,
    pub manifest_hash: [u8; 32],
}

/// A migration core committed, and what it still owes the seal service.
struct Migrated {
    report: SealMigrationReport,
    /// The mark of a rotation under the seal service, not yet sent.
    mark: Option<OwedMark>,
}

/// The mark of a vault committed under the service's staged KEK (ADR 0037).
/// Sending it needs no runtime state.
struct OwedMark {
    dir: PathBuf,
    socket: PathBuf,
    peer: SealPeer,
}

impl OwedMark {
    fn send(&self) -> Result<(), SealError> {
        let id = operator_seal::load_instance(&self.dir, false)?;
        OperatorSeal::connect_staged(&self.socket, id, &self.peer)?.mark_rewrapped()
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only failpoint: the named step returns `Unavailable` after the
    /// effect it names reached the disk, standing in for a crash there.
    pub(super) static CRASH: Cell<Option<&'static str>> = const { Cell::new(None) };
    /// Test-only defeat: activation installs the new vault file with no
    /// journal record, so a crash leaves a file the journal does not know.
    pub(super) static DEFEAT_ACTIVATION_RECORD: Cell<bool> = const { Cell::new(false) };
}

/// A failpoint (see [`CRASH`]). Never fails outside tests.
pub(super) fn crash(point: &'static str) -> Result<(), Refusal> {
    // With the process-kill feature the process dies at the step the
    // environment names (`rewrap_half` kills after its half file is written).
    #[cfg(feature = "test-kill-at-step")]
    if point != "rewrap_half" {
        operator_seal::kill_point(&format!("core_{point}"));
    }
    #[cfg(test)]
    if CRASH.with(Cell::get) == Some(point) {
        return Err(Refusal::Unavailable);
    }
    let _ = point;
    Ok(())
}

fn defeat_activation_record() -> bool {
    #[cfg(test)]
    {
        DEFEAT_ACTIVATION_RECORD.with(Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn a(f: ApprovalFault) -> Refusal {
    Refusal::Approval(f)
}

impl Inner {
    /// Test-only switch: the erase of the retired seal skips the quorum.
    fn defeat_erase_quorum(&self) -> bool {
        #[cfg(any(test, feature = "test-defeat-seal-erase-quorum"))]
        {
            self.cfg.defeat_seal_erase_quorum
        }
        #[cfg(not(any(test, feature = "test-defeat-seal-erase-quorum")))]
        {
            false
        }
    }

    pub(in crate::runtime) fn is_team(&self) -> bool {
        self.policy.as_ref().is_some_and(|p| p.mode == Mode::Team)
            || self.vault.as_ref().is_some_and(|v| v.team.is_some())
    }

    /// The committed vault's counter and manifest hash, from the file.
    fn committed_manifest(&self) -> Result<(u64, [u8; 32]), Refusal> {
        let bytes = vault::read_file(&self.cfg.dir.join(VAULT_FILE)).map_err(vf)?;
        let hash = Vault::file_hash(&bytes).ok_or(vf(VaultFault::Corrupt))?;
        let counter = self.vault.as_ref().map_or(0, |v| v.counter);
        Ok((counter, hash))
    }

    /// What the approvers sign: the target and the exact state it moves from.
    fn seal_payload(&self, step: SealStep<'_>) -> Result<Vec<u8>, Refusal> {
        let seal = self.seal.as_ref().ok_or(vf(VaultFault::NotInitialized))?;
        let (counter, hash) = self.committed_manifest()?;
        Ok(codec::encode(&array(vec![
            text(PAYLOAD_DOMAIN),
            uint(step.code()),
            bytes(&step.digest()),
            bytes(&seal.config_digest()),
            uint(seal.epoch()),
            uint(counter),
            bytes(&hash),
        ])))
    }

    fn seal_state_ready(&self) -> Result<(), Refusal> {
        self.require_normal()?;
        self.vault_ready()?;
        if !self.denied.is_empty() {
            return Err(Refusal::Denied);
        }
        Ok(())
    }

    /// Checks that apply to every migration, plain or approved.
    fn seal_migration_preconditions(&self, target: &SealTarget) -> Result<(), Refusal> {
        self.seal_state_ready()?;
        if self.cfg.seal_service.is_some() {
            // Away from the operator seal stays refused by name (ADR 0029).
            // A rotation of the service's own KEK is the one step allowed: it
            // rewraps this vault to the staged KEK (ADR 0037).
            return match target {
                SealTarget::RotateKek => Ok(()),
                SealTarget::Operator { .. } => Err(vf(VaultFault::OperatorSealMigration)),
            };
        }
        // The software seal is retired (feature `ccsd-software-seal-retired`):
        // a software-sealed store moves to the service, and its KEK is never
        // rotated outside a `test-software-seal` build.
        if *target == SealTarget::RotateKek && !cfg!(any(test, feature = "test-software-seal")) {
            return Err(vf(VaultFault::Unsupported));
        }
        // Only one retained old key at a time: erase the last one first.
        if SoftwareSeal::has_retired(&self.cfg.kek_dir) {
            return Err(vf(VaultFault::SealRetirePending));
        }
        Ok(())
    }

    /// What the approvers' request needs before it is made or spent.
    fn seal_step_preconditions(&self, step: SealStep<'_>) -> Result<(), Refusal> {
        match step {
            SealStep::Migrate(t) => self.seal_migration_preconditions(t),
            SealStep::Retire => {
                self.seal_state_ready()?;
                if self.retired_material().is_none() {
                    return Err(vf(VaultFault::NothingToRetire));
                }
                Ok(())
            }
        }
    }

    /// Runs the six steps of the module doc, up to and including promotion.
    fn migrate_seal(
        &mut self,
        uid: u32,
        target: &SealTarget,
        outcome: u16,
    ) -> Result<Migrated, Refusal> {
        self.seal_migration_preconditions(target)?;
        let now = self.now()?;
        let dir = self.cfg.kek_dir.clone();
        // 1. Create the new key.
        let new: DynSeal = match target {
            SealTarget::RotateKek if self.cfg.seal_service.is_some() => {
                // The service's staged KEK (ADR 0037). Nothing is staged:
                // `RotationState`, and the operator stages first.
                let seal = operator_seal::load_instance(&self.cfg.dir, false)
                    .and_then(|id| {
                        let sock = self.cfg.seal_service.as_deref().expect("checked");
                        OperatorSeal::connect_staged(sock, id, &self.cfg.seal_peer)
                    })
                    .map_err(|e| vf(VaultFault::Seal(e)))?;
                Box::new(seal)
            }
            SealTarget::RotateKek => {
                let cur = SoftwareSeal::open(&dir).map_err(|e| vf(VaultFault::Seal(e)))?;
                if Some(cur.epoch()) != self.vault.as_ref().map(|v| v.kek_epoch) {
                    return Err(vf(VaultFault::Tampered));
                }
                Box::new(cur.create_next().map_err(|e| vf(VaultFault::Seal(e)))?)
            }
            SealTarget::Operator { socket } => {
                // The vault is live and the state lock is held, so no reply
                // here is waited for past the shorter bound.
                let seal = operator_seal::load_instance(&self.cfg.dir, true)
                    .and_then(|id| {
                        OperatorSeal::connect_under_live_vault(socket, id, &self.cfg.seal_peer)
                    })
                    .and_then(|s| s.register(self.cfg.store_id, self.incarnation).map(|_| s))
                    .map_err(|e| vf(VaultFault::Seal(e)))?;
                Box::new(seal)
            }
        };
        let r = crash("new_key").and_then(|_| self.reseal_and_activate(uid, new, now, outcome));
        match r {
            Ok(report) => self.finish_migration(target, report),
            Err(e) => {
                // The journal never got the record unless the vault is
                // poisoned: the staged key serves nothing.
                if !self.vault_poisoned && self.cfg.seal_service.is_none() {
                    SoftwareSeal::discard_next(&dir);
                }
                Err(e)
            }
        }
    }

    fn reseal_and_activate(
        &mut self,
        uid: u32,
        new: DynSeal,
        now: u64,
        outcome: u16,
    ) -> Result<SealMigrationReport, Refusal> {
        let old_vault = self.vault.clone().ok_or(vf(VaultFault::NotInitialized))?;
        let old_seal = self.seal.take().ok_or(vf(VaultFault::NotInitialized))?;
        let (from_profile, from_epoch) = (old_seal.capabilities().profile, old_seal.epoch());
        let to_profile = new.capabilities().profile;
        let built = self.reseal_checked(&old_vault, old_seal.as_ref(), new.as_ref());
        let (next, new_bytes) = match built {
            Ok(x) => x,
            Err(e) => {
                self.seal = Some(old_seal);
                return Err(e);
            }
        };
        let to_epoch = new.epoch();
        let entries = old_vault.sealed_entries();
        let counter = next.counter;
        // 2 and 3 are done. 4. Activate.
        self.seal = Some(new);
        let hash = Vault::file_hash(&new_bytes).ok_or(vf(VaultFault::Corrupt));
        let committed = hash.and_then(|h| {
            if defeat_activation_record() {
                // Defeat: install with no journal record, then "crash".
                let newp = self.cfg.dir.join(VAULT_NEW_FILE);
                vault::write_new(&newp, &new_bytes).map_err(vf)?;
                vault::install(&newp, &self.cfg.dir.join(VAULT_FILE)).map_err(vf)?;
                return Err(Refusal::Unavailable);
            }
            self.commit_vault_detail(
                next,
                VAULT_SEAL_MIGRATE,
                AuditAction::SealMigrate,
                uid,
                outcome,
                now,
                h,
            )
            .map(|_| h)
        });
        match committed {
            Ok(h) => Ok(SealMigrationReport {
                entries_rewrapped: entries,
                from_profile,
                to_profile,
                from_epoch,
                to_epoch,
                vault_counter: counter,
                manifest_hash: h,
            }),
            Err(e) => {
                // A poisoned vault means the journal is ahead: keep the new
                // seal, the next start rolls forward. Else nothing changed.
                if !self.vault_poisoned {
                    self.seal = Some(old_seal);
                }
                Err(e)
            }
        }
    }

    /// Steps 2 and 3: rewrap, then verify by opening everything. Returns the
    /// new vault and its file bytes.
    fn reseal_checked(
        &self,
        old_vault: &Vault,
        old: &dyn SealBackend,
        new: &dyn SealBackend,
    ) -> Result<(Vault, Vec<u8>), Refusal> {
        let next = old_vault.resealed(old, new).map_err(vf)?;
        let (new_bytes, _) = next.encode(new).map_err(vf)?;
        if crash("rewrap_half").is_err() {
            // Half of the new file reached the disk.
            let newp = self.cfg.dir.join(VAULT_NEW_FILE);
            let _ = vault::write_new(&newp, &new_bytes[..new_bytes.len() / 2]);
            return Err(Refusal::Unavailable);
        }
        #[cfg(feature = "test-kill-at-step")]
        if std::env::var("CCSD_TEST_KILL_AT").is_ok_and(|v| v == "core_rewrap_half") {
            let _ = vault::write_new(
                &self.cfg.dir.join(VAULT_NEW_FILE),
                &new_bytes[..new_bytes.len() / 2],
            );
            operator_seal::kill_point("core_rewrap_half");
        }
        let (decoded, _) = Vault::decode(&new_bytes, new).map_err(vf)?;
        if decoded != next || next.verify_opens(new).map_err(vf)? != old_vault.sealed_entries() {
            return Err(vf(VaultFault::Tampered));
        }
        Ok((next, new_bytes))
    }

    /// Step 5 and the in-memory switch.
    fn finish_migration(
        &mut self,
        target: &SealTarget,
        report: SealMigrationReport,
    ) -> Result<Migrated, Refusal> {
        let mut mark = None;
        let poison = |g: &mut Inner| {
            g.vault_poisoned = true;
            Err(Refusal::Unavailable)
        };
        if crash("after_install").is_err() {
            return poison(self);
        }
        match target {
            SealTarget::RotateKek if self.cfg.seal_service.is_some() => {
                // The vault is committed under the staged KEK: the service
                // is told once the state lock is let go
                // (`Runtime::tell_seal_service`).
                mark = Some(OwedMark {
                    dir: self.cfg.dir.clone(),
                    socket: self.cfg.seal_service.clone().expect("checked"),
                    peer: self.cfg.seal_peer.clone(),
                });
            }
            SealTarget::RotateKek => {
                let dir = self.cfg.kek_dir.clone();
                if SoftwareSeal::promote_next(&dir).is_err() {
                    return poison(self);
                }
                match SoftwareSeal::open(&dir) {
                    Ok(s) => self.seal = Some(Box::new(s)),
                    Err(_) => return poison(self),
                }
            }
            SealTarget::Operator { socket } => self.cfg.seal_service = Some(socket.clone()),
        }
        Ok(Migrated { report, mark })
    }

    fn seal_quorum_request(
        &mut self,
        uid: u32,
        step: SealStep<'_>,
        validity_secs: u64,
    ) -> Result<PendingRequest, Refusal> {
        self.require_admin(uid)?;
        self.seal_step_preconditions(step)?;
        let now = self.now()?;
        if validity_secs == 0 || validity_secs > MAX_VALIDITY_SECS {
            return Err(a(ApprovalFault::BadWindow));
        }
        let roster = self.team.roster.clone().ok_or(a(ApprovalFault::NoRoster))?;
        let payload = self.seal_payload(step)?;
        let (counter, _) = self.committed_manifest()?;
        self.drop_expired_pending(now);
        if self.team.pending.len() >= crate::runtime::team_ops::MAX_PENDING_APPROVALS {
            return Err(Refusal::Unavailable);
        }
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| Refusal::Unavailable)?;
        let request = ApprovalRequest {
            store_id: self.cfg.store_id,
            store_incarnation: self.incarnation,
            operation_id: random16()?,
            nonce,
            action: step.action(),
            target: step.target_name().to_string(),
            target_version: counter,
            expected_base_hash: approval::hash(&payload),
            payload_hash: approval::hash(&payload),
            requester_id: requester_of(uid),
            requester_assurance: 0,
            policy_epoch: self.policy.as_ref().map_or(0, |p| p.policy_epoch),
            roster_epoch: roster.epoch,
            issued_at: now,
            expires_at: now + validity_secs,
            recipient_key_hash: None,
        };
        let raw = request.encode();
        self.commit(
            Event::TeamRequested {
                time: now,
                actor_uid: uid,
                request: raw.clone(),
            },
            None,
        )?;
        self.team.pending.insert(
            request.operation_id,
            Pending {
                request_hash: approval::hash(&raw),
                expires_at: request.expires_at,
                deadline: Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(validity_secs),
                ),
                target: TARGET_NAME.to_string(),
                request: raw.clone(),
                payload: payload.clone(),
            },
        );
        Ok(PendingRequest {
            request: raw,
            payload,
        })
    }

    /// Verifies and consumes a bundle for exactly this migration from exactly
    /// this state. The consumption is journaled before the caller runs the step.
    fn seal_quorum_consume(
        &mut self,
        uid: u32,
        bundle_bytes: &[u8],
        step: SealStep<'_>,
    ) -> Result<(), Refusal> {
        self.require_admin(uid)?;
        self.seal_state_ready()?;
        let now = self.now()?;
        let bundle = Bundle::decode(bundle_bytes).map_err(a)?;
        let req = ApprovalRequest::decode(&bundle.request).map_err(a)?;
        if req.store_id != self.cfg.store_id {
            return Err(Refusal::WrongStore);
        }
        if req.store_incarnation != self.incarnation {
            return Err(Refusal::IncarnationMismatch);
        }
        if req.action != step.action() {
            return Err(a(ApprovalFault::BadPayload));
        }
        let request_hash = approval::hash(&bundle.request);
        if self.team.consumed.contains_key(&req.operation_id) {
            return Err(a(ApprovalFault::Replayed));
        }
        match self.team.pending.get(&req.operation_id) {
            Some(p) if p.request_hash == request_hash => {
                if p.expired(now) {
                    self.team.pending.remove(&req.operation_id);
                    return Err(a(ApprovalFault::Expired));
                }
            }
            _ => return Err(a(ApprovalFault::NotPending)),
        }
        let roster = self.team.roster.clone().ok_or(a(ApprovalFault::NoRoster))?;
        let verified =
            approval::verify_bundle(&bundle, &roster, now, VerifyOptions::default()).map_err(a)?;
        if req.policy_epoch != self.policy.as_ref().map_or(0, |p| p.policy_epoch)
            || req.roster_epoch != roster.epoch
        {
            return Err(a(ApprovalFault::StalePrecondition));
        }
        self.seal_step_preconditions(step)?;
        // The bundle names this step and this exact starting state.
        let expected = self.seal_payload(step)?;
        let (counter, _) = self.committed_manifest()?;
        if bundle.payload != expected || req.target != step.target_name() {
            return Err(a(ApprovalFault::BadPayload));
        }
        if req.target_version != counter || req.expected_base_hash != approval::hash(&expected) {
            return Err(a(ApprovalFault::StalePrecondition));
        }
        let meta = Meta::new(
            uid,
            AuditAction::TeamApproval,
            req.operation_id,
            req.policy_epoch,
            OUTCOME_ALLOWED_SOFTWARE_APPROVERS,
        )
        .with_detail(request_hash);
        self.commit(
            Event::TeamApproval {
                time: now,
                actor_uid: uid,
                kind: req.action as u8,
                operation_id: req.operation_id,
                request_hash,
                target_version: req.target_version,
                expected_base_hash: req.expected_base_hash,
                policy_epoch: req.policy_epoch,
                roster_epoch: req.roster_epoch,
                tier: verified.tier as u8,
                signers: u8::try_from(verified.signers.len()).unwrap_or(u8::MAX),
                recipient: [0; 32],
                payload: bundle.payload.clone(),
            },
            Some(meta),
        )?;
        self.team.pending.remove(&req.operation_id);
        self.team.consumed.insert(
            req.operation_id,
            Consumed {
                request_hash,
                outcome: ApprovalOutcome {
                    operation_id: req.operation_id,
                    action: req.action,
                    policy_epoch: req.policy_epoch,
                    roster_epoch: req.roster_epoch,
                    tier: verified.tier,
                    signer_count: verified.signers.len(),
                    signers: verified.signers,
                    export: None,
                    recorded: false,
                },
            },
        );
        Ok(())
    }
}

fn bundle_op(bundle: &[u8]) -> [u8; 16] {
    Bundle::decode(bundle)
        .ok()
        .and_then(|b| ApprovalRequest::decode(&b.request).ok())
        .map_or([0; 16], |r| r.operation_id)
}

impl Runtime {
    fn seal_steps(&self) -> Result<MutexGuard<'_, ()>, Refusal> {
        self.seal_steps.lock().map_err(|_| Refusal::Unavailable)
    }

    /// Ends a committed migration. A rotation under the seal service owes the
    /// service its mark. It is sent with the state lock let go, because the
    /// service answers only once the mark is on its disk: no grant and no
    /// denial waits behind that. A mark that fails poisons the vault, and the
    /// next start repeats it (`custody::open_seal_at`).
    fn tell_seal_service(
        &self,
        g: MutexGuard<'_, Inner>,
        uid: u32,
        operation: [u8; 16],
        done: Migrated,
    ) -> Result<SealMigrationReport, Refusal> {
        let Some(mark) = done.mark else {
            return Ok(done.report);
        };
        drop(g);
        if mark.send().is_ok() {
            let _ = crash("after_mark");
            return Ok(done.report);
        }
        let mut g = self.lock_state()?;
        g.settle();
        g.vault_poisoned = true;
        g.refuse(
            uid,
            AuditAction::SealMigrate,
            operation,
            Refusal::Unavailable,
        )
    }

    /// Migrates the vault to `target` on an administrator's call. In team mode
    /// this is `QuorumRequired`: use [`Runtime::seal_migrate_approved`].
    pub fn seal_migrate(
        &self,
        uid: u32,
        target: &SealTarget,
    ) -> Result<SealMigrationReport, Refusal> {
        let _steps = self.seal_steps()?;
        let mut g = self.guard()?;
        let r = (|| {
            g.require_admin(uid)?;
            if g.is_team() {
                return Err(Refusal::QuorumRequired);
            }
            g.migrate_seal(uid, target, OUTCOME_ALLOWED)
        })();
        match r {
            Ok(done) => self.tell_seal_service(g, uid, [0; 16], done),
            Err(e) => g.refuse(uid, AuditAction::SealMigrate, [0; 16], e),
        }
    }

    /// Puts a migration in front of the approvers: returns the canonical
    /// request and the payload they review and sign.
    pub fn seal_migration_request(
        &self,
        uid: u32,
        target: &SealTarget,
        validity_secs: u64,
    ) -> Result<PendingRequest, Refusal> {
        let mut g = self.guard()?;
        match g.seal_quorum_request(uid, SealStep::Migrate(target), validity_secs) {
            Ok(r) => Ok(r),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, [0; 16], e),
        }
    }

    /// Runs the migration a verified quorum bundle names. The bundle is spent
    /// even if the migration then fails: the approvers sign a new request.
    pub fn seal_migrate_approved(
        &self,
        uid: u32,
        bundle: &[u8],
        target: &SealTarget,
    ) -> Result<SealMigrationReport, Refusal> {
        let _steps = self.seal_steps()?;
        let mut g = self.guard()?;
        if let Err(e) = g.seal_quorum_consume(uid, bundle, SealStep::Migrate(target)) {
            return g.refuse(uid, AuditAction::TeamApproval, bundle_op(bundle), e);
        }
        match g.migrate_seal(uid, target, OUTCOME_ALLOWED_SOFTWARE_APPROVERS) {
            Ok(done) => self.tell_seal_service(g, uid, bundle_op(bundle), done),
            Err(e) => g.refuse(uid, AuditAction::SealMigrate, bundle_op(bundle), e),
        }
    }

    /// Erases the old sealing material after a restore drill. The drill reads
    /// the committed vault file back, opens it under the live seal, decrypts
    /// every entry, and requires that the old material opens none of them.
    /// Administrators only.
    /// In team mode this is `QuorumRequired` (ADR 0029): use
    /// [`Runtime::erase_retired_seal_approved`].
    pub fn erase_retired_seal(&self, uid: u32) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let r = (|| {
            g.require_admin(uid)?;
            if g.is_team() && !g.defeat_erase_quorum() {
                return Err(Refusal::QuorumRequired);
            }
            g.erase_retired(uid, OUTCOME_ALLOWED)
        })();
        match r {
            Ok(()) => Ok(()),
            Err(e) => g.refuse(uid, AuditAction::SealRetire, [0; 16], e),
        }
    }

    /// Puts the erase of the retired seal in front of the approvers.
    pub fn seal_retire_request(
        &self,
        uid: u32,
        validity_secs: u64,
    ) -> Result<PendingRequest, Refusal> {
        let mut g = self.guard()?;
        match g.seal_quorum_request(uid, SealStep::Retire, validity_secs) {
            Ok(r) => Ok(r),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, [0; 16], e),
        }
    }

    /// Runs the erase a verified quorum bundle names. The bundle is spent even
    /// if the erase is then refused (the drill failed): the approvers sign a
    /// new request.
    pub fn erase_retired_seal_approved(&self, uid: u32, bundle: &[u8]) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        if let Err(e) = g.seal_quorum_consume(uid, bundle, SealStep::Retire) {
            return g.refuse(uid, AuditAction::TeamApproval, bundle_op(bundle), e);
        }
        match g.erase_retired(uid, OUTCOME_ALLOWED_SOFTWARE_APPROVERS) {
            Ok(()) => Ok(()),
            Err(e) => g.refuse(uid, AuditAction::SealRetire, bundle_op(bundle), e),
        }
    }
}

impl Inner {
    /// The old material a migration left: the retired KEK of a rotation (false),
    /// or the software KEK a migration to the operator seal left behind (true).
    fn retired_material(&self) -> Option<bool> {
        let dir = &self.cfg.kek_dir;
        match (SoftwareSeal::has_retired(dir), &self.cfg.seal_service) {
            (true, None) => Some(false),
            (false, Some(_)) if SoftwareSeal::exists(dir) => Some(true),
            _ => None,
        }
    }

    fn erase_retired(&mut self, uid: u32, outcome: u16) -> Result<(), Refusal> {
        self.require_admin(uid)?;
        self.require_normal()?;
        self.vault_ready()?;
        let now = self.now()?;
        let dir = self.cfg.kek_dir.clone();
        let operator = self
            .retired_material()
            .ok_or(vf(VaultFault::NothingToRetire))?;
        let old = if operator {
            SoftwareSeal::open(&dir)
        } else {
            SoftwareSeal::open_retired(&dir)
        };
        let old = old.map_err(|e| vf(VaultFault::Seal(e)))?;
        // The restore drill.
        let seal = self.seal.as_ref().expect("checked");
        let live = self.vault.as_ref().expect("checked");
        let bytes = vault::read_file(&self.cfg.dir.join(VAULT_FILE)).map_err(vf)?;
        let (disk, hash) = Vault::decode(&bytes, seal).map_err(vf)?;
        if disk != *live || disk.verify_opens(seal).map_err(vf)? != live.sealed_entries() {
            return Err(vf(VaultFault::Tampered));
        }
        if live.opens_with(&old) {
            return Err(vf(VaultFault::Tampered));
        }
        let erased = if operator {
            SoftwareSeal::erase_current(&dir)
        } else {
            SoftwareSeal::erase_retired(&dir)
        };
        erased.map_err(|_| vf(VaultFault::Io))?;
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta =
            Meta::new(uid, AuditAction::SealRetire, [0; 16], epoch, outcome).with_detail(hash);
        self.commit(Event::AuditOnly { time: now }, Some(meta))
    }
}

#[cfg(test)]
#[path = "seal_migration_tests.rs"]
mod tests;
