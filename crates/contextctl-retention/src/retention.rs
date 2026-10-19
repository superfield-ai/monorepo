//! Independent retention policies (`ctx-retention-export`,
//! `docs/contextctl/architecture.md` §§4, 12.2).
//!
//! Four classes age on their own clocks: source revisions (`sources`,
//! `records`, `relationships`), projection revisions, delivery receipts, and
//! execution retry identities (idempotency epochs). Configuration kinds
//! (`domains`, `templates`, `channels`, `policies`) are never expired here:
//! a backup manifest and a published projection name their revisions.
//!
//! Expiry never touches a current head, a revision a live read pin still sees,
//! a revision the caller pins (an operation's inputs), or an epoch a pending
//! outbox intent or the caller pins. An expired revision is withdrawn the way a
//! purge withdraws it: a commit carries its path marker, so readers stop seeing
//! it at once, and a restore under the current overlay cannot bring it back.
//! The bytes are then erased. A run stopped between the two steps leaves the
//! revision unreadable, and the next run finishes the erasure.
//!
//! A revision whose publishing commit has left the journal has no known age and
//! is kept. Each run reports what it withdrew, what it kept and why, what it
//! physically deleted, which retained objects are unavailable, and which
//! backups expired or still hold withdrawn content.

use crate::backup::{Manifest, MANIFEST_FILE};
use contextctl::schema::Identifier;
use contextctl::store::{
    CommitRequest, EraseReport, NamespaceStore, ObjectPath, StoreError, StoreSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RetentionClass {
    Source,
    Projection,
    Delivery,
    Execution,
}

impl RetentionClass {
    /// The class an object kind ages under; `None` for configuration kinds.
    pub fn of_kind(kind: &str) -> Option<Self> {
        match kind {
            "sources" | "records" | "relationships" => Some(RetentionClass::Source),
            "projections" => Some(RetentionClass::Projection),
            "deliveries" => Some(RetentionClass::Delivery),
            _ => None,
        }
    }
}

/// How long one class keeps superseded revisions. A revision is expired only
/// when it is past every bound that is set; with no bound set nothing expires.
/// For [`RetentionClass::Execution`] the units are epochs, not revisions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Keep at least this many superseded revisions per head (epochs before
    /// the current one, for executions).
    pub keep_latest: Option<usize>,
    /// Keep anything published within this many commits of the head. Unused
    /// for executions.
    pub max_age_commits: Option<u64>,
}

impl RetentionPolicy {
    fn is_set(&self) -> bool {
        self.keep_latest.is_some() || self.max_age_commits.is_some()
    }
}

/// One policy per class; a class absent from the map keeps everything.
pub type RetentionPolicies = BTreeMap<RetentionClass, RetentionPolicy>;

/// What the caller holds beyond the store's own read pins and pending intents:
/// revisions an in-flight operation reads, and the epochs it will retry under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionPins {
    /// Relative object paths (`<kind>/<id>/revisions/<rev>.jsonl`).
    pub revisions: BTreeSet<String>,
    pub epochs: BTreeSet<u64>,
}

/// Why a superseded revision was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptBecause {
    /// A live read pin's position still sees it as the head.
    ReadPin,
    /// The caller pinned it.
    Pinned,
    /// Its publishing commit has left the journal.
    UnknownAge,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassReport {
    /// Revisions this run withdrew.
    pub expired: Vec<String>,
    /// Revisions the policy would expire but something holds.
    pub kept: Vec<(String, KeptBecause)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionPlan {
    pub at_commit: u64,
    pub classes: BTreeMap<RetentionClass, ClassReport>,
    pub retire_epochs: Vec<u64>,
    /// Epochs the execution policy would retire but pending work pins.
    pub pinned_epochs: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub plan: RetentionPlan,
    /// The commit that withdrew the expired revisions, if any.
    pub expiry_commit: Option<u64>,
    pub retired_epochs: Vec<u64>,
    /// Bytes physically removed this run (expired and purged alike).
    pub erased: EraseReport,
    /// Withdrawn bytes still on disk after the run.
    pub pending_erasures: EraseReport,
    /// Retained, unwithdrawn objects whose bytes are missing or damaged.
    pub unavailable_evidence: Vec<String>,
}

/// What a request for one revision as evidence would find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStatus {
    Available,
    /// Purged or expired: withdrawn by a committed marker.
    Withdrawn,
    /// Never committed in this namespace.
    Unknown,
    /// Committed and not withdrawn, but its bytes are missing or damaged.
    Unavailable,
}

#[derive(Debug)]
pub enum RetentionError {
    Store(StoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for RetentionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RetentionError::Store(e) => write!(f, "store: {e}"),
            RetentionError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for RetentionError {}

impl From<StoreError> for RetentionError {
    fn from(e: StoreError) -> Self {
        RetentionError::Store(e)
    }
}

impl From<std::io::Error> for RetentionError {
    fn from(e: std::io::Error) -> Self {
        RetentionError::Io(e)
    }
}

/// Per head key, the revisions the journal still shows it moving to, oldest
/// first, and the commit each object was published at.
struct History {
    published: BTreeMap<String, u64>,
    moves: BTreeMap<String, Vec<(u64, String)>>,
}

fn history(store: &NamespaceStore) -> Result<History, StoreError> {
    let window = store.replay_window();
    let after = window.oldest_commit_seq.saturating_sub(1);
    let changes = match store.changes_since(after) {
        Ok(c) => c,
        Err(StoreError::HistoryExpired { .. }) => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut published = BTreeMap::new();
    let mut moves: BTreeMap<String, Vec<(u64, String)>> = BTreeMap::new();
    for c in changes {
        for path in c.objects {
            published.insert(path, c.commit_seq);
        }
        for (key, rev) in c.heads {
            moves.entry(key).or_default().push((c.commit_seq, rev));
        }
    }
    Ok(History { published, moves })
}

impl History {
    /// Whether `revision` was the head of `key` at commit `at`.
    fn head_at(&self, key: &str, revision: &str, at: u64) -> bool {
        self.moves
            .get(key)
            .and_then(|m| m.iter().rev().find(|(seq, _)| *seq <= at))
            .is_some_and(|(_, rev)| rev == revision)
    }
}

/// Decide what the policies expire at the store's current position. Nothing is
/// written.
pub fn plan(
    store: &NamespaceStore,
    policies: &RetentionPolicies,
    pins: &RetentionPins,
) -> Result<RetentionPlan, StoreError> {
    let snapshot = store.snapshot();
    let head = snapshot.current_at;
    let history = history(store)?;
    let read_pins = store.read_pins();
    let mut plan = RetentionPlan {
        at_commit: head,
        ..RetentionPlan::default()
    };

    // Superseded revisions per head key, newest first by publishing commit;
    // unknown ages sort last and are always kept.
    let mut superseded: BTreeMap<String, Vec<(Option<u64>, String, String)>> = BTreeMap::new();
    for path in snapshot.retained_paths() {
        let Ok(object) = ObjectPath::parse(path) else {
            continue;
        };
        let key = object.head_key();
        if snapshot.head(&key) == Some(object.revision_id()) {
            continue;
        }
        superseded.entry(key).or_default().push((
            history.published.get(path).copied(),
            object.revision_id().to_string(),
            path.to_string(),
        ));
    }
    for (key, mut revisions) in superseded {
        let kind = key.split('/').next().unwrap_or_default();
        let Some(class) = RetentionClass::of_kind(kind) else {
            continue;
        };
        let Some(policy) = policies.get(&class).filter(|p| p.is_set()) else {
            continue;
        };
        revisions.sort_by(|a, b| b.0.unwrap_or(u64::MAX).cmp(&a.0.unwrap_or(u64::MAX)));
        let report = plan.classes.entry(class).or_default();
        for (rank, (published, revision, path)) in revisions.into_iter().enumerate() {
            let past_count = policy.keep_latest.is_none_or(|n| rank >= n);
            let past_age = match (policy.max_age_commits, published) {
                (None, _) => true,
                (Some(max), Some(seq)) => head.saturating_sub(seq) > max,
                (Some(_), None) => false,
            };
            if !(past_count && past_age) {
                continue;
            }
            if published.is_none() {
                report.kept.push((path, KeptBecause::UnknownAge));
            } else if pins.revisions.contains(&path) {
                report.kept.push((path, KeptBecause::Pinned));
            } else if read_pins
                .values()
                .any(|at| history.head_at(&key, &revision, *at))
            {
                report.kept.push((path, KeptBecause::ReadPin));
            } else {
                report.expired.push(path);
            }
        }
    }

    if let Some(keep) = policies
        .get(&RetentionClass::Execution)
        .and_then(|p| p.keep_latest)
    {
        let current = store.current_epoch();
        let retired = store.retired_epochs();
        let pending: BTreeSet<u64> = store
            .pending_outbox()
            .iter()
            .filter_map(|i| i.epoch)
            .collect();
        for epoch in 1..current.saturating_sub(keep as u64) {
            if retired.contains(&epoch) {
                continue;
            }
            if pending.contains(&epoch) || pins.epochs.contains(&epoch) {
                plan.pinned_epochs.push(epoch);
            } else {
                plan.retire_epochs.push(epoch);
            }
        }
    }
    Ok(plan)
}

/// Commit the plan's expiry barrier and retire its epochs. Expired revisions
/// are unreadable once this returns; their bytes stay until [`erase`] runs.
pub fn commit_expiry(
    store: &NamespaceStore,
    plan: &RetentionPlan,
    principal: &str,
) -> Result<(Option<u64>, Vec<u64>), StoreError> {
    let paths: Vec<&String> = plan.classes.values().flat_map(|c| &c.expired).collect();
    let mut expiry_commit = None;
    if !paths.is_empty() {
        let markers: Vec<String> = paths.iter().map(|p| store.path_marker(p)).collect();
        let counts: BTreeMap<String, usize> = plan
            .classes
            .iter()
            .map(|(class, r)| (format!("{class:?}").to_lowercase(), r.expired.len()))
            .collect();
        let digest = contextctl::sha256_hex(&serde_json::to_vec(&markers).unwrap_or_default());
        let tx = store.begin()?;
        let ack = store.commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: digest,
                purge_markers: markers,
                events: vec![serde_json::json!({
                    "kind": "retention-expiry",
                    "at_commit": plan.at_commit,
                    "expired": counts,
                })],
                result: serde_json::json!({ "expired": paths.len() }),
                ..CommitRequest::default()
            },
        )?;
        expiry_commit = Some(ack.commit_seq);
    }
    let mut retired = Vec::new();
    for epoch in &plan.retire_epochs {
        match store.retire_epoch(*epoch, principal) {
            Ok(_) => retired.push(*epoch),
            // Pending work took the epoch after the plan was made: keep it.
            Err(StoreError::EpochPinned { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok((expiry_commit, retired))
}

/// Whether one revision can still be served as evidence.
pub fn evidence_status(
    store: &NamespaceStore,
    snapshot: &StoreSnapshot,
    relative: &str,
) -> EvidenceStatus {
    if snapshot.is_purged(relative) {
        return EvidenceStatus::Withdrawn;
    }
    let Ok(path) = ObjectPath::parse(relative) else {
        return EvidenceStatus::Unknown;
    };
    if snapshot.retained_digest(relative).is_none() {
        return EvidenceStatus::Unknown;
    }
    match store.read_object(&path) {
        Ok(Some(_)) => EvidenceStatus::Available,
        Ok(None) => EvidenceStatus::Withdrawn,
        Err(_) => EvidenceStatus::Unavailable,
    }
}

/// Plan, commit the expiry, erase every withdrawn byte, and report. Safe to run
/// again after it stops anywhere: a committed expiry is never undone, and the
/// erasure only removes what a committed marker withdraws.
pub fn run(
    store: &NamespaceStore,
    policies: &RetentionPolicies,
    pins: &RetentionPins,
    principal: &str,
) -> Result<RetentionReport, RetentionError> {
    let plan = plan(store, policies, pins)?;
    let (expiry_commit, retired_epochs) = commit_expiry(store, &plan, principal)?;
    let erased = store.erase_withdrawn()?;
    let snapshot = store.snapshot();
    let unavailable_evidence = snapshot
        .retained_paths()
        .filter(|p| evidence_status(store, &snapshot, p) == EvidenceStatus::Unavailable)
        .map(String::from)
        .collect();
    Ok(RetentionReport {
        plan,
        expiry_commit,
        retired_epochs,
        erased,
        pending_erasures: store.pending_erasures(),
        unavailable_evidence,
    })
}

// --- backups -----------------------------------------------------------

/// How long a deployment keeps its own backups of a namespace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupPolicy {
    /// A backup whose last commit is more than this many commits behind the
    /// namespace head is deleted. `None` keeps every backup.
    pub max_age_commits: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupExpiry {
    pub path: PathBuf,
    pub last_commit_seq: u64,
    /// Removed from disk by this run. Copies already handed to a consumer
    /// cannot be erased remotely; they are outside this report.
    pub deleted: bool,
    /// Files the backup holds that the namespace has since withdrawn: restoring
    /// it needs the current overlay.
    pub withdrawn_files: usize,
}

/// Apply `policy` to every backup of `store`'s namespace and lineage directly
/// under `backups_root`, deleting the expired ones. Backups of other
/// namespaces, and directories without a readable manifest, are left alone.
pub fn expire_backups(
    store: &NamespaceStore,
    backups_root: &Path,
    policy: &BackupPolicy,
) -> Result<Vec<BackupExpiry>, RetentionError> {
    let head = store.head_commit_seq();
    let snapshot = store.snapshot();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(backups_root) else {
        return Ok(out);
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        let Ok(bytes) = std::fs::read(dir.join(MANIFEST_FILE)) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
            continue;
        };
        if manifest.namespace != store.namespace().as_str()
            || manifest.lineage != store.lineage_digest()
        {
            continue;
        }
        let withdrawn_files = manifest
            .files
            .iter()
            .filter(|f| match f.path.strip_prefix("artifacts/") {
                Some(digest) => snapshot.is_digest_withdrawn(digest),
                None => snapshot.is_purged(&f.path),
            })
            .count();
        let expired = policy
            .max_age_commits
            .is_some_and(|max| head.saturating_sub(manifest.last_commit_seq) > max);
        if expired {
            std::fs::remove_dir_all(&dir)?;
        }
        out.push(BackupExpiry {
            path: dir,
            last_commit_seq: manifest.last_commit_seq,
            deleted: expired,
            withdrawn_files,
        });
    }
    Ok(out)
}
