// quota/volume.rs — durable volume ownership, budgets and fenced writer attachment.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("Admission and quotas":
//     the volume paragraph)
//   - crates/fastenv/docs/service-seam.md ("Admission and volumes, as implemented")
//
// A volume has an owner principal, a scope (the service that may write it), a durable
// id, a byte budget, an inode budget, a retain policy and an attachment generation.
// Rules, all fail closed:
//
//   1. `exclusive-write` is compare-and-swap fenced. `attach` names the generation the
//      caller last saw. A stale generation is refused. A grant bumps the generation.
//   2. A second writer is refused while the first is attached. Handover to a new writer
//      happens only when a `Liveness` source proves the old incarnation terminated. A
//      live or unknown old writer refuses the handover. Nothing guesses.
//   3. A writer proves itself at the point of use with `check_write`: its token's
//      generation must still be the volume's current writer generation. An old writer's
//      token dies the moment a handover happens.
//   4. Multiwriter access, and any access other than `exclusive-write` and `read-only`,
//      is refused by name. Only an explicitly shared read-only volume crosses service
//      scopes, and only for its owner principal. A foreign principal is always refused.
//      One exception, the setup-job hand-over (`attach_hand_over`): a job that declares it ends
//      before the owning service starts writes the volume, only while that service has no live
//      incarnation. It is fenced like any writer (rules 1 to 3), and the service's scope attaches
//      nothing until the job is proven terminated.
//   5. Removing a service detaches. It never deletes data. A volume is deleted only on
//      the owner's explicit request, only while detached, and only if its retain policy
//      says `delete-on-request`.
//   6. The byte and inode budgets are stored and the budget is reserved in the admission
//      ledger. They are NOT enforced on writes. `observe_usage` walks the tree and
//      reports the overshoot after the fact. A request for a hard guarantee is refused
//      unless the host has proven one (`StorageCapability::Hard`, which nothing in this
//      crate can prove yet; `fastenv-runtime-storage-quota` owns it).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::admission::{
    AdmissionError, Class, DiskGuarantee, Kind, Ledger, ReserveRequest, Resources,
    StorageCapability,
};
use super::durable::{Store, StoreError};
use crate::backend::{IncarnationId, Lifecycle, Refusal};
use crate::journal::Journal;

// ---- liveness -----------------------------------------------------------------

/// What is known about an incarnation's process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    /// Proven gone: its cgroup is empty and the outcome is recorded.
    Terminated,
    Live,
    /// Not proven either way. Treated as live.
    Unknown,
}

/// The source that proves an old writer is gone. Without proof there is no handover.
pub trait Liveness {
    fn life(&self, incarnation: &str) -> Life;
}

/// Liveness from the runtime journal. `Exited` and `Removed` are terminated. `Failed`
/// and `Uncertain` are unknown, because a failure or an uncertain activation may leave
/// a process pinned. An incarnation the journal does not know is unknown. Everything
/// else is live.
pub struct JournalLiveness<'a>(pub &'a Journal);

/// The liveness a recorded lifecycle proves.
pub fn life_of(l: Lifecycle) -> Life {
    match l {
        Lifecycle::Exited | Lifecycle::Removed => Life::Terminated,
        Lifecycle::Failed | Lifecycle::Uncertain => Life::Unknown,
        Lifecycle::Created
        | Lifecycle::Preparing
        | Lifecycle::Prepared
        | Lifecycle::Activating
        | Lifecycle::Running
        | Lifecycle::Stopping => Life::Live,
    }
}

impl Liveness for JournalLiveness<'_> {
    fn life(&self, incarnation: &str) -> Life {
        let Ok(id) = IncarnationId::parse(incarnation) else {
            return Life::Unknown;
        };
        self.0
            .incarnation(&id)
            .map_or(Life::Unknown, |v| life_of(v.lifecycle))
    }
}

// ---- types ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    ExclusiveWrite,
    ReadOnly,
}

impl Access {
    /// Only the two supported modes parse. `multi-write` and the rest are refused by name.
    pub fn parse(s: &str) -> Result<Access, VolumeError> {
        match s {
            "exclusive-write" => Ok(Access::ExclusiveWrite),
            "read-only" => Ok(Access::ReadOnly),
            other => Err(VolumeError::Unsupported(format!(
                "access '{other}' is not supported; volumes take exclusive-write or read-only \
                 (multiwriter is unsupported)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Retain {
    /// Never deleted by the runtime. Only an operator removes it out of band.
    Retain,
    /// The owner may delete it while it is detached.
    DeleteOnRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub incarnation: String,
    pub scope: String,
    pub access: Access,
    /// The volume generation at which this attachment was granted.
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub id: String,
    pub owner: String,
    pub scope: String,
    pub byte_budget: u64,
    pub inode_budget: u64,
    pub retain: Retain,
    pub shared_readonly: bool,
    /// Bumped by every `exclusive-write` grant.
    pub generation: u64,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VState {
    version: u32,
    volumes: BTreeMap<String, VolumeRecord>,
}

/// A setup job's declared hand-over of a volume to the service that owns it.
pub struct HandOver<'a> {
    /// The scope (`deployment/service`) the job declares it ends before.
    pub service_scope: &'a str,
    /// An incarnation of that scope that is not proven ended, when there is one. It is asked under
    /// the registry's lock, so it sits in the same step as the grant.
    pub service_live: &'a dyn Fn() -> Option<String>,
}

/// What a writer holds. `check_write` verifies it at the point of use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteToken {
    pub volume: String,
    pub incarnation: String,
    pub generation: u64,
}

/// A request to create a volume.
#[derive(Debug, Clone)]
pub struct NewVolume {
    pub id: String,
    pub owner: String,
    pub scope: String,
    pub byte_budget: u64,
    pub inode_budget: u64,
    pub retain: Retain,
    pub shared_readonly: bool,
    pub guarantee: DiskGuarantee,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeError {
    Unknown(String),
    Exists(String),
    /// The principal is not the owner, or the scope may not use this access.
    Foreign(String),
    /// The expected generation is not the current one.
    StaleGeneration {
        expected: u64,
        current: u64,
    },
    /// An exclusive writer is attached and not proven terminated.
    WriterAttached {
        incarnation: String,
        life: Life,
    },
    /// A setup job asked to write while the volume's service has a live incarnation.
    ServiceLive {
        volume: String,
        scope: String,
        incarnation: String,
    },
    /// The token's generation or incarnation is no longer the writer's.
    StaleWriter {
        volume: String,
        token: u64,
        current: u64,
    },
    /// The volume is still attached.
    Attached(String),
    /// The retain policy forbids the deletion.
    RetainedByPolicy(String),
    /// Multiwriter or another unsupported access, or an unproven hard guarantee.
    Unsupported(String),
    Invalid(String),
    Admission(AdmissionError),
    Corrupt(String),
    Locked(String),
    PersistenceFailed(String),
}

impl VolumeError {
    pub fn refusal(&self) -> Refusal {
        match self {
            VolumeError::Unknown(v) => {
                Refusal::new("volume", &format!("unknown-volume: {v}"), None)
            }
            VolumeError::Exists(v) => Refusal::new("volume", &format!("already-exists: {v}"), None),
            VolumeError::Foreign(m) => Refusal::new("volume", &format!("foreign: {m}"), None),
            VolumeError::StaleGeneration { expected, current } => Refusal::new(
                "volume.generation",
                &format!("stale-generation: expected {expected}, current {current}"),
                None,
            ),
            VolumeError::WriterAttached { incarnation, life } => Refusal::new(
                "volume",
                &format!(
                    "writer-attached: incarnation {incarnation} holds the exclusive write and is \
                     {life:?}, not proven terminated"
                ),
                None,
            ),
            VolumeError::ServiceLive {
                volume,
                scope,
                incarnation,
            } => Refusal::new(
                "volume",
                &format!(
                    "service-live: {volume} belongs to {scope}, whose incarnation {incarnation} is \
                     not proven terminated; a setup job writes it only before the service starts"
                ),
                None,
            ),
            VolumeError::StaleWriter {
                volume,
                token,
                current,
            } => Refusal::new(
                "volume",
                &format!("stale-writer: {volume} token generation {token}, current {current}"),
                None,
            ),
            VolumeError::Attached(v) => Refusal::new(
                "volume",
                &format!("attached: {v} still has attachments"),
                None,
            ),
            VolumeError::RetainedByPolicy(v) => {
                Refusal::new("volume", &format!("retained-by-policy: {v}"), None)
            }
            VolumeError::Unsupported(m) => Refusal::new(
                "volume.access",
                &format!("unsupported: {m}"),
                Some("volume:access"),
            ),
            VolumeError::Invalid(m) => Refusal::new("volume", m, None),
            VolumeError::Admission(a) => a.refusal(),
            VolumeError::Corrupt(m) => Refusal::new("journal", &format!("corrupt: {m}"), None),
            VolumeError::Locked(m) => Refusal::new("journal", &format!("locked: {m}"), None),
            VolumeError::PersistenceFailed(m) => {
                Refusal::new("journal", &format!("persistence-failed: {m}"), None)
            }
        }
    }
}

impl std::fmt::Display for VolumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.refusal())
    }
}

impl std::error::Error for VolumeError {}

fn from_store(e: StoreError) -> VolumeError {
    match e {
        StoreError::Locked(p) => VolumeError::Locked(p.display().to_string()),
        StoreError::Corrupt(m) => VolumeError::Corrupt(m),
        StoreError::Io(e) => VolumeError::PersistenceFailed(e.to_string()),
    }
}

/// A broken invariant found by `Volumes::audit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeViolation {
    /// More than one exclusive writer is attached.
    TwoWriters {
        volume: String,
        writers: Vec<String>,
    },
    /// An attachment is from a generation the volume has not reached.
    GenerationAhead { volume: String },
    /// A budget of zero: the volume is unbounded in that dimension.
    ZeroBudget { volume: String },
}

/// Test-only removal of an enforcement mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeDefeat {
    None,
    /// `attach` no longer checks for an attached writer or the generation.
    NoFencing,
}

/// Usage found by walking a volume's tree after the fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedUsage {
    pub bytes: u64,
    pub inodes: u64,
    pub over_bytes: bool,
    pub over_inodes: bool,
}

// ---- the registry -----------------------------------------------------------------

pub struct Volumes {
    store: Store,
    state: Mutex<VState>,
    root: PathBuf,
    no_fencing: AtomicBool,
}

impl std::fmt::Debug for Volumes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Volumes").field("root", &self.root).finish()
    }
}

fn valid(what: &str, s: &str) -> Result<(), VolumeError> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        && s != "."
        && s != "..";
    if ok {
        Ok(())
    } else {
        Err(VolumeError::Invalid(format!(
            "{what}: 1 to 128 characters of letters, digits and . _ - :"
        )))
    }
}

impl Volumes {
    /// Open the registry in `dir`. Volume data lives under `dir/data/<id>`.
    pub fn open(dir: &Path) -> Result<Volumes, VolumeError> {
        let (store, stored) = Store::open::<VState>(dir, "volumes").map_err(from_store)?;
        let state = match stored {
            Some(s) if s.version == 1 => s,
            Some(s) => {
                return Err(VolumeError::Corrupt(format!(
                    "unknown state version {}",
                    s.version
                )))
            }
            None => {
                let s = VState {
                    version: 1,
                    volumes: BTreeMap::new(),
                };
                store.write(&s).map_err(from_store)?;
                s
            }
        };
        let root = dir.join("data");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .map_err(|e| VolumeError::PersistenceFailed(e.to_string()))?;
        Ok(Volumes {
            store,
            state: Mutex::new(state),
            root,
            no_fencing: AtomicBool::new(false),
        })
    }

    pub fn set_defeat(&self, d: VolumeDefeat) {
        self.no_fencing
            .store(d == VolumeDefeat::NoFencing, Ordering::SeqCst);
    }

    pub fn set_write_failure(&self, on: bool) {
        self.store.set_write_failure(on);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn commit(&self, g: &mut VState, next: VState) -> Result<(), VolumeError> {
        self.store.write(&next).map_err(from_store)?;
        *g = next;
        Ok(())
    }

    pub fn data_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    /// Make the data directory of a volume no record names yet. Returns whether this call made it.
    /// A directory already there is a leftover of an earlier run (a crash between the mkdir and the
    /// commit, a teardown that dropped the registry file only). An empty one holds nothing and is
    /// adopted. A non-empty one may hold another volume's data and is refused by name.
    fn make_data_dir(&self, id: &str) -> Result<bool, VolumeError> {
        let dir = self.data_dir(id);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let empty = fs::symlink_metadata(&dir)
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
                    && fs::read_dir(&dir)
                        .map(|mut r| r.next().is_none())
                        .unwrap_or(false);
                if empty {
                    Ok(false)
                } else {
                    Err(VolumeError::PersistenceFailed(format!(
                        "the data directory of {id} exists and is not empty: {}",
                        dir.display()
                    )))
                }
            }
            Err(e) => Err(VolumeError::PersistenceFailed(e.to_string())),
        }
    }

    pub fn get(&self, id: &str) -> Option<VolumeRecord> {
        self.lock().volumes.get(id).cloned()
    }

    pub fn ids(&self) -> Vec<String> {
        self.lock().volumes.keys().cloned().collect()
    }

    /// The ledger holder key of a volume's budget. `reconcile` callers keep these live.
    pub fn holder(id: &str) -> String {
        format!("volume:{id}")
    }

    /// Create a volume: store its ownership and budgets, reserve its bytes in the
    /// ledger, make its data directory. A hard guarantee is refused unless proven. On
    /// any failure nothing stays reserved.
    pub fn create(
        &self,
        new: NewVolume,
        ledger: &Ledger,
        node: &str,
        storage: StorageCapability,
    ) -> Result<VolumeRecord, VolumeError> {
        valid("volume id", &new.id)?;
        valid("owner", &new.owner)?;
        valid("scope", &new.scope.replace('/', "_"))?;
        if new.byte_budget == 0 || new.inode_budget == 0 {
            return Err(VolumeError::Invalid(
                "unbounded-budget: a volume needs a byte budget and an inode budget above zero"
                    .to_owned(),
            ));
        }
        if new.guarantee == DiskGuarantee::Hard && storage != StorageCapability::Hard {
            return Err(VolumeError::Admission(
                AdmissionError::UnsupportedDiskGuarantee,
            ));
        }
        let mut g = self.lock();
        if g.volumes.contains_key(&new.id) {
            return Err(VolumeError::Exists(new.id));
        }
        let holder = Self::holder(&new.id);
        ledger
            .reserve(ReserveRequest {
                holder: holder.clone(),
                node: node.to_owned(),
                kind: Kind::State,
                class: Class::Work,
                amount: Resources {
                    writable_bytes: new.byte_budget,
                    ..Resources::default()
                },
            })
            .map_err(VolumeError::Admission)?;
        let rec = VolumeRecord {
            id: new.id.clone(),
            owner: new.owner,
            scope: new.scope,
            byte_budget: new.byte_budget,
            inode_budget: new.inode_budget,
            retain: new.retain,
            shared_readonly: new.shared_readonly,
            generation: 0,
            attachments: Vec::new(),
        };
        let mut next = g.clone();
        next.volumes.insert(rec.id.clone(), rec.clone());
        let mut made_dir = false;
        let made = self
            .make_data_dir(&rec.id)
            .map(|fresh| made_dir = fresh)
            .and_then(|()| self.commit(&mut g, next));
        if let Err(e) = made {
            // Only a directory this call made is removed: a leftover it adopted is not its to delete.
            if made_dir {
                let _ = fs::remove_dir(self.data_dir(&rec.id));
            }
            // If the release cannot be stored either, the reservation stays charged,
            // which is the safe side; `reconcile` frees it.
            let _ = ledger.release_uncgrouped(&holder);
            return Err(e);
        }
        Ok(rec)
    }

    /// Ensure a scoped retained volume exists. If it does not exist, it is created
    /// with retain policy `Retain` and initial generation 0.
    pub fn ensure_scoped_volume(
        &self,
        owner: &str,
        scope: &str,
        id: &str,
    ) -> Result<VolumeRecord, VolumeError> {
        valid("volume id", id)?;
        valid("owner", owner)?;
        valid("scope", &scope.replace('/', "_"))?;
        let mut g = self.lock();
        if let Some(v) = g.volumes.get(id) {
            return Ok(v.clone());
        }
        let rec = VolumeRecord {
            id: id.to_owned(),
            owner: owner.to_owned(),
            scope: scope.to_owned(),
            byte_budget: 10 << 30,
            inode_budget: 1_000_000,
            retain: Retain::Retain,
            shared_readonly: false,
            generation: 0,
            attachments: Vec::new(),
        };
        let mut next = g.clone();
        next.volumes.insert(rec.id.clone(), rec.clone());
        self.make_data_dir(&rec.id)
            .and_then(|_| self.commit(&mut g, next))?;
        Ok(rec)
    }

    /// Attach `incarnation` at `access`. For `exclusive-write`, `expected_generation`
    /// is compare-and-swapped, and a prior writer must be proven terminated by `life`.
    #[allow(clippy::too_many_arguments)]
    pub fn attach(
        &self,
        principal: &str,
        scope: &str,
        id: &str,
        incarnation: &str,
        access: Access,
        expected_generation: u64,
        life: &dyn Liveness,
    ) -> Result<WriteToken, VolumeError> {
        self.attach_as(
            principal,
            scope,
            id,
            incarnation,
            access,
            expected_generation,
            life,
            None,
        )
    }

    /// Attach a setup job as the one exclusive writer of a volume that belongs to the service it
    /// ends before. Everything `attach` fences holds. Refused by name besides: a declared service
    /// that is not the volume's scope (`not-ordered`), and a service with a live incarnation or an
    /// attachment not proven terminated (`service-live`).
    #[allow(clippy::too_many_arguments)]
    pub fn attach_hand_over(
        &self,
        principal: &str,
        scope: &str,
        id: &str,
        incarnation: &str,
        expected_generation: u64,
        life: &dyn Liveness,
        hand_over: &HandOver<'_>,
    ) -> Result<WriteToken, VolumeError> {
        self.attach_as(
            principal,
            scope,
            id,
            incarnation,
            Access::ExclusiveWrite,
            expected_generation,
            life,
            Some(hand_over),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_as(
        &self,
        principal: &str,
        scope: &str,
        id: &str,
        incarnation: &str,
        access: Access,
        expected_generation: u64,
        life: &dyn Liveness,
        hand_over: Option<&HandOver<'_>>,
    ) -> Result<WriteToken, VolumeError> {
        valid("incarnation", incarnation)?;
        let mut g = self.lock();
        let v = g
            .volumes
            .get(id)
            .ok_or_else(|| VolumeError::Unknown(id.to_owned()))?;
        if v.owner != principal {
            return Err(VolumeError::Foreign(format!(
                "{id} belongs to another principal"
            )));
        }
        let in_scope = v.scope == scope;
        match access {
            Access::ExclusiveWrite if !in_scope => {
                let Some(h) = hand_over else {
                    return Err(VolumeError::Foreign(format!(
                        "{id} may be written only by its own service scope, or by a setup job \
                         ordered before that service"
                    )));
                };
                if v.scope != h.service_scope {
                    return Err(VolumeError::Foreign(format!(
                        "{id} may be written only by its own service scope: not-ordered: this job \
                         is ordered before {}, and the volume belongs to {}",
                        h.service_scope, v.scope
                    )));
                }
                let attached = v
                    .attachments
                    .iter()
                    .filter(|a| a.scope == v.scope)
                    .find(|a| life.life(&a.incarnation) != Life::Terminated)
                    .map(|a| a.incarnation.clone());
                if let Some(live) = attached.or_else(|| (h.service_live)()) {
                    return Err(VolumeError::ServiceLive {
                        volume: id.to_owned(),
                        scope: v.scope.clone(),
                        incarnation: live,
                    });
                }
            }
            Access::ReadOnly if !in_scope && !v.shared_readonly => {
                return Err(VolumeError::Foreign(format!(
                    "{id} is not shared read-only across service scopes"
                )))
            }
            _ => {}
        }
        // The service reads nothing a setup job is still writing. Its writer is refused by the
        // fence below.
        if in_scope && access == Access::ReadOnly {
            if let Some((w, state)) = v
                .attachments
                .iter()
                .filter(|a| a.access == Access::ExclusiveWrite && a.scope != v.scope)
                .map(|a| (a, life.life(&a.incarnation)))
                .find(|(_, l)| *l != Life::Terminated)
            {
                return Err(VolumeError::WriterAttached {
                    incarnation: w.incarnation.clone(),
                    life: state,
                });
            }
        }
        if v.attachments.iter().any(|a| a.incarnation == incarnation) {
            return Err(VolumeError::Invalid(format!(
                "already-attached: {incarnation} is attached to {id}; detach it first"
            )));
        }
        let defeated = self.no_fencing.load(Ordering::SeqCst);
        let mut next = g.clone();
        let nv = next.volumes.get_mut(id).expect("present above");
        let token_generation = match access {
            Access::ReadOnly => v.generation,
            Access::ExclusiveWrite => {
                if !defeated && expected_generation != v.generation {
                    return Err(VolumeError::StaleGeneration {
                        expected: expected_generation,
                        current: v.generation,
                    });
                }
                if !defeated {
                    for w in v
                        .attachments
                        .iter()
                        .filter(|a| a.access == Access::ExclusiveWrite)
                    {
                        match life.life(&w.incarnation) {
                            Life::Terminated => {}
                            other => {
                                return Err(VolumeError::WriterAttached {
                                    incarnation: w.incarnation.clone(),
                                    life: other,
                                })
                            }
                        }
                    }
                    nv.attachments
                        .retain(|a| a.access != Access::ExclusiveWrite);
                }
                nv.generation = v
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| VolumeError::Invalid("generation overflow".to_owned()))?;
                nv.generation
            }
        };
        nv.attachments.push(Attachment {
            incarnation: incarnation.to_owned(),
            scope: scope.to_owned(),
            access,
            generation: token_generation,
        });
        self.commit(&mut g, next)?;
        Ok(WriteToken {
            volume: id.to_owned(),
            incarnation: incarnation.to_owned(),
            generation: token_generation,
        })
    }

    /// Detach `incarnation`. A writer detaches only once it is proven terminated: the
    /// service stops the incarnation first, then detaches. Readers detach freely.
    pub fn detach(
        &self,
        principal: &str,
        id: &str,
        incarnation: &str,
        life: &dyn Liveness,
    ) -> Result<bool, VolumeError> {
        let mut g = self.lock();
        let v = g
            .volumes
            .get(id)
            .ok_or_else(|| VolumeError::Unknown(id.to_owned()))?;
        if v.owner != principal {
            return Err(VolumeError::Foreign(format!(
                "{id} belongs to another principal"
            )));
        }
        let Some(a) = v.attachments.iter().find(|a| a.incarnation == incarnation) else {
            return Ok(false);
        };
        if a.access == Access::ExclusiveWrite {
            match life.life(incarnation) {
                Life::Terminated => {}
                other => {
                    return Err(VolumeError::WriterAttached {
                        incarnation: incarnation.to_owned(),
                        life: other,
                    })
                }
            }
        }
        let mut next = g.clone();
        if let Some(nv) = next.volumes.get_mut(id) {
            nv.attachments.retain(|a| a.incarnation != incarnation);
        }
        self.commit(&mut g, next)?;
        Ok(true)
    }

    /// Detach every attachment of a service scope, as `remove` does. The data stays.
    /// All or nothing: if any writer is not proven terminated, nothing is detached.
    pub fn release_scope(
        &self,
        principal: &str,
        scope: &str,
        life: &dyn Liveness,
    ) -> Result<usize, VolumeError> {
        let mut g = self.lock();
        let mut next = g.clone();
        let mut n = 0;
        for v in next.volumes.values_mut().filter(|v| v.owner == principal) {
            for a in v.attachments.iter().filter(|a| a.scope == scope) {
                if a.access == Access::ExclusiveWrite {
                    match life.life(&a.incarnation) {
                        Life::Terminated => {}
                        other => {
                            return Err(VolumeError::WriterAttached {
                                incarnation: a.incarnation.clone(),
                                life: other,
                            })
                        }
                    }
                }
                n += 1;
            }
            v.attachments.retain(|a| a.scope != scope);
        }
        if n > 0 {
            self.commit(&mut g, next)?;
        }
        Ok(n)
    }

    /// The fence at the point of use: the token must still be the current writer's.
    pub fn check_write(&self, token: &WriteToken) -> Result<(), VolumeError> {
        let g = self.lock();
        let v = g
            .volumes
            .get(&token.volume)
            .ok_or_else(|| VolumeError::Unknown(token.volume.clone()))?;
        let current = v
            .attachments
            .iter()
            .find(|a| a.access == Access::ExclusiveWrite);
        match current {
            Some(a) if a.incarnation == token.incarnation && a.generation == token.generation => {
                Ok(())
            }
            _ => Err(VolumeError::StaleWriter {
                volume: token.volume.clone(),
                token: token.generation,
                current: v.generation,
            }),
        }
    }

    /// Delete a volume and its data, on the owner's explicit request. Refused while
    /// attached, and refused unless the retain policy is `delete-on-request`.
    pub fn delete(&self, principal: &str, id: &str, ledger: &Ledger) -> Result<(), VolumeError> {
        let mut g = self.lock();
        let v = g
            .volumes
            .get(id)
            .ok_or_else(|| VolumeError::Unknown(id.to_owned()))?;
        if v.owner != principal {
            return Err(VolumeError::Foreign(format!(
                "{id} belongs to another principal"
            )));
        }
        if !v.attachments.is_empty() {
            return Err(VolumeError::Attached(id.to_owned()));
        }
        if v.retain != Retain::DeleteOnRequest {
            return Err(VolumeError::RetainedByPolicy(id.to_owned()));
        }
        let mut next = g.clone();
        next.volumes.remove(id);
        // The record goes first. If the data removal then fails, the data is orphaned
        // on disk but no volume names it, which is the safe side.
        self.commit(&mut g, next)?;
        let _ = fs::remove_dir_all(self.data_dir(id));
        ledger
            .release_uncgrouped(&Self::holder(id))
            .map_err(VolumeError::Admission)?;
        Ok(())
    }

    /// Walk the data tree and count bytes and inodes. This is an observation after
    /// the fact, not a bound: a writer can pass either budget between two walks.
    pub fn observe_usage(&self, id: &str) -> Result<ObservedUsage, VolumeError> {
        let v = self
            .get(id)
            .ok_or_else(|| VolumeError::Unknown(id.to_owned()))?;
        let (mut bytes, mut inodes) = (0u64, 0u64);
        let mut stack = vec![self.data_dir(id)];
        while let Some(dir) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(VolumeError::PersistenceFailed(e.to_string())),
            };
            for entry in rd.flatten() {
                let Ok(md) = fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                inodes = inodes.saturating_add(1);
                if md.is_dir() {
                    stack.push(entry.path());
                } else {
                    // Allocated blocks, not apparent size: a sparse file is not free.
                    bytes = bytes.saturating_add(md.blocks().saturating_mul(512));
                }
            }
        }
        Ok(ObservedUsage {
            bytes,
            inodes,
            over_bytes: bytes > v.byte_budget,
            over_inodes: inodes > v.inode_budget,
        })
    }

    pub fn audit(&self) -> Vec<VolumeViolation> {
        let g = self.lock();
        let mut out = Vec::new();
        for v in g.volumes.values() {
            let writers: Vec<String> = v
                .attachments
                .iter()
                .filter(|a| a.access == Access::ExclusiveWrite)
                .map(|a| a.incarnation.clone())
                .collect();
            if writers.len() > 1 {
                out.push(VolumeViolation::TwoWriters {
                    volume: v.id.clone(),
                    writers,
                });
            }
            if v.attachments.iter().any(|a| a.generation > v.generation) {
                out.push(VolumeViolation::GenerationAhead {
                    volume: v.id.clone(),
                });
            }
            if v.byte_budget == 0 || v.inode_budget == 0 {
                out.push(VolumeViolation::ZeroBudget {
                    volume: v.id.clone(),
                });
            }
        }
        out
    }
}
