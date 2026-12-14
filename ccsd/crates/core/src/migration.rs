//! Shard migration on the runtime (ADR 0019): move a shard's secrets from one
//! store to another, which has its own KEK, so that exactly one of the two
//! holds authority at every instant and the old copy is crypto-erased only
//! after the new one verified.
//!
//! A child of [`crate::runtime`], so it shares the runtime's mutex and journal.
//!
//! The steps, with the durable record each one leaves:
//!
//! 1. Source `migrate_begin`: journals `BEGUN` and fences. A fenced source
//!    serves nothing, and the fence is replayed from the journal at every start.
//! 2. Source `migrate_export`: seals every data key to a one-time transport key
//!    agreed with the target (X25519 and HKDF). The KEK and every plaintext
//!    stay out of the bundle. Journals `EXPORTED`.
//! 3. Target `migrate_receive`: verifies the bundle, proves every ciphertext
//!    opens, seals the keys under its own KEK as incarnation + 1, journals
//!    `RECEIVED`, and holds the vault inactive. It returns an authenticated
//!    activation receipt.
//! 4. Source `migrate_erase`: verifies the receipt, journals `ERASED`, then
//!    deletes the vault and the KEK. Only now may the target serve.
//! 5. Target `migrate_activate`: verifies the erase receipt, journals
//!    `ACTIVATED`. The target starts in `ReconcileRequired` as any restored
//!    store does.
//!
//! `migrate_abort` on a fenced source resumes it. It cannot follow step 4, and
//! no target activates without step 4, so an abort never leaves two writers.
//!
//! Not implemented: team or Tier 2 shards (refused by name), carrying denials
//! (a migration is refused while any denial stands), providers' derivatives
//! issued before the fence (they live to their expiry), and any wire message.
//! The wire numbers 140 to 150 are reserved for it in `ccsd-protocol`.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use ring::{agreement, hkdf, hmac, rand::SystemRandom};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;
use crate::audit::{OUTCOME_ALLOWED_DEVELOPMENT_RESET, OUTCOME_ERASE_INCOMPLETE};
use crate::codec;
use crate::journal::{
    MIGRATION_ABORTED, MIGRATION_ACTIVATED, MIGRATION_BEGUN, MIGRATION_ERASED, MIGRATION_EXPORTED,
    MIGRATION_RECEIVED, VAULT_RESTORE,
};
use crate::operator_seal::{self, OperatorSeal};
use crate::seal::{DynSeal, SoftwareSeal, KEK_FILE};
use crate::vault::{self, MigrationHeader, VAULT_FILE, VAULT_NEW_FILE};

/// The transport MAC key of one migration, kept in the store's directory
/// until the migration ends. It is not a KEK and opens no vault.
const KEY_FILE: &str = "migration.key";
const BUNDLE_MAGIC: &[u8; 8] = b"CCSDMIG1";
const TAG_LEN: usize = 32;
const MAX_RECEIPT: usize = 512;
const DOMAIN_RECEIVED: &[u8] = b"ccsd-migration-received-v1\0";
const DOMAIN_ERASED: &[u8] = b"ccsd-migration-erased-v1\0";

fn vf(f: VaultFault) -> Refusal {
    Refusal::Vault(f)
}

fn mismatch() -> Refusal {
    vf(VaultFault::MigrationMismatch)
}

/// What this store is in a migration, rebuilt from the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MigState {
    None,
    /// Source: fenced since `BEGUN`, not yet erased or aborted.
    Fenced([u8; 16]),
    /// Source: the secrets are crypto-erased. Holds the content digest.
    Erased([u8; 16], [u8; 32]),
    /// Target: received and verified, inactive until the source erased.
    Incoming([u8; 16]),
}

/// A shard's standing in a migration, for operators and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationStanding {
    None,
    Fenced,
    Erased,
    Incoming,
}

impl MigState {
    /// Refuses every call that serves or changes authority unless the store is
    /// not in a migration. Test builds may defeat it.
    pub(super) fn require_serving(&self, cfg: &Config) -> Result<(), Refusal> {
        #[cfg(test)]
        if cfg.defeat_migration_fence {
            return Ok(());
        }
        #[cfg(not(test))]
        let _ = cfg;
        match self {
            MigState::None => Ok(()),
            MigState::Erased(..) => Err(vf(VaultFault::Erased)),
            MigState::Fenced(_) | MigState::Incoming(_) => Err(vf(VaultFault::Migrating)),
        }
    }
}

impl Replay {
    pub(super) fn apply_migration(&mut self, event: &Event) -> Result<(), JournalError> {
        let Event::MigrationStep { kind, id, hash, .. } = event else {
            return Ok(());
        };
        self.migration = match (*kind, self.migration) {
            (MIGRATION_BEGUN, MigState::None) => MigState::Fenced(*id),
            (MIGRATION_EXPORTED, MigState::Fenced(f)) if f == *id => MigState::Fenced(f),
            (MIGRATION_ABORTED, MigState::Fenced(f)) if f == *id => MigState::None,
            (MIGRATION_ERASED, MigState::Fenced(f)) if f == *id => MigState::Erased(f, *hash),
            (MIGRATION_RECEIVED, MigState::None) => MigState::Incoming(*id),
            (MIGRATION_ACTIVATED, MigState::Incoming(f)) if f == *id => MigState::None,
            _ => return Err(corrupt("migration step out of order")),
        };
        Ok(())
    }
}

/// Why a crypto-erase did not finish. The journal's `ERASED` stands, the store
/// stays erased, and no erase receipt is issued until a retry completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EraseIncomplete {
    /// The seal service did not confirm the revoke: it was down, it refused,
    /// or a probe seal under this instance was not refused.
    SealRevoke,
    /// The vault or the software KEK file is still on disk.
    Unlink,
}

/// Removes what a crypto-erase removes. Idempotent: the journal's `ERASED`
/// comes first, and every start finishes an erase a crash interrupted. Under
/// the operator seal service it reports success only after reading the
/// registry state back (ADR 0019). The software KEK path reports a file that
/// stayed.
pub(super) fn finish_erase(cfg: &Config) -> Result<(), EraseIncomplete> {
    let mut out = Ok(());
    for name in [VAULT_FILE, VAULT_NEW_FILE] {
        let p = cfg.dir.join(name);
        if fs::remove_file(&p).is_err() && p.exists() {
            out = Err(EraseIncomplete::Unlink);
        }
    }
    #[cfg(test)]
    if cfg.migration_crash == Some("erase_after_vault") {
        return out;
    }
    // Under the operator seal service the KEK is not here: revoke this
    // instance at the service, so the vault can never be unwrapped again.
    if cfg.seal_service.is_some() && !revoke_confirmed(cfg) {
        out = Err(EraseIncomplete::SealRevoke);
    }
    let kek = cfg.kek_dir.join(KEK_FILE);
    if let Ok(meta) = fs::metadata(&kek) {
        // Overwrite before unlinking, best effort: the unlink is what counts.
        if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&kek) {
            let _ = f.write_all(&vec![0u8; meta.len() as usize]);
            let _ = f.sync_all();
        }
        if fs::remove_file(&kek).is_err() && kek.exists() {
            out = out.and(Err(EraseIncomplete::Unlink));
        }
    }
    if let Ok(d) = fs::File::open(&cfg.dir) {
        let _ = d.sync_all();
    }
    out
}

/// Revokes this instance at the service and reads the registry state back.
fn revoke_confirmed(cfg: &Config) -> bool {
    #[cfg(test)]
    if cfg.defeat_erase_ignores_revoke {
        return true;
    }
    let Some(seal) = super::custody::open_seal_for_erase(cfg) else {
        return false;
    };
    // An unknown instance answers the revoke with a refusal: the probe below
    // decides, because an unknown instance unwraps nothing either.
    let _ = seal.revoke();
    matches!(seal.confirm_revoked(), Ok(true))
}

impl Inner {
    /// Records an erase that did not finish, or the retry that finished it.
    /// A clock set back writes none: the refusal is what the caller sees.
    pub(super) fn audit_erase(
        &mut self,
        uid: u32,
        outcome: u16,
        digest: [u8; 32],
    ) -> Result<(), Refusal> {
        let Ok(now) = self.now() else { return Ok(()) };
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(uid, AuditAction::MigrationErase, [0; 16], epoch, outcome)
            .with_detail(digest);
        self.audit_effect(Event::AuditOnly { time: now }, meta)
    }
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// The two keys one migration derives from its X25519 agreement.
struct Transport {
    aead: Zeroizing<[u8; 32]>,
    mac: Zeroizing<[u8; 32]>,
}

fn derive(secret: &[u8], id: &[u8; 16]) -> Transport {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, id).extract(secret);
    let mut aead = Zeroizing::new([0u8; 32]);
    let mut mac = Zeroizing::new([0u8; 32]);
    // Expanding 32 bytes from SHA-256 HKDF cannot fail.
    prk.expand(&[b"ccsd-migration-v1 aead"], Len(32))
        .and_then(|o| o.fill(&mut aead[..]))
        .expect("hkdf");
    prk.expand(&[b"ccsd-migration-v1 mac"], Len(32))
        .and_then(|o| o.fill(&mut mac[..]))
        .expect("hkdf");
    Transport { aead, mac }
}

fn tag(mac: &[u8; 32], domain: &[u8], data: &[u8]) -> [u8; TAG_LEN] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, mac);
    let mut msg = domain.to_vec();
    msg.extend_from_slice(data);
    let t = hmac::sign(&k, &msg);
    let mut out = [0u8; TAG_LEN];
    out.copy_from_slice(t.as_ref());
    out
}

fn tag_ok(mac: &[u8; 32], domain: &[u8], data: &[u8], t: &[u8]) -> bool {
    let k = hmac::Key::new(hmac::HMAC_SHA256, mac);
    let mut msg = domain.to_vec();
    msg.extend_from_slice(data);
    hmac::verify(&k, &msg, t).is_ok()
}

fn write_key(dir: &Path, mac: &[u8; 32]) -> Result<(), Refusal> {
    let p = dir.join(KEY_FILE);
    let _ = fs::remove_file(&p);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&p)
        .map_err(|_| Refusal::Unavailable)?;
    f.write_all(mac)
        .and_then(|_| f.sync_all())
        .map_err(|_| Refusal::Unavailable)?;
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| Refusal::Unavailable)
}

fn read_key(dir: &Path) -> Result<Zeroizing<[u8; 32]>, Refusal> {
    let b = Zeroizing::new(fs::read(dir.join(KEY_FILE)).map_err(|_| mismatch())?);
    let mut k = Zeroizing::new([0u8; 32]);
    if b.len() != 32 {
        return Err(mismatch());
    }
    k.copy_from_slice(&b);
    Ok(k)
}

fn peer_digest(public: &[u8]) -> [u8; 32] {
    Sha256::digest(public).into()
}

/// How long a begin receipt and its bundle stay acceptable, in clock seconds.
pub const ENROLLMENT_TOKEN_TTL_SECS: u64 = 3600;

/// What `migrate_begin` returns. The operator carries it to the target, which
/// refuses a bundle that does not match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeginReceipt {
    pub id: [u8; 16],
    pub counter: u64,
    pub manifest_hash: [u8; 32],
    /// Clock seconds after which `migrate_receive` refuses this receipt
    /// (`ENROLLMENT_TOKEN_TTL_SECS` after it was issued).
    pub expires_at: u64,
}

/// The target's one-time transport key pair. Its public half goes to the
/// source. The private half is consumed by one `migrate_receive`.
pub struct TargetSession {
    private: agreement::EphemeralPrivateKey,
    public: Vec<u8>,
}

impl TargetSession {
    pub fn new() -> Result<TargetSession, Refusal> {
        let rng = SystemRandom::new();
        let private = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| Refusal::Unavailable)?;
        let public = private
            .compute_public_key()
            .map_err(|_| Refusal::Unavailable)?
            .as_ref()
            .to_vec();
        Ok(TargetSession { private, public })
    }

    pub fn public(&self) -> &[u8] {
        &self.public
    }

    /// Consumes the private half in one X25519 agreement with `peer` and
    /// hands the shared secret to `f`. A low-order `peer` (an all-zero shared
    /// secret) is refused. Used by the sync transport (ADR 0041).
    pub(super) fn agree<R>(self, peer: &[u8], f: impl FnOnce(&[u8]) -> R) -> Result<R, Refusal> {
        agreement::agree_ephemeral(
            self.private,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, peer),
            |s| (s.iter().any(|b| *b != 0)).then(|| f(s)),
        )
        .ok()
        .flatten()
        .ok_or(Refusal::Unavailable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveReport {
    pub id: [u8; 16],
    pub new_incarnation: u64,
    pub vault_counter: u64,
    /// Entries whose data ciphertext authenticated under the moved key.
    pub entries_verified: usize,
    /// Send to the source's `migrate_erase`.
    pub activation_receipt: Vec<u8>,
}

fn receipt_body(id: &[u8; 16], digest: &[u8; 32], incarnation: u64, entries: usize) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::bytes(id),
        codec::bytes(digest),
        codec::uint(incarnation),
        codec::uint(entries as u64),
    ]))
}

fn signed(mac: &[u8; 32], domain: &[u8], body: Vec<u8>) -> Vec<u8> {
    let t = tag(mac, domain, &body);
    let mut out = body;
    out.extend_from_slice(&t);
    out
}

/// Verifies `receipt` and returns (digest, incarnation, entries).
fn open_receipt(
    mac: &[u8; 32],
    domain: &[u8],
    id: &[u8; 16],
    receipt: &[u8],
) -> Result<([u8; 32], u64, usize), Refusal> {
    if receipt.len() <= TAG_LEN || receipt.len() > MAX_RECEIPT {
        return Err(mismatch());
    }
    let (body, t) = receipt.split_at(receipt.len() - TAG_LEN);
    if !tag_ok(mac, domain, body, t) {
        return Err(mismatch());
    }
    let value = codec::decode_canonical(body, MAX_RECEIPT).map_err(|_| mismatch())?;
    let mut f = codec::Fields::new(&value).map_err(|_| mismatch())?;
    let rid: [u8; 16] = f.fixed().map_err(|_| mismatch())?;
    let digest: [u8; 32] = f.fixed().map_err(|_| mismatch())?;
    let inc = f.u64().map_err(|_| mismatch())?;
    let n = f.u64().map_err(|_| mismatch())?;
    f.finish().map_err(|_| mismatch())?;
    if rid != *id {
        return Err(mismatch());
    }
    Ok((digest, inc, n as usize))
}

impl Inner {
    #[cfg(test)]
    fn crash_at(&self, point: &str) -> Result<(), Refusal> {
        if self.cfg.migration_crash == Some(point) {
            return Err(Refusal::Unavailable);
        }
        Ok(())
    }

    #[cfg(not(test))]
    fn crash_at(&self, _point: &str) -> Result<(), Refusal> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn mig_commit(
        &mut self,
        uid: u32,
        action: AuditAction,
        kind: u8,
        id: [u8; 16],
        counter: u64,
        hash: [u8; 32],
        peer: [u8; 32],
        now: u64,
    ) -> Result<(), Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let mut meta = Meta::new(
            uid,
            action,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED_DEVELOPMENT_RESET,
        );
        meta.detail = hash;
        self.commit(
            Event::MigrationStep {
                time: now,
                kind,
                id,
                counter,
                hash,
                peer,
            },
            Some(meta),
        )
    }

    fn fenced_id(&self) -> Result<[u8; 16], Refusal> {
        match self.migration {
            MigState::Fenced(id) => Ok(id),
            _ => Err(mismatch()),
        }
    }
}

impl Runtime {
    /// What the store is in a migration.
    pub fn migration_standing(&self) -> Result<MigrationStanding, Refusal> {
        let g = self.guard()?;
        Ok(match g.migration {
            MigState::None => MigrationStanding::None,
            MigState::Fenced(_) => MigrationStanding::Fenced,
            MigState::Erased(..) => MigrationStanding::Erased,
            MigState::Incoming(_) => MigrationStanding::Incoming,
        })
    }

    /// Source, step 1: fences the store. Administrators only. Refused while
    /// any denial stands, in team mode, with a Tier 2 or rotating secret, or
    /// when the store is not `Normal`.
    pub fn migrate_begin(&self, uid: u32) -> Result<BeginReceipt, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        g.vault_ready()?;
        if !g.denied.is_empty() {
            return Err(Refusal::Denied);
        }
        if g.policy.as_ref().is_some_and(|p| p.mode == Mode::Team)
            || g.vault.as_ref().is_some_and(|v| v.team.is_some())
        {
            return Err(Refusal::QuorumRequired);
        }
        let now = g.now()?;
        let bytes = vault::read_file(&g.cfg.dir.join(VAULT_FILE)).map_err(vf)?;
        let (v, hash) = {
            let seal = g.seal.as_ref().expect("checked");
            Vault::decode(&bytes, seal).map_err(vf)?
        };
        if v != *g.vault.as_ref().expect("checked") {
            g.vault_poisoned = true;
            return Err(vf(VaultFault::Tampered));
        }
        v.migratable().map_err(vf)?;
        let id = random16()?;
        g.mig_commit(
            uid,
            AuditAction::MigrationBegin,
            MIGRATION_BEGUN,
            id,
            v.counter,
            hash,
            [0; 32],
            now,
        )?;
        g.migration = MigState::Fenced(id);
        g.crash_at("begin_after_journal")?;
        Ok(BeginReceipt {
            id,
            counter: v.counter,
            manifest_hash: hash,
            expires_at: now.saturating_add(ENROLLMENT_TOKEN_TTL_SECS),
        })
    }

    /// Source, while fenced: the begin receipt again, if the first answer was
    /// lost in a crash. It is recomputed from the committed vault.
    /// The expiry is not journaled, so a recomputed receipt gets a new window.
    pub fn migrate_begin_receipt(&self, uid: u32) -> Result<BeginReceipt, Refusal> {
        let g = self.guard()?;
        let now = g.now()?;
        g.require_admin(uid)?;
        let id = g.fenced_id()?;
        g.vault_ready()?;
        let v = g.vault.as_ref().expect("checked");
        let (_, hash) = v.encode(g.seal.as_ref().expect("checked")).map_err(vf)?;
        Ok(BeginReceipt {
            id,
            counter: v.counter,
            manifest_hash: hash,
            expires_at: now.saturating_add(ENROLLMENT_TOKEN_TTL_SECS),
        })
    }

    /// Source, step 2: the bundle for the target whose one-time public key is
    /// `target_public`. May be called again with a new key while fenced.
    pub fn migrate_export(&self, uid: u32, target_public: &[u8]) -> Result<Vec<u8>, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        let id = g.fenced_id()?;
        g.vault_ready()?;
        if !g.denied.is_empty() {
            return Err(Refusal::Denied);
        }
        let now = g.now()?;
        let vault = g.vault.clone().expect("checked");
        let (_, hash) = {
            let seal = g.seal.as_ref().expect("checked");
            vault.encode(seal).map_err(vf)?
        };
        let rng = SystemRandom::new();
        let private = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| Refusal::Unavailable)?;
        let sender_public = private
            .compute_public_key()
            .map_err(|_| Refusal::Unavailable)?
            .as_ref()
            .to_vec();
        let keys = agreement::agree_ephemeral(
            private,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, target_public),
            |s| derive(s, &id),
        )
        .map_err(|_| mismatch())?;
        write_key(&g.cfg.dir, &keys.mac)?;
        g.crash_at("export_after_key")?;
        g.mig_commit(
            uid,
            AuditAction::MigrationExport,
            MIGRATION_EXPORTED,
            id,
            vault.counter,
            hash,
            peer_digest(target_public),
            now,
        )?;
        let header = MigrationHeader {
            id,
            store_id: vault.store_id,
            source_incarnation: vault.incarnation,
            source_counter: vault.counter,
            source_hash: hash,
            content_digest: vault.content_digest(),
            sender_public,
            expires_at: now.saturating_add(ENROLLMENT_TOKEN_TTL_SECS),
        };
        let body = {
            let seal = g.seal.as_ref().expect("checked");
            vault
                .export_migration(seal, &keys.aead, &header)
                .map_err(vf)?
        };
        let mut out = BUNDLE_MAGIC.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(&tag(&keys.mac, b"ccsd-migration-bundle-v1\0", &body));
        #[cfg(test)]
        if g.cfg.defeat_migration_erase_first {
            // The defeat run: erase before anything verified the copy.
            g.mig_commit(
                uid,
                AuditAction::MigrationErase,
                MIGRATION_ERASED,
                id,
                vault.counter,
                vault.content_digest(),
                [0; 32],
                now,
            )?;
            g.migration = MigState::Erased(id, vault.content_digest());
            let _ = finish_erase(&g.cfg);
            g.vault = None;
            g.seal = None;
        }
        Ok(out)
    }

    /// Source, step 4: crypto-erases the secrets after the target's activation
    /// receipt verifies. Returns the erase receipt for the target.
    pub fn migrate_erase(&self, uid: u32, activation_receipt: &[u8]) -> Result<Vec<u8>, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        let id = g.fenced_id()?;
        g.vault_ready()?;
        if !g.denied.is_empty() {
            // A denial after the fence would not reach the target.
            return Err(Refusal::Denied);
        }
        let now = g.now()?;
        let mac = read_key(&g.cfg.dir)?;
        let vault = g.vault.clone().expect("checked");
        let digest = vault.content_digest();
        let (d, inc, n) = open_receipt(&mac, DOMAIN_RECEIVED, &id, activation_receipt)?;
        if d != digest || inc != vault.incarnation + 1 || n != vault.live_entries() {
            return Err(mismatch());
        }
        g.mig_commit(
            uid,
            AuditAction::MigrationErase,
            MIGRATION_ERASED,
            id,
            vault.counter,
            digest,
            [0; 32],
            now,
        )?;
        g.migration = MigState::Erased(id, digest);
        g.vault = None;
        g.seal = None;
        // The keys the vault held leave memory too (ADR 0040).
        g.unload_signing_keys();
        g.crash_at("erase_after_journal")?;
        let erased = finish_erase(&g.cfg);
        g.crash_at("erase_after_vault")?;
        if erased.is_err() {
            g.audit_erase(uid, OUTCOME_ERASE_INCOMPLETE, digest)?;
            return Err(vf(VaultFault::EraseIncomplete));
        }
        Ok(signed(
            &mac,
            DOMAIN_ERASED,
            receipt_body(&id, &digest, inc, n),
        ))
    }

    /// Source, after step 4: the erase receipt again, if the first answer was
    /// lost in a crash. The journal holds the digest and the MAC key stays.
    pub fn migrate_erase_receipt(
        &self,
        uid: u32,
        activation_receipt: &[u8],
    ) -> Result<Vec<u8>, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        let MigState::Erased(id, digest) = g.migration else {
            return Err(mismatch());
        };
        let mac = read_key(&g.cfg.dir)?;
        let (d, inc, n) = open_receipt(&mac, DOMAIN_RECEIVED, &id, activation_receipt)?;
        if d != digest {
            return Err(mismatch());
        }
        // The receipt says the old secrets are gone: retry what a failed erase
        // left, and issue it only when the revoke is observed.
        if finish_erase(&g.cfg).is_err() {
            g.audit_erase(uid, OUTCOME_ERASE_INCOMPLETE, digest)?;
            return Err(vf(VaultFault::EraseIncomplete));
        }
        Ok(signed(
            &mac,
            DOMAIN_ERASED,
            receipt_body(&id, &digest, inc, n),
        ))
    }

    /// Resumes a fenced source. It cannot follow an erase, and no target
    /// activates without the erase, so no two writers can result.
    pub fn migrate_abort(&self, uid: u32) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        let id = g.fenced_id()?;
        let now = g.now()?;
        let counter = g.vault.as_ref().map_or(0, |v| v.counter);
        g.mig_commit(
            uid,
            AuditAction::MigrationAbort,
            MIGRATION_ABORTED,
            id,
            counter,
            [0; 32],
            [0; 32],
            now,
        )?;
        g.migration = MigState::None;
        let _ = fs::remove_file(g.cfg.dir.join(KEY_FILE));
        Ok(())
    }

    /// Target, step 3. `cfg` names an empty directory and the target's own
    /// seal: under `cfg.seal_service` a new service instance registered for
    /// the store at incarnation + 1 (ADR 0022 item 7, feature
    /// `ccsd-software-seal-retired`), so the target keeps no KEK. Otherwise
    /// the target's own software KEK in `cfg.kek_dir`. The store keeps the
    /// source's store ID and starts as incarnation + 1. It serves nothing until
    /// `migrate_activate`.
    pub fn migrate_receive(
        cfg: Config,
        uid: u32,
        bundle: &[u8],
        session: TargetSession,
        begin: &BeginReceipt,
    ) -> Result<(Runtime, ReceiveReport), Refusal> {
        if !cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let occupied = [
            cfg.journal_path(),
            cfg.latch_path(),
            cfg.dir.join(VAULT_FILE),
            cfg.dir.join(VAULT_NEW_FILE),
            cfg.dir.join(KEY_FILE),
            cfg.dir.join(operator_seal::INSTANCE_FILE),
        ];
        if occupied.iter().any(|p| p.exists()) {
            return Err(vf(VaultFault::TargetNotEmpty));
        }
        let software = match cfg.seal_service {
            None => Some(SoftwareSeal::open(&cfg.kek_dir).map_err(|e| vf(VaultFault::Seal(e)))?),
            Some(_) => None,
        };
        if bundle.len() < 12 + TAG_LEN || &bundle[..8] != BUNDLE_MAGIC {
            return Err(vf(VaultFault::Corrupt));
        }
        let blen = u32::from_le_bytes(bundle[8..12].try_into().expect("4")) as usize;
        if bundle.len() != 12 + blen + TAG_LEN {
            return Err(vf(VaultFault::Corrupt));
        }
        let body = &bundle[12..12 + blen];
        let header = Vault::migration_header(body).map_err(vf)?;
        if header.id != begin.id
            || header.source_counter != begin.counter
            || header.source_hash != begin.manifest_hash
            || header.store_id != cfg.store_id
        {
            return Err(mismatch());
        }
        // The token is spent after its expiry, whichever copy says so. The
        // bundle's copy is MAC covered. Nothing is written before this check.
        let now = (cfg.clock)();
        #[cfg(any(test, feature = "test-defeat-enrollment-expiry"))]
        let skip = cfg.defeat_enrollment_expiry;
        #[cfg(not(any(test, feature = "test-defeat-enrollment-expiry")))]
        let skip = false;
        if !skip && (now > header.expires_at || now > begin.expires_at) {
            return Err(vf(VaultFault::EnrollmentTokenExpired));
        }
        let keys = agreement::agree_ephemeral(
            session.private,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, &header.sender_public),
            |s| derive(s, &header.id),
        )
        .map_err(|_| mismatch())?;
        if !tag_ok(
            &keys.mac,
            b"ccsd-migration-bundle-v1\0",
            body,
            &bundle[12 + blen..],
        ) {
            return Err(vf(VaultFault::Tampered));
        }
        // The bundle verified. Under the service the target's instance is
        // registered only now, for the incarnation the import gives the store,
        // as a restore's is (ADR 0029). The instance file is removed again if
        // the service refuses, so the target directory stays empty.
        let seal: DynSeal = match (software, &cfg.seal_service) {
            (Some(s), _) => Box::new(s),
            (None, Some(sock)) => {
                let inc = header
                    .source_incarnation
                    .checked_add(1)
                    .ok_or(vf(VaultFault::Corrupt))?;
                let registered = operator_seal::load_instance(&cfg.dir, true)
                    .and_then(|id| OperatorSeal::connect_peer(sock, id, &cfg.seal_peer))
                    .and_then(|s| s.register(cfg.store_id, inc).map(|_| s));
                match registered {
                    Ok(s) => Box::new(s),
                    Err(e) => {
                        let _ = fs::remove_file(cfg.dir.join(operator_seal::INSTANCE_FILE));
                        return Err(vf(VaultFault::Seal(e)));
                    }
                }
            }
            (None, None) => return Err(vf(VaultFault::NotInitialized)),
        };
        let (vault, header, verified) =
            Vault::import_migration(body, &keys.aead, seal.as_ref()).map_err(vf)?;
        let digest = vault.content_digest();
        let new_inc = vault.incarnation;
        let counter = vault.counter;
        // The target holds the MAC key before anything else of it exists.
        write_key(&cfg.dir, &keys.mac)?;
        let rt = Runtime::bootstrap_with(cfg.clone(), new_inc)?;
        {
            let mut g = rt.guard()?;
            g.crash_at("receive_after_bootstrap")?;
            let now = g.now()?;
            g.mig_commit(
                uid,
                AuditAction::MigrationReceive,
                MIGRATION_RECEIVED,
                header.id,
                header.source_counter,
                header.source_hash,
                [0; 32],
                now,
            )?;
            g.migration = MigState::Incoming(header.id);
            g.crash_at("receive_after_received")?;
            g.seal = Some(seal);
            g.commit_vault(
                vault,
                VAULT_RESTORE,
                AuditAction::MigrationReceive,
                uid,
                OUTCOME_ALLOWED_DEVELOPMENT_RESET,
                now,
            )?;
            g.crash_at("receive_after_vault")?;
        }
        // No clean-shutdown marker: the reopened store starts reconcile-required.
        drop(rt);
        let (rt, _) = Runtime::open(cfg)?;
        let receipt = signed(
            &keys.mac,
            DOMAIN_RECEIVED,
            receipt_body(&header.id, &digest, new_inc, verified),
        );
        Ok((
            rt,
            ReceiveReport {
                id: header.id,
                new_incarnation: new_inc,
                vault_counter: counter,
                entries_verified: verified,
                activation_receipt: receipt,
            },
        ))
    }

    /// Target, after step 3: the activation receipt again, if the first answer
    /// was lost in a crash.
    pub fn migrate_receipt(&self, uid: u32) -> Result<Vec<u8>, Refusal> {
        let g = self.guard()?;
        g.require_admin(uid)?;
        let MigState::Incoming(id) = g.migration else {
            return Err(mismatch());
        };
        g.vault_ready()?;
        let v = g.vault.as_ref().expect("checked");
        let mac = read_key(&g.cfg.dir)?;
        Ok(signed(
            &mac,
            DOMAIN_RECEIVED,
            receipt_body(&id, &v.content_digest(), v.incarnation, v.live_entries()),
        ))
    }

    /// Target, step 5: activates after the source's erase receipt verifies. The
    /// store stays `ReconcileRequired` until a responder confirms.
    pub fn migrate_activate(&self, uid: u32, erase_receipt: &[u8]) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        let MigState::Incoming(id) = g.migration else {
            return Err(mismatch());
        };
        g.vault_ready()?;
        let (digest, counter, n) = {
            let v = g.vault.as_ref().expect("checked");
            (v.content_digest(), v.counter, v.live_entries())
        };
        let mac = read_key(&g.cfg.dir)?;
        let (d, _, en) = open_receipt(&mac, DOMAIN_ERASED, &id, erase_receipt)?;
        if d != digest || en != n {
            return Err(mismatch());
        }
        let now = g.now()?;
        g.mig_commit(
            uid,
            AuditAction::MigrationActivate,
            MIGRATION_ACTIVATED,
            id,
            counter,
            digest,
            [0; 32],
            now,
        )?;
        g.migration = MigState::None;
        g.crash_at("activate_after_journal")?;
        let _ = fs::remove_file(g.cfg.dir.join(KEY_FILE));
        Ok(())
    }
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "migration_erase_tests.rs"]
mod erase_tests;
