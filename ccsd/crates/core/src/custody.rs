//! Secret custody on the runtime: vault lifecycle, broker release, backup and
//! restore. A child of [`crate::runtime`], so it shares the runtime's single
//! mutex and single journal writer.
//!
//! Rules, all fail closed:
//!
//! * Every vault change is journaled (with its signed audit record) before the
//!   new vault file is installed. A crash between the two is rolled forward at
//!   the next start only when the leftover file is exactly the committed one.
//! * A vault file that is older than the journal, differs from the journal's
//!   hash, belongs to another store or incarnation, or fails authentication
//!   stops the store from starting. At runtime any authentication failure
//!   poisons the vault until a restart verifies it again. A seal service that
//!   cannot be reached (`SealError::Unavailable`) is refused and does not
//!   poison: the next call tries the service again.
//! * A secret reaches only a broker UID configured for the secret's provider,
//!   inside a bound, live, undenied session whose principal owns the secret,
//!   after typed policy allows `ccsd-proxy` delivery. The use-intent is
//!   journaled and audited before the value is decrypted. No other call returns
//!   a value. File delivery of a vault secret is refused by policy shape.
//! * Restore always starts a new store incarnation, carries the old latch's
//!   denials, and leaves the runtime in `ReconcileRequired`.
//!
//! Shard migration to a store with its own KEK is in `migration.rs` (ADR 0019).
//!
//! Seal migration and KEK rotation are in `seal_migration.rs` (ADR 0026).
//!
//! Not implemented: Tier 2 shared custody, hardened seal backends,
//! off-host checkpoints, quorum authorization,
//! the fencing evidence kinds other than the explicit development exception,
//! and any wire message for these operations.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use super::*;
use crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET;
use crate::journal::{VAULT_IMPORT, VAULT_INIT, VAULT_RESTORE, VAULT_RETIRE};
use crate::operator_seal::{self, OperatorSeal};
use crate::policy::DeliveryMode;
use crate::seal::{DynSeal, SealBackend, SealError, SoftwareSeal};
use crate::vault::{self, EntryState, SecretInfo, VAULT_FILE, VAULT_NEW_FILE};

/// Fencing evidence kind recorded in the journal for the development exception.
pub const FENCING_DEVELOPMENT_UNFENCED: u8 = 1;
/// Recorded when the new store was held fenced by the machine of ADR 0025.
pub const FENCING_STATE_MACHINE: u8 = 2;

fn vf(f: VaultFault) -> Refusal {
    Refusal::Vault(f)
}

/// What a broker asks for. The session, not this struct, names the principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerRequest {
    pub path: String,
    pub destination: Option<String>,
    pub scopes: BTreeSet<String>,
}

/// A secret value released to its broker for one session. It is not `Clone`,
/// has no `Debug` output of the value, and zeroizes on drop. The broker must
/// not use it past `expires_at`.
pub struct BrokerSecret {
    pub session_id: [u8; 16],
    pub path: String,
    pub version: u64,
    pub expires_at: u64,
    value: Zeroizing<Vec<u8>>,
}

impl BrokerSecret {
    /// Core builds one when it opens a secret for a broker. The broker's wire
    /// client ([`crate::pg_broker::WireCore`]) builds one from core's reply.
    pub(crate) fn new(
        session_id: [u8; 16],
        path: String,
        version: u64,
        expires_at: u64,
        value: Zeroizing<Vec<u8>>,
    ) -> Self {
        Self {
            session_id,
            path,
            version,
            expires_at,
            value,
        }
    }

    pub fn expose(&self) -> &[u8] {
        &self.value
    }
}

impl std::fmt::Debug for BrokerSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerSecret")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("value", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    /// The incarnation that wrote the backed-up vault.
    pub incarnation: u64,
    pub counter: u64,
    pub manifest_hash: [u8; 32],
}

/// Evidence that the old writer can no longer issue authority (ADR 0010).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencingEvidence {
    /// None. Restore is refused.
    None,
    /// The explicit development exception. The residual dual-writer window is
    /// recorded in the audit chain. There is no hardened-mode equivalent.
    DevelopmentUnfenced,
    /// A signed termination record from trusted infrastructure, to be
    /// submitted to the fence the restore opens (ADR 0027). Accepted only with
    /// `Config::fencing` set. The machine that checks it is [`crate::fencing`].
    TrustedInfrastructure,
    /// A quorum-signed manual attestation, submitted the same way. Accepted
    /// only with `Config::fencing` set.
    ManualAttestation,
}

/// Proof that the backup is not older than what the operator last saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// A checkpoint retained outside the store: the lowest acceptable
    /// incarnation, the lowest acceptable vault counter and, if the backup's
    /// counter equals it, that counter's hash. A backup of an older incarnation
    /// is stale whatever its counter: once a newer incarnation exists, the old
    /// writer's lineage is superseded (ADR 0031, review of 11 December 2026,
    /// finding C2).
    Checkpoint {
        incarnation: u64,
        counter: u64,
        manifest_hash: [u8; 32],
    },
    /// No checkpoint. Development may reset explicitly as a new lineage
    /// (ADR 0005). The report says freshness is unproven. A hardened store
    /// refuses it.
    DevelopmentReset,
    /// Read the newest checkpoint from `Config::checkpoint` (ADR 0031). The
    /// store, not the caller, says how new the backup must be. No reachable
    /// checkpoint refuses the restore.
    External,
}

/// Where the old store's denial latch is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriorLatch {
    /// The old store's latch file. Its denials are carried into the new store.
    Path(PathBuf),
    /// The operator has no latch. Standing denials cannot be carried. The
    /// runtime still starts in `ReconcileRequired`.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    pub uid: u32,
    pub evidence: FencingEvidence,
    pub freshness: Freshness,
    pub prior_latch: PriorLatch,
    /// Under `--seal-service`: the service instance of the old store, which
    /// opens the backup (ADR 0029). With writer fencing configured it
    /// defaults to the fencing setup's old instance. Ignored for a software
    /// seal.
    pub prior_seal_instance: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub prior_incarnation: u64,
    pub new_incarnation: u64,
    pub from_counter: u64,
    pub vault_counter: u64,
    pub entries_rewrapped: usize,
    pub freshness_proven: bool,
    pub denials_carried: usize,
    /// The old latch was torn: its unknown-scope denial became a store denial.
    pub carried_torn_as_store_denial: bool,
    pub denials_unknown: bool,
    pub recovery: RecoveryReport,
}

/// Opens the configured seal: the operator seal service when `seal_service` is
/// set, otherwise the software KEK. A service that cannot be reached is an
/// error. Nothing falls back to a local key.
/// Under the service, `epoch` is the KEK epoch the committed
/// vault file names: when it is the service's staged KEK the seal is pinned to
/// it, so a vault rewrapped before the service promoted opens (ADR 0037).
pub(super) fn open_seal_at(cfg: &Config, epoch: Option<u64>) -> Result<DynSeal, SealError> {
    match &cfg.seal_service {
        Some(sock) => {
            let instance = operator_seal::load_instance(&cfg.dir, false)?;
            match OperatorSeal::connect_unix_at(sock, instance, epoch, &cfg.seal_peer) {
                Ok(s) => Ok(Box::new(s)),
                #[cfg(any(test, feature = "test-defeat-seal-fallback"))]
                Err(_) if cfg.defeat_seal_fallback => {
                    Ok(Box::new(SoftwareSeal::open(&cfg.kek_dir)?))
                }
                Err(e) => Err(e),
            }
        }
        None => Ok(Box::new(SoftwareSeal::open(&cfg.kek_dir)?)),
    }
}

/// The service client for a crypto-erase, or `None` when it cannot be built.
pub(super) fn open_seal_for_erase(cfg: &Config) -> Option<OperatorSeal> {
    let sock = cfg.seal_service.as_ref()?;
    let instance = operator_seal::load_instance(&cfg.dir, false).ok()?;
    OperatorSeal::connect_peer(sock, instance, &cfg.seal_peer).ok()
}

/// Verifies the vault against the journal. Called by `Runtime::open` before it
/// journals anything.
pub(super) fn load_vault(
    cfg: &Config,
    journaled: Option<(u64, [u8; 32])>,
    incarnation: u64,
) -> Result<(Option<DynSeal>, Option<Vault>), Refusal> {
    let path = cfg.dir.join(VAULT_FILE);
    let newp = cfg.dir.join(VAULT_NEW_FILE);
    let Some((counter, hash)) = journaled else {
        if path.exists() {
            // A vault the journal never committed: planted or restored without
            // its journal.
            return Err(vf(VaultFault::Tampered));
        }
        // An uncommitted leftover from a crash before the journal append.
        let _ = fs::remove_file(&newp);
        return Ok((None, None));
    };
    #[cfg(test)]
    let defeat = cfg.defeat_vault_checks;
    #[cfg(not(test))]
    let defeat = false;
    if newp.exists() {
        // The journal committed a change whose install did not finish only if
        // the leftover is exactly the committed file. The check reads the
        // body hash, so it needs no seal: a seal migration's committed file
        // is sealed by a backend this configuration may not name.
        let rolled = vault::read_file(&newp)
            .ok()
            .and_then(|b| Vault::file_hash(&b))
            .is_some_and(|h| h == hash);
        if rolled {
            vault::install(&newp, &path).map_err(vf)?;
        } else {
            let _ = fs::remove_file(&newp);
        }
    }
    if cfg.seal_service.is_none() && SoftwareSeal::has_next(&cfg.kek_dir) {
        resolve_staged_kek(cfg, &path, hash)?;
    }
    let bytes = vault::read_file(&path).map_err(vf)?;
    let seal =
        open_seal_at(cfg, Vault::file_kek_epoch(&bytes)).map_err(|e| vf(VaultFault::Seal(e)))?;
    let (v, h) = Vault::decode(&bytes, &seal).map_err(vf)?;
    if v.store_id != cfg.store_id {
        return Err(vf(VaultFault::WrongStore));
    }
    if !defeat {
        if v.incarnation != incarnation {
            return Err(vf(VaultFault::WrongIncarnation));
        }
        if v.counter < counter {
            return Err(vf(VaultFault::RolledBack));
        }
        if v.counter > counter || h != hash {
            return Err(vf(VaultFault::Tampered));
        }
    }
    repeat_rotation_mark(cfg, v.kek_epoch)?;
    Ok((Some(seal), Some(v)))
}

/// A vault committed under the service's staged KEK and a core killed before
/// its mark: the mark is repeated, so the service's promote waits for this
/// instance and no longer (ADR 0037). Nothing to do for any other epoch.
fn repeat_rotation_mark(cfg: &Config, epoch: u64) -> Result<(), Refusal> {
    let Some(sock) = &cfg.seal_service else {
        return Ok(());
    };
    // The defeat run serves from a local copy of the KEK with the service
    // down: there is no service to tell.
    #[cfg(any(test, feature = "test-defeat-seal-fallback"))]
    if cfg.defeat_seal_fallback {
        return Ok(());
    }
    let marked = operator_seal::load_instance(&cfg.dir, false)
        .and_then(|id| OperatorSeal::connect_unix_at(sock, id, Some(epoch), &cfg.seal_peer))
        .and_then(|s| {
            if s.on_staged() {
                s.mark_rewrapped()
            } else {
                Ok(())
            }
        });
    marked.map_err(|e| vf(VaultFault::Seal(e)))
}

/// A KEK rotation staged `software.kek.next`. It becomes the KEK only if the
/// journal's committed vault is the one rewrapped under it (the file's hash is
/// the journaled hash and its epoch is the staged epoch). Otherwise the
/// rotation never activated and the staged key is erased (ADR 0026).
fn resolve_staged_kek(cfg: &Config, vault_path: &Path, hash: [u8; 32]) -> Result<(), Refusal> {
    // A crash between the creation of the staged file and its sync leaves a
    // short or empty file. No commit used it, so it is erased, not refused.
    if SoftwareSeal::next_is_partial(&cfg.kek_dir) {
        SoftwareSeal::discard_next(&cfg.kek_dir);
        return Ok(());
    }
    let next = SoftwareSeal::open_next(&cfg.kek_dir).map_err(|e| vf(VaultFault::Seal(e)))?;
    let committed_epoch = vault::read_file(vault_path)
        .ok()
        .filter(|b| Vault::file_hash(b) == Some(hash))
        .and_then(|b| Vault::file_kek_epoch(&b));
    if committed_epoch == Some(next.epoch()) {
        SoftwareSeal::promote_next(&cfg.kek_dir).map_err(|e| vf(VaultFault::Seal(e)))
    } else {
        SoftwareSeal::discard_next(&cfg.kek_dir);
        Ok(())
    }
}

impl Inner {
    pub(super) fn vault_ready(&self) -> Result<(), Refusal> {
        if self.vault_poisoned {
            return Err(vf(VaultFault::Poisoned));
        }
        if self.vault.is_none() || self.seal.is_none() {
            return Err(vf(VaultFault::NotInitialized));
        }
        Ok(())
    }

    pub(super) fn require_admin(&self, uid: u32) -> Result<(), Refusal> {
        if self.cfg.admins.contains(&uid) {
            Ok(())
        } else {
            Err(Refusal::Unauthorized)
        }
    }

    pub(super) fn denied_store_wide(&self) -> bool {
        self.is_denied(&Scope::Store)
    }

    /// Journals the commit, then installs the new vault file. See the module
    /// rules. Nothing changes on failure before the journal append.
    pub(super) fn commit_vault(
        &mut self,
        next: Vault,
        kind: u8,
        action: AuditAction,
        uid: u32,
        outcome: u16,
        now: u64,
    ) -> Result<(), Refusal> {
        self.commit_vault_detail(next, kind, action, uid, outcome, now, [0; 32])
    }

    /// As [`Self::commit_vault`], with a digest the signed audit record binds.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_vault_detail(
        &mut self,
        next: Vault,
        kind: u8,
        action: AuditAction,
        uid: u32,
        outcome: u16,
        now: u64,
        detail: [u8; 32],
    ) -> Result<(), Refusal> {
        self.commit_vault_keyed(next, kind, action, uid, outcome, now, [0; 16], detail)
    }

    /// As [`Self::commit_vault_detail`], with the 16-byte `id` the signed audit
    /// record carries in its id slot (a code-signing key ID, ADR 0040).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_vault_keyed(
        &mut self,
        next: Vault,
        kind: u8,
        action: AuditAction,
        uid: u32,
        outcome: u16,
        now: u64,
        id: [u8; 16],
        detail: [u8; 32],
    ) -> Result<(), Refusal> {
        let seal = self.seal.as_ref().ok_or(vf(VaultFault::NotInitialized))?;
        let (bytes, hash) = next.encode(seal).map_err(vf)?;
        let newp = self.cfg.dir.join(VAULT_NEW_FILE);
        let path = self.cfg.dir.join(VAULT_FILE);
        vault::write_new(&newp, &bytes).map_err(vf)?;
        #[cfg(any(test, feature = "test-kill-at-step"))]
        seal_migration::crash("before_activation")?;
        if kind == crate::journal::VAULT_SYNC_IMPORT {
            secret_sync::kill_point(secret_sync::KILL_TARGET_BEFORE_COMMIT_RECORD);
        }
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(uid, action, id, epoch, outcome).with_detail(detail);
        let committed = self.commit(
            Event::VaultCommit {
                time: now,
                kind,
                counter: next.counter,
                manifest_hash: hash,
            },
            Some(meta),
        );
        if let Err(e) = committed {
            let _ = fs::remove_file(&newp);
            return Err(e);
        }
        if kind == crate::journal::VAULT_SYNC_IMPORT {
            secret_sync::kill_point(secret_sync::KILL_TARGET_AFTER_COMMIT_RECORD);
        }
        #[cfg(any(test, feature = "test-kill-at-step"))]
        if let Err(e) = seal_migration::crash("after_activation") {
            // A crash here leaves the journal ahead of the file.
            self.vault_poisoned = true;
            return Err(e);
        }
        if vault::install(&newp, &path).is_err() {
            // The journal is ahead of the file. The next start rolls forward
            // from the leftover. Until then no vault call is served.
            self.vault_poisoned = true;
            return Err(Refusal::Unavailable);
        }
        self.publish_checkpoint(&next, hash);
        self.vault = Some(next);
        Ok(())
    }

    /// Publishes the checkpoint of the vault just committed (ADR 0031). The
    /// commit stands if the store cannot be reached: the lag is recorded, the
    /// next backup retries, and a restore from this store's backup is never
    /// proven fresher than the newest checkpoint that did reach the sink.
    pub(super) fn publish_checkpoint(&mut self, v: &Vault, hash: [u8; 32]) {
        let Some(setup) = &self.cfg.checkpoint else {
            return;
        };
        let policy = self.policy.as_ref().map(|p| p.encode());
        let body = crate::checkpoint::CheckpointBody {
            store_id: self.cfg.store_id,
            incarnation: self.incarnation,
            vault_counter: v.counter,
            manifest_hash: hash,
            policy_hash: crate::checkpoint::hash_or_zero(policy.as_deref()),
            roster_hash: crate::checkpoint::hash_or_zero(v.team.as_ref().map(|t| &t.roster[..])),
            audit_seq: self.audit.seq,
            audit_head: self.audit.head,
        };
        self.checkpoint_lag = setup.store.publish(&body).is_err();
    }
}

impl Runtime {
    /// Creates the software KEK and an empty vault. Administrators only. Fails
    /// if a vault or a KEK already exists.
    pub fn init_vault(&self, uid: u32) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        if g.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        let now = g.now()?;
        let exists = match g.cfg.seal_service {
            Some(_) => g.cfg.dir.join(operator_seal::INSTANCE_FILE).exists(),
            None => SoftwareSeal::exists(&g.cfg.kek_dir),
        };
        if g.vault.is_some() || exists {
            return Err(vf(VaultFault::Exists));
        }
        let (seal, kek_path): (DynSeal, PathBuf) = match &g.cfg.seal_service {
            Some(sock) => {
                let seal = operator_seal::load_instance(&g.cfg.dir, true)
                    .and_then(|id| OperatorSeal::connect_peer(sock, id, &g.cfg.seal_peer))
                    .and_then(|s| s.register(g.cfg.store_id, g.incarnation).map(|_| s))
                    .map_err(|e| vf(VaultFault::Seal(e)));
                let path = g.cfg.dir.join(operator_seal::INSTANCE_FILE);
                match seal {
                    Ok(s) => (Box::new(s), path),
                    Err(e) => {
                        let _ = fs::remove_file(path);
                        return Err(e);
                    }
                }
            }
            None => {
                let s =
                    SoftwareSeal::create(&g.cfg.kek_dir).map_err(|e| vf(VaultFault::Seal(e)))?;
                let path = s.path().to_path_buf();
                (Box::new(s), path)
            }
        };
        let mut v = Vault::empty(g.cfg.store_id, g.incarnation, seal.epoch());
        // A store that already has a roster keeps it in the vault from the
        // first commit, so a restore of any backup comes up in team mode.
        v.team = g.team_anchor();
        g.seal = Some(Box::new(seal));
        let r = g.commit_vault(
            v,
            VAULT_INIT,
            AuditAction::VaultInit,
            uid,
            OUTCOME_ALLOWED,
            now,
        );
        // A poisoned vault means the journal committed and names this KEK, so keep it.
        if r.is_err() && g.vault.is_none() && !g.vault_poisoned {
            // Nothing was committed: leave no orphan KEK.
            g.seal = None;
            let _ = fs::remove_file(kek_path);
        }
        r
    }

    /// Imports `value` as a new version of `path`, held for `owner_uid`. The
    /// previous version, if any, is crypto-erased in the same commit.
    /// Administrators only. Tier 2 is refused until the quorum ceremony is
    /// configured, and then only as a first version. Returns the version.
    pub fn import_secret(
        &self,
        uid: u32,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: Zeroizing<Vec<u8>>,
    ) -> Result<u64, Refusal> {
        self.import(uid, owner_uid, path, tier, provider, value, true)
    }

    /// As [`Runtime::import_secret`], for the first version of `path` only:
    /// a path that already holds an active version is refused with
    /// `AlreadyImported` and nothing changes. The check and the commit hold
    /// the runtime's one lock, so two administrators cannot both create the
    /// path (wire type 70, `ccsd-ctl vault import` without `--replace`).
    pub fn import_new_secret(
        &self,
        uid: u32,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: Zeroizing<Vec<u8>>,
    ) -> Result<u64, Refusal> {
        self.import(uid, owner_uid, path, tier, provider, value, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn import(
        &self,
        uid: u32,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        value: Zeroizing<Vec<u8>>,
        replace: bool,
    ) -> Result<u64, Refusal> {
        let mut g = self.guard()?;
        // The defeat run of `tests/operator_cli.rs` turns the administrator
        // check off, to show the refusal test would see a non-administrator's
        // import land.
        #[cfg(any(test, feature = "test-defeat-operator-admin"))]
        let defeat = g.cfg.defeat_operator_admin;
        #[cfg(not(any(test, feature = "test-defeat-operator-admin")))]
        let defeat = false;
        if !defeat && g.require_admin(uid).is_err() {
            // A workload that tries to replace a secret is refused and audited under its own UID
            // (ADR 0035, item 14).
            return g.refuse(
                uid,
                AuditAction::VaultImport,
                [0; 16],
                Refusal::Unauthorized,
            );
        }
        // Releasable static secrets enter only through `store_static_secret`,
        // which fixes their tier and audits them as such (ADR 0012).
        if provider == super::static_secret::STATIC_RELEASE_PROVIDER {
            return Err(vf(VaultFault::BadName));
        }
        // An App key entry must hold an App id and a usable RSA key.
        super::app_jwt::check_import(provider, &value)?;
        g.require_normal()?;
        if g.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        g.vault_ready()?;
        if !replace
            && g.vault
                .as_ref()
                .expect("checked")
                .latest_active(path)
                .is_some()
        {
            return Err(vf(VaultFault::AlreadyImported));
        }
        // A synced path, such as a Tier 1 password-hash entry copied by
        // `secret sync`, takes its value from its source (ADR 0041). Once it
        // is retired here, a local import takes it over and its provenance
        // goes, as for `secret store`.
        let synced = g
            .vault
            .as_ref()
            .expect("checked")
            .provenance
            .get(path)
            .map(|p| p.retired);
        if synced == Some(false) {
            return Err(Refusal::Sync(
                super::secret_sync::SyncFault::SyncedPathLocalStore,
            ));
        }
        let now = g.now()?;
        // A Tier 2 secret is sealed to the quorum key once the ceremony is
        // configured. Replacing one is a rotation, which needs the quorum.
        let quorum = if tier == 2 { g.tier2_quorum() } else { None };
        if tier == 2
            && replace
            && g.vault
                .as_ref()
                .expect("checked")
                .latest_active(path)
                .is_some()
        {
            return Err(Refusal::QuorumRequired);
        }
        let (mut next, version) = {
            let seal = g.seal.as_ref().expect("checked");
            g.vault
                .as_ref()
                .expect("checked")
                .import_with(
                    seal,
                    owner_uid,
                    path,
                    tier,
                    provider,
                    &value,
                    now,
                    quorum.as_ref(),
                )
                .map_err(vf)?
        };
        if synced.is_some() {
            next.provenance.remove(path);
        }
        g.commit_vault(
            next,
            VAULT_IMPORT,
            AuditAction::VaultImport,
            uid,
            OUTCOME_ALLOWED,
            now,
        )?;
        Ok(version)
    }

    /// Crypto-erases one version. Administrators only.
    pub fn retire_secret(&self, uid: u32, path: &str, version: u64) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        if g.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        g.vault_ready()?;
        let now = g.now()?;
        let next = g
            .vault
            .as_ref()
            .expect("checked")
            .with_retire(path, version)
            .map_err(vf)?;
        g.commit_vault(
            next,
            VAULT_RETIRE,
            AuditAction::VaultRetire,
            uid,
            OUTCOME_ALLOWED,
            now,
        )
    }

    /// Metadata of `path`, never a value. An administrator or the owner may
    /// ask. A missing path and another owner's path give the same answer.
    pub fn inspect_secret(&self, uid: u32, path: &str) -> Result<Vec<SecretInfo>, Refusal> {
        let g = self.guard()?;
        g.vault_ready()?;
        let info = g.vault.as_ref().expect("checked").info(path);
        let admin = g.cfg.admins.contains(&uid);
        if info.is_empty() || !(admin || info.iter().all(|i| i.owner_uid == uid)) {
            return Err(vf(VaultFault::NoSuchSecret));
        }
        Ok(info)
    }

    /// Releases the active version of `req.path` to a broker for one session.
    ///
    /// Preconditions, all checked before any decryption: the caller is a
    /// configured broker for the secret's provider; the session exists, is
    /// bound, live (a fresh observation of the same incarnation), unexpired,
    /// undenied and in the current policy epoch; the session's principal owns
    /// the secret; typed policy allows `ccsd-proxy` delivery at the entry's
    /// tier for the remaining session time. The use-intent is journaled and
    /// audited before the value is opened. Identity assurance is taken as 0:
    /// a rule that requires more denies.
    pub fn release_to_broker(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        req: BrokerRequest,
        live: Liveness,
    ) -> Result<BrokerSecret, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        // No secret leaves the vault while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse(broker_uid, AuditAction::VaultRelease, session_id, r);
        }
        let Some(provider) = g.cfg.brokers.get(&broker_uid).cloned() else {
            return Err(Refusal::Unauthorized);
        };
        g.vault_ready()?;
        let Some(owner) = g.sessions.get(&session_id).map(|s| s.rec.uid) else {
            return Err(Refusal::UnknownSession);
        };
        let action = AuditAction::VaultRelease;
        let now = g.check_session_for(broker_uid, owner, &session_id, action)?;
        let s = &g.sessions[&session_id];
        let (status, incarnation, expiry) = (s.status, s.rec.incarnation_id, s.rec.expiry);
        let stale = if status != Status::Bound {
            Some(Refusal::Replay)
        } else if live.incarnation_id != incarnation {
            Some(Refusal::IncarnationMismatch)
        } else if !fresh(now, live.observed_at) {
            Some(Refusal::StaleLiveness)
        } else {
            None
        };
        if let Some(r) = stale {
            return g.refuse(broker_uid, action, session_id, r);
        }
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(&req.path)
            .map(|e| (e.owner_uid, e.tier, e.version, e.provider.clone()));
        // A missing secret and another principal's secret look the same.
        let Some((e_owner, tier, version, e_provider)) = found.filter(|f| f.0 == owner) else {
            return g.refuse(broker_uid, action, session_id, vf(VaultFault::NoSuchSecret));
        };
        debug_assert_eq!(e_owner, owner);
        // A static secret stored for direct release, and a password whose only
        // release is its hash, are never a broker's root.
        if e_provider == super::static_secret::STATIC_RELEASE_PROVIDER
            || e_provider == super::password_hash::PASSWORD_HASH_PROVIDER
            || e_provider.starts_with(super::app_jwt::APP_KEY_PROVIDER_PREFIX)
        {
            return g.refuse(broker_uid, action, session_id, vf(VaultFault::NoSuchSecret));
        }
        if e_provider != provider {
            return g.refuse(broker_uid, action, session_id, Refusal::Unauthorized);
        }
        let Some(policy) = g.policy.as_ref() else {
            return g.refuse(broker_uid, action, session_id, Refusal::NoPolicy);
        };
        let remaining = expiry.saturating_sub(now);
        let request = policy::Request {
            action: policy::Action::Authorize,
            uid: owner,
            path: req.path.clone(),
            tier,
            assurance: 0,
            local_lifetime_secs: remaining.max(1),
            upstream_lifetime_secs: None,
            scopes: req.scopes.clone(),
            destination: req.destination.clone(),
            delivery_mode: DeliveryMode::CcsdProxy,
        };
        if let Err(d) = policy.evaluate(&request) {
            return g.refuse(broker_uid, action, session_id, Refusal::Policy(d));
        }
        // Use-intent first. If it cannot be made durable, no value is opened.
        let epoch = g.sessions[&session_id].rec.policy_epoch;
        let meta = Meta::new(broker_uid, action, session_id, epoch, OUTCOME_ALLOWED);
        g.commit(
            Event::SecretReleased {
                time: now,
                session_id,
                broker_uid,
                path: req.path.clone(),
                version,
            },
            Some(meta),
        )?;
        let opened = {
            let seal = g.seal.as_ref().expect("checked");
            let v = g.vault.as_ref().expect("checked");
            let entry = v.latest_active(&req.path).expect("found above");
            v.open_entry(seal, entry)
        };
        match opened {
            Ok(value) => Ok(BrokerSecret {
                session_id,
                path: req.path,
                version,
                expires_at: expiry,
                value,
            }),
            Err(f) => Err(g.poison_vault(broker_uid, &f)),
        }
    }

    /// Copies the committed vault file to `dest` (mode 0600, must not exist).
    /// The backup holds ciphertext only. It does not hold the KEK: the operator
    /// keeps the KEK in separate custody or the backup cannot be opened.
    /// Administrators only.
    pub fn backup_vault(&self, uid: u32, dest: &Path) -> Result<BackupInfo, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        g.vault_ready()?;
        let now = g.now()?;
        let bytes = vault::read_file(&g.cfg.dir.join(VAULT_FILE)).map_err(vf)?;
        let (v, hash) = {
            let seal = g.seal.as_ref().expect("checked");
            Vault::decode(&bytes, seal).map_err(vf)?
        };
        let cur = g.vault.as_ref().expect("checked");
        if v != *cur {
            g.vault_poisoned = true;
            return Err(vf(VaultFault::Tampered));
        }
        if g.checkpoint_lag {
            g.publish_checkpoint(&v, hash);
            if g.checkpoint_lag {
                return Err(vf(VaultFault::CheckpointUnpublished));
            }
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)
            .map_err(|_| Refusal::Unavailable)?;
        if f.write_all(&bytes).and_then(|_| f.sync_all()).is_err() {
            drop(f);
            let _ = fs::remove_file(dest);
            return Err(Refusal::Unavailable);
        }
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::VaultBackup,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(
            Event::VaultBackedUp {
                time: now,
                counter: v.counter,
                manifest_hash: hash,
            },
            Some(meta),
        )?;
        Ok(BackupInfo {
            incarnation: v.incarnation,
            counter: v.counter,
            manifest_hash: hash,
        })
    }

    /// Restores `backup` into the empty directory `cfg.dir` as a new store
    /// incarnation. States: requested (administrator, empty target), fenced
    /// (evidence), verified (KEK opens the backup, store matches, freshness),
    /// activated (new journal, latch and vault, old denials carried).
    ///
    /// The KEK must already be in `cfg.kek_dir`. Under `cfg.seal_service` there
    /// is no KEK: the old store's service instance opens the backup and the new
    /// store gets its own instance (ADR 0029). The runtime is returned in
    /// `ReconcileRequired`: a responder must confirm before any authority is
    /// issued. Sessions, leases and approvals of the old incarnation do not
    /// exist in the new store, and the old incarnation's wrapped keys do not
    /// open under the new binding. A failure before activation leaves the
    /// target to be emptied by the operator. A failed activation never leaves a
    /// store that starts.
    pub fn restore(
        cfg: Config,
        backup: &Path,
        req: RestoreRequest,
    ) -> Result<(Runtime, RestoreReport), Refusal> {
        // requested
        if !cfg.admins.contains(&req.uid) {
            return Err(Refusal::Unauthorized);
        }
        require_readable_format(&cfg)?;
        let occupied = [
            cfg.journal_path(),
            cfg.latch_path(),
            cfg.dir.join(VAULT_FILE),
            cfg.dir.join(VAULT_NEW_FILE),
            cfg.dir.join(crate::fencing::LOG_FILE),
        ];
        if occupied.iter().any(|p| p.exists()) {
            return Err(vf(VaultFault::TargetNotEmpty));
        }
        // fenced
        // With writer fencing configured (ADR 0027) the new store is held
        // fenced by `fence.log` until evidence activates it. The development
        // exception is refused there: it is the old way to skip the machine.
        match (req.evidence, &cfg.fencing) {
            (FencingEvidence::None, _) => return Err(vf(VaultFault::FencingRequired)),
            (FencingEvidence::DevelopmentUnfenced, Some(_)) => {
                return Err(vf(VaultFault::FencingRequired))
            }
            (FencingEvidence::TrustedInfrastructure | FencingEvidence::ManualAttestation, None) => {
                return Err(vf(VaultFault::Unsupported))
            }
            _ => {}
        }
        // verified
        // The seal that opens the backup: the software KEK in `kek_dir`, or
        // under `--seal-service` the old store's service instance (ADR 0029).
        let (seal, prior_instance): (DynSeal, Option<[u8; 16]>) = match &cfg.seal_service {
            None => (
                Box::new(SoftwareSeal::open(&cfg.kek_dir).map_err(|e| vf(VaultFault::Seal(e)))?),
                None,
            ),
            Some(sock) => {
                let prior = req
                    .prior_seal_instance
                    .or_else(|| cfg.fencing.as_ref().map(|f| f.old_instance))
                    .ok_or(vf(VaultFault::PriorSealRequired))?;
                if cfg.dir.join(operator_seal::INSTANCE_FILE).exists() {
                    return Err(vf(VaultFault::TargetNotEmpty));
                }
                let s = OperatorSeal::connect_peer(sock, prior, &cfg.seal_peer)
                    .map_err(|e| vf(VaultFault::Seal(e)))?;
                (Box::new(s), Some(prior))
            }
        };
        let bytes = vault::read_file(backup).map_err(vf)?;
        let (old, old_hash) = Vault::decode(&bytes, seal.as_ref()).map_err(vf)?;
        if old.store_id != cfg.store_id {
            return Err(vf(VaultFault::WrongStore));
        }
        let hardened = cfg.checkpoint.as_ref().is_some_and(|c| c.hardened);
        let freshness = match req.freshness {
            Freshness::External => {
                // The checkpoint comes from the store. Nothing the caller
                // says counts, and nothing reachable means no restore.
                let setup = cfg
                    .checkpoint
                    .as_ref()
                    .ok_or(vf(VaultFault::CheckpointUnavailable))?;
                let newest = setup
                    .newest_verified(cfg.store_id)
                    .map_err(|_| vf(VaultFault::CheckpointUnavailable))?
                    .ok_or(vf(VaultFault::CheckpointUnavailable))?;
                Freshness::Checkpoint {
                    incarnation: newest.body.incarnation,
                    counter: newest.body.vault_counter,
                    manifest_hash: newest.body.manifest_hash,
                }
            }
            other => {
                // A hardened store takes freshness from the store only.
                if hardened {
                    return Err(vf(VaultFault::FreshnessRequired));
                }
                other
            }
        };
        let proven = match freshness {
            Freshness::External => unreachable!("replaced above"),
            Freshness::Checkpoint {
                incarnation,
                counter,
                manifest_hash,
            } => {
                // A fenced-out writer's lineage is superseded by the newer
                // incarnation, whatever counter it reached (finding C2).
                #[cfg(any(test, feature = "test-defeat-restore-incarnation"))]
                let incarnation = if cfg.defeat_restore_incarnation {
                    0
                } else {
                    incarnation
                };
                if old.incarnation < incarnation {
                    return Err(vf(VaultFault::StaleBackup));
                }
                if old.counter < counter {
                    return Err(vf(VaultFault::StaleBackup));
                }
                if old.counter == counter && old_hash != manifest_hash {
                    return Err(vf(VaultFault::Tampered));
                }
                true
            }
            Freshness::DevelopmentReset => false,
        };
        let new_inc = old
            .incarnation
            .checked_add(1)
            .ok_or(vf(VaultFault::Corrupt))?;
        let entries = old
            .list()
            .iter()
            .filter(|i| i.state == EntryState::Active)
            .count();
        let prior = match &req.prior_latch {
            PriorLatch::Path(p) => {
                let l = crate::latch::Latch::open(p, cfg.store_id, old.incarnation)
                    .map_err(|_| vf(VaultFault::Io))?;
                Some(l.read().map_err(|_| vf(VaultFault::Io))?)
            }
            PriorLatch::Unavailable => None,
        };
        // The team state the prior incarnation held rides in the sealed
        // manifest. A roster or a team policy that does not decode, or that
        // names another store, fails the restore before anything activates.
        let carried_team = match &old.team {
            None => None,
            Some(t) => {
                let roster = crate::approval::Roster::decode(&t.roster)
                    .map_err(|_| vf(VaultFault::Corrupt))?;
                let policy = match &t.policy {
                    None => None,
                    Some(b) => Some(Policy::decode(b).map_err(|_| vf(VaultFault::Corrupt))?),
                };
                if roster.store_id != cfg.store_id
                    || policy.as_ref().is_some_and(|p| {
                        p.store_id != cfg.store_id
                            || p.mode != Mode::Team
                            || p.roster_epoch != roster.epoch
                    })
                {
                    return Err(vf(VaultFault::Corrupt));
                }
                Some((roster, policy, t.clone()))
            }
        };
        #[cfg(test)]
        let carried_team = if cfg.defeat_restore_team_carry {
            None
        } else {
            carried_team
        };
        // Rewrap every key under the new incarnation. Under the operator seal
        // the new store gets its own service instance, registered for the new
        // incarnation, and the old instance is left alone: it keeps opening
        // the backup until the fencing evidence revokes it, and a failed
        // restore can be retried from the same backup.
        let (seal, rewrapped): (DynSeal, Vault) = match (&cfg.seal_service, prior_instance) {
            (Some(sock), Some(prior)) => {
                let new_instance = match &cfg.fencing {
                    Some(f) => f.new_instance,
                    None => random16()?,
                };
                if new_instance == prior {
                    return Err(vf(VaultFault::PriorSealRequired));
                }
                let new = operator_seal::store_instance(&cfg.dir, new_instance)
                    .and_then(|_| OperatorSeal::connect_peer(sock, new_instance, &cfg.seal_peer))
                    .and_then(|s| s.register_restore(cfg.store_id, new_inc, prior).map(|_| s))
                    .map_err(|e| vf(VaultFault::Seal(e)))?;
                let next = old.resealed_for(seal.as_ref(), &new, new_inc).map_err(vf)?;
                if next.verify_opens(&new).map_err(vf)? != old.sealed_entries() {
                    return Err(vf(VaultFault::Tampered));
                }
                (Box::new(new), next)
            }
            _ => {
                let next = old.rewrapped_for(seal.as_ref(), new_inc).map_err(vf)?;
                (seal, next)
            }
        };
        // The recovery is requested and B confirms it serves nothing before the
        // new store exists. Evidence is submitted to it after the restore.
        if let Some(setup) = &cfg.fencing {
            let now = (cfg.clock)();
            let nonce = random16()?;
            let r = super::fence_ops::restore_request(&cfg, setup, new_inc, nonce);
            let mut f = crate::fencing::Fence::request(&cfg.dir, setup.config.clone(), r, now)
                .map_err(|_| Refusal::Unavailable)?;
            f.fence(now).map_err(|_| Refusal::Unavailable)?;
        }
        // activated
        let rt = Runtime::bootstrap_with(cfg.clone(), new_inc)?;
        let (carried, torn) = {
            let mut g = rt.guard()?;
            let now = g.now()?;
            let epoch = 0;
            let mut carried = 0usize;
            let mut torn = false;
            if let Some(c) = &prior {
                #[cfg(test)]
                let carry_cleared = cfg.defeat_restore_cleared_carry;
                #[cfg(not(test))]
                let carry_cleared = false;
                for r in &c.records {
                    // A block the given latch marks cleared is not carried,
                    // whatever the backup's age. A latch from before the clear
                    // carries it: the clear is rolled back with it. A block
                    // stays one the operator may clear.
                    if r.cleared && !carry_cleared {
                        continue;
                    }
                    let Some(seq) = g.latch_scope(r.denier_uid, r.scope, now, r.block) else {
                        return Err(Refusal::Unavailable);
                    };
                    let meta = Meta::new(
                        req.uid,
                        AuditAction::Denial,
                        [0; 16],
                        epoch,
                        OUTCOME_ALLOWED,
                    );
                    g.commit(
                        Event::Denial {
                            latch_seq: seq,
                            scope: r.scope,
                            time: now,
                            uid: r.denier_uid,
                        },
                        Some(meta),
                    )?;
                    g.denied.insert(r.scope);
                    carried += 1;
                }
                if c.torn > 0 {
                    // An unknown-scope denial stays a standing store denial.
                    let Some(seq) = g.latch_scope(req.uid, Scope::Store, now, false) else {
                        return Err(Refusal::Unavailable);
                    };
                    let meta = Meta::new(
                        req.uid,
                        AuditAction::Denial,
                        [0; 16],
                        epoch,
                        OUTCOME_ALLOWED,
                    );
                    g.commit(
                        Event::Denial {
                            latch_seq: seq,
                            scope: Scope::Store,
                            time: now,
                            uid: req.uid,
                        },
                        Some(meta),
                    )?;
                    g.denied.insert(Scope::Store);
                    torn = true;
                }
            }
            let outcome = OUTCOME_ALLOWED_DEVELOPMENT_RESET;
            let meta = Meta::new(req.uid, AuditAction::VaultRestore, [0; 16], epoch, outcome);
            g.commit(
                Event::Restored {
                    time: now,
                    prior_incarnation: old.incarnation,
                    from_counter: old.counter,
                    from_hash: old_hash,
                    freshness_proven: u8::from(proven),
                    evidence: if cfg.fencing.is_some() {
                        FENCING_STATE_MACHINE
                    } else {
                        FENCING_DEVELOPMENT_UNFENCED
                    },
                },
                Some(meta),
            )?;
            if let Some((roster, policy, anchor)) = carried_team {
                // Team mode survives the restore: the roster and the team
                // policy come back, so `apply_policy` stays `QuorumRequired`
                // and only a quorum bundle changes either (ADR 0001).
                let meta = Meta::new(
                    req.uid,
                    AuditAction::VaultRestore,
                    [0; 16],
                    policy.as_ref().map_or(0, |p| p.policy_epoch),
                    outcome,
                );
                g.commit(
                    Event::TeamCarried {
                        time: now,
                        prior_incarnation: old.incarnation,
                        roster: anchor.roster,
                        policy: anchor.policy.unwrap_or_default(),
                    },
                    Some(meta),
                )?;
                g.team.set_carried(roster);
                g.policy = policy;
            }
            g.seal = Some(Box::new(seal));
            g.commit_vault(
                rewrapped.clone(),
                VAULT_RESTORE,
                AuditAction::VaultRestore,
                req.uid,
                outcome,
                now,
            )?;
            (carried, torn)
        };
        let vault_counter = rewrapped.counter;
        // No clean-shutdown marker: opening treats the new store as unclean and
        // starts it in ReconcileRequired (ADR 0010).
        drop(rt);
        let (rt, recovery) = Runtime::open(cfg)?;
        Ok((
            rt,
            RestoreReport {
                prior_incarnation: old.incarnation,
                new_incarnation: new_inc,
                from_counter: old.counter,
                vault_counter,
                entries_rewrapped: entries,
                freshness_proven: proven,
                denials_carried: carried,
                carried_torn_as_store_denial: torn,
                denials_unknown: prior.is_none(),
                recovery,
            },
        ))
    }
}

#[path = "seal_migration.rs"]
mod seal_migration;
pub use seal_migration::{describe_seal_payload, SealMigrationReport, SealTarget};

#[cfg(test)]
#[path = "custody_tests.rs"]
mod tests;
