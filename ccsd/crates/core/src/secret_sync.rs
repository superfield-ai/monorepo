//! The operator-run copy of named static secrets between two stores
//! (ADR 0041). A child of [`crate::runtime`], so it shares the runtime's single
//! mutex, journal writer and vault.
//!
//! `ccsd-ctl secret sync` runs three exchanges. The target's offer
//! ([`Runtime::sync_offer`]) answers its store ID, incarnation, a one-time
//! X25519 public key and the rows it holds under the prefix, and keeps the
//! private half in memory for at most [`SYNC_OFFER_TTL_SECS`], one offer per
//! prefix. The source's export ([`Runtime::sync_export`]) opens each value in
//! this process's memory only and seals it to the offer's key. The target's
//! import ([`Runtime::sync_import_begin`], [`Runtime::sync_import_entry`],
//! [`Runtime::sync_commit`]) opens every sealed entry, checks every rule and
//! commits the whole set as one journaled vault commit of kind
//! [`VAULT_SYNC_IMPORT`]. Nothing leaves either core in the clear: `ccsd-ctl`
//! carries ciphertext, store IDs, paths and versions.
//!
//! Rules, all fail closed:
//!
//! * Only an administrator offers, exports, imports or retires. A refusal of
//!   an export or an import is audited.
//! * The set is every Tier 0 [`STATIC_RELEASE_PROVIDER`] entry and every
//!   Tier 1 [`PASSWORD_HASH_PROVIDER`] entry under the prefix by whole
//!   segments, never under `/ccsd` or `/melt/db` (ADR 0041, amended 15
//!   December 2026). A password-hash entry travels sealed core to core like a
//!   static value, with its own row kind [`SYNC_ENTRY_HASH_VALUE`], and the
//!   target installs it at Tier 1 under the same provider, so its only release
//!   there stays the Argon2id hash of ADR 0012.
//! * The target keeps per synced path the source store, incarnation and
//!   version ([`Provenance`]). A lower (incarnation, version) is refused, an
//!   equal one is a no-op, a higher source incarnation needs the operator's
//!   acceptance, a lower one never passes, another source is refused, a
//!   retired path stays retired without `--revive`, and a local path is
//!   written only with `--adopt` and the same owner.
//! * A path is retired only by an explicit retire row. A path the source no
//!   longer lists changes nothing.
//! * Plaintext is held in [`Zeroizing`] buffers, opened at the source and
//!   sealed again at the target, and never formatted.

use std::collections::{BTreeMap, BTreeSet};

use ccsd_protocol::sync_wire::{
    SyncApprovalRequestWire, SyncEntryWire, SyncExportWire, SyncExportedWire, SyncImportWire,
    SyncOfferRequestWire, SyncOfferWire, SyncRowWire, SyncSourceListWire, SyncSourceRowWire,
    SYNC_ENTRY_HASH_VALUE, SYNC_ENTRY_RETIRE, SYNC_ENTRY_VALUE, SYNC_EXPORT_LIST,
    SYNC_EXPORT_REQUEST, SYNC_EXPORT_RUN, SYNC_OFFER_CHECK, SYNC_OFFER_LOOKUP, SYNC_OFFER_NEW,
    SYNC_ROW_ACTIVE, SYNC_ROW_HELD, SYNC_ROW_LOCAL, SYNC_ROW_RETIRED, SYNC_SOURCE_ACTIVE,
    SYNC_SOURCE_RETIRED,
};
use ring::{agreement, hkdf, rand::SystemRandom};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;
use crate::audit::OUTCOME_ALLOWED;
use crate::codec;
use crate::journal::{VAULT_RETIRE, VAULT_SYNC_IMPORT};
use crate::seal::{self, KEY_LEN};
use crate::vault::{EntryState, Provenance, MAX_ENTRIES};

/// How long a target keeps an offer's one-time key: the longest validity of
/// an approval request (ADR 0001), so a team-mode run fits in it.
pub const SYNC_OFFER_TTL_SECS: u64 = crate::approval::MAX_VALIDITY_SECS;
/// Most entries one run exports.
pub const MAX_SYNC_ENTRIES: usize = 1024;
/// Most value bytes one run exports.
pub const MAX_SYNC_BYTES: usize = 32 * 1024 * 1024;
/// Longest canonical Export payload of a team-mode run. It stays well inside
/// one wire byte string with the request and the signatures beside it.
pub const MAX_SYNC_APPROVAL_PAYLOAD: usize = 48 * 1024;

/// Lower caps a process test sets (feature `test-sync-knobs`). Each `None`
/// keeps the shipped cap.
#[derive(Clone, Copy, Debug, Default)]
pub struct SyncCaps {
    pub vault_entries: Option<usize>,
    pub set_entries: Option<usize>,
    pub set_bytes: Option<usize>,
}

const KEY_HASH_DOMAIN: &[u8] = b"ccsd-secret-sync-key-v1\0";
const SALT: &[u8] = b"ccsd-secret-sync-v1";
const ENTRY_DOMAIN: &str = "ccsd-secret-sync-entry-v1";
const EXPORT_DOMAIN: &[u8] = b"ccsd-secret-sync-export-v1\0";
const IMPORT_DOMAIN: &[u8] = b"ccsd-secret-sync-import-v1\0";
const LIST_DOMAIN: &[u8] = b"ccsd-secret-sync-list-v1\0";
const NONCE_LEN: usize = 24;
/// Longest byte string on the wire: a longer sealed entry continues in
/// `sealed_b`.
const SPLIT: usize = ccsd_protocol::MAX_STRING_LEN;

/// Every process kill point compiled into the sync, for
/// `tests/secret_sync_crash_process.rs` (`CCSD_TEST_KILL_AT`).
pub const SYNC_KILL_POINTS: [&str; 5] = [
    KILL_SOURCE_AFTER_EXPORT_RECORD,
    KILL_TARGET_AFTER_STAGE,
    KILL_TARGET_BEFORE_COMMIT_RECORD,
    KILL_TARGET_AFTER_COMMIT_RECORD,
    KILL_TARGET_BEFORE_ENTRY_AUDIT,
];
pub const KILL_SOURCE_AFTER_EXPORT_RECORD: &str = "sync_source_after_export_record";
pub const KILL_TARGET_AFTER_STAGE: &str = "sync_target_after_stage";
/// In `custody.rs`: the new vault file is written, the journal record not.
pub const KILL_TARGET_BEFORE_COMMIT_RECORD: &str = "sync_target_before_commit_record";
/// In `custody.rs`: the journal record is durable, the file not installed.
pub const KILL_TARGET_AFTER_COMMIT_RECORD: &str = "sync_target_after_commit_record";
pub const KILL_TARGET_BEFORE_ENTRY_AUDIT: &str = "sync_target_before_entry_audit";

pub(super) fn kill_point(point: &str) {
    #[cfg(feature = "test-kill-at-step")]
    crate::operator_seal::kill_point(point);
    let _ = point;
}

/// Why a sync or a retire was refused. Each has its own refusal code and
/// reason text. None carries a path or a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFault {
    OfferExpired,
    SyncedPathLocalStore,
    SourceIncarnationNotAccepted,
    SourceIncarnationLower,
    VersionFloor,
    OtherSourceOwnsPath,
    LocalPathNeedsAdopt,
    OwnerMismatch,
    RetiredPathNeedsRevive,
    SetOverCap,
    VaultFull,
    ExportApprovalMissing,
    ExportApprovalMismatch,
    ReservedPrefix,
    BadPrefix,
    TransportOpen,
    ChangedSinceOffer,
    BadKey,
    NoActiveStatic,
    FramesMismatch,
}

impl SyncFault {
    pub const COUNT: u16 = 20;

    pub const ALL: [SyncFault; 20] = [
        SyncFault::OfferExpired,
        SyncFault::SyncedPathLocalStore,
        SyncFault::SourceIncarnationNotAccepted,
        SyncFault::SourceIncarnationLower,
        SyncFault::VersionFloor,
        SyncFault::OtherSourceOwnsPath,
        SyncFault::LocalPathNeedsAdopt,
        SyncFault::OwnerMismatch,
        SyncFault::RetiredPathNeedsRevive,
        SyncFault::SetOverCap,
        SyncFault::VaultFull,
        SyncFault::ExportApprovalMissing,
        SyncFault::ExportApprovalMismatch,
        SyncFault::ReservedPrefix,
        SyncFault::BadPrefix,
        SyncFault::TransportOpen,
        SyncFault::ChangedSinceOffer,
        SyncFault::BadKey,
        SyncFault::NoActiveStatic,
        SyncFault::FramesMismatch,
    ];

    /// The reason a `RuntimeRefused` names.
    pub fn reason(self) -> &'static str {
        match self {
            SyncFault::OfferExpired => "sync offer expired",
            SyncFault::SyncedPathLocalStore => "synced path refused for local store",
            SyncFault::SourceIncarnationNotAccepted => "source incarnation not accepted",
            SyncFault::SourceIncarnationLower => "source incarnation lower",
            SyncFault::VersionFloor => "version floor",
            SyncFault::OtherSourceOwnsPath => "other source owns path",
            SyncFault::LocalPathNeedsAdopt => "local path needs --adopt",
            SyncFault::OwnerMismatch => "owner mismatch",
            SyncFault::RetiredPathNeedsRevive => "retired path needs --revive",
            SyncFault::SetOverCap => "set over cap",
            SyncFault::VaultFull => "vault full",
            SyncFault::ExportApprovalMissing => "export approval missing",
            SyncFault::ExportApprovalMismatch => "export approval mismatch",
            SyncFault::ReservedPrefix => "reserved prefix",
            SyncFault::BadPrefix => "invalid prefix",
            SyncFault::TransportOpen => "sealed entry did not open",
            SyncFault::ChangedSinceOffer => "target changed since offer",
            SyncFault::BadKey => "invalid transport key",
            SyncFault::NoActiveStatic => "no active static secret",
            SyncFault::FramesMismatch => "import frames do not match",
        }
    }
}

pub(super) fn sf(f: SyncFault) -> Refusal {
    Refusal::Sync(f)
}

/// The recipient key hash of a one-time public key: what a team-mode Export
/// approval names and how the target finds its offer.
pub fn key_hash(public: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(KEY_HASH_DOMAIN);
    h.update(public);
    h.finalize().into()
}

/// Refuses a prefix that is not a valid policy path, has a wildcard, is the
/// root, or is or lies under a reserved tree.
pub fn check_prefix(prefix: &str) -> Result<(), SyncFault> {
    if prefix == "/" || prefix.contains('*') || !crate::policy::is_valid_path(prefix) {
        return Err(SyncFault::BadPrefix);
    }
    for reserved in ["/ccsd", "/melt/db"] {
        if prefix == reserved || under(reserved, prefix) {
            return Err(SyncFault::ReservedPrefix);
        }
    }
    Ok(())
}

/// Whether `path` lies under `prefix` by whole segments.
pub fn under(prefix: &str, path: &str) -> bool {
    path.len() > prefix.len() + 1
        && path.starts_with(prefix)
        && path.as_bytes()[prefix.len()] == b'/'
}

/// The value row kind of an entry in the sync set: a Tier 0 static secret is
/// [`SYNC_ENTRY_VALUE`], a Tier 1 password whose only release is its hash is
/// [`SYNC_ENTRY_HASH_VALUE`]. Any other entry is outside the set.
pub(crate) fn value_kind(provider: &str, tier: u8) -> Option<u8> {
    match (provider, tier) {
        (STATIC_RELEASE_PROVIDER, 0) => Some(SYNC_ENTRY_VALUE),
        (PASSWORD_HASH_PROVIDER, 1) => Some(SYNC_ENTRY_HASH_VALUE),
        _ => None,
    }
}

/// The tier and provider a target installs a value row of `kind` under.
fn install_class(kind: u8) -> (u8, &'static str) {
    if kind == SYNC_ENTRY_HASH_VALUE {
        (1, PASSWORD_HASH_PROVIDER)
    } else {
        (0, STATIC_RELEASE_PROVIDER)
    }
}

fn in_set(prefix: &str, e: &crate::vault::SecretInfo) -> bool {
    value_kind(&e.provider, e.tier).is_some() && under(prefix, &e.path)
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// What the transport key binds besides the shared secret.
#[derive(Clone)]
pub(crate) struct Binding {
    pub source_store: [u8; 16],
    pub source_incarnation: u64,
    pub target_store: [u8; 16],
    pub target_incarnation: u64,
    pub target_public: Vec<u8>,
    pub source_public: Vec<u8>,
}

pub(crate) fn transport_key(shared: &[u8], b: &Binding) -> Zeroizing<[u8; KEY_LEN]> {
    let info = codec::encode(&codec::array(vec![
        codec::bytes(&b.source_store),
        codec::uint(b.source_incarnation),
        codec::bytes(&b.target_store),
        codec::uint(b.target_incarnation),
        codec::bytes(&b.target_public),
        codec::bytes(&b.source_public),
    ]));
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(shared);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    // Expanding 32 bytes from SHA-256 HKDF cannot fail.
    prk.expand(&[&info], Len(KEY_LEN))
        .and_then(|o| o.fill(&mut key[..]))
        .expect("hkdf");
    key
}

fn entry_aad(path: &str, version: u64, kind: u8) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::text(ENTRY_DOMAIN),
        codec::text(path),
        codec::uint(version),
        codec::uint(u64::from(kind)),
    ]))
}

/// Seals one value (empty for a retire row) for the transport.
pub(crate) fn seal_entry(
    key: &[u8; KEY_LEN],
    path: &str,
    version: u64,
    kind: u8,
    value: &[u8],
) -> Result<SyncEntryWire, Refusal> {
    let (nonce, ct) = seal::aead_encrypt(key, &entry_aad(path, version, kind), value)
        .map_err(|_| Refusal::Unavailable)?;
    let mut sealed = nonce.to_vec();
    sealed.extend_from_slice(&ct);
    let sealed_b = if sealed.len() > SPLIT {
        sealed.split_off(SPLIT)
    } else {
        Vec::new()
    };
    Ok(SyncEntryWire {
        path: path.to_string(),
        source_version: version,
        kind,
        sealed_a: sealed,
        sealed_b,
    })
}

/// Opens one sealed entry. Any change of key, path, version or kind fails.
pub(crate) fn open_entry(
    key: &[u8; KEY_LEN],
    e: &SyncEntryWire,
) -> Result<Zeroizing<Vec<u8>>, SyncFault> {
    let mut sealed = e.sealed_a.clone();
    sealed.extend_from_slice(&e.sealed_b);
    if sealed.len() < NONCE_LEN + 16 {
        return Err(SyncFault::TransportOpen);
    }
    let nonce: [u8; NONCE_LEN] = sealed[..NONCE_LEN].try_into().expect("24");
    seal::aead_decrypt(
        key,
        &nonce,
        &entry_aad(&e.path, e.source_version, e.kind),
        &sealed[NONCE_LEN..],
    )
    .map_err(|_| SyncFault::TransportOpen)
}

/// The canonical Export payload a team-mode quorum signs (ADR 0001, ADR 0041).
pub fn approval_payload(
    target_store: &[u8; 16],
    target_incarnation: u64,
    rows: &[(String, u64)],
) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::bytes(target_store),
        codec::uint(target_incarnation),
        codec::array(
            rows.iter()
                .map(|(p, v)| codec::array(vec![codec::text(p), codec::uint(*v)]))
                .collect(),
        ),
    ]))
}

/// The fields of a sync Export payload, for `ccsd-approver show`.
/// The decoded sync Export payload: target store ID, target incarnation and
/// the (path, version) list.
pub type SyncApprovalPayload = ([u8; 16], u64, Vec<(String, u64)>);

pub fn decode_approval_payload(bytes: &[u8]) -> Option<SyncApprovalPayload> {
    let value = codec::decode_canonical(bytes, crate::approval::MAX_APPROVAL_PAYLOAD).ok()?;
    let mut f = codec::Fields::new(&value).ok()?;
    let store: [u8; 16] = f.fixed().ok()?;
    let incarnation = f.u64().ok()?;
    let mut list = f.array(MAX_SYNC_ENTRIES).ok()?;
    f.finish().ok()?;
    let mut rows = Vec::new();
    while list.remaining() > 0 {
        let mut r = codec::Fields::new(list.next_value().ok()?).ok()?;
        let path = r
            .text(ccsd_protocol::sync_wire::MAX_SYNC_PATH)
            .ok()?
            .to_string();
        let version = r.u64().ok()?;
        r.finish().ok()?;
        // Valid policy paths only, so `ccsd-approver show` prints no control
        // character, and no zero version.
        if !crate::policy::is_valid_path(&path) || version == 0 {
            return None;
        }
        rows.push((path, version));
    }
    (approval_payload(&store, incarnation, &rows) == bytes).then_some((store, incarnation, rows))
}

/// One offer the target keeps in memory.
pub(super) struct Offer {
    prefix: String,
    session: migration::TargetSession,
    expires_at: u64,
    vault_counter: u64,
    staged: Option<Staged>,
}

struct Staged {
    import: SyncImportWire,
    entries: Vec<SyncEntryWire>,
}

/// The offers a target holds, by recipient key hash. Memory only: a restart
/// loses them.
#[derive(Default)]
pub(super) struct SyncState {
    offers: BTreeMap<[u8; 32], Offer>,
}

/// What an export answers.
pub enum SyncExportReply {
    Exported(SyncExportedWire, Vec<SyncEntryWire>),
    List(SyncSourceListWire),
    Request(SyncApprovalRequestWire),
}

/// The newest version of each path in the set at the source: active, or the
/// newest retired one of a path with no active version.
fn source_rows(v: &Vault, prefix: &str) -> Vec<SyncSourceRowWire> {
    let mut by_path: BTreeMap<String, (u64, bool)> = BTreeMap::new();
    for e in v.list().iter().filter(|e| in_set(prefix, e)) {
        let active = e.state == EntryState::Active;
        let slot = by_path.entry(e.path.clone()).or_insert((0, false));
        if active || (!slot.1 && e.version > slot.0) {
            *slot = (e.version, active);
        }
    }
    by_path
        .into_iter()
        .map(|(path, (version, active))| SyncSourceRowWire {
            path,
            version,
            state: if active {
                SYNC_SOURCE_ACTIVE
            } else {
                SYNC_SOURCE_RETIRED
            },
        })
        .collect()
}

/// What the source sends for one of its rows, given the target's row. `None`
/// sends nothing.
fn plan_row(
    source_store: &[u8; 16],
    source_incarnation: u64,
    row: &SyncSourceRowWire,
    target: Option<&SyncRowWire>,
    revive: &BTreeSet<String>,
) -> Option<u8> {
    // Versions order first: an older backup of the source, restored at a
    // higher incarnation, never replaces a newer target version (ADR 0041).
    let pair = (row.version, source_incarnation);
    let same_source =
        target.filter(|t| t.state != SYNC_ROW_LOCAL && t.source_store_id == *source_store);
    if row.state == SYNC_SOURCE_RETIRED {
        // A retire row only for a path this source synced and the target
        // still holds active.
        return same_source
            .filter(|t| matches!(t.state, SYNC_ROW_ACTIVE | SYNC_ROW_HELD))
            .map(|_| SYNC_ENTRY_RETIRE);
    }
    let Some(t) = same_source else {
        // Nothing synced from this source: a new, local or other-source path.
        // The target decides on the last two.
        return Some(SYNC_ENTRY_VALUE);
    };
    let held = (t.source_version, t.source_incarnation);
    match t.state {
        SYNC_ROW_RETIRED if !revive.contains(&row.path) => None,
        SYNC_ROW_ACTIVE if pair <= held => None,
        // A held row is confirmed by an equal pair; a lower one is refused at
        // the target, so it is not sent.
        SYNC_ROW_HELD if pair < held => None,
        _ => Some(SYNC_ENTRY_VALUE),
    }
}

impl Inner {
    #[cfg(any(test, feature = "test-sync-knobs"))]
    fn sync_caps(&self) -> SyncCaps {
        self.cfg.sync_caps
    }
    #[cfg(not(any(test, feature = "test-sync-knobs")))]
    fn sync_caps(&self) -> SyncCaps {
        SyncCaps::default()
    }

    /// The administrator check of an export and an import. The defeat run of
    /// `secret_sync_tests.rs` turns it off.
    fn require_sync_admin(&self, uid: u32) -> Result<(), Refusal> {
        #[cfg(any(test, feature = "test-defeat-operator-admin"))]
        if self.cfg.defeat_operator_admin {
            return Ok(());
        }
        self.require_admin(uid)
    }

    /// Audits a refused export or import, then returns the refusal.
    fn refuse_sync<T>(
        &mut self,
        uid: u32,
        action: AuditAction,
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(uid, action, [0; 16], epoch, refusal_code(&why));
        if let Ok(t) = self.now() {
            self.audit(Event::AuditOnly { time: t }, meta)?;
        }
        Err(why)
    }

    /// The rows the target holds under `prefix`: each local static entry with
    /// an active version, and each synced path.
    fn target_rows(&self, prefix: &str) -> Vec<SyncRowWire> {
        let v = self.vault.as_ref().expect("checked");
        let mut rows: BTreeMap<String, SyncRowWire> = BTreeMap::new();
        for e in v.list().iter().filter(|e| in_set(prefix, e)) {
            let r = rows.entry(e.path.clone()).or_insert(SyncRowWire {
                path: e.path.clone(),
                version: 0,
                owner_uid: e.owner_uid,
                source_store_id: [0; 16],
                source_incarnation: 0,
                source_version: 0,
                state: SYNC_ROW_LOCAL,
            });
            if e.state == EntryState::Active {
                r.version = e.version;
            }
        }
        rows.retain(|path, r| {
            match v.provenance.get(path) {
                Some(p) => {
                    r.source_store_id = p.source_store;
                    r.source_incarnation = p.source_incarnation;
                    r.source_version = p.source_version;
                    r.state = if p.retired {
                        SYNC_ROW_RETIRED
                    } else if p.synced_incarnation != v.incarnation {
                        SYNC_ROW_HELD
                    } else {
                        SYNC_ROW_ACTIVE
                    };
                    true
                }
                // A local path with nothing active is not offered.
                None => r.version > 0,
            }
        });
        rows.into_values().collect()
    }
}

impl Runtime {
    /// Target: an offer for `prefix`, the rows only for a check, or the live
    /// offer named by its key hash. Administrators only.
    pub fn sync_offer(
        &self,
        uid: u32,
        req: &SyncOfferRequestWire,
    ) -> Result<SyncOfferWire, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        check_prefix(&req.prefix).map_err(sf)?;
        g.vault_ready()?;
        let now = g.now()?;
        // Expired offers go first, so a lookup never finds one.
        g.sync.offers.retain(|_, o| o.expires_at > now);
        let (store_id, incarnation) = {
            let v = g.vault.as_ref().expect("checked");
            (v.store_id, v.incarnation)
        };
        let rows = g.target_rows(&req.prefix);
        let (public_key, expires_at) = match req.mode {
            SYNC_OFFER_CHECK => (Vec::new(), 0),
            SYNC_OFFER_NEW => {
                let session = migration::TargetSession::new()?;
                let public = session.public().to_vec();
                let counter = g.vault.as_ref().expect("checked").counter;
                // One live offer per prefix: a newer one replaces it.
                g.sync.offers.retain(|_, o| o.prefix != req.prefix);
                let expires_at = now.saturating_add(SYNC_OFFER_TTL_SECS);
                g.sync.offers.insert(
                    key_hash(&public),
                    Offer {
                        prefix: req.prefix.clone(),
                        session,
                        expires_at,
                        vault_counter: counter,
                        staged: None,
                    },
                );
                (public, expires_at)
            }
            SYNC_OFFER_LOOKUP => {
                let o = g
                    .sync
                    .offers
                    .get(&req.key_hash)
                    .filter(|o| o.prefix == req.prefix)
                    .ok_or(sf(SyncFault::OfferExpired))?;
                (o.session.public().to_vec(), o.expires_at)
            }
            _ => return Err(sf(SyncFault::FramesMismatch)),
        };
        Ok(SyncOfferWire {
            store_id,
            incarnation,
            public_key,
            expires_at,
            rows,
        })
    }

    /// Source: the export sealed to `x.offer`, the names and versions under
    /// the prefix, or the team-mode approval request. Administrators only.
    pub fn sync_export(&self, uid: u32, x: &SyncExportWire) -> Result<SyncExportReply, Refusal> {
        let mut g = self.guard()?;
        let act = AuditAction::SyncExport;
        if let Err(r) = g.require_sync_admin(uid) {
            return g.refuse_sync(uid, act, r);
        }
        if let Err(r) = g.require_normal() {
            return g.refuse_sync(uid, act, r);
        }
        if g.denied_store_wide() {
            return g.refuse_sync(uid, act, Refusal::Denied);
        }
        // No secret leaves the vault while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse_sync(uid, act, r);
        }
        if let Err(f) = check_prefix(&x.prefix) {
            return g.refuse_sync(uid, act, sf(f));
        }
        g.vault_ready()?;
        let now = g.now()?;
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let team = g.is_team();
        let (store_id, incarnation, rows) = {
            let v = g.vault.as_ref().expect("checked");
            (v.store_id, v.incarnation, source_rows(v, &x.prefix))
        };
        if x.mode == SYNC_EXPORT_LIST {
            // A read of names and versions: audited, no value, no quorum.
            let mut h = Sha256::new();
            h.update(LIST_DOMAIN);
            h.update(x.prefix.as_bytes());
            let meta = Meta::new(uid, act, [0; 16], epoch, OUTCOME_ALLOWED)
                .with_detail(h.finalize().into());
            g.audit(Event::AuditOnly { time: now }, meta)?;
            return Ok(SyncExportReply::List(SyncSourceListWire {
                store_id,
                incarnation,
                team,
                rows,
            }));
        }
        let offer = &x.offer;
        if offer.public_key.len() != ccsd_protocol::sync_wire::SYNC_PUBLIC_KEY_LEN {
            return g.refuse_sync(uid, act, sf(SyncFault::BadKey));
        }
        let revive: BTreeSet<String> = x.revive.iter().cloned().collect();
        let targets: BTreeMap<&str, &SyncRowWire> =
            offer.rows.iter().map(|r| (r.path.as_str(), r)).collect();
        let plan: Vec<(String, u64, u8)> = {
            let v = g.vault.as_ref().expect("checked");
            rows.iter()
                .filter_map(|r| {
                    plan_row(
                        &store_id,
                        incarnation,
                        r,
                        targets.get(r.path.as_str()).copied(),
                        &revive,
                    )
                    .map(|k| (r.path.clone(), r.version, k))
                })
                // A value row names the class of the entry it carries, so the
                // target keeps its tier and provider.
                .map(|(path, version, k)| {
                    let k = if k == SYNC_ENTRY_VALUE {
                        v.latest_active(&path)
                            .and_then(|e| value_kind(&e.provider, e.tier))
                            .unwrap_or(k)
                    } else {
                        k
                    };
                    (path, version, k)
                })
                .collect()
        };
        let listed: Vec<(String, u64)> = plan.iter().map(|p| (p.0.clone(), p.1)).collect();
        let payload = approval_payload(&offer.store_id, offer.incarnation, &listed);
        let caps = g.sync_caps();
        let over = plan.len() > caps.set_entries.unwrap_or(MAX_SYNC_ENTRIES)
            || (team && payload.len() > MAX_SYNC_APPROVAL_PAYLOAD);
        if over {
            return g.refuse_sync(uid, act, sf(SyncFault::SetOverCap));
        }
        let hash = key_hash(&offer.public_key);
        match (team, x.mode) {
            (false, SYNC_EXPORT_RUN) if x.bundle.is_empty() => {}
            (false, _) => return g.refuse_sync(uid, act, sf(SyncFault::ExportApprovalMismatch)),
            (true, SYNC_EXPORT_REQUEST) => {
                return match g.sync_approval_request(uid, &x.prefix, hash, &payload) {
                    Ok(req) => Ok(SyncExportReply::Request(req)),
                    Err(r) => g.refuse_sync(uid, act, r),
                };
            }
            (true, SYNC_EXPORT_RUN) => {
                if x.bundle.is_empty() {
                    return g.refuse_sync(uid, act, sf(SyncFault::ExportApprovalMissing));
                }
                if let Err(r) = g.sync_consume_approval(uid, &x.prefix, hash, &payload, &x.bundle) {
                    return g.refuse_sync(uid, act, r);
                }
            }
            _ => return g.refuse_sync(uid, act, sf(SyncFault::FramesMismatch)),
        }
        // The source's one-time key. A low-order target key fails here,
        // before any record or frame.
        let rng = SystemRandom::new();
        let private = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| Refusal::Unavailable)?;
        let source_public = private
            .compute_public_key()
            .map_err(|_| Refusal::Unavailable)?
            .as_ref()
            .to_vec();
        let binding = Binding {
            source_store: store_id,
            source_incarnation: incarnation,
            target_store: offer.store_id,
            target_incarnation: offer.incarnation,
            target_public: offer.public_key.clone(),
            source_public: source_public.clone(),
        };
        let key = agreement::agree_ephemeral(
            private,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, &offer.public_key),
            |s| (s.iter().any(|b| *b != 0)).then(|| transport_key(s, &binding)),
        )
        .ok()
        .flatten();
        let Some(key) = key else {
            return g.refuse_sync(uid, act, sf(SyncFault::BadKey));
        };
        // The export record binds the target, its incarnation, the key hash
        // and each path's name digest, and is durable before any frame.
        let mut h = Sha256::new();
        h.update(EXPORT_DOMAIN);
        h.update(offer.store_id);
        h.update(offer.incarnation.to_be_bytes());
        h.update(hash);
        for (path, version, kind) in &plan {
            h.update(secret_name_digest(path));
            h.update(version.to_be_bytes());
            h.update([*kind]);
        }
        let meta = Meta::new(uid, act, offer.store_id, epoch, OUTCOME_ALLOWED)
            .with_detail(h.finalize().into());
        g.audit(Event::AuditOnly { time: now }, meta)?;
        kill_point(KILL_SOURCE_AFTER_EXPORT_RECORD);
        let mut entries = Vec::with_capacity(plan.len());
        let mut total = 0usize;
        for (path, version, kind) in &plan {
            let value = if *kind != SYNC_ENTRY_RETIRE {
                let opened = {
                    let seal = g.seal.as_ref().expect("checked");
                    let v = g.vault.as_ref().expect("checked");
                    let entry = v.latest_active(path).expect("planned from the vault");
                    v.open_entry(seal, entry)
                };
                match opened {
                    Ok(value) => value,
                    Err(f) => return Err(g.poison_vault(uid, &f)),
                }
            } else {
                Zeroizing::new(Vec::new())
            };
            total += value.len();
            if total > caps.set_bytes.unwrap_or(MAX_SYNC_BYTES) {
                return Err(sf(SyncFault::SetOverCap));
            }
            entries.push(seal_entry(&key, path, *version, *kind, &value)?);
        }
        Ok(SyncExportReply::Exported(
            SyncExportedWire {
                store_id,
                incarnation,
                sender_public: source_public,
                count: entries.len() as u64,
            },
            entries,
        ))
    }

    /// Target: starts the import of the offer named by `x.key_hash`.
    pub fn sync_import_begin(&self, uid: u32, x: SyncImportWire) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        if let Err(r) = g.require_sync_admin(uid) {
            return g.refuse_sync(uid, AuditAction::SyncImport, r);
        }
        let now = g.now()?;
        g.sync.offers.retain(|_, o| o.expires_at > now);
        if x.count > MAX_SYNC_ENTRIES as u64 {
            return Err(sf(SyncFault::SetOverCap));
        }
        let offer = g
            .sync
            .offers
            .get_mut(&x.key_hash)
            .ok_or(sf(SyncFault::OfferExpired))?;
        offer.staged = Some(Staged {
            import: x,
            entries: Vec::new(),
        });
        Ok(())
    }

    /// Target: stages one sealed entry of the import begun on `key_hash`.
    pub fn sync_import_entry(
        &self,
        uid: u32,
        key_hash: &[u8; 32],
        entry: SyncEntryWire,
    ) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        g.require_sync_admin(uid)?;
        let staged = g
            .sync
            .offers
            .get_mut(key_hash)
            .and_then(|o| o.staged.as_mut())
            .ok_or(sf(SyncFault::OfferExpired))?;
        if staged.entries.len() as u64 >= staged.import.count {
            return Err(sf(SyncFault::FramesMismatch));
        }
        staged.entries.push(entry);
        Ok(())
    }

    /// Target: opens and checks every staged entry and commits the import as
    /// one journaled vault commit. The offer is consumed, committed or not.
    pub fn sync_commit(
        &self,
        uid: u32,
        key_hash: &[u8; 32],
    ) -> Result<ccsd_protocol::sync_wire::SyncCommittedWire, Refusal> {
        let mut g = self.guard()?;
        let act = AuditAction::SyncImport;
        if let Err(r) = g.require_sync_admin(uid) {
            return g.refuse_sync(uid, act, r);
        }
        let now = g.now()?;
        g.sync.offers.retain(|_, o| o.expires_at > now);
        let Some(offer) = g.sync.offers.remove(key_hash) else {
            return g.refuse_sync(uid, act, sf(SyncFault::OfferExpired));
        };
        kill_point(KILL_TARGET_AFTER_STAGE);
        match g.sync_commit_offer(uid, offer, now) {
            Ok(c) => Ok(c),
            Err(r) => g.refuse_sync(uid, act, r),
        }
    }

    /// Retires the active version of the static secret `path`, under the
    /// state lock. Administrators only. Allowed under a denial: it takes
    /// authority away. Returns the retired version.
    pub fn retire_static_secret(&self, uid: u32, path: &str) -> Result<u64, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        if path.starts_with(crate::vault::SIGNING_KEY_PREFIX) {
            return Err(Refusal::Vault(VaultFault::BadName));
        }
        g.vault_ready()?;
        let now = g.now()?;
        let version = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .filter(|e| value_kind(&e.provider, e.tier).is_some())
            .map(|e| e.version)
            .ok_or(sf(SyncFault::NoActiveStatic))?;
        let mut next = g
            .vault
            .as_ref()
            .expect("checked")
            .with_retire(path, version)
            .map_err(Refusal::Vault)?;
        let counter = next.counter;
        if let Some(p) = next.provenance.get_mut(path) {
            p.retired = true;
            p.changed_at = counter;
        }
        g.commit_vault_detail(
            next,
            VAULT_RETIRE,
            AuditAction::VaultRetire,
            uid,
            OUTCOME_ALLOWED,
            now,
            secret_name_digest(path),
        )?;
        Ok(version)
    }
}

/// One decided change at the target.
enum Change {
    Install(Zeroizing<Vec<u8>>),
    Retire,
    /// Confirms an equal pair: only the provenance's incarnation stamp moves.
    Confirm,
}

impl Inner {
    fn sync_commit_offer(
        &mut self,
        uid: u32,
        offer: Offer,
        now: u64,
    ) -> Result<ccsd_protocol::sync_wire::SyncCommittedWire, Refusal> {
        self.require_normal()?;
        if self.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        self.vault_ready()?;
        let Some(staged) = offer.staged else {
            return Err(sf(SyncFault::FramesMismatch));
        };
        let x = staged.import;
        if staged.entries.len() as u64 != x.count {
            return Err(sf(SyncFault::FramesMismatch));
        }
        let vault = self.vault.as_ref().expect("checked");
        // A local write between the offer and the commit changes the base.
        if vault.counter != offer.vault_counter {
            return Err(sf(SyncFault::ChangedSinceOffer));
        }
        let binding = Binding {
            source_store: x.source_store_id,
            source_incarnation: x.source_incarnation,
            target_store: vault.store_id,
            target_incarnation: vault.incarnation,
            target_public: offer.session.public().to_vec(),
            source_public: x.sender_public.clone(),
        };
        let key = offer
            .session
            .agree(&x.sender_public, |s| transport_key(s, &binding))
            .map_err(|_| sf(SyncFault::BadKey))?;
        // Incarnation of the source against what this store holds from it.
        let held_max = vault
            .provenance
            .iter()
            .filter(|(p, v)| under(&offer.prefix, p) && v.source_store == x.source_store_id)
            .map(|(_, v)| v.source_incarnation)
            .max();
        if let Some(held) = held_max {
            if x.source_incarnation < held {
                return Err(sf(SyncFault::SourceIncarnationLower));
            }
            if x.source_incarnation > held && x.accept_source_incarnation != x.source_incarnation {
                return Err(sf(SyncFault::SourceIncarnationNotAccepted));
            }
        }
        if x.accept_source_incarnation != 0 && x.accept_source_incarnation != x.source_incarnation {
            return Err(sf(SyncFault::SourceIncarnationNotAccepted));
        }
        let revive: BTreeSet<&str> = x.revive.iter().map(String::as_str).collect();
        let mut seen = BTreeSet::new();
        let mut changes: Vec<(String, u64, u8, Change)> = Vec::new();
        for e in &staged.entries {
            if !under(&offer.prefix, &e.path)
                || !seen.insert(e.path.clone())
                || !matches!(
                    e.kind,
                    SYNC_ENTRY_VALUE | SYNC_ENTRY_HASH_VALUE | SYNC_ENTRY_RETIRE
                )
                || e.source_version == 0
            {
                return Err(sf(SyncFault::FramesMismatch));
            }
            let value = open_entry(&key, e).map_err(sf)?;
            if e.kind == SYNC_ENTRY_RETIRE && !value.is_empty() {
                return Err(sf(SyncFault::FramesMismatch));
            }
            // The version floor orders by source version, then incarnation:
            // see `plan_row`.
            let pair = (e.source_version, x.source_incarnation);
            let prov = vault.provenance.get(&e.path);
            let infos = vault.info(&e.path);
            if infos.iter().any(|i| i.owner_uid != x.owner_uid) {
                return Err(sf(SyncFault::OwnerMismatch));
            }
            // Every version the target holds of the path is of the class the
            // row carries: a value row never changes a path's tier or
            // provider, and a retire row touches only a path in the set.
            let class_ok = |i: &crate::vault::SecretInfo| {
                let have = value_kind(&i.provider, i.tier);
                if e.kind == SYNC_ENTRY_RETIRE {
                    have.is_some()
                } else {
                    have == Some(e.kind)
                }
            };
            if !infos.iter().all(class_ok) {
                return Err(Refusal::Vault(VaultFault::BadName));
            }
            let local_active = infos.iter().any(|i| i.state == EntryState::Active);
            let change = match prov {
                Some(p) if p.source_store != x.source_store_id && !(p.retired && x.adopt) => {
                    return Err(sf(SyncFault::OtherSourceOwnsPath));
                }
                Some(p) if p.source_store == x.source_store_id => {
                    let held = (p.source_version, p.source_incarnation);
                    if pair < held {
                        return Err(sf(SyncFault::VersionFloor));
                    }
                    match e.kind {
                        SYNC_ENTRY_RETIRE if p.retired => continue,
                        SYNC_ENTRY_RETIRE => Change::Retire,
                        _ if p.retired && !revive.contains(e.path.as_str()) => continue,
                        _ if p.retired => Change::Install(value),
                        _ if pair == held && p.synced_incarnation == vault.incarnation => continue,
                        _ if pair == held => Change::Confirm,
                        _ => Change::Install(value),
                    }
                }
                // No provenance (or a retired one from a lost source that the
                // operator adopts): a local path.
                _ => {
                    if e.kind == SYNC_ENTRY_RETIRE {
                        continue;
                    }
                    if local_active && !x.adopt {
                        return Err(sf(SyncFault::LocalPathNeedsAdopt));
                    }
                    Change::Install(value)
                }
            };
            changes.push((e.path.clone(), e.source_version, e.kind, change));
        }
        // An accepted higher source incarnation is recorded on every row this
        // source holds under the prefix, also when nothing else changes, so
        // the next sync needs no second acceptance and an export from the old
        // incarnation (a fenced old writer) is refused from now on.
        let accepted = held_max.is_some_and(|held| x.source_incarnation > held);
        if changes.is_empty() && !accepted {
            return Ok(ccsd_protocol::sync_wire::SyncCommittedWire {
                installed: 0,
                retired: 0,
                vault_counter: vault.counter,
            });
        }
        let installs = changes
            .iter()
            .filter(|c| matches!(c.3, Change::Install(_)))
            .count();
        if vault.len() + installs > self.sync_caps().vault_entries.unwrap_or(MAX_ENTRIES) {
            return Err(sf(SyncFault::VaultFull));
        }
        let base_counter = vault.counter;
        let incarnation = vault.incarnation;
        let mut next = vault.clone();
        let (mut installed, mut retired) = (0u64, 0u64);
        let mut digest = Sha256::new();
        digest.update(IMPORT_DOMAIN);
        let mut owed = 0u64;
        for (path, version, kind, change) in &changes {
            let changed = match change {
                Change::Install(value) => {
                    let seal = self.seal.as_ref().expect("checked");
                    let (tier, provider) = install_class(*kind);
                    next = next
                        .with_import(seal, x.owner_uid, path, tier, provider, value, now)
                        .map_err(Refusal::Vault)?
                        .0;
                    installed += 1;
                    true
                }
                Change::Retire => {
                    if let Some(active) = next.latest_active(path).map(|e| e.version) {
                        next = next.with_retire(path, active).map_err(Refusal::Vault)?;
                    }
                    retired += 1;
                    true
                }
                Change::Confirm => false,
            };
            let row = next.provenance.entry(path.clone()).or_insert(Provenance {
                source_store: x.source_store_id,
                source_incarnation: x.source_incarnation,
                source_version: *version,
                retired: false,
                synced_incarnation: incarnation,
                changed_at: base_counter + 1,
            });
            row.source_store = x.source_store_id;
            row.source_incarnation = x.source_incarnation;
            row.source_version = *version;
            row.retired = *kind == SYNC_ENTRY_RETIRE;
            row.synced_incarnation = incarnation;
            if changed {
                row.changed_at = base_counter + 1;
                owed += 1;
                digest.update(secret_name_digest(path));
                digest.update(version.to_be_bytes());
                digest.update([*kind]);
            }
        }
        if accepted {
            for (path, row) in next.provenance.iter_mut() {
                if under(&offer.prefix, path) && row.source_store == x.source_store_id {
                    row.source_incarnation = row.source_incarnation.max(x.source_incarnation);
                }
            }
        }
        // One commit: the counter moves by one whatever the set's size.
        next.counter = base_counter + 1;
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&owed.to_be_bytes());
        self.commit_vault_keyed(
            next,
            VAULT_SYNC_IMPORT,
            AuditAction::SyncImport,
            uid,
            OUTCOME_ALLOWED,
            now,
            id,
            digest.finalize().into(),
        )?;
        kill_point(KILL_TARGET_BEFORE_ENTRY_AUDIT);
        let entries: Vec<(String, u64, u8)> = changes
            .iter()
            .filter(|c| !matches!(c.3, Change::Confirm))
            .map(|c| (c.0.clone(), c.1, c.2))
            .collect();
        for (path, version, kind) in entries {
            self.audit_sync_entry(uid, &path, version, kind, now)?;
        }
        Ok(ccsd_protocol::sync_wire::SyncCommittedWire {
            installed,
            retired,
            vault_counter: base_counter + 1,
        })
    }

    /// The per-path record of an import: the name digest and the source
    /// version with the row kind.
    fn audit_sync_entry(
        &mut self,
        uid: u32,
        path: &str,
        version: u64,
        kind: u8,
        now: u64,
    ) -> Result<(), Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&version.to_be_bytes());
        id[8] = kind;
        let meta = Meta::new(uid, AuditAction::SyncEntry, id, epoch, OUTCOME_ALLOWED)
            .with_detail(secret_name_digest(path));
        self.audit(Event::AuditOnly { time: now }, meta)
    }

    /// Writes the per-path records a sync commit is owed after a crash between
    /// the commit record and them, from the provenance it wrote.
    pub(super) fn write_owed_sync_entries(
        &mut self,
        owed: Option<SyncOwed>,
    ) -> Result<(), Refusal> {
        let Some(o) = owed else { return Ok(()) };
        if o.seen.len() as u64 >= o.owed {
            return Ok(());
        }
        let Some(v) = self.vault.as_ref() else {
            return Ok(());
        };
        let missing: Vec<(String, u64, u8)> = v
            .provenance
            .iter()
            .filter(|(path, p)| {
                p.changed_at == o.counter && !o.seen.contains(&secret_name_digest(path))
            })
            .map(|(path, p)| {
                let kind = if p.retired {
                    SYNC_ENTRY_RETIRE
                } else {
                    v.latest_active(path)
                        .and_then(|e| value_kind(&e.provider, e.tier))
                        .unwrap_or(SYNC_ENTRY_VALUE)
                };
                (path.clone(), p.source_version, kind)
            })
            .collect();
        let Ok(now) = self.now() else { return Ok(()) };
        for (path, version, kind) in missing {
            self.audit_sync_entry(o.uid, &path, version, kind, now)?;
        }
        Ok(())
    }
}

/// The per-path records the last sync commit of a journal is owed, rebuilt by
/// replay.
pub(super) struct SyncOwed {
    pub uid: u32,
    pub counter: u64,
    pub owed: u64,
    pub seen: BTreeSet<[u8; 32]>,
}

impl SyncOwed {
    /// Tracks one replayed record. A sync commit starts a new count. Each
    /// per-path record after it is seen.
    pub(super) fn track(
        cur: &mut Option<SyncOwed>,
        event: &Event,
        rec: Option<&crate::audit::AuditRecord>,
    ) {
        match (event, rec) {
            (Event::VaultCommit { kind, counter, .. }, Some(r)) if *kind == VAULT_SYNC_IMPORT => {
                let mut n = [0u8; 8];
                n.copy_from_slice(&r.session_id[..8]);
                *cur = Some(SyncOwed {
                    uid: r.principal_uid,
                    counter: *counter,
                    owed: u64::from_be_bytes(n),
                    seen: BTreeSet::new(),
                });
            }
            (Event::VaultCommit { .. }, _) => *cur = None,
            (Event::AuditOnly { .. }, Some(r)) if r.action == AuditAction::SyncEntry as u8 => {
                if let Some(c) = cur.as_mut() {
                    c.seen.insert(r.detail);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "secret_sync_tests.rs"]
mod secret_sync_tests;
