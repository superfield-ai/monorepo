//! The encrypted secret vault (architecture §2, ADR 0005, ADR 0008).
//!
//! One file holds every secret version. Each version has its own random data
//! encryption key (DEK). The DEK encrypts the secret with XChaCha20-Poly1305.
//! The data's authenticated context is the store ID, the schema version, the
//! canonical path, the version, the tier, the owner, the provider and the entry
//! ID, so a ciphertext moved to another path, version, tier or owner fails to
//! open. A [`SealBackend`] wraps the DEK under a binding that also holds the
//! store incarnation. The file's manifest (every entry's metadata and wrapped
//! key) is covered by one sealed tag, so deleting, adding or reordering an
//! entry is detected even when no secret is opened.
//!
//! The vault file alone cannot tell a current copy from an old one. The
//! journal (see [`crate::runtime`]) records the vault's commit counter and
//! manifest hash before the file is replaced. Opening a vault whose counter or
//! hash differs from the journal is refused as rolled back or tampered. A
//! rollback of the vault and the journal together is not detectable without an
//! external checkpoint (ADR 0005), and this module does not claim otherwise.
//!
//! Nothing here returns a plaintext secret to a caller outside this crate:
//! [`Vault::open_entry`] is `pub(crate)` and is reached only through
//! [`crate::runtime::Runtime::release_to_broker`], which applies policy,
//! session state, denial and audit first. Provider roots are never written to
//! the journal, the latch, the audit chain or any log. Only ciphertext reaches
//! the disk.
//!
//! Tier 2 (shared custody) is sealed to a quorum-held public key, never to the
//! software KEK (`vault_quorum.rs`). Core cannot open a Tier 2 entry. A Tier 2
//! import without a configured quorum key is refused by name.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::codec::{self, CodecError, Fields};
use crate::seal::{self, Binding, SealBackend, SealError, UnsealAuth, AEAD_NONCE_LEN, KEY_LEN};

/// The paths of durable code-signing keys (ADR 0040). Only
/// [`crate::signing_keys`] writes, erases or opens them.
pub(crate) const SIGNING_KEY_PREFIX: &str = "/ccsd/signing-keys/";
/// The provider identity of those entries. No broker serves it.
pub(crate) const SIGNING_KEY_PROVIDER: &str = "ccsd-signing-key";

fn reserved(path: &str) -> bool {
    path.starts_with(SIGNING_KEY_PREFIX)
}

pub const VAULT_FILE: &str = "vault.db";
pub const VAULT_NEW_FILE: &str = "vault.db.new";
const MAGIC: &[u8; 8] = b"CCSDVLT1";
const FORMAT: u64 = 1;
const SCHEMA: u64 = 1;
/// Most entries, including retired ones, in one vault. There is no compaction.
pub const MAX_ENTRIES: usize = 4096;
/// Longest secret value.
pub const MAX_SECRET_LEN: usize = 64 * 1024;
const MAX_FILE: usize = 16 * 1024 * 1024;
const MAX_NAME: usize = 128;
const ENTRY_DOMAIN: &str = "ccsd-vault-entry-v1";
const MANIFEST_DOMAIN: &[u8] = b"ccsd-vault-manifest-v1\0";
const MANIFEST_KEY_ID: [u8; 16] = *b"ccsd-vault-manif";

/// Why a vault call failed. No variant carries secret bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultFault {
    /// The runtime has no vault. Initialize one first.
    NotInitialized,
    /// A vault already exists.
    Exists,
    /// The journal records a vault but the file is gone.
    Missing,
    /// Not a vault file, or not in canonical form.
    Corrupt,
    /// A tag, ciphertext or wrapped key failed authentication, or the file does
    /// not match the journal's hash for its counter.
    Tampered,
    /// The vault is older than the journal says it must be.
    RolledBack,
    WrongStore,
    /// The vault belongs to another life of the store.
    WrongIncarnation,
    Seal(SealError),
    Full,
    TooLarge,
    BadName,
    NoSuchSecret,
    /// A new version of a path must keep its owner.
    OwnerMismatch,
    /// A first import named a path that already holds an active version. The
    /// operator replaces it only by saying so (`ccsd-ctl vault import
    /// --replace`).
    AlreadyImported,
    /// A new version of a path must keep its tier (ADR 0008: re-tiering needs
    /// its own authority, which does not exist yet).
    TierChange,
    /// Tier 2 shared custody is not implemented.
    UnsupportedTier,
    /// A vault operation failed to authenticate earlier. Restart verifies again.
    Poisoned,
    /// The backup is older than the external checkpoint.
    StaleBackup,
    /// Restore needs fencing evidence for the old writer.
    FencingRequired,
    /// This kind of evidence or profile is not implemented.
    Unsupported,
    /// Restore needs an empty target directory.
    TargetNotEmpty,
    /// Disk failure. Nothing was acknowledged.
    Io,
    /// The shard is fenced for a migration, or is a migration's target that
    /// is not yet activated. It serves nothing (ADR 0019).
    Migrating,
    /// The shard's secrets were crypto-erased after a migration (ADR 0019).
    Erased,
    /// A migration call out of sequence, or a bundle or receipt that does not
    /// match the migration it names.
    MigrationMismatch,
    /// The enrollment token (begin receipt and bundle) is past its expiry
    /// (ADR 0019). The target stays empty. Begin the migration again.
    EnrollmentTokenExpired,
    /// A seal migration left old key material that has not been erased yet
    /// (ADR 0026). Erase it after the restore drill before the next one.
    SealRetirePending,
    /// The store was opened by `ccsd --migrate-from-software-kek`: it serves
    /// only `seal migrate` to a seal service and `seal erase-retired`. Restart
    /// it with `--seal-service` once the KEK is erased (feature
    /// `ccsd-software-seal-retired`).
    MigrateOnly,
    /// There is no retired seal material to erase.
    NothingToRetire,
    /// A migration or rotation of a vault that the operator seal service
    /// already seals is refused by name (ADR 0029): moving back to a software
    /// KEK is not built. `rotate-kek` on such a vault is the rewrap to the
    /// service's staged KEK (ADR 0037).
    OperatorSealMigration,
    /// A restore under `--seal-service` needs the old store's service
    /// instance to open the backup (ADR 0029).
    PriorSealRequired,
    /// No checkpoint could be read from the external store, or the one read
    /// is stale or forged. A restore that needs one is refused (ADR 0031).
    CheckpointUnavailable,
    /// A hardened restore takes freshness from the external checkpoint only.
    FreshnessRequired,
    /// The vault committed but its checkpoint was not published. A backup is
    /// refused until it is (ADR 0031).
    CheckpointUnpublished,
    /// A crypto-erase did not finish: the operator seal service did not
    /// confirm the revoke, or a secret file could not be removed (ADR 0019).
    /// The store stays in the erased state and no erase receipt is issued.
    /// `migrate_erase_receipt` retries.
    EraseIncomplete,
}

impl From<SealError> for VaultFault {
    fn from(e: SealError) -> Self {
        VaultFault::Seal(e)
    }
}

impl From<io::Error> for VaultFault {
    fn from(_: io::Error) -> Self {
        VaultFault::Io
    }
}

impl From<CodecError> for VaultFault {
    fn from(_: CodecError) -> Self {
        VaultFault::Corrupt
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryState {
    Active = 1,
    /// Crypto-erased: the wrapped key and ciphertext are gone.
    Retired = 2,
    /// A rotation's staged new version (ADR 0007). It holds a sealed value and
    /// is never issued, released or returned by `latest_active`, until one
    /// atomic commit makes it `Active`. A vault file with this state is not
    /// readable by an older build (format 1 files without it stay readable).
    Candidate = 3,
    /// The version a completed activation replaced. It is never issued. Its
    /// key is kept until the provider confirms the retirement, then erased.
    Retiring = 4,
}

impl EntryState {
    /// The states whose entry holds a wrapped key and a ciphertext.
    fn holds_key(self) -> bool {
        self != EntryState::Retired
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: [u8; 16],
    pub path: String,
    pub version: u64,
    pub tier: u8,
    pub owner_uid: u32,
    pub provider: String,
    pub state: EntryState,
    pub created: u64,
    /// Who approved a Tier 2 entry's custody: 1 software, 2 hardware, and 0
    /// for a Tier 0 or Tier 1 entry. Encoded only for Tier 2.
    pub approver_tier: u8,
    wrapped_dek: Vec<u8>,
    nonce: [u8; AEAD_NONCE_LEN],
    ciphertext: Vec<u8>,
}

// Ciphertext is not secret, but the entry is never formatted wholesale.
impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("tier", &self.tier)
            .finish_non_exhaustive()
    }
}

/// Metadata of one secret version. Never holds a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretInfo {
    pub path: String,
    pub version: u64,
    pub tier: u8,
    pub owner_uid: u32,
    pub provider: String,
    pub state: EntryState,
    pub created: u64,
    /// See [`Entry::approver_tier`].
    pub approver_tier: u8,
}

/// The team state a restore carries into the next incarnation (ADR 0001,
/// ADR 0005). It rides inside the sealed manifest, so a backup of a team store
/// cannot be restored without it and the manifest tag covers it. An absent
/// anchor encodes as the six-field body that existed before, byte for byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamAnchor {
    /// The canonical roster.
    pub roster: Vec<u8>,
    /// The canonical governing policy, present only while that policy is a
    /// team policy.
    pub policy: Option<Vec<u8>>,
}

/// Longest roster or policy the anchor holds.
const MAX_ANCHOR_PART: usize = 1024 * 1024;

/// Where a synced path came from (ADR 0041). It rides in the sealed manifest,
/// so a backup, a restore, a seal migration and a KEK rotation keep it, and the
/// manifest tag covers it. Names and versions only, never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub source_store: [u8; 16],
    pub source_incarnation: u64,
    pub source_version: u64,
    /// The source retired the path, or this store retired it locally.
    pub retired: bool,
    /// The incarnation of this store at the last sync that confirmed the
    /// path. A restore raises the incarnation, so a synced entry is held
    /// until a sync confirms it again.
    pub synced_incarnation: u64,
    /// The vault counter of the commit that last installed or retired it.
    pub changed_at: u64,
}

/// Provenance state on disk.
const PROVENANCE_ACTIVE: u64 = 1;
const PROVENANCE_RETIRED: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vault {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    /// Commit counter. 0 for a new vault, +1 per committed change.
    pub counter: u64,
    pub kek_epoch: u64,
    entries: Vec<Entry>,
    /// The team roster and policy the store held at the last team change or
    /// vault creation. `None` for a store that never had a roster.
    pub team: Option<TeamAnchor>,
    /// Provenance of each synced path (ADR 0041), empty for a store that never
    /// imported a sync. An empty table encodes as nothing, so such a vault's
    /// bytes are as before.
    pub provenance: std::collections::BTreeMap<String, Provenance>,
}

pub(crate) fn valid_provider(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn random16() -> Result<[u8; 16], VaultFault> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| VaultFault::Seal(SealError::Unavailable))?;
    Ok(b)
}

impl Entry {
    fn data_aad(&self, store_id: &[u8; 16]) -> Vec<u8> {
        codec::encode(&codec::array(vec![
            codec::text(ENTRY_DOMAIN),
            codec::bytes(store_id),
            codec::uint(SCHEMA),
            codec::text(&self.path),
            codec::uint(self.version),
            codec::uint(u64::from(self.tier)),
            codec::uint(u64::from(self.owner_uid)),
            codec::text(&self.provider),
            codec::bytes(&self.id),
        ]))
    }

    fn encode(&self) -> ciborium::Value {
        use codec::{array, bytes, text, uint};
        let mut fields = vec![
            bytes(&self.id),
            text(&self.path),
            uint(self.version),
            uint(u64::from(self.tier)),
            uint(u64::from(self.owner_uid)),
            text(&self.provider),
            uint(self.state as u64),
            uint(self.created),
            bytes(&self.wrapped_dek),
            bytes(&self.nonce),
            bytes(&self.ciphertext),
        ];
        if self.tier == 2 {
            fields.push(uint(u64::from(self.approver_tier)));
        }
        array(fields)
    }

    fn decode(f: &mut Fields<'_>) -> Result<Entry, VaultFault> {
        let id = f.fixed()?;
        let path = f.text(MAX_NAME * 17)?.to_string();
        let version = f.u64()?;
        let tier = f.u8()?;
        let owner_uid = f.u32()?;
        let provider = f.text(MAX_NAME)?.to_string();
        let state = match f.u64()? {
            1 => EntryState::Active,
            2 => EntryState::Retired,
            3 => EntryState::Candidate,
            4 => EntryState::Retiring,
            _ => return Err(VaultFault::Corrupt),
        };
        let created = f.u64()?;
        let wrapped_dek = f.blob(4096)?.to_vec();
        let nonce = f.fixed()?;
        let ciphertext = f.blob(MAX_SECRET_LEN + 64)?.to_vec();
        let approver_tier = if tier == 2 { f.u8()? } else { 0 };
        if !crate::policy::is_valid_path(&path)
            || !valid_provider(&provider)
            || version == 0
            || tier > 2
            || (tier == 2 && !matches!(approver_tier, 1 | 2))
            || (state == EntryState::Retired && (!wrapped_dek.is_empty() || !ciphertext.is_empty()))
            || (state.holds_key() && (wrapped_dek.is_empty() || ciphertext.len() < 16))
        {
            return Err(VaultFault::Corrupt);
        }
        Ok(Entry {
            id,
            path,
            version,
            tier,
            owner_uid,
            provider,
            state,
            created,
            approver_tier,
            wrapped_dek,
            nonce,
            ciphertext,
        })
    }
}

fn manifest_hash(body: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(MANIFEST_DOMAIN);
    h.update(body);
    h.finalize().into()
}

impl Vault {
    pub fn empty(store_id: [u8; 16], incarnation: u64, kek_epoch: u64) -> Vault {
        Vault {
            store_id,
            incarnation,
            counter: 0,
            kek_epoch,
            entries: Vec::new(),
            team: None,
            provenance: Default::default(),
        }
    }

    /// Test-only: appends `n` active static secrets under `prefix` with no
    /// sealed value, to reach a sync cap without `n` commits.
    #[cfg(test)]
    pub(crate) fn pad_static(&mut self, prefix: &str, n: usize, owner_uid: u32) {
        for i in 0..n {
            self.entries.push(Entry {
                id: [(i % 251) as u8; 16],
                path: format!("{prefix}/k{i}"),
                version: 1,
                tier: 0,
                owner_uid,
                provider: "ccsd-static-release".into(),
                state: EntryState::Active,
                created: 0,
                approver_tier: 0,
                wrapped_dek: Vec::new(),
                nonce: [0; AEAD_NONCE_LEN],
                ciphertext: Vec::new(),
            });
        }
    }

    /// Test-only: appends `n` retired tombstones, to reach the entry cap
    /// without `n` commits.
    #[cfg(test)]
    pub(crate) fn pad_retired(&mut self, n: usize) {
        for i in 0..n {
            self.entries.push(Entry {
                id: [(i % 251) as u8; 16],
                path: format!("/pad/p{i}"),
                version: 1,
                tier: 1,
                owner_uid: 1,
                provider: "p".into(),
                state: EntryState::Retired,
                created: 0,
                approver_tier: 0,
                wrapped_dek: Vec::new(),
                nonce: [0; AEAD_NONCE_LEN],
                ciphertext: Vec::new(),
            });
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn binding(&self, seal: &dyn SealBackend, key_id: [u8; 16]) -> Binding {
        Binding {
            store_id: self.store_id,
            store_incarnation: self.incarnation,
            key_id,
            epoch: self.kek_epoch,
            config_digest: seal.config_digest(),
        }
    }

    /// Metadata of every version of `path`, oldest first.
    pub fn info(&self, path: &str) -> Vec<SecretInfo> {
        self.entries
            .iter()
            .filter(|e| e.path == path)
            .map(info_of)
            .collect()
    }

    /// Metadata of every entry.
    pub fn list(&self) -> Vec<SecretInfo> {
        self.entries.iter().map(info_of).collect()
    }

    pub(crate) fn latest_active(&self, path: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.path == path && e.state == EntryState::Active)
            .max_by_key(|e| e.version)
    }

    /// The vault after importing `value` as a new version of `path`. The
    /// previous active version is crypto-erased in the same commit. The caller
    /// commits the result. `self` is unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn with_import(
        &self,
        seal: &dyn SealBackend,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: &[u8],
        now: u64,
    ) -> Result<(Vault, u64), VaultFault> {
        self.import_with(seal, owner_uid, path, tier, provider, value, now, None)
    }

    /// As [`Vault::with_import`]. A Tier 2 import needs the quorum key and
    /// seals its key to it, never to `seal`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn import_with(
        &self,
        seal: &dyn SealBackend,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: &[u8],
        now: u64,
        quorum: Option<&QuorumKey>,
    ) -> Result<(Vault, u64), VaultFault> {
        if reserved(path) {
            return Err(VaultFault::BadName);
        }
        self.add_version(seal, owner_uid, path, tier, provider, value, now, quorum)
    }

    /// The vault with a new code-signing key at `path`, a Tier 1 entry.
    pub(crate) fn with_signing_key(
        &self,
        seal: &dyn SealBackend,
        owner_uid: u32,
        path: &str,
        value: &[u8],
        now: u64,
    ) -> Result<(Vault, u64), VaultFault> {
        if !reserved(path) {
            return Err(VaultFault::BadName);
        }
        self.add_version(
            seal,
            owner_uid,
            path,
            1,
            SIGNING_KEY_PROVIDER,
            value,
            now,
            None,
        )
    }

    /// The active code-signing key entry of `path`.
    pub(crate) fn signing_key(&self, path: &str) -> Option<&Entry> {
        self.latest_active(path)
            .filter(|e| reserved(&e.path) && e.tier == 1 && e.provider == SIGNING_KEY_PROVIDER)
    }

    /// Every active code-signing key entry.
    pub(crate) fn signing_keys(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| {
            reserved(&e.path)
                && e.state == EntryState::Active
                && e.tier == 1
                && e.provider == SIGNING_KEY_PROVIDER
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn add_version(
        &self,
        seal: &dyn SealBackend,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: &[u8],
        now: u64,
        quorum: Option<&QuorumKey>,
    ) -> Result<(Vault, u64), VaultFault> {
        if !crate::policy::is_valid_path(path) || !valid_provider(provider) {
            return Err(VaultFault::BadName);
        }
        if tier > 2 || (tier == 2 && quorum.is_none()) {
            return Err(VaultFault::UnsupportedTier);
        }
        if value.is_empty() || value.len() > MAX_SECRET_LEN {
            return Err(VaultFault::TooLarge);
        }
        let mut next = self.clone();
        let mut version = 1u64;
        for e in next.entries.iter_mut().filter(|e| e.path == path) {
            if e.owner_uid != owner_uid {
                return Err(VaultFault::OwnerMismatch);
            }
            if e.tier != tier {
                return Err(VaultFault::TierChange);
            }
            version = version.max(e.version + 1);
            // A staged candidate and a retiring version go with the active one.
            if e.state.holds_key() {
                e.state = EntryState::Retired;
                e.wrapped_dek = Vec::new();
                e.ciphertext = Vec::new();
            }
        }
        if next.entries.len() >= MAX_ENTRIES {
            return Err(VaultFault::Full);
        }
        let mut dek = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(&mut dek[..]).map_err(|_| VaultFault::Seal(SealError::Unavailable))?;
        let mut entry = Entry {
            id: random16()?,
            path: path.to_string(),
            version,
            tier,
            owner_uid,
            provider: provider.to_string(),
            state: EntryState::Active,
            created: now,
            approver_tier: quorum.filter(|_| tier == 2).map_or(0, |q| q.approver_tier),
            wrapped_dek: Vec::new(),
            nonce: [0; AEAD_NONCE_LEN],
            ciphertext: Vec::new(),
        };
        let (nonce, ct) = seal::aead_encrypt(&dek, &entry.data_aad(&self.store_id), value)?;
        entry.nonce = nonce;
        entry.ciphertext = ct;
        entry.wrapped_dek = match quorum.filter(|_| tier == 2) {
            Some(q) => quorum::wrap(q, &dek, &entry.data_aad(&self.store_id))?,
            None => seal.seal(&dek[..], &next.binding(seal, entry.id))?,
        };
        next.entries.push(entry);
        next.counter += 1;
        Ok((next, version))
    }

    /// The vault after crypto-erasing one version. Retiring the active version
    /// leaves the path without a usable value. A `Retiring` version may be
    /// erased too (the operator's way out of a rotation that never confirmed
    /// the provider's retirement). A candidate is erased by the rotation job.
    pub fn with_retire(&self, path: &str, version: u64) -> Result<Vault, VaultFault> {
        if reserved(path) {
            return Err(VaultFault::BadName);
        }
        self.erase_version(path, version)
    }

    /// The vault after crypto-erasing the code-signing key at `path`.
    pub(crate) fn without_signing_key(&self, path: &str) -> Result<Vault, VaultFault> {
        let version = self
            .signing_key(path)
            .ok_or(VaultFault::NoSuchSecret)?
            .version;
        self.erase_version(path, version)
    }

    fn erase_version(&self, path: &str, version: u64) -> Result<Vault, VaultFault> {
        let mut next = self.clone();
        let e = next
            .entries
            .iter_mut()
            .find(|e| {
                e.path == path
                    && e.version == version
                    && matches!(e.state, EntryState::Active | EntryState::Retiring)
            })
            .ok_or(VaultFault::NoSuchSecret)?;
        e.state = EntryState::Retired;
        e.wrapped_dek = Vec::new();
        e.ciphertext = Vec::new();
        next.counter += 1;
        Ok(next)
    }

    /// Decrypts one entry. Authentication failure is [`VaultFault::Tampered`].
    pub(crate) fn open_entry(
        &self,
        seal: &dyn SealBackend,
        entry: &Entry,
    ) -> Result<Zeroizing<Vec<u8>>, VaultFault> {
        // A code-signing key never leaves core: no release path opens it.
        if reserved(&entry.path) {
            return Err(VaultFault::BadName);
        }
        self.decrypt(seal, entry)
    }

    /// Opens a code-signing key entry, for [`crate::signing_keys`] only.
    pub(crate) fn open_signing_key(
        &self,
        seal: &dyn SealBackend,
        entry: &Entry,
    ) -> Result<Zeroizing<Vec<u8>>, VaultFault> {
        if !reserved(&entry.path) || entry.provider != SIGNING_KEY_PROVIDER {
            return Err(VaultFault::BadName);
        }
        self.decrypt(seal, entry)
    }

    fn decrypt(
        &self,
        seal: &dyn SealBackend,
        entry: &Entry,
    ) -> Result<Zeroizing<Vec<u8>>, VaultFault> {
        if entry.state != EntryState::Active {
            return Err(VaultFault::NoSuchSecret);
        }
        // Tier 2 is sealed to the quorum key. Core never opens it.
        if entry.tier >= 2 {
            return Err(VaultFault::UnsupportedTier);
        }
        let dek = seal
            .unseal(
                &entry.wrapped_dek,
                &self.binding(seal, entry.id),
                &UnsealAuth::core(),
            )
            .map_err(|e| match e {
                SealError::CorruptBlob | SealError::InvalidBinding => VaultFault::Tampered,
                other => VaultFault::Seal(other),
            })?;
        let key: Zeroizing<[u8; KEY_LEN]> = Zeroizing::new(
            (*dek)
                .as_slice()
                .try_into()
                .map_err(|_| VaultFault::Tampered)?,
        );
        seal::aead_decrypt(
            &key,
            &entry.nonce,
            &entry.data_aad(&self.store_id),
            &entry.ciphertext,
        )
        .map_err(|_| VaultFault::Tampered)
    }

    /// The same entries under a new incarnation: every wrapped key is opened
    /// under the old binding and wrapped under the new one. Data ciphertext is
    /// untouched. Retired entries stay retired. The counter advances.
    pub fn rewrapped_for(
        &self,
        seal: &dyn SealBackend,
        new_incarnation: u64,
    ) -> Result<Vault, VaultFault> {
        let mut next = self.clone();
        next.incarnation = new_incarnation;
        next.counter += 1;
        let digest = seal.config_digest();
        for (old, new) in self.entries.iter().zip(next.entries.iter_mut()) {
            // A Tier 2 key is sealed to the quorum key, not to this store.
            if !old.state.holds_key() || old.tier >= 2 {
                continue;
            }
            let dek = seal
                .unseal(
                    &old.wrapped_dek,
                    &self.binding(seal, old.id),
                    &UnsealAuth::core(),
                )
                .map_err(|_| VaultFault::Tampered)?;
            let binding = Binding {
                store_id: self.store_id,
                store_incarnation: new_incarnation,
                key_id: old.id,
                epoch: self.kek_epoch,
                config_digest: digest,
            };
            new.wrapped_dek = seal.seal(&dek[..], &binding)?;
        }
        Ok(next)
    }

    /// Serializes and seals the manifest. Returns the file bytes and the
    /// manifest hash the journal records.
    pub fn encode(&self, seal: &dyn SealBackend) -> Result<(Vec<u8>, [u8; 32]), VaultFault> {
        let mut fields = vec![
            codec::uint(FORMAT),
            codec::bytes(&self.store_id),
            codec::uint(self.incarnation),
            codec::uint(self.counter),
            codec::uint(self.kek_epoch),
            codec::array(self.entries.iter().map(Entry::encode).collect()),
        ];
        if let Some(t) = &self.team {
            fields.push(codec::array(vec![
                codec::bytes(&t.roster),
                codec::bytes(t.policy.as_deref().unwrap_or(&[])),
            ]));
        } else if !self.provenance.is_empty() {
            // No team anchor: an empty array holds its place.
            fields.push(codec::array(Vec::new()));
        }
        if !self.provenance.is_empty() {
            fields.push(codec::array(
                self.provenance
                    .iter()
                    .map(|(path, p)| {
                        codec::array(vec![
                            codec::text(path),
                            codec::bytes(&p.source_store),
                            codec::uint(p.source_incarnation),
                            codec::uint(p.source_version),
                            codec::uint(if p.retired {
                                PROVENANCE_RETIRED
                            } else {
                                PROVENANCE_ACTIVE
                            }),
                            codec::uint(p.synced_incarnation),
                            codec::uint(p.changed_at),
                        ])
                    })
                    .collect(),
            ));
        }
        let body = codec::encode(&codec::array(fields));
        let hash = manifest_hash(&body);
        let tag = seal.seal(&hash, &self.binding(seal, MANIFEST_KEY_ID))?;
        let mut out = Vec::with_capacity(body.len() + tag.len() + 16);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        out.extend_from_slice(&tag);
        if out.len() > MAX_FILE {
            return Err(VaultFault::TooLarge);
        }
        Ok((out, hash))
    }

    /// Parses a vault file and verifies its sealed tag. Compares nothing with
    /// the journal. Returns the vault and its manifest hash.
    pub fn decode(bytes: &[u8], seal: &dyn SealBackend) -> Result<(Vault, [u8; 32]), VaultFault> {
        if bytes.len() < 16 || bytes.len() > MAX_FILE || &bytes[..8] != MAGIC {
            return Err(VaultFault::Corrupt);
        }
        let blen = u32::from_le_bytes(bytes[8..12].try_into().expect("4")) as usize;
        let body_end = 12usize.checked_add(blen).ok_or(VaultFault::Corrupt)?;
        if bytes.len() < body_end + 4 {
            return Err(VaultFault::Corrupt);
        }
        let body = &bytes[12..body_end];
        let tlen =
            u32::from_le_bytes(bytes[body_end..body_end + 4].try_into().expect("4")) as usize;
        if bytes.len() != body_end + 4 + tlen {
            return Err(VaultFault::Corrupt);
        }
        let tag = &bytes[body_end + 4..];
        let value = codec::decode_canonical(body, MAX_FILE)?;
        let mut f = Fields::new(&value)?;
        if f.u64()? != FORMAT {
            return Err(VaultFault::Corrupt);
        }
        let store_id = f.fixed()?;
        let incarnation = f.u64()?;
        let counter = f.u64()?;
        let kek_epoch = f.u64()?;
        let mut list = f.array(MAX_ENTRIES)?;
        let team = if f.peek().is_some() {
            let mut a = f.array(2)?;
            if a.remaining() == 0 {
                // The place holder of a vault with provenance and no anchor.
                None
            } else {
                let roster = a.blob(MAX_ANCHOR_PART)?.to_vec();
                let policy = a.blob(MAX_ANCHOR_PART)?;
                a.finish()?;
                if roster.is_empty() {
                    return Err(VaultFault::Corrupt);
                }
                Some(TeamAnchor {
                    roster,
                    policy: (!policy.is_empty()).then(|| policy.to_vec()),
                })
            }
        } else {
            None
        };
        let had_anchor_slot = team.is_some() || value_has_slot(&value, 6);
        let provenance = if f.peek().is_some() {
            decode_provenance(f.array(MAX_ENTRIES)?)?
        } else {
            Default::default()
        };
        f.finish()?;
        // One encoding only: a place holder with no table after it is not
        // canonical.
        if team.is_none() && had_anchor_slot && provenance.is_empty() {
            return Err(VaultFault::Corrupt);
        }
        let mut vault = Vault {
            store_id,
            incarnation,
            counter,
            kek_epoch,
            entries: Vec::new(),
            team,
            provenance,
        };
        // The tag binds store, incarnation and epoch, taken from the body: a
        // body edited to name another life of the store fails here.
        let hash = manifest_hash(body);
        let opened = seal
            .unseal(
                tag,
                &vault.binding(seal, MANIFEST_KEY_ID),
                &UnsealAuth::core(),
            )
            .map_err(|e| match e {
                SealError::CorruptBlob | SealError::InvalidBinding => VaultFault::Tampered,
                other => VaultFault::Seal(other),
            })?;
        if opened[..] != hash[..] {
            return Err(VaultFault::Tampered);
        }
        while list.remaining() > 0 {
            let v = list.next_value()?;
            let mut ef = Fields::new(v)?;
            let e = Entry::decode(&mut ef)?;
            ef.finish()?;
            vault.entries.push(e);
        }
        vault.check_invariants()?;
        Ok((vault, hash))
    }

    fn check_invariants(&self) -> Result<(), VaultFault> {
        use std::collections::HashMap;
        #[derive(Default)]
        struct Path {
            owner_tier: Option<(u32, u8)>,
            active: Vec<u64>,
            candidate: Vec<u64>,
            retiring: Vec<u64>,
            /// Newest version that is not a candidate.
            newest_settled: u64,
        }
        let mut seen = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        let mut per_path: HashMap<&str, Path> = HashMap::new();
        for e in &self.entries {
            if !seen.insert((e.path.as_str(), e.version)) || !ids.insert(e.id) {
                return Err(VaultFault::Corrupt);
            }
            let p = per_path.entry(e.path.as_str()).or_default();
            if *p.owner_tier.get_or_insert((e.owner_uid, e.tier)) != (e.owner_uid, e.tier) {
                return Err(VaultFault::Corrupt);
            }
            match e.state {
                EntryState::Active => p.active.push(e.version),
                EntryState::Candidate => p.candidate.push(e.version),
                EntryState::Retiring => p.retiring.push(e.version),
                EntryState::Retired => {}
            }
            if e.state != EntryState::Candidate {
                p.newest_settled = p.newest_settled.max(e.version);
            }
        }
        for p in per_path.values() {
            // At most one of each, the active one is the newest settled
            // version, a candidate is newer than it, a retiring one is older.
            if p.active.len() > 1 || p.candidate.len() > 1 || p.retiring.len() > 1 {
                return Err(VaultFault::Corrupt);
            }
            if let Some(a) = p.active.first() {
                if *a != p.newest_settled
                    || p.candidate.iter().any(|c| c < a)
                    || p.retiring.iter().any(|r| r > a)
                {
                    return Err(VaultFault::Corrupt);
                }
            }
        }
        Ok(())
    }
}

#[path = "vault_rotation.rs"]
mod rotation;

#[path = "vault_migration.rs"]
mod migration;

#[path = "vault_reseal.rs"]
mod reseal;
pub use migration::MigrationHeader;

#[path = "vault_quorum.rs"]
mod quorum;
pub use quorum::QuorumKey;

/// Whether the manifest array `value` has an item at `index`.
fn value_has_slot(value: &ciborium::Value, index: usize) -> bool {
    matches!(value, ciborium::Value::Array(a) if a.len() > index)
}

fn decode_provenance(
    mut list: Fields<'_>,
) -> Result<std::collections::BTreeMap<String, Provenance>, VaultFault> {
    let mut out = std::collections::BTreeMap::new();
    let mut last: Option<String> = None;
    if list.remaining() == 0 {
        return Err(VaultFault::Corrupt);
    }
    while list.remaining() > 0 {
        let mut r = Fields::new(list.next_value()?)?;
        let path = r.text(MAX_NAME * 17)?.to_string();
        let p = Provenance {
            source_store: r.fixed()?,
            source_incarnation: r.u64()?,
            source_version: r.u64()?,
            retired: match r.u64()? {
                PROVENANCE_ACTIVE => false,
                PROVENANCE_RETIRED => true,
                _ => return Err(VaultFault::Corrupt),
            },
            synced_incarnation: r.u64()?,
            changed_at: r.u64()?,
        };
        r.finish()?;
        // Sorted and unique, as the map encodes it.
        if !crate::policy::is_valid_path(&path)
            || p.source_version == 0
            || last.as_ref().is_some_and(|l| *l >= path)
        {
            return Err(VaultFault::Corrupt);
        }
        last = Some(path.clone());
        out.insert(path, p);
    }
    Ok(out)
}

fn info_of(e: &Entry) -> SecretInfo {
    SecretInfo {
        path: e.path.clone(),
        version: e.version,
        tier: e.tier,
        owner_uid: e.owner_uid,
        provider: e.provider.clone(),
        state: e.state,
        created: e.created,
        approver_tier: e.approver_tier,
    }
}

/// Reads a vault file. Missing is [`VaultFault::Missing`].
pub fn read_file(path: &Path) -> Result<Vec<u8>, VaultFault> {
    match fs::metadata(path) {
        Ok(m) if m.len() as usize > MAX_FILE => return Err(VaultFault::Corrupt),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(VaultFault::Missing),
        Err(_) => return Err(VaultFault::Io),
    }
    fs::read(path).map_err(|_| VaultFault::Io)
}

/// Writes `bytes` to `path` (mode 0600, must not exist) and fsyncs it.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), VaultFault> {
    let _ = fs::remove_file(path);
    let mut f: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let r = f.write_all(bytes).and_then(|_| f.sync_all());
    if r.is_err() {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(VaultFault::Io);
    }
    Ok(())
}

/// Renames `from` over `to` and fsyncs the directory.
pub fn install(from: &Path, to: &Path) -> Result<(), VaultFault> {
    fs::rename(from, to)?;
    if let Some(dir) = to.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
impl Vault {
    /// Flips one ciphertext bit in memory, as damage after load.
    pub(crate) fn corrupt_first_ciphertext(&mut self) {
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.state == EntryState::Active)
        {
            e.ciphertext[0] ^= 1;
        }
    }

    /// Puts this vault's wrapped keys into `target` (same entry order) and
    /// opens every active entry. Fails if any wrapped key does not open under
    /// the target's binding.
    pub(crate) fn splice_wrapped_keys_into(
        &self,
        target: &Vault,
        seal: &dyn SealBackend,
    ) -> Result<(), VaultFault> {
        let mut t = target.clone();
        for (old, new) in self.entries.iter().zip(t.entries.iter_mut()) {
            new.wrapped_dek = old.wrapped_dek.clone();
        }
        for e in t.entries.iter().filter(|e| e.state == EntryState::Active) {
            t.open_entry(seal, e)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seal::{SoftwareSeal, DEFEAT_BINDING};

    const STORE: [u8; 16] = [3; 16];

    fn seal() -> (tempfile::TempDir, SoftwareSeal) {
        let d = tempfile::tempdir().unwrap();
        let s = SoftwareSeal::create(&d.path().join("kek")).unwrap();
        (d, s)
    }

    fn two(seal: &SoftwareSeal) -> Vault {
        let v = Vault::empty(STORE, 1, seal.epoch());
        let (v, _) = v
            .with_import(seal, 7, "/app/a", 1, "p", b"SECRET-A", 1)
            .unwrap();
        let (v, _) = v
            .with_import(seal, 7, "/app/b", 1, "p", b"SECRET-B", 2)
            .unwrap();
        v
    }

    fn open(v: &Vault, s: &SoftwareSeal, path: &str) -> Result<Vec<u8>, VaultFault> {
        let e = v.latest_active(path).unwrap();
        v.open_entry(s, e).map(|z| z.to_vec())
    }

    #[test]
    fn the_team_anchor_rides_in_the_sealed_manifest_and_changes_its_hash() {
        let (_d, s) = seal();
        let plain = two(&s);
        let (plain_bytes, plain_hash) = plain.encode(&s).unwrap();
        let mut team = plain.clone();
        team.team = Some(TeamAnchor {
            roster: vec![1, 2, 3],
            policy: Some(vec![4, 5]),
        });
        let (bytes, hash) = team.encode(&s).unwrap();
        assert_ne!(hash, plain_hash);
        let (back, h2) = Vault::decode(&bytes, &s).unwrap();
        assert_eq!(back, team);
        assert_eq!(h2, hash);
        // No policy is a distinct, round-tripping anchor.
        team.team = Some(TeamAnchor {
            roster: vec![1],
            policy: None,
        });
        let (b3, _) = team.encode(&s).unwrap();
        assert_eq!(Vault::decode(&b3, &s).unwrap().0, team);
        // A vault with no anchor still decodes with none.
        assert_eq!(Vault::decode(&plain_bytes, &s).unwrap().0.team, None);
        // Stripping the anchor from the file breaks the sealed tag: an edit
        // cannot turn a team backup into a plain one.
        let mut stripped = team.clone();
        stripped.team = None;
        let (sb, _) = stripped.encode(&s).unwrap();
        let body_len = u32::from_le_bytes(b3[8..12].try_into().unwrap()) as usize;
        let sbody_len = u32::from_le_bytes(sb[8..12].try_into().unwrap()) as usize;
        let mut forged = Vec::new();
        forged.extend_from_slice(&sb[..12 + sbody_len]);
        forged.extend_from_slice(&b3[12 + body_len..]);
        assert!(Vault::decode(&forged, &s).is_err());
    }

    fn body(bytes: &[u8]) -> &[u8] {
        let blen = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        &bytes[12..12 + blen]
    }

    /// The manifest body as the encoder wrote it before provenance existed:
    /// six fields, and the team anchor as a seventh when there is one.
    fn body_before_provenance(v: &Vault) -> Vec<u8> {
        let mut fields = vec![
            codec::uint(FORMAT),
            codec::bytes(&v.store_id),
            codec::uint(v.incarnation),
            codec::uint(v.counter),
            codec::uint(v.kek_epoch),
            codec::array(v.entries.iter().map(Entry::encode).collect()),
        ];
        if let Some(t) = &v.team {
            fields.push(codec::array(vec![
                codec::bytes(&t.roster),
                codec::bytes(t.policy.as_deref().unwrap_or(&[])),
            ]));
        }
        codec::encode(&codec::array(fields))
    }

    fn provenance() -> std::collections::BTreeMap<String, Provenance> {
        [(
            "/app/a".to_string(),
            Provenance {
                source_store: [5; 16],
                source_incarnation: 2,
                source_version: 7,
                retired: false,
                synced_incarnation: 1,
                changed_at: 3,
            },
        )]
        .into_iter()
        .collect()
    }

    #[test]
    fn a_vault_with_no_provenance_encodes_as_before_with_and_without_a_team_anchor() {
        let (_d, s) = seal();
        let plain = two(&s);
        let (bytes, _) = plain.encode(&s).unwrap();
        assert_eq!(body(&bytes), &body_before_provenance(&plain)[..]);
        let mut team = plain.clone();
        team.team = Some(TeamAnchor {
            roster: vec![1, 2, 3],
            policy: None,
        });
        let (bytes, _) = team.encode(&s).unwrap();
        assert_eq!(body(&bytes), &body_before_provenance(&team)[..]);
        // The empty vault too, whose body is fixed.
        let empty = Vault::empty(STORE, 1, 1);
        let (bytes, _) = empty.encode(&s).unwrap();
        assert_eq!(
            body(&bytes),
            &[
                0x86, 0x01, 0x50, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 0x01, 0x00, 0x01,
                0x80
            ][..]
        );
    }

    #[test]
    fn provenance_round_trips_with_and_without_a_team_anchor_and_the_tag_covers_it() {
        let (_d, s) = seal();
        for anchor in [
            None,
            Some(TeamAnchor {
                roster: vec![1],
                policy: Some(vec![2]),
            }),
        ] {
            let mut v = two(&s);
            v.team = anchor.clone();
            let (before, _) = v.encode(&s).unwrap();
            v.provenance = provenance();
            let (bytes, hash) = v.encode(&s).unwrap();
            assert_ne!(body(&bytes), body(&before));
            let (back, h2) = Vault::decode(&bytes, &s).unwrap();
            assert_eq!((back.clone(), h2), (v.clone(), hash));
            assert_eq!(back.team, anchor);
            // The same body with the table taken off fails the sealed tag.
            let mut stripped = v.clone();
            stripped.provenance.clear();
            let (sb, _) = stripped.encode(&s).unwrap();
            let mut forged = Vec::new();
            forged.extend_from_slice(&sb[..12 + body(&sb).len()]);
            forged.extend_from_slice(&bytes[12 + body(&bytes).len()..]);
            assert!(Vault::decode(&forged, &s).is_err());
        }
    }

    #[test]
    fn a_reincarnated_vault_keeps_its_provenance() {
        let (_d, s) = seal();
        let mut v = two(&s);
        v.provenance = provenance();
        let n = v.rewrapped_for(&s, 2).unwrap();
        assert_eq!(n.provenance, v.provenance);
        let (bytes, _) = n.encode(&s).unwrap();
        assert_eq!(
            Vault::decode(&bytes, &s).unwrap().0.provenance,
            v.provenance
        );
    }

    #[test]
    fn roundtrip_and_canonical_encoding() {
        let (_d, s) = seal();
        let v = two(&s);
        let (bytes, hash) = v.encode(&s).unwrap();
        let (back, h2) = Vault::decode(&bytes, &s).unwrap();
        assert_eq!((back.clone(), h2), (v.clone(), hash));
        assert_eq!(open(&back, &s, "/app/a").unwrap(), b"SECRET-A");
        assert_eq!(open(&back, &s, "/app/b").unwrap(), b"SECRET-B");
        assert!(!bytes.windows(8).any(|w| w == b"SECRET-A"));
    }

    #[test]
    fn nonces_and_keys_are_unique_per_entry() {
        let (_d, s) = seal();
        let mut v = Vault::empty(STORE, 1, s.epoch());
        for i in 0..64 {
            let path = format!("/app/k{i}");
            v = v
                .with_import(&s, 7, &path, 1, "p", b"same value", 1)
                .unwrap()
                .0;
        }
        let mut nonces = std::collections::HashSet::new();
        let mut wrapped = std::collections::HashSet::new();
        let mut cts = std::collections::HashSet::new();
        for e in &v.entries {
            assert!(nonces.insert(e.nonce));
            assert!(wrapped.insert(e.wrapped_dek.clone()));
            assert!(
                cts.insert(e.ciphertext.clone()),
                "same value, same ciphertext"
            );
        }
    }

    /// An attacker who edits the file cannot re-seal it, so the manifest tag
    /// catches these. This test removes the tag from the picture and shows the
    /// entry encryption stops each relabeling by itself.
    fn relabeled(v: &Vault) -> Vault {
        // Entry A's key and ciphertext placed under B's name and ID.
        let mut t = v.clone();
        let a = t.entries[0].clone();
        let b = &mut t.entries[1];
        b.wrapped_dek = a.wrapped_dek;
        b.nonce = a.nonce;
        b.ciphertext = a.ciphertext;
        t
    }

    #[test]
    fn relabeled_ciphertext_does_not_open() {
        let (_d, s) = seal();
        let t = relabeled(&two(&s));
        assert_eq!(open(&t, &s, "/app/b"), Err(VaultFault::Tampered));
        // Same key and ciphertext, but the path, version, tier and owner of the
        // entry edited: also refused.
        for edit in 0..4 {
            let mut t = two(&s);
            match edit {
                0 => t.entries[0].path = "/app/z".into(),
                1 => t.entries[0].version = 9,
                2 => t.entries[0].tier = 0,
                _ => t.entries[0].owner_uid = 8,
            }
            let e = t.entries[0].clone();
            assert_eq!(
                t.open_entry(&s, &e),
                Err(VaultFault::Tampered),
                "edit {edit}"
            );
        }
    }

    #[test]
    fn defeat_run_without_authenticated_context_the_relabel_succeeds() {
        let (_d, s) = seal();
        let t = relabeled(&two(&s));
        assert!(open(&t, &s, "/app/b").is_err());
        DEFEAT_BINDING.with(|c| c.set(true));
        let sealed_defeated = {
            // Built with the defeat on, as a store written by the defeated code.
            let v = Vault::empty(STORE, 1, s.epoch());
            let (v, _) = v
                .with_import(&s, 7, "/app/a", 1, "p", b"SECRET-A", 1)
                .unwrap();
            let (v, _) = v
                .with_import(&s, 7, "/app/b", 1, "p", b"SECRET-B", 2)
                .unwrap();
            v
        };
        let t = relabeled(&sealed_defeated);
        let leaked = open(&t, &s, "/app/b");
        DEFEAT_BINDING.with(|c| c.set(false));
        // Detected: the defeated code hands A's secret out under B's name.
        assert_eq!(leaked.unwrap(), b"SECRET-A");
    }

    #[test]
    fn old_incarnation_wrapped_keys_do_not_open_in_the_new_one() {
        let (_d, s) = seal();
        let v = two(&s);
        let n = v.rewrapped_for(&s, 2).unwrap();
        assert_eq!((n.incarnation, n.counter), (2, v.counter + 1));
        assert_eq!(open(&n, &s, "/app/a").unwrap(), b"SECRET-A");
        assert!(v.splice_wrapped_keys_into(&n, &s).is_err());
        // The reverse: new wrapped keys in the old vault.
        assert!(n.splice_wrapped_keys_into(&v, &s).is_err());
        // Relabeling the vault's incarnation without rewrapping.
        let mut fake = v.clone();
        fake.incarnation = 2;
        assert_eq!(open(&fake, &s, "/app/a"), Err(VaultFault::Tampered));
    }

    #[test]
    fn defeat_run_without_incarnation_binding_old_keys_open_in_the_new_incarnation() {
        let (_d, s) = seal();
        DEFEAT_BINDING.with(|c| c.set(true));
        let v = two(&s);
        let mut fake = v.clone();
        fake.incarnation = 2;
        let r = open(&fake, &s, "/app/a");
        DEFEAT_BINDING.with(|c| c.set(false));
        assert_eq!(
            r.unwrap(),
            b"SECRET-A",
            "defeated binding revives the old life"
        );
    }

    #[test]
    fn decode_rejects_structural_lies() {
        let (_d, s) = seal();
        let enc = |v: &Vault| Vault::decode(&v.encode(&s).unwrap().0, &s);
        // Duplicate (path, version).
        let mut v = two(&s);
        v.entries[1].path = v.entries[0].path.clone();
        assert_eq!(enc(&v).unwrap_err(), VaultFault::Corrupt);
        // Two active versions of one path.
        let mut v = two(&s);
        v.entries[1].path = v.entries[0].path.clone();
        v.entries[1].version = 2;
        assert_eq!(enc(&v).unwrap_err(), VaultFault::Corrupt);
        // An older version active under a newer retired one.
        let mut v = two(&s)
            .with_import(&s, 7, "/app/a", 1, "p", b"NEW", 3)
            .unwrap()
            .0;
        v.entries[0].state = EntryState::Active;
        v.entries[0].wrapped_dek = vec![1; 8];
        v.entries[0].ciphertext = vec![1; 32];
        assert_eq!(enc(&v).unwrap_err(), VaultFault::Corrupt);
        // One path, two owners.
        let mut v = two(&s);
        v.entries[1].path = v.entries[0].path.clone();
        v.entries[1].version = 2;
        v.entries[1].owner_uid = 99;
        v.entries[0].state = EntryState::Retired;
        v.entries[0].wrapped_dek.clear();
        v.entries[0].ciphertext.clear();
        assert_eq!(enc(&v).unwrap_err(), VaultFault::Corrupt);
    }

    #[test]
    fn full_vault_is_refused() {
        let (_d, s) = seal();
        let mut v = Vault::empty(STORE, 1, s.epoch());
        // Fill with retired tombstones cheaply.
        for i in 0..MAX_ENTRIES {
            v.entries.push(Entry {
                id: [(i % 251) as u8; 16],
                path: format!("/t/p{i}"),
                version: 1,
                tier: 1,
                owner_uid: 1,
                provider: "p".into(),
                state: EntryState::Retired,
                created: 0,
                approver_tier: 0,
                wrapped_dek: Vec::new(),
                nonce: [0; AEAD_NONCE_LEN],
                ciphertext: Vec::new(),
            });
        }
        assert_eq!(
            v.with_import(&s, 7, "/app/a", 1, "p", b"x", 1).unwrap_err(),
            VaultFault::Full
        );
    }
}
