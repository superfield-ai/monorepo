//! The runtime's side of durable code-signing keys (ADR 0040): create, import,
//! public, delete, the load at start, and the audit records of release
//! manifest signing. The vault holds the key, and every change is one
//! journaled vault commit with its audit record.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use zeroize::Zeroizing;

use super::*;
use crate::journal::{VAULT_IMPORT, VAULT_RETIRE};
use crate::keys::random_signing_key;
use crate::signing_keys::{self, SigningKeyFault, TIER};
use crate::typed_sign::{AuditRefused, ReleaseAudit};
use ccsd_protocol::{KeyId, PUBLIC_KEY_LEN};
use p256::ecdsa::SigningKey;
use sha2::{Digest, Sha256};

fn vf(f: VaultFault) -> Refusal {
    Refusal::Vault(f)
}

fn sf(f: SigningKeyFault) -> Refusal {
    Refusal::SigningKey(f)
}

/// SHA-256 of the public key, the detail of a key change record.
fn change_detail(key: &SigningKey) -> [u8; 32] {
    Sha256::digest(crate::keys::public_key(key)).into()
}

/// Most refusal records of action 114 one UID writes in one window (ADR 0040).
const REFUSALS_PER_UID: u32 = 32;
/// Most refusal records of action 114 all UIDs write in one window.
const REFUSALS_TOTAL: u32 = 256;
/// The window, in seconds.
const REFUSAL_WINDOW_SECS: u64 = 60;

/// The pending counts a refused clean stop kept, in the store directory
/// (ADR 0040): a header, the audit stream epoch it was written in, and one
/// line `uid count window_start` for each UID.
pub(super) const PENDING_FILE: &str = "signing.pending";
const PENDING_HEADER: &str = "ccsd-signing-pending 1";
/// Longest file read.
const MAX_PENDING_BYTES: u64 = 1 << 20;

/// The counts [`PENDING_FILE`] holds.
#[derive(Default)]
pub(super) struct Pending {
    epoch: u64,
    /// UID, count and window start.
    counts: Vec<(u32, u64, u64)>,
}

/// One written summary record.
pub(super) struct Summary {
    uid: u32,
    start: u64,
    epoch: u64,
}

impl Summary {
    /// A summary of a removed record, from a compaction's saved state.
    pub(super) fn from_parts(uid: u32, start: u64, epoch: u64) -> Summary {
        Summary { uid, start, epoch }
    }

    pub(super) fn parts(&self) -> (u32, u64, u64) {
        (self.uid, self.start, self.epoch)
    }

    /// The summary `rec` is, if it is one.
    pub(super) fn of(rec: &AuditRecord) -> Option<Summary> {
        let summary = rec.action == AuditAction::ReleaseManifestSign as u8
            && rec.outcome == OUTCOME_DENIED_BASE + code_map::REFUSALS_SUPPRESSED;
        summary.then(|| Summary {
            uid: rec.principal_uid,
            start: u64::from_be_bytes(rec.detail[8..16].try_into().expect("8 bytes")),
            epoch: rec.stream_epoch,
        })
    }
}

fn parse_pending(text: &str) -> Option<Pending> {
    let mut lines = text.strip_suffix('\n')?.split('\n');
    if lines.next()? != PENDING_HEADER {
        return None;
    }
    let epoch = lines.next()?.parse().ok()?;
    let counts = lines
        .map(|l| {
            let mut f = l.split(' ');
            let uid = f.next()?.parse().ok()?;
            let count = f.next()?.parse().ok()?;
            let start = f.next()?.parse().ok()?;
            f.next().is_none().then_some((uid, count, start))
        })
        .collect::<Option<_>>()?;
    Some(Pending { epoch, counts })
}

/// Reads the kept counts of the store in `dir`, none when there is no file. A
/// file that does not parse refuses the start.
pub(super) fn read_pending(dir: &Path) -> Result<Pending, Refusal> {
    use std::io::Read;
    let mut text = String::new();
    match std::fs::File::open(dir.join(PENDING_FILE)) {
        Ok(f) => f
            .take(MAX_PENDING_BYTES)
            .read_to_string(&mut text)
            .map_err(|_| Refusal::Unavailable)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Pending::default()),
        Err(_) => return Err(Refusal::Unavailable),
    };
    parse_pending(&text).ok_or_else(|| {
        eprintln!("ccsd: {PENDING_FILE} in {} does not parse", dir.display());
        Refusal::Unavailable
    })
}

/// What one UID wrote and what it was refused without a record, this window.
struct UidWindow {
    start: u64,
    written: u32,
    suppressed: u64,
}

/// State of the bounds on release manifest refusal records, and the entries
/// already reported unreadable. In memory only (ADR 0040).
#[derive(Default)]
pub(super) struct SigningAudit {
    uids: BTreeMap<u32, UidWindow>,
    all_start: u64,
    all_written: u32,
    unreadable: HashSet<String>,
    /// The UIDs whose pending count [`PENDING_FILE`] holds with no summary
    /// record yet. The file is removed when the last one is written.
    kept: BTreeSet<u32>,
    /// Test-only: how many vault entries were unsealed.
    #[cfg(test)]
    unseals: std::sync::atomic::AtomicUsize,
}

impl SigningAudit {
    #[cfg(test)]
    pub(crate) fn unseals(&self) -> usize {
        self.unseals.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The private key a vault entry holds.
fn open_key(inner: &Inner, path: &str) -> Result<SigningKey, Refusal> {
    #[cfg(test)]
    inner
        .signing_audit
        .unseals
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    #[cfg(any(test, feature = "test-unopenable-signing-key"))]
    if inner.cfg.unopenable_signing_key {
        return Err(vf(VaultFault::Tampered));
    }
    let vault = inner.vault.as_ref().expect("checked");
    let seal = inner.seal.as_ref().expect("checked");
    let entry = vault
        .signing_key(path)
        .ok_or(sf(SigningKeyFault::NoSuchKey))?;
    let scalar = vault.open_signing_key(seal, entry).map_err(vf)?;
    SigningKey::from_slice(&scalar).map_err(|_| vf(VaultFault::Corrupt))
}

impl Inner {
    /// The checks of a change, in order: administrator, state, denial.
    fn signing_key_admin(&self, uid: u32) -> Result<(), Refusal> {
        self.require_admin(uid)?;
        self.require_normal()?;
        if self.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        Ok(())
    }

    /// Remembers `keys` as a holder of this store's code-signing keys.
    fn hold_key_store(&mut self, keys: &KeyStore) {
        if !self.key_stores.iter().any(|k| k.same_keys(keys)) {
            self.key_stores.push(keys.share());
        }
    }

    /// Drops every code-signing key from memory. A migration erase calls it:
    /// the vault that held them is gone.
    pub(super) fn unload_signing_keys(&self) {
        self.key_stores
            .iter()
            .for_each(KeyStore::unload_all_code_signing);
    }

    /// Whether a loaded key store holds the code-signing key `name`, as `keys`
    /// or any store this runtime loaded keys into.
    fn loaded_id(&self, name: &str, keys: &KeyStore) -> Option<KeyId> {
        std::iter::once(keys)
            .chain(self.key_stores.iter())
            .find_map(|k| k.code_signing_key(name))
            .map(|(id, _)| id)
    }

    /// Refuses the key `id` when any active vault entry already holds it,
    /// loaded or not: two names for one key would stop the next start. A loaded
    /// key is compared in memory and never unsealed. An entry that cannot be
    /// opened is skipped and named once (ADR 0040), so it blocks nothing.
    fn require_new_key(&mut self, uid: u32, id: &KeyId, keys: &KeyStore) -> Result<(), Refusal> {
        let paths: Vec<String> = self
            .vault
            .as_ref()
            .expect("checked")
            .signing_keys()
            .map(|e| e.path.clone())
            .collect();
        for path in paths {
            let name = &path[crate::vault::SIGNING_KEY_PREFIX.len()..];
            let held = match self.loaded_id(name, keys) {
                Some(held) => held,
                None => match open_key(self, &path) {
                    Ok(k) => signing_keys::key_id(&crate::keys::public_key(&k)),
                    #[cfg(test)]
                    Err(r) if self.cfg.defeat_first_unreadable_stops => return Err(r),
                    Err(_) => {
                        self.note_unreadable(uid, &path);
                        continue;
                    }
                },
            };
            if held == *id {
                return Err(sf(SigningKeyFault::KeyAlreadyHeld));
            }
        }
        Ok(())
    }

    /// Logs the entry `path` that could not be opened, and writes one 115
    /// record for it, once per path in this process.
    pub(super) fn note_unreadable(&mut self, uid: u32, path: &str) {
        if !self.signing_audit.unreadable.insert(path.to_string()) {
            return;
        }
        eprintln!("ccsd: code-signing key {path} cannot be opened and is skipped");
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::SigningKeyChange,
            [0; 16],
            epoch,
            OUTCOME_DENIED_BASE + code_map::SIGNING_KEY_UNREADABLE,
        )
        .with_detail(Sha256::digest(path.as_bytes()).into());
        let time = (self.cfg.clock)().max(self.high_water);
        if self.commit(Event::AuditOnly { time }, Some(meta)).is_err() {
            // Not recorded: named again once the journal writes.
            self.signing_audit.unreadable.remove(path);
        }
    }

    /// Commits the new key `key` under `name`, then loads it.
    fn add_signing_key(
        &mut self,
        uid: u32,
        owner_uid: u32,
        name: &str,
        key: SigningKey,
        keys: &KeyStore,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), Refusal> {
        let path = signing_keys::vault_path(name).map_err(sf)?;
        if owner_uid == 0 {
            return Err(sf(SigningKeyFault::RootOwner));
        }
        if self.is_denied(&Scope::Principal(owner_uid)) {
            return Err(Refusal::Denied);
        }
        self.vault_ready()?;
        let vault = self.vault.as_ref().expect("checked");
        if vault.latest_active(&path).is_some() {
            return Err(sf(SigningKeyFault::NameTaken));
        }
        let id = signing_keys::key_id(&crate::keys::public_key(&key));
        self.require_new_key(uid, &id, keys)?;
        // A workload key under the same ID: never overwritten.
        if keys.holds(&id) {
            return Err(sf(SigningKeyFault::KeyAlreadyHeld));
        }
        self.hold_key_store(keys);
        let vault = self.vault.as_ref().expect("checked");
        let now = self.now()?;
        let scalar = Zeroizing::new(key.to_bytes());
        let (next, _) = vault
            .with_signing_key(
                self.seal.as_ref().expect("checked"),
                owner_uid,
                &path,
                &scalar,
                now,
            )
            .map_err(vf)?;
        let detail = change_detail(&key);
        self.commit_vault_keyed(
            next,
            VAULT_IMPORT,
            AuditAction::SigningKeyChange,
            uid,
            OUTCOME_ALLOWED,
            now,
            id,
            detail,
        )?;
        let public = keys
            .load_code_signing(id, owner_uid, name, key)
            .map_err(|_| Refusal::Unavailable)?;
        Ok((id, public))
    }

    /// Records a refused change under the caller's UID.
    fn audited_change<T>(&mut self, uid: u32, out: Result<T, Refusal>) -> Result<T, Refusal> {
        match out {
            Ok(v) => Ok(v),
            Err(r) => self.refuse(uid, AuditAction::SigningKeyChange, [0; 16], r),
        }
    }

    /// Whether core may sign a release manifest for `uid` now.
    fn release_admit(&mut self, uid: u32) -> Result<(), Refusal> {
        self.require_normal()?;
        if self.denied_store_wide() || self.is_denied(&Scope::Principal(uid)) {
            return Err(Refusal::Denied);
        }
        self.audit_gate()?;
        self.vault_ready()?;
        self.now().map(|_| ())
    }

    /// One action 114 record, with the key `key` in its id slot.
    fn release_record(
        &mut self,
        uid: u32,
        outcome: u16,
        key: KeyId,
        detail: [u8; 32],
    ) -> Result<(), Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(uid, AuditAction::ReleaseManifestSign, key, epoch, outcome)
            .with_detail(detail);
        let time = (self.cfg.clock)().max(self.high_water);
        self.commit(Event::AuditOnly { time }, Some(meta))
    }

    /// Writes the summary of `uid`'s unwritten refusals, 100 + code 127: the
    /// count and the window start, big-endian, in the first 16 bytes.
    fn release_summary(&mut self, uid: u32, count: u64, start: u64) -> Result<(), Refusal> {
        let mut detail = [0; 32];
        detail[..8].copy_from_slice(&count.to_be_bytes());
        detail[8..16].copy_from_slice(&start.to_be_bytes());
        self.release_record(
            uid,
            OUTCOME_DENIED_BASE + code_map::REFUSALS_SUPPRESSED,
            [0; 16],
            detail,
        )?;
        if self.signing_audit.kept.remove(&uid) && self.signing_audit.kept.is_empty() {
            self.remove_pending_file();
        }
        Ok(())
    }

    /// A file that stays names only counts the journal shows as written.
    fn remove_pending_file(&self) {
        let _ = std::fs::remove_file(self.cfg.dir.join(PENDING_FILE));
    }

    /// Takes up the counts a refused clean stop kept, except those `written`
    /// shows a later epoch recorded before this start.
    pub(super) fn load_pending_refusals(&mut self, pending: Pending, written: &[Summary]) {
        #[cfg(test)]
        if self.cfg.defeat_pending_refusals {
            return;
        }
        let mut any = false;
        for (uid, count, start) in pending.counts {
            any = true;
            let settled = written
                .iter()
                .any(|s| s.uid == uid && s.start == start && s.epoch > pending.epoch);
            if settled || count == 0 {
                continue;
            }
            self.signing_audit.uids.insert(
                uid,
                UidWindow {
                    start,
                    written: 0,
                    suppressed: count,
                },
            );
            self.signing_audit.kept.insert(uid);
        }
        if any && self.signing_audit.kept.is_empty() {
            self.remove_pending_file();
        }
    }

    /// Writes every pending count to [`PENDING_FILE`].
    pub(super) fn keep_pending_refusals(&mut self) {
        #[cfg(test)]
        if self.cfg.defeat_pending_refusals {
            return;
        }
        let mut text = format!("{PENDING_HEADER}\n{}\n", self.audit.epoch);
        let mut kept = BTreeSet::new();
        for (uid, w) in &self.signing_audit.uids {
            if w.suppressed > 0 {
                text.push_str(&format!("{uid} {} {}\n", w.suppressed, w.start));
                kept.insert(*uid);
            }
        }
        if kept.is_empty() {
            return;
        }
        let path = self.cfg.dir.join(PENDING_FILE);
        match crate::store_format::replace(&path, text.as_bytes()) {
            Ok(()) => self.signing_audit.kept = kept,
            Err(e) => eprintln!(
                "ccsd: the pending signing refusal counts of {} UIDs are not kept: {e}",
                kept.len()
            ),
        }
    }

    /// Ends `uid`'s window when it is over, writing its summary first.
    fn roll_refusal_window(&mut self, uid: u32, now: u64) {
        let over = self
            .signing_audit
            .uids
            .get(&uid)
            .is_some_and(|w| now >= w.start.saturating_add(REFUSAL_WINDOW_SECS));
        if !over {
            return;
        }
        let w = self.signing_audit.uids.remove(&uid).expect("checked");
        if w.suppressed > 0 && self.release_summary(uid, w.suppressed, w.start).is_err() {
            // Not written: the count stays with the next window.
            self.signing_audit.uids.insert(
                uid,
                UidWindow {
                    start: now,
                    written: 0,
                    suppressed: w.suppressed,
                },
            );
        }
    }

    /// Writes every pending summary, as a clean stop does. A failure leaves the
    /// count unwritten and is returned, after every summary was tried: the
    /// stop is refused.
    pub(super) fn flush_refusal_summaries(&mut self) -> Result<(), Refusal> {
        let mut wrote = Ok(());
        let pending: Vec<(u32, u64, u64)> = self
            .signing_audit
            .uids
            .iter()
            .filter(|(_, w)| w.suppressed > 0)
            .map(|(uid, w)| (*uid, w.suppressed, w.start))
            .collect();
        for (uid, count, start) in pending {
            match self.release_summary(uid, count, start) {
                Ok(()) => {
                    if let Some(w) = self.signing_audit.uids.get_mut(&uid) {
                        w.suppressed = 0;
                    }
                }
                Err(r) => wrote = wrote.and(Err(r)),
            }
        }
        wrote
    }

    /// Gives back the slot of a refusal record that was not written.
    fn refund_refusal_slot(&mut self, uid: u32) {
        let a = &mut self.signing_audit;
        a.all_written = a.all_written.saturating_sub(1);
        if let Some(w) = a.uids.get_mut(&uid) {
            w.written = w.written.saturating_sub(1);
        }
    }

    /// Whether `uid` may write one more refusal record now. A refusal that may
    /// not is counted for its summary.
    fn refusal_slot(&mut self, uid: u32, now: u64) -> bool {
        #[cfg(test)]
        if self.cfg.defeat_no_refusal_limit {
            return true;
        }
        let a = &mut self.signing_audit;
        if now >= a.all_start.saturating_add(REFUSAL_WINDOW_SECS) {
            a.all_start = now;
            a.all_written = 0;
        }
        let w = a.uids.entry(uid).or_insert(UidWindow {
            start: now,
            written: 0,
            suppressed: 0,
        });
        if w.written < REFUSALS_PER_UID && a.all_written < REFUSALS_TOTAL {
            w.written += 1;
            a.all_written += 1;
            true
        } else {
            w.suppressed += 1;
            false
        }
    }
}

impl Runtime {
    /// Unseals every code-signing key and loads it into `keys`. The daemon
    /// calls it once, before it serves. A key that cannot be opened is an
    /// error: nothing is served with a pinned key missing. Returns the count.
    pub fn load_signing_keys(&self, keys: &KeyStore) -> Result<usize, Refusal> {
        let mut g = self.guard()?;
        g.hold_key_store(keys);
        // No vault, or an erased shard: there is no key to load.
        if g.vault.is_none() {
            return Ok(0);
        }
        g.vault_ready()?;
        let found: Vec<(String, u32)> = g
            .vault
            .as_ref()
            .expect("checked")
            .signing_keys()
            .map(|e| (e.path.clone(), e.owner_uid))
            .collect();
        for (path, owner_uid) in &found {
            let key = match open_key(&g, path) {
                Ok(k) => k,
                Err(r) => {
                    // The start refusal names the entry (ADR 0040).
                    eprintln!("ccsd: code-signing key {path} cannot be opened: {r:?}");
                    return Err(match &r {
                        Refusal::Vault(f) => g.poison_vault(0, f),
                        _ => r,
                    });
                }
            };
            let name = &path[crate::vault::SIGNING_KEY_PREFIX.len()..];
            let id = signing_keys::key_id(&crate::keys::public_key(&key));
            keys.load_code_signing(id, *owner_uid, name, key)
                .map_err(|_| Refusal::Unavailable)?;
        }
        Ok(found.len())
    }

    /// Test-only: how many vault entries were unsealed so far.
    #[cfg(test)]
    pub(crate) fn unseal_count(&self) -> usize {
        self.inner.lock().unwrap().signing_audit.unseals()
    }

    /// Test-only: flips one ciphertext bit of the first active vault entry in
    /// memory, so that entry cannot be opened.
    #[cfg(test)]
    pub(crate) fn corrupt_first_vault_entry(&self) {
        let mut g = self.inner.lock().unwrap();
        g.vault
            .as_mut()
            .expect("a vault")
            .corrupt_first_ciphertext();
    }

    /// Makes a new P-256 code-signing key inside core. Administrators only.
    pub fn signing_key_create(
        &self,
        uid: u32,
        owner_uid: u32,
        name: &str,
        tier: u8,
        keys: &KeyStore,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), Refusal> {
        let mut g = self.guard()?;
        let out = g
            .signing_key_admin(uid)
            .and_then(|()| check_tier(tier))
            .and_then(|()| random_signing_key().map_err(|_| Refusal::Unavailable))
            .and_then(|key| g.add_signing_key(uid, owner_uid, name, key, keys));
        g.audited_change(uid, out)
    }

    /// Imports one PKCS#8 DER P-256 private key as a code-signing key.
    /// Administrators only.
    pub fn signing_key_import(
        &self,
        uid: u32,
        owner_uid: u32,
        name: &str,
        tier: u8,
        pkcs8: &[u8],
        keys: &KeyStore,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), Refusal> {
        let mut g = self.guard()?;
        let out = g
            .signing_key_admin(uid)
            .and_then(|()| check_tier(tier))
            .and_then(|()| signing_keys::parse_pkcs8(pkcs8).map_err(sf))
            .and_then(|key| g.add_signing_key(uid, owner_uid, name, key, keys));
        g.audited_change(uid, out)
    }

    /// The ID and public key of the code-signing key `name`, for its owner or
    /// an administrator. Any other peer is `Unauthorized`, whether or not the
    /// name exists.
    pub fn signing_key_public(
        &self,
        uid: u32,
        name: &str,
        keys: &KeyStore,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), Refusal> {
        let g = self.guard()?;
        let admin = g.cfg.admins.contains(&uid);
        let path = signing_keys::vault_path(name).map_err(sf)?;
        let owner = g
            .vault
            .as_ref()
            .and_then(|v| v.signing_key(&path))
            .map(|e| e.owner_uid);
        if !admin && owner != Some(uid) {
            return Err(Refusal::Unauthorized);
        }
        g.vault_ready()?;
        owner.ok_or(sf(SigningKeyFault::NoSuchKey))?;
        keys.code_signing_key(name)
            .ok_or(sf(SigningKeyFault::NoSuchKey))
    }

    /// Crypto-erases the code-signing key `name`. Administrators only.
    pub fn signing_key_delete(&self, uid: u32, name: &str, keys: &KeyStore) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let out = g.signing_key_admin(uid).and_then(|()| {
            let path = signing_keys::vault_path(name).map_err(sf)?;
            g.vault_ready()?;
            let key = open_key(&g, &path)?;
            let detail = change_detail(&key);
            let owner_uid = g
                .vault
                .as_ref()
                .and_then(|v| v.signing_key(&path))
                .map(|e| e.owner_uid)
                .ok_or(sf(SigningKeyFault::NoSuchKey))?;
            let now = g.now()?;
            let next = g
                .vault
                .as_ref()
                .expect("checked")
                .without_signing_key(&path)
                .map_err(vf)?;
            // Unloaded first: a commit that stops half way signs nothing.
            keys.unload_code_signing(name);
            let id = signing_keys::key_id(&crate::keys::public_key(&key));
            let committed = g.commit_vault_keyed(
                next,
                VAULT_RETIRE,
                AuditAction::SigningKeyChange,
                uid,
                OUTCOME_ALLOWED,
                now,
                id,
                detail,
            );
            // Nothing was journaled, so the vault still holds the key: load it
            // again. A poisoned vault means the journal took the delete.
            if committed.is_err() && !g.vault_poisoned {
                keys.load_code_signing(id, owner_uid, name, key)
                    .map_err(|_| Refusal::Unavailable)?;
            }
            committed
        });
        g.audited_change(uid, out)
    }
}

fn check_tier(tier: u8) -> Result<(), Refusal> {
    match tier {
        TIER => Ok(()),
        2 => Err(sf(SigningKeyFault::Tier2SigningCeremonyMissing)),
        _ => Err(sf(SigningKeyFault::UnsupportedTier)),
    }
}

impl ReleaseAudit for Runtime {
    fn admit(&self, uid: u32) -> Result<(), AuditRefused> {
        let mut g = self.guard().map_err(|r| AuditRefused::Runtime(r.code()))?;
        g.release_admit(uid)
            .map_err(|r| AuditRefused::Runtime(r.code()))
    }

    fn accepted(
        &self,
        uid: u32,
        key: KeyId,
        manifest: [u8; 32],
        sign: &mut dyn FnMut(),
    ) -> Result<(), AuditRefused> {
        let mut g = self.guard().map_err(|r| AuditRefused::Runtime(r.code()))?;
        // Checked again under the lock that writes the record.
        g.release_admit(uid)
            .map_err(|r| AuditRefused::Runtime(r.code()))?;
        let now = (g.cfg.clock)().max(g.high_water);
        g.roll_refusal_window(uid, now);
        // An accepted signature is never limited: it spends a version, and the
        // per-key budget bounds those.
        g.release_record(uid, OUTCOME_ALLOWED, key, manifest)
            .map_err(|_| AuditRefused::Unwritten)?;
        // Signed under the same lock, so no denial or stop returns between the
        // record and the signature. Lock order is the runtime, then the key
        // store, as in every key change. `sign` never calls the runtime.
        sign();
        drop(g);
        Ok(())
    }

    fn refused(
        &self,
        uid: u32,
        key: Option<KeyId>,
        code: u16,
        manifest: [u8; 32],
    ) -> Result<(), AuditRefused> {
        let mut g = self.guard().map_err(|r| AuditRefused::Runtime(r.code()))?;
        let now = (g.cfg.clock)().max(g.high_water);
        g.roll_refusal_window(uid, now);
        if g.refusal_slot(uid, now) {
            let wrote = g.release_record(
                uid,
                OUTCOME_DENIED_BASE + code,
                key.unwrap_or([0; 16]),
                manifest,
            );
            if wrote.is_err() {
                g.refund_refusal_slot(uid);
            }
            g.recorded(wrote)
                .map_err(|r| AuditRefused::Runtime(r.code()))?;
        }
        // The window's summary may be what could not be written.
        g.unfaulted().map_err(|r| AuditRefused::Runtime(r.code()))
    }
}
