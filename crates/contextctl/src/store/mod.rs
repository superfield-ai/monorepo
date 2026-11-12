//! The namespace JSONL store (`ctx-jsonl-transactions`, `architecture.md` §4):
//! one exclusive writer per namespace, immutable objects at validated
//! semantic paths, and a hash-linked commit journal that is the sole
//! authority for what is visible.
//!
//! Publication order, exactly as §4 states it:
//!
//! 1. A transaction stages bounded immutable objects privately under
//!    `staging/<transaction>/`; nothing staged is readable as knowledge.
//! 2. `commit` takes the namespace write lock (held for the store's lifetime
//!    by the single writer process; the in-process guard serialises
//!    transactions), validates every expected head and resolves the
//!    idempotency key. No model call, remote read or unbounded scan runs here:
//!    the work under the lock is bounded by the request.
//! 3. Objects are finalised to their immutable paths and synchronised, bytes
//!    and directory entries; an existing object under the same identity is
//!    never replaced.
//! 4. One complete commit record is appended and synchronised: the durable
//!    publication point.
//! 5. The committed head view is installed, then the caller is acknowledged.
//!    The rebuildable `derived/heads.jsonl` follows, best-effort.
//!
//! Recovery (`open`) rebuilds heads, idempotency results and pending outbox
//! intents from the latest snapshot and the journal after it, trims only an
//! incomplete trailing line, and refuses a digest-invalid complete record,
//! interior corruption, or a committed object that is missing. Journals
//! rotate behind synchronised snapshots; sequence numbers never restart;
//! segments retire only once a snapshot covers them and no read pin, pending
//! intent or operation input still needs them. Idempotency keys carry a
//! service-issued epoch; a retired epoch leaves a marker, and a key under it
//! is refused as expired rather than replayed or repeated.
//!
//! This is the service module of §15: it depends on the schema layer and the
//! filesystem, and on nothing above it.

#[cfg(feature = "store-contract")]
pub mod contract;
pub mod journal;
pub mod port;
pub mod snapshot;

use crate::schema::{validate_identifier, Digest, Identifier, NamespaceId, SchemaError};
pub use journal::{CommitRecord, HeadTransition, IdempotencyKey, ObjectRef, OutboxIntent};
pub use port::ContextStore;
use serde_json::Value;
pub use snapshot::{IdempotencyEntry, Snapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Where a fault may be injected: every boundary of the publication protocol
/// a crash or a sync error can land on. Production uses [`NoFaults`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPoint {
    AfterStageWrite,
    AfterObjectFinalize,
    BeforeJournalAppend,
    AfterJournalSync,
    BeforeInstallHeads,
    BeforeAck,
    AfterSnapshotWrite,
    BeforeSegmentDelete,
}

pub trait FaultHook: Send + Sync {
    fn at(&self, point: FaultPoint) -> std::io::Result<()>;
}

pub struct NoFaults;

impl FaultHook for NoFaults {
    fn at(&self, _point: FaultPoint) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Schema(SchemaError),
    /// Another writer holds the namespace.
    Locked(PathBuf),
    /// The journal, a snapshot or a committed object is not what the record
    /// says: recovery refuses rather than guessing.
    Corrupt(String),
    MissingObject {
        path: String,
        commit_seq: u64,
    },
    InvalidPath(String),
    ExpectedHeadMismatch {
        key: String,
        expected: Option<String>,
        actual: Option<String>,
    },
    IdempotencyConflict {
        key: IdempotencyKey,
    },
    ExpiredEpoch {
        epoch: u64,
    },
    UnknownEpoch {
        epoch: u64,
    },
    EpochPinned {
        epoch: u64,
        by: Vec<String>,
    },
    ObjectExists {
        path: String,
    },
    /// A staged object's bytes no longer match what was staged.
    StagedObjectChanged {
        path: String,
    },
    TooLarge {
        path: String,
        len: u64,
        limit: u64,
    },
    PinnedPosition {
        pin: String,
        commit_seq: u64,
    },
    /// A change feed asked for history the journal no longer holds.
    HistoryExpired {
        requested_after: u64,
        oldest_retained: u64,
    },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io: {e}"),
            StoreError::Schema(e) => write!(f, "{e}"),
            StoreError::Locked(p) => write!(f, "namespace is held by another writer ({})", p.display()),
            StoreError::Corrupt(why) => write!(f, "recovery refused: {why}"),
            StoreError::MissingObject { path, commit_seq } => write!(
                f,
                "recovery refused: commit {commit_seq} references object {path} which is missing or changed"
            ),
            StoreError::InvalidPath(why) => write!(f, "invalid object path: {why}"),
            StoreError::ExpectedHeadMismatch { key, expected, actual } => write!(
                f,
                "head {key} is {} but the transaction expected {}",
                actual.as_deref().unwrap_or("absent"),
                expected.as_deref().unwrap_or("absent")
            ),
            StoreError::IdempotencyConflict { key } => write!(
                f,
                "idempotency key {}/{} was used with a different request",
                key.epoch, key.key
            ),
            StoreError::ExpiredEpoch { epoch } => write!(f, "idempotency epoch {epoch} is retired: the key is expired"),
            StoreError::UnknownEpoch { epoch } => write!(f, "idempotency epoch {epoch} was never issued"),
            StoreError::EpochPinned { epoch, by } => write!(
                f,
                "epoch {epoch} is pinned by pending work: {}",
                by.join(", ")
            ),
            StoreError::ObjectExists { path } => write!(f, "object {path} already exists with different bytes"),
            StoreError::StagedObjectChanged { path } => write!(f, "staged object {path} changed after staging"),
            StoreError::TooLarge { path, len, limit } => write!(f, "object {path} is {len} bytes, over the {limit}-byte limit"),
            StoreError::PinnedPosition { pin, commit_seq } => write!(f, "read pin {pin} holds commit {commit_seq}"),
            StoreError::HistoryExpired { requested_after, oldest_retained } => write!(
                f,
                "history after commit {requested_after} is no longer held (oldest retained is {oldest_retained}): resnapshot"
            ),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// The object kinds §4 lays out as `<kind>/<id>/revisions/<revision>.jsonl`.
pub const REVISIONED_KINDS: &[&str] = &[
    "domains",
    "sources",
    "records",
    "relationships",
    "templates",
    "projections",
    "channels",
    "policies",
    "deliveries",
    "proposals",
    "feedback",
    "interventions",
];

/// A validated semantic object path: never user-supplied traversal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectPath {
    kind: &'static str,
    id: String,
    revision: String,
}

impl ObjectPath {
    /// `<kind>/<id>/revisions/<revision>.jsonl` for a revisioned kind.
    pub fn revision(kind: &str, id: &str, revision: &str) -> StoreResult<Self> {
        let kind = REVISIONED_KINDS
            .iter()
            .copied()
            .find(|k| *k == kind)
            .ok_or_else(|| StoreError::InvalidPath(format!("unknown object kind {kind:?}")))?;
        validate_identifier("object", id).map_err(StoreError::Schema)?;
        validate_identifier("revision", revision).map_err(StoreError::Schema)?;
        Ok(ObjectPath {
            kind,
            id: id.to_string(),
            revision: revision.to_string(),
        })
    }

    /// The head key this object's revision advances: `<kind>/<id>`.
    pub fn head_key(&self) -> String {
        format!("{}/{}", self.kind, self.id)
    }

    pub fn revision_id(&self) -> &str {
        &self.revision
    }

    pub fn relative(&self) -> String {
        format!(
            "{}/{}/revisions/{}.jsonl",
            self.kind, self.id, self.revision
        )
    }

    /// Parse a relative path a journal record names; refuses anything that
    /// is not the shape this store writes.
    pub fn parse(relative: &str) -> StoreResult<Self> {
        let parts: Vec<&str> = relative.split('/').collect();
        if parts.len() != 4 || parts[2] != "revisions" {
            return Err(StoreError::InvalidPath(format!(
                "{relative:?} is not <kind>/<id>/revisions/<revision>.jsonl"
            )));
        }
        let revision = parts[3].strip_suffix(".jsonl").ok_or_else(|| {
            StoreError::InvalidPath(format!("{relative:?} does not end in .jsonl"))
        })?;
        Self::revision(parts[0], parts[1], revision)
    }
}

/// A staged object, private until its transaction commits.
#[derive(Debug, Clone)]
struct Staged {
    path: ObjectPath,
    staging_file: PathBuf,
    digest: String,
    len: u64,
}

#[derive(Debug, Clone)]
struct StagedArtifact {
    staging_file: PathBuf,
    digest: String,
    len: u64,
}

/// A transaction: staged objects and artifacts waiting for `commit`.
pub struct Transaction {
    id: String,
    dir: PathBuf,
    objects: Vec<Staged>,
    artifacts: Vec<StagedArtifact>,
}

impl Transaction {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// What a commit asks for, beyond the staged bytes.
#[derive(Debug, Clone, Default)]
pub struct CommitRequest {
    pub principal: String,
    pub idempotency: Option<IdempotencyKey>,
    /// Digest of the caller's request; a reused key with a different digest
    /// is a conflict.
    pub request_digest: String,
    /// Expected head per staged object's key (`None` = must be absent). A
    /// staged object whose key is not listed moves from whatever the head is.
    pub expected_heads: BTreeMap<String, Option<String>>,
    pub events: Vec<Value>,
    pub outbox: Vec<OutboxIntent>,
    pub completed_intents: Vec<String>,
    pub purge_markers: Vec<String>,
    /// The mutation result stored with the commit and replayed to retries.
    pub result: Value,
}

/// The acknowledgement: only ever returned after the committed head view is
/// installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitAck {
    pub commit_seq: u64,
    pub result: Value,
    /// The key had already been committed with the same request: nothing ran
    /// again, the saved result is returned.
    pub replayed: bool,
}

/// The committed state, in memory: installed only after the journal sync.
#[derive(Debug, Clone, Default)]
struct State {
    last_commit_seq: u64,
    last_digest: Option<String>,
    heads: BTreeMap<String, String>,
    retained_objects: BTreeMap<String, String>,
    retained_artifacts: BTreeMap<String, u64>,
    idempotency: BTreeMap<IdempotencyKey, IdempotencyEntry>,
    current_epoch: u64,
    retired_epochs: BTreeSet<u64>,
    pending_outbox: BTreeMap<String, OutboxIntent>,
    read_pins: BTreeMap<String, u64>,
    purge_markers: BTreeSet<String>,
    /// The first commit sequence still readable from the journal on disk.
    oldest_retained_seq: u64,
}

impl State {
    fn from_snapshot(s: Snapshot) -> Self {
        State {
            last_commit_seq: s.last_commit_seq,
            last_digest: s.last_digest,
            heads: s.heads,
            retained_objects: s.retained_objects,
            retained_artifacts: s.retained_artifacts,
            idempotency: s
                .idempotency
                .into_iter()
                .map(|row| {
                    (
                        IdempotencyKey {
                            epoch: row.epoch,
                            key: row.key,
                        },
                        IdempotencyEntry {
                            request_digest: row.request_digest,
                            result: row.result,
                            commit_seq: row.commit_seq,
                        },
                    )
                })
                .collect(),
            current_epoch: s.current_epoch,
            retired_epochs: s.retired_epochs,
            pending_outbox: s.pending_outbox,
            read_pins: s.read_pins,
            purge_markers: s.purge_markers,
            oldest_retained_seq: s.last_commit_seq + 1,
        }
    }

    fn to_snapshot(&self) -> Snapshot {
        Snapshot {
            format_version: snapshot::SNAPSHOT_FORMAT_VERSION,
            last_commit_seq: self.last_commit_seq,
            last_digest: self.last_digest.clone(),
            heads: self.heads.clone(),
            retained_objects: self.retained_objects.clone(),
            retained_artifacts: self.retained_artifacts.clone(),
            idempotency: self
                .idempotency
                .iter()
                .map(|(k, e)| snapshot::IdempotencyRow {
                    epoch: k.epoch,
                    key: k.key.clone(),
                    request_digest: e.request_digest.clone(),
                    result: e.result.clone(),
                    commit_seq: e.commit_seq,
                })
                .collect(),
            current_epoch: self.current_epoch,
            retired_epochs: self.retired_epochs.clone(),
            pending_outbox: self.pending_outbox.clone(),
            read_pins: self.read_pins.clone(),
            purge_markers: self.purge_markers.clone(),
        }
    }

    fn apply(&mut self, record: &CommitRecord, digest: &str) {
        for o in &record.objects {
            self.retained_objects
                .insert(o.path.clone(), o.digest.clone());
        }
        for a in &record.artifacts {
            self.retained_artifacts.insert(a.digest.clone(), a.len);
        }
        for h in &record.heads {
            self.heads.insert(h.key.clone(), h.to.clone());
        }
        if let Some(key) = &record.idempotency {
            self.idempotency.insert(
                key.clone(),
                IdempotencyEntry {
                    request_digest: record.request_digest.clone(),
                    result: record.result.clone(),
                    commit_seq: record.commit_seq,
                },
            );
        }
        for intent in &record.outbox {
            self.pending_outbox
                .insert(intent.intent_id.clone(), intent.clone());
        }
        for done in &record.completed_intents {
            self.pending_outbox.remove(done);
        }
        // An epoch a commit used, pinned or retired was issued: recovery and
        // restore must not issue it again, or forget it and refuse a retry
        // under it as unknown.
        let used = record
            .idempotency
            .iter()
            .map(|k| k.epoch)
            .chain(record.outbox.iter().filter_map(|i| i.epoch))
            .chain(record.retired_epochs.iter().copied());
        self.current_epoch = used.fold(self.current_epoch, u64::max);
        for epoch in &record.retired_epochs {
            self.retired_epochs.insert(*epoch);
            self.idempotency.retain(|k, _| k.epoch != *epoch);
        }
        self.purge_markers
            .extend(record.purge_markers.iter().cloned());
        self.last_commit_seq = record.commit_seq;
        self.last_digest = Some(digest.to_string());
    }
}

/// The replay window the store advertises: the oldest commit still in the
/// journal on disk and the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayWindow {
    pub oldest_commit_seq: u64,
    pub head_commit_seq: u64,
}

/// An atomic, immutable copy of what a namespace committed through
/// `current_at`: every head, the digest of every retained object and every
/// purge marker, taken under one lock so the three agree
/// (`ctx-snapshot-freshness`). A reader that works from one of these sees one
/// consistent position and nothing committed after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSnapshot {
    pub namespace: String,
    pub current_at: u64,
    heads: BTreeMap<String, String>,
    retained: BTreeMap<String, String>,
    purged: BTreeSet<String>,
    salt: Vec<u8>,
}

impl StoreSnapshot {
    /// A snapshot a backend other than the file store builds: the namespace,
    /// the commit position it was taken at, the visible heads and the digest
    /// of every retained object (by `<kind>/<id>/revisions/<revision>.jsonl`).
    /// It records no purge markers until [`StoreSnapshot::with_purge_markers`]
    /// adds them.
    pub fn new(
        namespace: impl Into<String>,
        current_at: u64,
        heads: BTreeMap<String, String>,
        retained: BTreeMap<String, String>,
    ) -> Self {
        StoreSnapshot {
            namespace: namespace.into(),
            current_at,
            heads,
            retained,
            purged: BTreeSet::new(),
            salt: Vec::new(),
        }
    }

    /// Record the purge markers a backend has committed and the salt it hashes
    /// them with. Every head whose revision object is withdrawn and every
    /// withdrawn retained object is dropped, as the file store drops them, so
    /// a reader of this snapshot never sees what a barrier withdrew.
    pub fn with_purge_markers(mut self, salt: Vec<u8>, markers: BTreeSet<String>) -> Self {
        self.salt = salt;
        self.purged = markers;
        let withdrawn = |relative: &str| {
            self.purged
                .contains(&purge_marker(&self.salt, "p", relative))
        };
        let heads: BTreeMap<String, String> = self
            .heads
            .iter()
            .filter(|(key, rev)| match key.split_once('/') {
                Some((kind, id)) => !withdrawn(&format!("{kind}/{id}/revisions/{rev}.jsonl")),
                None => true,
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let retained: BTreeMap<String, String> = self
            .retained
            .iter()
            .filter(|(path, _)| !withdrawn(path))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.heads = heads;
        self.retained = retained;
        self
    }

    /// The marker a barrier commits to withdraw the object at `relative`.
    pub fn path_marker(&self, relative: &str) -> String {
        purge_marker(&self.salt, "p", relative)
    }

    /// The marker a barrier commits to withdraw content with this digest.
    pub fn digest_marker(&self, digest: &str) -> String {
        purge_marker(&self.salt, "d", digest)
    }

    /// A salted hash of `value` in `domain`, under this store's salt, so a
    /// caller can recognise a name later without keeping it.
    pub fn salted_ref(&self, domain: &str, value: &str) -> String {
        purge_marker(&self.salt, domain, value)
    }

    pub fn head(&self, key: &str) -> Option<&str> {
        self.heads.get(key).map(String::as_str)
    }

    pub fn heads(&self) -> &BTreeMap<String, String> {
        &self.heads
    }

    /// The digest the store committed for the object at `relative`
    /// (`<kind>/<id>/revisions/<revision>.jsonl`), if it is retained.
    pub fn retained_digest(&self, relative: &str) -> Option<&str> {
        self.retained.get(relative).map(String::as_str)
    }

    /// The relative paths of every retained object that has not been purged.
    pub fn retained_paths(&self) -> impl Iterator<Item = &str> {
        self.retained.keys().map(String::as_str)
    }

    /// Whether the object at `relative` has been purged: a barrier committed a
    /// marker for it. Markers are salted hashes, never names.
    pub fn is_purged(&self, relative: &str) -> bool {
        self.purged
            .contains(&purge_marker(&self.salt, "p", relative))
    }

    /// Whether content with this digest has been withdrawn, by a purge of the
    /// object or artifact that held it.
    pub fn is_digest_withdrawn(&self, digest: &str) -> bool {
        self.purged.contains(&purge_marker(&self.salt, "d", digest))
    }
}

/// A pinned read position; drop it with [`NamespaceStore::release_pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadPin {
    pub name: String,
    pub commit_seq: u64,
}

/// Limits the store enforces before anything is staged.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_object_bytes: u64,
    pub max_artifact_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_object_bytes: 16 * 1024 * 1024,
            max_artifact_bytes: 256 * 1024 * 1024,
        }
    }
}

/// The marker a purge barrier commits for `value` in `domain` (`p` for an
/// object path, `d` for a content digest): a hash with the namespace's own
/// secret salt, so the journal and the state it feeds never carry a restricted
/// name or digest, and a marker cannot be guessed from a candidate name.
pub fn purge_marker(salt: &[u8], domain: &str, value: &str) -> String {
    let mut input = salt.to_vec();
    input.extend_from_slice(value.as_bytes());
    format!("{domain}:{}", crate::sha256_hex(&input))
}

/// What one commit changed, for a change feed. It names objects and heads;
/// the feed decides what a given reader may be told of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    pub commit_seq: u64,
    pub principal: String,
    /// Relative paths of the objects the commit published.
    pub objects: Vec<String>,
    /// `(head key, new revision)` for each head the commit moved.
    pub heads: Vec<(String, String)>,
    /// How many purge markers the commit carried (a barrier is not named).
    pub purge_markers: usize,
}

/// What a physical erasure removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EraseReport {
    pub objects: usize,
    pub artifacts: usize,
}

/// One namespace's store: the exclusive writer.
pub struct NamespaceStore {
    namespace: NamespaceId,
    root: PathBuf,
    _lock: File,
    state: Mutex<State>,
    /// Serialises transactions' commits within this process.
    commit_guard: Mutex<()>,
    faults: Arc<dyn FaultHook>,
    limits: Limits,
    next_transaction: Mutex<u64>,
    /// The journal segment commits append to.
    active_segment: Mutex<u64>,
    /// Secret salt for purge markers, kept beside the store (`purge.salt`).
    purge_salt: Vec<u8>,
}

pub const LOCK_FILE: &str = "store.lock";

impl NamespaceStore {
    /// Open (creating if needed) `context_root/<namespace>` as its exclusive
    /// writer, recovering committed state from disk.
    pub fn open(context_root: &Path, namespace: &NamespaceId) -> StoreResult<Self> {
        Self::open_with(
            context_root,
            namespace,
            Arc::new(NoFaults),
            Limits::default(),
        )
    }

    pub fn open_with(
        context_root: &Path,
        namespace: &NamespaceId,
        faults: Arc<dyn FaultHook>,
        limits: Limits,
    ) -> StoreResult<Self> {
        let root = context_root.join(namespace.as_str());
        for sub in [
            "events/commits",
            "staging",
            "snapshots",
            "artifacts",
            "derived",
        ] {
            std::fs::create_dir_all(root.join(sub))?;
        }
        let lock = lock_exclusive(&root.join(LOCK_FILE))?;
        let namespace_file = root.join("namespace.jsonl");
        if !namespace_file.exists() {
            write_file_synced(
                &namespace_file,
                format!(
                    "{}\n",
                    serde_json::json!({"namespace": namespace.as_str(), "format_version": 1})
                )
                .as_bytes(),
            )?;
        }
        let purge_salt = load_or_create_salt(&root)?;
        let (state, active_segment) = recover(&root, &purge_salt)?;
        // Staging is private to a transaction; nothing in it survived.
        for entry in std::fs::read_dir(root.join("staging"))?.flatten() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
        let store = NamespaceStore {
            namespace: namespace.clone(),
            root,
            _lock: lock,
            state: Mutex::new(state),
            commit_guard: Mutex::new(()),
            faults,
            limits,
            next_transaction: Mutex::new(1),
            active_segment: Mutex::new(active_segment),
            purge_salt,
        };
        store.write_derived_heads();
        Ok(store)
    }

    pub fn namespace(&self) -> &NamespaceId {
        &self.namespace
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // --- reads ---------------------------------------------------------

    /// The committed head revision of `key`, or `None`. A head whose object has
    /// been purged is not there: its name is not discoverable through the store.
    pub fn head(&self, key: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let rev = state.heads.get(key)?;
        (!self.head_purged(&state, key, rev)).then(|| rev.clone())
    }

    /// Every visible head. Purged heads are absent.
    pub fn heads(&self) -> BTreeMap<String, String> {
        let state = self.state.lock().unwrap();
        self.visible_heads(&state)
    }

    fn head_purged(&self, state: &State, key: &str, revision: &str) -> bool {
        match key.split_once('/') {
            Some((kind, id)) => {
                let relative = format!("{kind}/{id}/revisions/{revision}.jsonl");
                state
                    .purge_markers
                    .contains(&purge_marker(&self.purge_salt, "p", &relative))
            }
            None => false,
        }
    }

    fn visible_heads(&self, state: &State) -> BTreeMap<String, String> {
        state
            .heads
            .iter()
            .filter(|(k, v)| !self.head_purged(state, k, v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Whether a purge barrier has been committed for the object at `relative`.
    pub fn is_purged(&self, relative: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .purge_markers
            .contains(&purge_marker(&self.purge_salt, "p", relative))
    }

    /// The markers a purge barrier would commit for an object path or a digest.
    pub fn path_marker(&self, relative: &str) -> String {
        purge_marker(&self.purge_salt, "p", relative)
    }

    pub fn digest_marker(&self, digest: &str) -> String {
        purge_marker(&self.purge_salt, "d", digest)
    }

    /// A salted hash of `value` in `domain`, for callers (the purge ledger)
    /// that must recognise a name later without keeping it.
    pub fn salted_ref(&self, domain: &str, value: &str) -> String {
        purge_marker(&self.purge_salt, domain, value)
    }

    pub fn head_commit_seq(&self) -> u64 {
        self.state.lock().unwrap().last_commit_seq
    }

    /// Digest of the last committed record: the journal's chain head.
    pub fn last_record_digest(&self) -> Option<String> {
        self.state.lock().unwrap().last_digest.clone()
    }

    /// Every purge marker committed so far, sorted. Markers are salted hashes,
    /// so the list names nothing it withdrew.
    pub fn purge_markers(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .purge_markers
            .iter()
            .cloned()
            .collect()
    }

    /// Digest of the purge salt: the namespace's lineage. Copies of one
    /// namespace share it; the salt itself is never exported.
    pub fn lineage_digest(&self) -> String {
        crate::sha256_hex(&self.purge_salt)
    }

    /// Run `f` on the namespace directory with commits held off, so a copy made
    /// inside it sees one committed position in every file.
    pub fn quiesce<T>(&self, f: impl FnOnce(&Path) -> T) -> T {
        let _serial = self.commit_guard.lock().unwrap();
        f(&self.root)
    }

    /// What each commit after `after` changed, oldest first, up to the head.
    /// `HistoryExpired` when the journal no longer holds commit `after + 1`:
    /// the caller must take a fresh snapshot. Positions are the logical commit
    /// sequence, which rotation and pruning never renumber.
    pub fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        let _serial = self.commit_guard.lock().unwrap();
        let (head, oldest) = {
            let state = self.state.lock().unwrap();
            (state.last_commit_seq, state.oldest_retained_seq)
        };
        if after >= head {
            return Ok(Vec::new());
        }
        if after + 1 < oldest {
            return Err(StoreError::HistoryExpired {
                requested_after: after,
                oldest_retained: oldest,
            });
        }
        let mut out = Vec::new();
        for (_index, path) in journal::list_segments(&self.root.join("events/commits"))? {
            let bytes = std::fs::read(&path)?;
            // Only complete lines: the store is the sole writer and holds the
            // commit guard, so a partial tail is a crash remnant already
            // handled at open.
            for raw in bytes.split(|b| *b == b'\n') {
                if raw.is_empty() {
                    continue;
                }
                let Ok(line) = serde_json::from_slice::<serde_json::Value>(raw) else {
                    continue;
                };
                let Some(record) = line.get("record") else {
                    continue;
                };
                let Ok(record) = serde_json::from_value::<journal::CommitRecord>(record.clone())
                else {
                    continue;
                };
                if record.commit_seq > after {
                    out.push(CommitSummary {
                        commit_seq: record.commit_seq,
                        principal: record.principal,
                        objects: record.objects.into_iter().map(|o| o.path).collect(),
                        heads: record.heads.into_iter().map(|h| (h.key, h.to)).collect(),
                        purge_markers: record.purge_markers.len(),
                    });
                }
            }
        }
        out.sort_by_key(|c| c.commit_seq);
        if out.first().is_some_and(|c| c.commit_seq != after + 1) {
            return Err(StoreError::HistoryExpired {
                requested_after: after,
                oldest_retained: out[0].commit_seq,
            });
        }
        Ok(out)
    }

    /// Heads, retained digests and purge markers at one commit position.
    pub fn snapshot(&self) -> StoreSnapshot {
        let state = self.state.lock().unwrap();
        let purged_path = |relative: &str| {
            state
                .purge_markers
                .contains(&purge_marker(&self.purge_salt, "p", relative))
        };
        StoreSnapshot {
            namespace: self.namespace.as_str().to_string(),
            current_at: state.last_commit_seq,
            heads: self.visible_heads(&state),
            retained: state
                .retained_objects
                .iter()
                .filter(|(path, _)| !purged_path(path))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            purged: state.purge_markers.clone(),
            salt: self.purge_salt.clone(),
        }
    }

    /// A committed object's bytes, digest-verified; a staged or unknown path
    /// is `None`.
    pub fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        let digest = {
            let state = self.state.lock().unwrap();
            // A purged object is as good as absent to every reader.
            if state
                .purge_markers
                .contains(&purge_marker(&self.purge_salt, "p", &path.relative()))
            {
                return Ok(None);
            }
            state.retained_objects.get(&path.relative()).cloned()
        };
        let Some(digest) = digest else {
            return Ok(None);
        };
        let bytes = std::fs::read(self.root.join(path.relative()))?;
        if crate::sha256_hex(&bytes) != digest {
            return Err(StoreError::Corrupt(format!(
                "object {} does not match its committed digest",
                path.relative()
            )));
        }
        Ok(Some(bytes))
    }

    /// A committed artifact's bytes by digest, verified; uncommitted or
    /// unknown digests are `None`. A narrative or a mutable path never stands
    /// in for the retained bytes.
    pub fn read_artifact(&self, digest: &Digest) -> StoreResult<Option<Vec<u8>>> {
        let known = {
            let state = self.state.lock().unwrap();
            state.retained_artifacts.contains_key(digest.as_str())
                && !state.purge_markers.contains(&purge_marker(
                    &self.purge_salt,
                    "d",
                    digest.as_str(),
                ))
        };
        if !known {
            return Ok(None);
        }
        let bytes = std::fs::read(self.root.join("artifacts").join(digest.as_str()))?;
        if crate::sha256_hex(&bytes) != digest.as_str() {
            return Err(StoreError::Corrupt(format!(
                "artifact {} does not match its digest",
                digest.as_str()
            )));
        }
        Ok(Some(bytes))
    }

    pub fn pending_outbox(&self) -> Vec<OutboxIntent> {
        self.state
            .lock()
            .unwrap()
            .pending_outbox
            .values()
            .cloned()
            .collect()
    }

    pub fn idempotency_result(&self, key: &IdempotencyKey) -> Option<IdempotencyEntry> {
        self.state.lock().unwrap().idempotency.get(key).cloned()
    }

    pub fn replay_window(&self) -> ReplayWindow {
        let state = self.state.lock().unwrap();
        ReplayWindow {
            oldest_commit_seq: state.oldest_retained_seq.min(state.last_commit_seq.max(1)),
            head_commit_seq: state.last_commit_seq,
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.state.lock().unwrap().current_epoch
    }

    pub fn retired_epochs(&self) -> BTreeSet<u64> {
        self.state.lock().unwrap().retired_epochs.clone()
    }

    // --- transactions --------------------------------------------------

    pub fn begin(&self) -> StoreResult<Transaction> {
        let n = {
            let mut next = self.next_transaction.lock().unwrap();
            let n = *next;
            *next += 1;
            n
        };
        let id = format!("tx-{}-{n}", std::process::id());
        let dir = self.root.join("staging").join(&id);
        std::fs::create_dir_all(&dir)?;
        Ok(Transaction {
            id,
            dir,
            objects: Vec::new(),
            artifacts: Vec::new(),
        })
    }

    /// Stage one immutable object; its digest is what the commit will
    /// record. Bounded by [`Limits::max_object_bytes`].
    pub fn stage_object(
        &self,
        tx: &mut Transaction,
        path: ObjectPath,
        bytes: &[u8],
    ) -> StoreResult<Digest> {
        if bytes.len() as u64 > self.limits.max_object_bytes {
            return Err(StoreError::TooLarge {
                path: path.relative(),
                len: bytes.len() as u64,
                limit: self.limits.max_object_bytes,
            });
        }
        let digest = crate::sha256_hex(bytes);
        let staging_file = tx.dir.join(format!("obj-{}", tx.objects.len()));
        write_file_synced(&staging_file, bytes)?;
        self.faults.at(FaultPoint::AfterStageWrite)?;
        tx.objects.push(Staged {
            path,
            staging_file,
            digest: digest.clone(),
            len: bytes.len() as u64,
        });
        Ok(Digest::new(digest).expect("sha256 hex"))
    }

    /// Stage an immutable binary artifact, addressed by its digest.
    pub fn stage_artifact(&self, tx: &mut Transaction, bytes: &[u8]) -> StoreResult<Digest> {
        if bytes.len() as u64 > self.limits.max_artifact_bytes {
            return Err(StoreError::TooLarge {
                path: "artifact".into(),
                len: bytes.len() as u64,
                limit: self.limits.max_artifact_bytes,
            });
        }
        let digest = crate::sha256_hex(bytes);
        let staging_file = tx.dir.join(format!("art-{}", tx.artifacts.len()));
        write_file_synced(&staging_file, bytes)?;
        self.faults.at(FaultPoint::AfterStageWrite)?;
        tx.artifacts.push(StagedArtifact {
            staging_file,
            digest: digest.clone(),
            len: bytes.len() as u64,
        });
        Ok(Digest::new(digest).expect("sha256 hex"))
    }

    /// Abandon a transaction: its staging directory goes, nothing else.
    pub fn abort(&self, tx: Transaction) {
        let _ = std::fs::remove_dir_all(&tx.dir);
    }

    /// Publish: steps 2–5 of §4. Returns only after the committed view is
    /// installed, or an error with the old view intact.
    pub fn commit(&self, tx: Transaction, request: CommitRequest) -> StoreResult<CommitAck> {
        let _serial = self.commit_guard.lock().unwrap();
        let (record, segment, dir) = {
            // Everything validated against the current heads, under the lock
            // and bounded by the request: no external work here.
            let state = self.state.lock().unwrap();
            if let Some(key) = &request.idempotency {
                if state.retired_epochs.contains(&key.epoch) {
                    drop(state);
                    self.abort(tx);
                    return Err(StoreError::ExpiredEpoch { epoch: key.epoch });
                }
                if key.epoch == 0 || key.epoch > state.current_epoch {
                    drop(state);
                    self.abort(tx);
                    return Err(StoreError::UnknownEpoch { epoch: key.epoch });
                }
                if let Some(saved) = state.idempotency.get(key) {
                    let outcome = if saved.request_digest == request.request_digest {
                        Ok(CommitAck {
                            commit_seq: saved.commit_seq,
                            result: saved.result.clone(),
                            replayed: true,
                        })
                    } else {
                        Err(StoreError::IdempotencyConflict { key: key.clone() })
                    };
                    drop(state);
                    self.abort(tx);
                    return outcome;
                }
            }
            let mut heads = Vec::new();
            for staged in &tx.objects {
                let key = staged.path.head_key();
                let actual = state.heads.get(&key).cloned();
                if let Some(expected) = request.expected_heads.get(&key) {
                    if *expected != actual {
                        let err = StoreError::ExpectedHeadMismatch {
                            key,
                            expected: expected.clone(),
                            actual,
                        };
                        drop(state);
                        self.abort(tx);
                        return Err(err);
                    }
                }
                if let Some(existing) = state.retained_objects.get(&staged.path.relative()) {
                    if *existing != staged.digest {
                        let err = StoreError::ObjectExists {
                            path: staged.path.relative(),
                        };
                        drop(state);
                        self.abort(tx);
                        return Err(err);
                    }
                }
                heads.push(HeadTransition {
                    key,
                    from: actual,
                    to: staged.path.revision_id().to_string(),
                });
            }
            for key in request.expected_heads.keys() {
                if !tx.objects.iter().any(|o| o.path.head_key() == *key) {
                    // A precondition on a head the transaction does not move
                    // is still a precondition.
                    let actual = state.heads.get(key).cloned();
                    let expected = request.expected_heads.get(key).cloned().flatten();
                    if expected != actual {
                        let err = StoreError::ExpectedHeadMismatch {
                            key: key.clone(),
                            expected,
                            actual,
                        };
                        drop(state);
                        self.abort(tx);
                        return Err(err);
                    }
                }
            }
            let epoch = request.idempotency.as_ref().map(|k| k.epoch);
            let record = CommitRecord {
                commit_seq: state.last_commit_seq + 1,
                transaction_id: tx.id.clone(),
                principal: request.principal.clone(),
                idempotency: request.idempotency.clone(),
                request_digest: request.request_digest.clone(),
                objects: tx
                    .objects
                    .iter()
                    .map(|o| ObjectRef {
                        path: o.path.relative(),
                        digest: o.digest.clone(),
                        len: o.len,
                    })
                    .collect(),
                artifacts: tx
                    .artifacts
                    .iter()
                    .map(|a| ObjectRef {
                        path: format!("artifacts/{}", a.digest),
                        digest: a.digest.clone(),
                        len: a.len,
                    })
                    .collect(),
                heads,
                events: request.events.clone(),
                outbox: request
                    .outbox
                    .iter()
                    .map(|i| OutboxIntent {
                        epoch: i.epoch.or(epoch),
                        ..i.clone()
                    })
                    .collect(),
                completed_intents: request.completed_intents.clone(),
                purge_markers: request.purge_markers.clone(),
                retired_epochs: Vec::new(),
                result: request.result.clone(),
                prev: state.last_digest.clone(),
            };
            let segment = *self.active_segment.lock().unwrap();
            (record, segment, tx.dir.clone())
        };

        // Step 3: finalise objects, bytes and directories synchronised.
        for staged in &tx.objects {
            let bytes = std::fs::read(&staged.staging_file)?;
            if crate::sha256_hex(&bytes) != staged.digest {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(StoreError::StagedObjectChanged {
                    path: staged.path.relative(),
                });
            }
            self.finalize(
                &staged.staging_file,
                &self.root.join(staged.path.relative()),
                &staged.digest,
            )?;
        }
        for art in &tx.artifacts {
            self.finalize(
                &art.staging_file,
                &self.root.join("artifacts").join(&art.digest),
                &art.digest,
            )?;
        }
        self.faults.at(FaultPoint::AfterObjectFinalize)?;

        // Step 4: the durable publication point.
        let (bytes, digest) = journal::encode(&record)?;
        self.faults.at(FaultPoint::BeforeJournalAppend)?;
        let segment_path = self.segment_path(segment);
        journal::append_synced(&segment_path, &bytes)?;
        sync_dir(&self.root.join("events/commits"))?;
        self.faults.at(FaultPoint::AfterJournalSync)?;

        // Step 5: install, then acknowledge.
        self.faults.at(FaultPoint::BeforeInstallHeads)?;
        {
            let mut state = self.state.lock().unwrap();
            state.apply(&record, &digest);
        }
        let _ = std::fs::remove_dir_all(&dir);
        self.write_derived_heads();
        self.faults.at(FaultPoint::BeforeAck)?;
        Ok(CommitAck {
            commit_seq: record.commit_seq,
            result: record.result,
            replayed: false,
        })
    }

    fn finalize(&self, staging_file: &Path, target: &Path, digest: &str) -> StoreResult<()> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if target.exists() {
            // Concurrent inserts cannot replace an existing object under the
            // same identity: equal bytes are the same object, others refuse.
            let existing = std::fs::read(target)?;
            if crate::sha256_hex(&existing) == digest {
                let _ = std::fs::remove_file(staging_file);
                return Ok(());
            }
            return Err(StoreError::ObjectExists {
                path: target.display().to_string(),
            });
        }
        // The staged bytes were synchronised when written; link them into
        // place and synchronise the directory entry.
        std::fs::rename(staging_file, target)?;
        if let Some(parent) = target.parent() {
            sync_dir(parent)?;
        }
        Ok(())
    }

    fn segment_path(&self, index: u64) -> PathBuf {
        self.root
            .join("events/commits")
            .join(journal::segment_name(index))
    }

    /// Rebuildable: the committed heads, one line each, after every commit.
    fn write_derived_heads(&self) {
        let state = self.state.lock().unwrap();
        let mut out = String::new();
        for (k, v) in &self.visible_heads(&state) {
            out.push_str(&serde_json::json!({"key": k, "revision": v}).to_string());
            out.push('\n');
        }
        let _ = std::fs::write(self.root.join("derived/heads.jsonl"), out);
    }

    // --- epochs, pins, rotation ----------------------------------------

    /// Issue a new idempotency epoch for callers to key under.
    pub fn issue_epoch(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.current_epoch += 1;
        state.current_epoch
    }

    /// Retire an epoch: its result history goes, a marker stays, and a key
    /// under it is refused as expired from now on. Refused while pending
    /// work still pins the epoch, so rotation cannot retire the identity
    /// needed to finish accepted work. Recorded as a commit.
    pub fn retire_epoch(&self, epoch: u64, principal: &str) -> StoreResult<CommitAck> {
        {
            let state = self.state.lock().unwrap();
            let by: Vec<String> = state
                .pending_outbox
                .values()
                .filter(|i| i.epoch == Some(epoch))
                .map(|i| i.intent_id.clone())
                .collect();
            if !by.is_empty() {
                return Err(StoreError::EpochPinned { epoch, by });
            }
            if epoch == 0 || epoch > state.current_epoch {
                return Err(StoreError::UnknownEpoch { epoch });
            }
        }
        let tx = self.begin()?;
        let _serial = self.commit_guard.lock().unwrap();
        let (record, segment) = {
            let state = self.state.lock().unwrap();
            let record = CommitRecord {
                commit_seq: state.last_commit_seq + 1,
                transaction_id: tx.id.clone(),
                principal: principal.to_string(),
                idempotency: None,
                request_digest: crate::sha256_hex(format!("retire-epoch:{epoch}").as_bytes()),
                objects: Vec::new(),
                artifacts: Vec::new(),
                heads: Vec::new(),
                events: vec![serde_json::json!({"kind": "epoch-retired", "epoch": epoch})],
                outbox: Vec::new(),
                completed_intents: Vec::new(),
                purge_markers: Vec::new(),
                retired_epochs: vec![epoch],
                result: serde_json::json!({"retired_epoch": epoch}),
                prev: state.last_digest.clone(),
            };
            (record, *self.active_segment.lock().unwrap())
        };
        let (bytes, digest) = journal::encode(&record)?;
        journal::append_synced(&self.segment_path(segment), &bytes)?;
        sync_dir(&self.root.join("events/commits"))?;
        self.state.lock().unwrap().apply(&record, &digest);
        let _ = std::fs::remove_dir_all(&tx.dir);
        Ok(CommitAck {
            commit_seq: record.commit_seq,
            result: record.result,
            replayed: false,
        })
    }

    /// Remove the bytes of everything a purge barrier has withdrawn: object
    /// files and artifact files whose markers are committed. It refuses to touch
    /// anything without a marker, is safe to run again after a crash, and
    /// returns what it removed this time.
    pub fn erase_withdrawn(&self) -> StoreResult<EraseReport> {
        let _serial = self.commit_guard.lock().unwrap();
        let (objects, artifacts) = self.withdrawn_files();
        let mut report = EraseReport::default();
        for relative in objects {
            let path = self.root.join(&relative);
            if std::fs::remove_file(&path).is_ok() {
                report.objects += 1;
                // Empty revision and id directories carry names too.
                for dir in path.ancestors().skip(1).take(2) {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
        for digest in artifacts {
            if std::fs::remove_file(self.root.join("artifacts").join(&digest)).is_ok() {
                report.artifacts += 1;
            }
        }
        Ok(report)
    }

    /// Withdrawn objects and artifacts whose bytes are still on disk.
    pub fn pending_erasures(&self) -> EraseReport {
        let (objects, artifacts) = self.withdrawn_files();
        EraseReport {
            objects: objects.len(),
            artifacts: artifacts.len(),
        }
    }

    fn withdrawn_files(&self) -> (Vec<String>, Vec<String>) {
        let state = self.state.lock().unwrap();
        let objects = state
            .retained_objects
            .keys()
            .filter(|relative| {
                state
                    .purge_markers
                    .contains(&purge_marker(&self.purge_salt, "p", relative))
                    && self.root.join(relative).exists()
            })
            .cloned()
            .collect();
        let artifacts = state
            .retained_artifacts
            .keys()
            .filter(|digest| {
                state
                    .purge_markers
                    .contains(&purge_marker(&self.purge_salt, "d", digest))
                    && self.root.join("artifacts").join(digest).exists()
            })
            .cloned()
            .collect();
        (objects, artifacts)
    }

    /// Pin the current head position for a reader: segments holding it stay.
    pub fn pin_read(&self, name: &str) -> ReadPin {
        let mut state = self.state.lock().unwrap();
        let commit_seq = state.last_commit_seq;
        state.read_pins.insert(name.to_string(), commit_seq);
        ReadPin {
            name: name.to_string(),
            commit_seq,
        }
    }

    /// Every live read pin, by name, with the commit position it holds.
    pub fn read_pins(&self) -> BTreeMap<String, u64> {
        self.state.lock().unwrap().read_pins.clone()
    }

    pub fn release_pin(&self, pin: &ReadPin) {
        self.state.lock().unwrap().read_pins.remove(&pin.name);
    }

    /// Write a compacted snapshot of the committed state and synchronise it,
    /// then start a new journal segment. Sequence numbers continue.
    pub fn rotate(&self) -> StoreResult<PathBuf> {
        let _serial = self.commit_guard.lock().unwrap();
        let snapshot = self.state.lock().unwrap().to_snapshot();
        let path = snapshot::write(&self.root.join("snapshots"), &snapshot)?;
        self.faults.at(FaultPoint::AfterSnapshotWrite)?;
        let mut active = self.active_segment.lock().unwrap();
        *active += 1;
        Ok(path)
    }

    /// Delete journal segments the latest snapshot covers, unless a read pin,
    /// a pending intent's commit, or the active segment still needs them.
    /// Returns the segments removed.
    pub fn retire_segments(&self) -> StoreResult<Vec<PathBuf>> {
        let _serial = self.commit_guard.lock().unwrap();
        let Some(snapshot) = snapshot::load_latest(&self.root.join("snapshots"))? else {
            return Ok(Vec::new());
        };
        let active = *self.active_segment.lock().unwrap();
        let (min_pin, pending_seqs): (Option<u64>, Vec<u64>) = {
            let state = self.state.lock().unwrap();
            let min_pin = state.read_pins.values().copied().min();
            let pending: Vec<u64> = state
                .pending_outbox
                .values()
                .filter_map(|i| i.payload.get("commit_seq").and_then(|v| v.as_u64()))
                .collect();
            (min_pin, pending)
        };
        let mut removed = Vec::new();
        let mut oldest_kept: Option<u64> = None;
        let dir = self.root.join("events/commits");
        let mut chain_prev: Option<String> = None;
        let mut expected_seq = 1u64;
        for (index, path) in journal::list_segments(&dir)? {
            let bytes = std::fs::read(&path)?;
            let (scan, prev, next_seq) =
                journal::scan_segment(&path, &bytes, chain_prev.take(), expected_seq)?;
            chain_prev = prev;
            expected_seq = next_seq;
            let last_seq = scan.records.last().map(|(r, _)| r.commit_seq).unwrap_or(0);
            let covered = last_seq <= snapshot.last_commit_seq && index < active;
            let pinned = min_pin.is_some_and(|p| p <= last_seq)
                || pending_seqs.iter().any(|s| *s <= last_seq);
            if covered && !pinned && !scan.records.is_empty() {
                self.faults.at(FaultPoint::BeforeSegmentDelete)?;
                std::fs::remove_file(&path)?;
                removed.push(path);
            } else if let Some(first) = scan.records.first() {
                oldest_kept =
                    Some(oldest_kept.map_or(first.0.commit_seq, |o| o.min(first.0.commit_seq)));
            }
        }
        if !removed.is_empty() {
            sync_dir(&dir)?;
        }
        let mut state = self.state.lock().unwrap();
        state.oldest_retained_seq = oldest_kept.unwrap_or(state.last_commit_seq + 1);
        Ok(removed)
    }
}

/// Rebuild committed state from the latest snapshot and the journal after
/// it; trim an incomplete trailing line; refuse anything else that is wrong.
fn recover(root: &Path, salt: &[u8]) -> StoreResult<(State, u64)> {
    let snapshot = snapshot::load_latest(&root.join("snapshots"))?;
    let mut state = snapshot.map(State::from_snapshot).unwrap_or_default();
    let dir = root.join("events/commits");
    let segments = journal::list_segments(&dir)?;
    let mut active = segments.keys().next_back().copied().unwrap_or(1);
    if segments.is_empty() {
        active = 1;
    }
    let last_index = segments.keys().next_back().copied();
    // The chain is verified from the first segment on disk, snapshot or not:
    // the snapshot says what the state is up to its commit, the journal
    // proves every record after it.
    let mut chain_prev: Option<String> = None;
    let mut expected_seq: u64 = 1;
    let mut first_seq_on_disk: Option<u64> = None;
    let mut missing: Vec<(String, String, u64)> = Vec::new();
    for (index, path) in &segments {
        let bytes = std::fs::read(path)?;
        if chain_prev.is_none() && expected_seq == 1 && first_seq_on_disk.is_none() {
            // Segments retired before this one: the chain starts where the
            // first record says, which must be at or before the snapshot.
            if let Some(first_line) = bytes.split(|b| *b == b'\n').next() {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(first_line) {
                    if let Some(seq) = v.pointer("/record/commit_seq").and_then(|s| s.as_u64()) {
                        if seq > 1 {
                            if seq > state.last_commit_seq + 1 {
                                return Err(StoreError::Corrupt(format!(
                                    "{}: journal starts at commit {seq} but the snapshot covers only {}",
                                    path.display(),
                                    state.last_commit_seq
                                )));
                            }
                            expected_seq = seq;
                            chain_prev = v
                                .pointer("/record/prev")
                                .and_then(|p| p.as_str())
                                .map(str::to_string);
                        }
                    }
                }
            }
        }
        let (scan, prev, next_seq) =
            journal::scan_segment(path, &bytes, chain_prev.take(), expected_seq)?;
        if let Some(garbage) = scan.trailing_garbage {
            if Some(*index) != last_index {
                return Err(StoreError::Corrupt(format!(
                    "{}: an interior segment ends mid-record",
                    path.display()
                )));
            }
            journal::truncate_tail(path, garbage)?;
        }
        chain_prev = prev;
        expected_seq = next_seq;
        for (record, digest) in &scan.records {
            if first_seq_on_disk.is_none() {
                first_seq_on_disk = Some(record.commit_seq);
            }
            if record.commit_seq <= state.last_commit_seq {
                // Covered by the snapshot; the chain check above still ran.
                continue;
            }
            for o in record.objects.iter().chain(record.artifacts.iter()) {
                let on_disk = std::fs::read(root.join(&o.path)).ok();
                let ok = on_disk.is_some_and(|b| crate::sha256_hex(&b) == o.digest);
                if !ok {
                    // Not an error yet: a purge barrier committed later may
                    // have withdrawn it and physical cleanup removed the bytes.
                    // That is decided once every barrier has been folded in.
                    missing.push((o.path.clone(), o.digest.clone(), record.commit_seq));
                }
            }
            state.apply(record, digest);
        }
    }
    for (path, digest, commit_seq) in missing {
        let withdrawn = state
            .purge_markers
            .contains(&purge_marker(salt, "p", &path))
            || state
                .purge_markers
                .contains(&purge_marker(salt, "d", &digest));
        if !withdrawn {
            return Err(StoreError::MissingObject { path, commit_seq });
        }
    }
    if let Some(expected) = &state.last_digest {
        if state.last_commit_seq >= 1
            && chain_prev.as_ref() != Some(expected)
            && !segments.is_empty()
        {
            // The journal's chain head and the state's must agree.
            if chain_prev.is_some() {
                return Err(StoreError::Corrupt(
                    "journal chain head does not match the recovered state".to_string(),
                ));
            }
        }
    }
    state.oldest_retained_seq = first_seq_on_disk.unwrap_or(state.last_commit_seq + 1);
    Ok((state, active))
}

/// Exclusive advisory lock on `path` (`File::try_lock`), held while the file is open.
fn lock_exclusive(path: &Path) -> StoreResult<File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // The standard library's advisory lock (`flock` on unix), so this crate links no libc. Any
    // refusal is `Locked`, as the `flock` call it replaces did.
    if file.try_lock().is_err() {
        return Err(StoreError::Locked(path.to_path_buf()));
    }
    Ok(file)
}

/// Write `bytes` to `path` (truncating) and synchronise the file.
pub fn write_file_synced(path: &Path, bytes: &[u8]) -> StoreResult<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Synchronise a directory's entries.
pub fn sync_dir(dir: &Path) -> StoreResult<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// The namespace's purge salt: random, created once, never exported.
fn load_or_create_salt(root: &Path) -> StoreResult<Vec<u8>> {
    let path = root.join("purge.salt");
    if let Ok(existing) = std::fs::read(&path) {
        if existing.len() == 32 {
            return Ok(existing);
        }
    }
    use std::io::Read;
    let mut salt = vec![0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut salt)?;
    write_file_synced(&path, &salt)?;
    Ok(salt)
}
