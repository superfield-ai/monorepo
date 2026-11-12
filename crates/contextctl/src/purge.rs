//! Purge and revocation withdrawal (`ctx-purge-withdrawal`,
//! `docs/contextctl/architecture.md` §§5, 12.2).
//!
//! Purging a source first commits a **visibility barrier**: one store commit
//! whose markers withdraw the source's objects, every projection that depends on
//! it (transitively), and the content digests they held. From that commit on,
//! every read path treats those objects as absent: current reads, historical
//! replays, selector membership, head listings and the derived head index. No
//! dispatcher, cache, index or staged candidate has to catch up for that to hold,
//! because the barrier is in the same journal as everything else and reads
//! consult it. Only then does physical cleanup begin, and a cleanup that stops
//! half way cannot make anything readable again: the markers, not the files,
//! decide visibility.
//!
//! Markers are salted hashes under a per-namespace secret. The barrier commit
//! and the cleanup ledger carry counts and hashes, never a source id, a path or a
//! digest, and a head listing no longer names what was purged, so a restricted
//! name or digest cannot be discovered by asking what is gone. What this does not
//! do is rewrite earlier commits: the hash-chained journal still holds the
//! publication records of the data it described, which retention and export
//! (`ctx-retention-export`) must minimise under policy.
//!
//! Planning ([`plan`]) and the barrier itself ([`withdraw`]) run on any
//! [`ContextStore`] (`contextctl-maintained-enable-on-store-port`), so a product
//! on its own store withdraws dependent projections at once. The cleanup ledger,
//! physical erasure and guarded streaming stay on [`NamespaceStore`]:
//! [`commit_barrier`] is [`withdraw`] with the ledger around it.

use crate::freshness::{AccessCheck, DependencyCertificate};
use crate::sha256_hex;
use crate::store::{
    CommitRequest, ContextStore, EraseReport, IdempotencyKey, NamespaceStore, ObjectPath,
    StoreError,
};
use crate::template::LifecycleError;
use crate::template::ProjectionState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum PurgeError {
    /// No such source, or not visible to this caller: the two are not told apart.
    NotFound,
    Store(StoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for PurgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PurgeError::NotFound => write!(f, "not found"),
            PurgeError::Store(e) => write!(f, "store: {e}"),
            PurgeError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for PurgeError {}

impl From<StoreError> for PurgeError {
    fn from(e: StoreError) -> Self {
        PurgeError::Store(e)
    }
}
impl From<std::io::Error> for PurgeError {
    fn from(e: std::io::Error) -> Self {
        PurgeError::Io(e)
    }
}

/// What to purge: a source and every revision of it, plus any artifacts the
/// caller knows belong to it.
#[derive(Debug, Clone)]
pub struct PurgeSubject {
    pub source_id: String,
    pub artifact_digests: Vec<String>,
}

/// A projection the purge will withdraw, with every revision of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectedProjection {
    pub id: String,
    pub revisions: Vec<String>,
}

/// Everything a barrier will withdraw. Held in memory and never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgePlan {
    /// The purged source's salted reference (`store.salted_ref("s", "source:<id>")`),
    /// so a later step can find what refers to it without keeping its name.
    pub source_ref: String,
    /// Relative paths of the source's retained revisions.
    pub objects: Vec<String>,
    /// Content digests withdrawn with them.
    pub digests: Vec<String>,
    pub artifacts: Vec<String>,
    pub projections: Vec<AffectedProjection>,
}

fn touches_source(cert: &DependencyCertificate, source: &str) -> bool {
    let head = format!("sources/{source}");
    cert.exact
        .iter()
        .any(|e| e.kind == "sources" && e.id == source)
        || cert
            .live_heads
            .iter()
            .chain(&cert.policies)
            .chain(&cert.templates)
            .chain(&cert.schemas)
            .chain(&cert.applicability)
            .any(|h| h.key == head)
        || cert
            .selectors
            .iter()
            .any(|s| s.kind == "sources" && source.starts_with(&s.scope_prefix))
        || cert.ancestors.iter().any(|a| touches_source(a, source))
}

fn touches_head(cert: &DependencyCertificate, key: &str) -> bool {
    cert.live_heads
        .iter()
        .chain(&cert.policies)
        .chain(&cert.templates)
        .chain(&cert.schemas)
        .chain(&cert.applicability)
        .any(|h| h.key == key)
        || cert
            .exact
            .iter()
            .any(|e| format!("{}/{}", e.kind, e.id) == key)
        || cert.ancestors.iter().any(|a| touches_head(a, key))
}

/// Work out what purging `subject` withdraws: the source's revisions and every
/// projection that depends on it, directly or through another projection. A
/// store that cannot read a projection head fails the plan: a dependent that
/// could not be read is never left out of it.
pub fn plan<S: ContextStore + ?Sized>(
    store: &S,
    subject: &PurgeSubject,
) -> Result<PurgePlan, PurgeError> {
    crate::schema::validate_identifier("source", &subject.source_id)
        .map_err(|_| PurgeError::NotFound)?;
    let snapshot = store.snapshot()?;
    let prefix = format!("sources/{}/revisions/", subject.source_id);
    let objects: Vec<String> = snapshot
        .retained_paths()
        .filter(|p| p.starts_with(&prefix))
        .map(String::from)
        .collect();
    if objects.is_empty() {
        return Err(PurgeError::NotFound);
    }
    let mut digests: BTreeSet<String> = objects
        .iter()
        .filter_map(|p| snapshot.retained_digest(p).map(String::from))
        .collect();
    digests.extend(subject.artifact_digests.iter().cloned());

    // Retained projection states and the certificates they carry.
    let mut states: Vec<(String, ProjectionState)> = Vec::new();
    for key in snapshot
        .heads()
        .keys()
        .filter(|k| k.starts_with("projections/"))
    {
        let id = key.trim_start_matches("projections/").to_string();
        match crate::maintained::load_any_projection(store, &id) {
            Ok(Some(state)) => states.push((id, state)),
            Ok(None) => {}
            Err(LifecycleError::Store(e)) => return Err(PurgeError::Store(e)),
            // A record that is not a projection carries no certificate.
            Err(_) => {}
        }
    }
    let mut affected: BTreeSet<String> = BTreeSet::new();
    loop {
        let before = affected.len();
        for (id, state) in &states {
            if affected.contains(id) {
                continue;
            }
            let Some(cert) = &state.certificate else {
                continue;
            };
            let via_projection = affected
                .iter()
                .any(|q| touches_head(cert, &format!("projections/{q}")));
            if touches_source(cert, &subject.source_id) || via_projection {
                affected.insert(id.clone());
            }
        }
        if affected.len() == before {
            break;
        }
    }
    let projections = affected
        .iter()
        .map(|id| {
            let prefix = format!("projections/{id}/revisions/");
            let revisions: Vec<String> = snapshot
                .retained_paths()
                .filter(|p| p.starts_with(&prefix))
                .map(String::from)
                .collect();
            for r in &revisions {
                if let Some(d) = snapshot.retained_digest(r) {
                    digests.insert(d.to_string());
                }
            }
            AffectedProjection {
                id: id.clone(),
                revisions,
            }
        })
        .collect();
    Ok(PurgePlan {
        source_ref: snapshot.salted_ref("s", &format!("source:{}", subject.source_id)),
        objects,
        digests: digests.into_iter().collect(),
        artifacts: subject.artifact_digests.clone(),
        projections,
    })
}

// --- the cleanup ledger ------------------------------------------------

/// One line of the cleanup ledger. Counts and a barrier id: no names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum LedgerEntry {
    Planned {
        barrier: String,
        objects: usize,
        artifacts: usize,
        projections: usize,
        /// A salted hash: it finds references to the source, it does not name it.
        source_ref: String,
    },
    Barrier {
        barrier: String,
        commit_seq: u64,
    },
    Fenced {
        barrier: String,
        operations: usize,
    },
    Discarded {
        barrier: String,
        candidates: usize,
    },
    Erased {
        barrier: String,
        objects: usize,
        artifacts: usize,
    },
    Done {
        barrier: String,
    },
}

impl LedgerEntry {
    fn barrier(&self) -> &str {
        match self {
            LedgerEntry::Planned { barrier, .. }
            | LedgerEntry::Barrier { barrier, .. }
            | LedgerEntry::Fenced { barrier, .. }
            | LedgerEntry::Discarded { barrier, .. }
            | LedgerEntry::Erased { barrier, .. }
            | LedgerEntry::Done { barrier } => barrier,
        }
    }
}

/// Where a barrier's cleanup stands, as an observer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupProgress {
    pub barrier: String,
    pub planned_objects: usize,
    pub planned_artifacts: usize,
    pub planned_projections: usize,
    pub source_ref: Option<String>,
    /// The barrier commit, once it exists. Visibility is withdrawn from here.
    pub barrier_commit: Option<u64>,
    pub operations_fenced: Option<usize>,
    pub candidates_discarded: Option<usize>,
    pub objects_erased: usize,
    pub artifacts_erased: usize,
    pub done: bool,
}

pub struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub fn open(namespace_root: &Path) -> std::io::Result<Self> {
        let dir = namespace_root.join("purge");
        std::fs::create_dir_all(&dir)?;
        Ok(Ledger {
            path: dir.join("ledger.jsonl"),
        })
    }

    pub fn append(&self, entry: &LedgerEntry) -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let mut line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        line.push('\n');
        f.write_all(line.as_bytes())?;
        f.sync_data()
    }

    pub fn entries(&self) -> Vec<LedgerEntry> {
        std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Every barrier's progress, oldest first.
    pub fn progress(&self) -> Vec<CleanupProgress> {
        let mut out: Vec<CleanupProgress> = Vec::new();
        for e in self.entries() {
            let id = e.barrier().to_string();
            let idx = match out.iter().position(|p| p.barrier == id) {
                Some(i) => i,
                None => {
                    out.push(CleanupProgress {
                        barrier: id.clone(),
                        planned_objects: 0,
                        planned_artifacts: 0,
                        planned_projections: 0,
                        source_ref: None,
                        barrier_commit: None,
                        operations_fenced: None,
                        candidates_discarded: None,
                        objects_erased: 0,
                        artifacts_erased: 0,
                        done: false,
                    });
                    out.len() - 1
                }
            };
            let p = &mut out[idx];
            match e {
                LedgerEntry::Planned {
                    objects,
                    artifacts,
                    projections,
                    source_ref,
                    ..
                } => {
                    p.source_ref = Some(source_ref);
                    p.planned_objects = objects;
                    p.planned_artifacts = artifacts;
                    p.planned_projections = projections;
                }
                LedgerEntry::Barrier { commit_seq, .. } => p.barrier_commit = Some(commit_seq),
                LedgerEntry::Fenced { operations, .. } => p.operations_fenced = Some(operations),
                LedgerEntry::Discarded { candidates, .. } => {
                    p.candidates_discarded = Some(candidates)
                }
                LedgerEntry::Erased {
                    objects, artifacts, ..
                } => {
                    p.objects_erased += objects;
                    p.artifacts_erased += artifacts;
                }
                LedgerEntry::Done { .. } => p.done = true,
            }
        }
        out
    }

    /// Barriers whose cleanup is not finished: still visible to an operator.
    pub fn pending(&self) -> Vec<CleanupProgress> {
        self.progress().into_iter().filter(|p| !p.done).collect()
    }
}

// --- the barrier -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarrierReceipt {
    pub barrier_id: String,
    /// The commit position from which the purged data is not readable.
    pub commit_seq: u64,
    pub withdrawn_objects: usize,
    pub withdrawn_projections: usize,
    /// The same barrier had already been committed (a retry after a crash).
    pub replayed: bool,
}

fn ensure_epoch(store: &NamespaceStore) -> u64 {
    match store.current_epoch() {
        0 => store.issue_epoch(),
        e => e,
    }
}

/// Commit the visibility barrier for `plan` in one commit on any
/// [`ContextStore`], through [`ContextStore::commit_withdrawal`]. The markers
/// withdraw the source's revisions, every dependent projection's revisions and
/// every content digest they held. Idempotent on `barrier_id` under `epoch`, an
/// idempotency epoch the store accepts: a retry after a crash returns the same
/// commit.
pub fn withdraw<S: ContextStore + ?Sized>(
    store: &S,
    plan: &PurgePlan,
    barrier_id: &str,
    principal: &str,
    epoch: u64,
) -> Result<BarrierReceipt, PurgeError> {
    let snapshot = store.snapshot()?;
    let projection_paths: Vec<&String> =
        plan.projections.iter().flat_map(|p| &p.revisions).collect();
    let mut markers: BTreeSet<String> = BTreeSet::new();
    for p in plan.objects.iter().chain(projection_paths.iter().copied()) {
        markers.insert(snapshot.path_marker(p));
    }
    for d in plan.digests.iter().chain(&plan.artifacts) {
        markers.insert(snapshot.digest_marker(d));
    }
    let ack = store.commit_withdrawal(CommitRequest {
        principal: principal.to_string(),
        idempotency: Some(IdempotencyKey {
            epoch,
            key: format!("purge/{barrier_id}"),
        }),
        request_digest: sha256_hex(barrier_id.as_bytes()),
        purge_markers: markers.into_iter().collect(),
        // Counts only: the event names nothing that was purged.
        events: vec![serde_json::json!({
            "kind": "purge-barrier",
            "barrier": barrier_id,
            "objects": plan.objects.len() + projection_paths.len(),
            "projections": plan.projections.len(),
        })],
        result: serde_json::json!({ "barrier": barrier_id }),
        ..CommitRequest::default()
    })?;
    Ok(BarrierReceipt {
        barrier_id: barrier_id.to_string(),
        commit_seq: ack.commit_seq,
        withdrawn_objects: plan.objects.len() + projection_paths.len(),
        withdrawn_projections: plan.projections.len(),
        replayed: ack.replayed,
    })
}

/// Commit the visibility barrier for `plan` on the file store, recording it in
/// the cleanup ledger: [`withdraw`] under the store's current epoch, between a
/// `Planned` and a `Barrier` ledger entry. Idempotent on `barrier_id`.
pub fn commit_barrier(
    store: &NamespaceStore,
    ledger: &Ledger,
    plan: &PurgePlan,
    barrier_id: &str,
    principal: &str,
) -> Result<BarrierReceipt, PurgeError> {
    let revisions: usize = plan.projections.iter().map(|p| p.revisions.len()).sum();
    ledger.append(&LedgerEntry::Planned {
        barrier: barrier_id.to_string(),
        objects: plan.objects.len() + revisions,
        artifacts: plan.artifacts.len(),
        projections: plan.projections.len(),
        source_ref: plan.source_ref.clone(),
    })?;
    let receipt = withdraw(store, plan, barrier_id, principal, ensure_epoch(store))?;
    ledger.append(&LedgerEntry::Barrier {
        barrier: barrier_id.to_string(),
        commit_seq: receipt.commit_seq,
    })?;
    Ok(receipt)
}

/// Physically remove everything the committed barriers withdraw, recording
/// progress. Safe to run again after a crash: it removes what is still there.
pub fn erase(
    store: &NamespaceStore,
    ledger: &Ledger,
    barrier_id: &str,
) -> Result<EraseReport, PurgeError> {
    let report = store.erase_withdrawn()?;
    ledger.append(&LedgerEntry::Erased {
        barrier: barrier_id.to_string(),
        objects: report.objects,
        artifacts: report.artifacts,
    })?;
    Ok(report)
}

/// The barrier's cleanup is complete once nothing withdrawn remains on disk.
pub fn finish_if_clean(
    store: &NamespaceStore,
    ledger: &Ledger,
    barrier_id: &str,
) -> std::io::Result<bool> {
    let pending = store.pending_erasures();
    if pending.objects == 0 && pending.artifacts == 0 {
        ledger.append(&LedgerEntry::Done {
            barrier: barrier_id.to_string(),
        })?;
        Ok(true)
    } else {
        Ok(false)
    }
}

// --- guarded reads -----------------------------------------------------

/// Admission for each chunk of a streamed read: the object must not have been
/// purged since the stream began, and current access must still allow it.
pub fn chunk_admission<'a>(
    store: &'a NamespaceStore,
    path: &'a ObjectPath,
    access: &'a dyn AccessCheck,
) -> impl Fn(usize) -> bool + 'a {
    move |_chunk| !store.is_purged(&path.relative()) && access.allows(path)
}
