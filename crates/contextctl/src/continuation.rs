//! Continuation after a session is lost (`ctx-continuation`,
//! `docs/contextctl/architecture.md` §§8.1, 8.3).
//!
//! A resumed session composes, at a captured boundary `R`, the accepted
//! checkpoint through `P`, every eligible event in `(P, R]`, the required
//! applicable policies and the required artifacts ([`resume`]). Internally every
//! accepted event through `R` is accounted for exactly once: incorporated in the
//! checkpoint, delivered in the tail, or explicitly excluded with a reason; a
//! position that fits none of those is an engine fault, never a silent gap. What
//! a caller is told is a separate, redacted [`PublicReceipt`]: the capture
//! frontier `R` and the coverage frontier `P` are separate numbers, source gaps
//! are listed as gaps (an event that was never captured is never reported
//! recovered), and anything withheld from this caller turns "complete" into
//! "redacted" without a count. Evidence that is *required* and that the caller
//! may not read does not produce a quietly shorter continuation: it makes the
//! continuation unavailable.
//!
//! Three recovery profiles say what has to survive:
//!
//! - `context_only`: narrative and evidence. The workspace is an explicit
//!   external prerequisite, reported as such.
//! - `workspace_present`: the referenced workspace state is compared with the
//!   consumer's existing workspace, dirty changes included.
//! - `portable_artifacts`: source, patches or workspace snapshot, and result
//!   evidence are each retained in the namespace or retrievable by an immutable
//!   address, with the digest verified, before a checkpoint is acknowledged
//!   ([`acknowledge_portable`]). A mutable path is never enough. A commit with no
//!   record of the uncommitted work is not enough when the workspace was dirty.
//!
//! The runner owns snapshot creation and restoration; effects belong to the
//! systems that perform them. Both are interfaces here ([`WorkspaceProbe`],
//! [`EffectReconciler`]); this module verifies identity and availability and
//! binds tool and test evidence to the exact snapshot and an authoritative
//! producer, and it never repeats an effect whose outcome is unknown.

use crate::capture::{CaptureStream, StoredEvent};
use crate::compaction::{load_checkpoint, validity, Checkpoint, Invalid, Validity};
use crate::retrieval::Caller;
use crate::schema::Digest;
use crate::sha256_hex;
use crate::store::{CommitRequest, NamespaceStore};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// --- profiles and requirements ----------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    ContextOnly,
    WorkspacePresent,
    PortableArtifacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Source,
    /// Uncommitted changes as a patch.
    Patch,
    /// The workspace state as a whole.
    WorkspaceSnapshot,
    ResultEvidence,
}

/// Where an artifact's bytes can be had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Locator {
    /// An artifact of the namespace store.
    Retained,
    /// An address whose content cannot change (content-addressed or versioned
    /// object storage), resolved through an [`ImmutableResolver`].
    ImmutableRetrievable { uri: String },
    /// A pathname or branch name: whatever it names can change.
    MutablePath { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRequirement {
    pub role: Role,
    pub digest: String,
    pub locator: Locator,
}

/// The workspace state a session was working in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRef {
    pub repository: String,
    pub commit: String,
    /// The digest of uncommitted changes, if there were any.
    pub dirty_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryRequirements {
    pub workspace: Option<WorkspaceRef>,
    pub artifacts: Vec<ArtifactRequirement>,
}

/// The consumer's existing workspace, as the runner reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceState {
    Missing,
    Present {
        commit: String,
        dirty_digest: Option<String>,
    },
}

/// Runner-owned: observe, snapshot and restore a workspace. Contextctl only
/// calls the first; creating and restoring snapshots is the runner's.
pub trait WorkspaceProbe {
    fn state(&self) -> WorkspaceState;
}

/// Bytes at an immutable address, or `None` when they cannot be retrieved.
pub trait ImmutableResolver {
    fn fetch(&self, uri: &str) -> Option<Vec<u8>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectOutcome {
    Applied,
    NotApplied,
    Unknown,
}

/// The system that owns an effect says what happened to it.
pub trait EffectReconciler {
    fn reconcile(&self, effect_id: &str) -> EffectOutcome;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyState {
    /// In force, with this digest.
    Current(String),
    Revoked,
    Missing,
}

pub trait PolicyProbe {
    fn state(&self, policy_id: &str, revision: &str) -> PolicyState;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRef {
    pub policy_id: String,
    pub revision: String,
    /// The digest the checkpoint was composed under.
    pub digest: String,
}

// --- evidence bound to a workspace ------------------------------------

/// A tool or test result, bound to the exact workspace it ran in and the
/// producer that stands behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultEvidence {
    pub tool: String,
    pub output_digest: String,
    /// The digest of the workspace snapshot the tool ran against.
    pub workspace_digest: String,
    pub producer: String,
}

// --- results -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    NoCheckpoint,
    BoundaryBeyondCapture {
        boundary: u64,
        accepted: u64,
    },
    BoundaryBeforeCheckpoint {
        boundary: u64,
        prefix: u64,
    },
    CheckpointInvalid(Vec<Invalid>),
    PolicyRevoked,
    PolicyMissing,
    PolicyChanged,
    /// Required evidence the caller may not read.
    RequiredEvidenceUnauthorized,
    /// An accepted position is neither incorporated, delivered nor excluded.
    AccountingInexact,
    TailTooLarge {
        events: u64,
        limit: u64,
    },
    WorkspaceMissing,
    WorkspaceMismatch,
    MissingArtifact(Role),
    ArtifactUnreadable(Role),
    ArtifactDigestMismatch(Role),
    /// A mutable pathname cannot satisfy portable recovery.
    MutableLocator(Role),
    /// The workspace was dirty and nothing records the uncommitted work.
    DirtyWorkStateNotPreserved,
    EvidenceBoundToOtherWorkspace,
    EvidenceFromUnauthoritativeProducer {
        producer: String,
    },
}

/// What stays outside the profile's guarantee and must be provided elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalPrerequisite {
    WorkspaceAvailability,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    Incorporated,
    TailDelivered,
    Excluded(String),
}

/// Exact internal accounting: one entry per accepted event through `R`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accounting {
    pub entries: BTreeMap<u64, Disposition>,
}

impl Accounting {
    pub fn is_exact(&self, boundary: u64) -> bool {
        self.entries.len() as u64 == boundary
            && (1..=boundary).all(|n| self.entries.contains_key(&n))
    }

    pub fn count(&self, pick: impl Fn(&Disposition) -> bool) -> usize {
        self.entries.values().filter(|d| pick(d)).count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailEvent {
    pub capture_pos: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completeness {
    /// Everything the caller is owed, with nothing withheld.
    Complete,
    /// Something was withheld from this caller. No count says how much.
    Redacted,
}

/// What a caller is told. The two frontiers are separate and nothing here
/// claims more than it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicReceipt {
    pub stream: String,
    /// How far capture was accepted and composed.
    pub capture_frontier: u64,
    /// How far the checkpoint's summary reaches.
    pub coverage_frontier: u64,
    pub tail_events: usize,
    /// Known holes in what the producers delivered: never reported recovered.
    pub known_source_gaps: usize,
    pub completeness: Completeness,
}

#[derive(Debug, Clone)]
pub struct Continuation {
    pub boundary: u64,
    pub checkpoint: Option<Checkpoint>,
    pub tail: Vec<TailEvent>,
    pub policies: Vec<PolicyRef>,
    pub artifacts: Vec<ArtifactRequirement>,
    pub accounting: Accounting,
    pub external: Vec<ExternalPrerequisite>,
    pub unavailable: Vec<Unavailable>,
    redacted: bool,
    source_gaps: usize,
    stream: String,
    coverage_frontier: u64,
}

impl Continuation {
    pub fn is_available(&self) -> bool {
        self.unavailable.is_empty()
    }

    pub fn public_receipt(&self) -> PublicReceipt {
        PublicReceipt {
            stream: self.stream.clone(),
            capture_frontier: self.boundary,
            coverage_frontier: self.coverage_frontier,
            tail_events: self.tail.len(),
            known_source_gaps: self.source_gaps,
            completeness: if self.redacted {
                Completeness::Redacted
            } else {
                Completeness::Complete
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResumeLimits {
    pub max_tail_events: u64,
}

pub struct Environment<'a> {
    pub store: &'a NamespaceStore,
    pub stream: &'a CaptureStream<'a>,
    pub workspace: Option<&'a dyn WorkspaceProbe>,
    pub immutable: Option<&'a dyn ImmutableResolver>,
    pub policies: &'a dyn PolicyProbe,
    /// Whether this caller may read an event.
    pub can_read_event: &'a dyn Fn(&StoredEvent) -> bool,
    /// Whether this caller may read a required artifact.
    pub can_read_artifact: &'a dyn Fn(&ArtifactRequirement) -> bool,
}

pub struct ResumeRequest<'a> {
    pub caller: &'a Caller,
    /// The captured boundary `R` to resume at.
    pub boundary: u64,
    pub profile: Profile,
    pub requirements: &'a RecoveryRequirements,
    pub policy_digest: &'a str,
    pub selector_digest: &'a str,
    pub required_policies: &'a [PolicyRef],
    pub limits: ResumeLimits,
    pub authoritative_producers: &'a BTreeSet<String>,
}

// --- artifact verification --------------------------------------------

fn fetch(env: &Environment<'_>, a: &ArtifactRequirement) -> Result<Vec<u8>, Unavailable> {
    match &a.locator {
        Locator::MutablePath { .. } => Err(Unavailable::MutableLocator(a.role)),
        Locator::Retained => {
            let digest = Digest::new(a.digest.clone())
                .map_err(|_| Unavailable::ArtifactDigestMismatch(a.role))?;
            env.store
                .read_artifact(&digest)
                .ok()
                .flatten()
                .ok_or(Unavailable::MissingArtifact(a.role))
        }
        Locator::ImmutableRetrievable { uri } => env
            .immutable
            .and_then(|r| r.fetch(uri))
            .ok_or(Unavailable::ArtifactUnreadable(a.role)),
    }
}

/// Verify one required artifact: reachable, readable, and the digest it
/// claims. Returns its bytes.
pub fn verify_artifact(
    env: &Environment<'_>,
    a: &ArtifactRequirement,
) -> Result<Vec<u8>, Unavailable> {
    let bytes = fetch(env, a)?;
    if sha256_hex(&bytes) != a.digest {
        return Err(Unavailable::ArtifactDigestMismatch(a.role));
    }
    Ok(bytes)
}

fn check_profile(
    env: &Environment<'_>,
    req: &ResumeRequest<'_>,
    unavailable: &mut Vec<Unavailable>,
    external: &mut Vec<ExternalPrerequisite>,
) {
    let r = req.requirements;
    match req.profile {
        Profile::ContextOnly => external.push(ExternalPrerequisite::WorkspaceAvailability),
        Profile::WorkspacePresent => {
            let (Some(probe), Some(wanted)) = (env.workspace, &r.workspace) else {
                unavailable.push(Unavailable::WorkspaceMissing);
                return;
            };
            match probe.state() {
                WorkspaceState::Missing => unavailable.push(Unavailable::WorkspaceMissing),
                WorkspaceState::Present {
                    commit,
                    dirty_digest,
                } => {
                    if commit != wanted.commit || dirty_digest != wanted.dirty_digest {
                        unavailable.push(Unavailable::WorkspaceMismatch);
                    }
                }
            }
        }
        Profile::PortableArtifacts => {
            let mut verified: BTreeMap<Role, Vec<Vec<u8>>> = BTreeMap::new();
            for a in &r.artifacts {
                if !(env.can_read_artifact)(a) {
                    unavailable.push(Unavailable::RequiredEvidenceUnauthorized);
                    continue;
                }
                match verify_artifact(env, a) {
                    Ok(bytes) => verified.entry(a.role).or_default().push(bytes),
                    Err(e) => unavailable.push(e),
                }
            }
            for role in [Role::Source, Role::ResultEvidence] {
                if !r.artifacts.iter().any(|a| a.role == role) {
                    unavailable.push(Unavailable::MissingArtifact(role));
                }
            }
            // A dirty workspace is only preserved by a record of the dirty work.
            if let Some(ws) = &r.workspace {
                if let Some(dirty) = &ws.dirty_digest {
                    let preserved = r.artifacts.iter().any(|a| {
                        matches!(a.role, Role::Patch | Role::WorkspaceSnapshot)
                            && &a.digest == dirty
                    });
                    if !preserved {
                        unavailable.push(Unavailable::DirtyWorkStateNotPreserved);
                    }
                }
            }
            // Tool and test evidence belongs to the exact workspace snapshot and
            // to a producer that is authoritative for it.
            let snapshot_digest = r
                .workspace
                .as_ref()
                .and_then(|w| w.dirty_digest.clone())
                .or_else(|| {
                    r.artifacts
                        .iter()
                        .find(|a| a.role == Role::WorkspaceSnapshot)
                        .map(|a| a.digest.clone())
                });
            for bytes in verified.get(&Role::ResultEvidence).into_iter().flatten() {
                match serde_json::from_slice::<ResultEvidence>(bytes) {
                    Ok(ev) => {
                        if snapshot_digest
                            .as_ref()
                            .is_some_and(|d| *d != ev.workspace_digest)
                        {
                            unavailable.push(Unavailable::EvidenceBoundToOtherWorkspace);
                        }
                        if !req.authoritative_producers.contains(&ev.producer) {
                            unavailable.push(Unavailable::EvidenceFromUnauthoritativeProducer {
                                producer: ev.producer,
                            });
                        }
                    }
                    Err(_) => {
                        unavailable.push(Unavailable::ArtifactUnreadable(Role::ResultEvidence))
                    }
                }
            }
        }
    }
}

// --- resume ------------------------------------------------------------

/// Compose a continuation at boundary `req.boundary`.
pub fn resume(env: &Environment<'_>, req: &ResumeRequest<'_>) -> Continuation {
    let stream_name = env.stream.coverage().stream.to_string();
    let accepted = env.stream.coverage().accepted;
    let mut c = Continuation {
        boundary: req.boundary,
        checkpoint: None,
        tail: Vec::new(),
        policies: req.required_policies.to_vec(),
        artifacts: req.requirements.artifacts.clone(),
        accounting: Accounting {
            entries: BTreeMap::new(),
        },
        external: Vec::new(),
        unavailable: Vec::new(),
        redacted: false,
        source_gaps: env.stream.coverage().gaps.len(),
        stream: stream_name.clone(),
        coverage_frontier: 0,
    };
    if req.boundary == 0 || req.boundary > accepted {
        c.unavailable.push(Unavailable::BoundaryBeyondCapture {
            boundary: req.boundary,
            accepted,
        });
        return c;
    }
    let Some(cp) = load_checkpoint(env.store, &stream_name).ok().flatten() else {
        c.unavailable.push(Unavailable::NoCheckpoint);
        return c;
    };
    c.coverage_frontier = cp.prefix;
    if req.boundary < cp.prefix {
        c.unavailable.push(Unavailable::BoundaryBeforeCheckpoint {
            boundary: req.boundary,
            prefix: cp.prefix,
        });
        c.checkpoint = Some(cp);
        return c;
    }
    // The checkpoint must still hold: no correction inside it, same policy.
    if let Validity::Invalid(reasons) =
        validity(&cp, env.stream, req.policy_digest, req.selector_digest)
    {
        c.unavailable.push(Unavailable::CheckpointInvalid(reasons));
    }
    // Required policies must be in force and unchanged.
    for p in req.required_policies {
        match env.policies.state(&p.policy_id, &p.revision) {
            PolicyState::Revoked => c.unavailable.push(Unavailable::PolicyRevoked),
            PolicyState::Missing => c.unavailable.push(Unavailable::PolicyMissing),
            PolicyState::Current(d) if d != p.digest => {
                c.unavailable.push(Unavailable::PolicyChanged)
            }
            PolicyState::Current(_) => {}
        }
    }
    // Accounting: positions through P come from the checkpoint's manifest.
    for (from, to) in cp.coverage.incorporated.ranges() {
        for n in from..=to {
            c.accounting.entries.insert(n, Disposition::Incorporated);
        }
    }
    for e in &cp.coverage.excluded {
        c.accounting
            .entries
            .insert(e.capture_pos, Disposition::Excluded(e.reason.clone()));
    }
    // The tail: every accepted event in (P, R]. An unreadable payload is
    // excluded by name; one this caller may not read is withheld from the tail
    // and recorded internally, and makes the public receipt "redacted".
    let events = env.stream.read_events(cp.prefix + 1, req.boundary);
    if events.len() as u64 > req.limits.max_tail_events {
        c.unavailable.push(Unavailable::TailTooLarge {
            events: events.len() as u64,
            limit: req.limits.max_tail_events,
        });
    } else {
        for e in events {
            let pos = e.positions.capture_pos;
            match &e.payload {
                None => {
                    c.accounting
                        .entries
                        .insert(pos, Disposition::Excluded("payload unavailable".into()));
                }
                Some(_) if !(env.can_read_event)(&e) => {
                    c.accounting.entries.insert(
                        pos,
                        Disposition::Excluded("withheld from this caller".into()),
                    );
                    c.redacted = true;
                }
                Some(bytes) => {
                    c.accounting.entries.insert(pos, Disposition::TailDelivered);
                    c.tail.push(TailEvent {
                        capture_pos: pos,
                        payload: bytes.clone(),
                    });
                }
            }
        }
    }
    // Required artifacts the caller may not read make the continuation
    // unavailable, never shorter.
    check_profile(env, req, &mut c.unavailable, &mut c.external);
    if !c.accounting.is_exact(req.boundary)
        && !c
            .unavailable
            .iter()
            .any(|u| matches!(u, Unavailable::TailTooLarge { .. }))
    {
        // Every accepted position must be incorporated, delivered or excluded.
        c.unavailable.push(Unavailable::AccountingInexact);
    }
    c.checkpoint = Some(cp);
    c.unavailable.dedup();
    c
}

// --- portable acknowledgement -----------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableAck {
    pub revision: String,
    pub verified: Vec<(Role, String)>,
}

/// Acknowledge a portable checkpoint only once every required artifact has been
/// verified. The acknowledgement records which digests were verified; it is a
/// commit of the namespace, so it is durable before it is returned.
pub fn acknowledge_portable(
    env: &Environment<'_>,
    stream: &str,
    prefix: u64,
    requirements: &RecoveryRequirements,
    authoritative_producers: &BTreeSet<String>,
    principal: &str,
) -> Result<PortableAck, Vec<Unavailable>> {
    let caller = Caller {
        principal: principal.to_string(),
        audiences: BTreeSet::new(),
    };
    let probe = ResumeRequest {
        caller: &caller,
        boundary: prefix.max(1),
        profile: Profile::PortableArtifacts,
        requirements,
        policy_digest: "",
        selector_digest: "",
        required_policies: &[],
        limits: ResumeLimits {
            max_tail_events: u64::MAX,
        },
        authoritative_producers,
    };
    let mut unavailable = Vec::new();
    let mut external = Vec::new();
    check_profile(env, &probe, &mut unavailable, &mut external);
    if !unavailable.is_empty() {
        return Err(unavailable);
    }
    let verified: Vec<(Role, String)> = requirements
        .artifacts
        .iter()
        .map(|a| (a.role, a.digest.clone()))
        .collect();
    let body = serde_json::json!({
        "stream": stream,
        "prefix": prefix,
        "verified": verified.iter().map(|(r, d)| format!("{r:?}:{d}")).collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    let revision: String = sha256_hex(&bytes).chars().take(32).collect();
    let id = format!("portable-ack-{stream}");
    let path =
        crate::store::ObjectPath::revision("projections", &id, &revision).map_err(|_| vec![])?;
    let mut tx = env.store.begin().map_err(|_| vec![])?;
    if env.store.stage_object(&mut tx, path, &bytes).is_err() {
        env.store.abort(tx);
        return Err(vec![]);
    }
    env.store
        .commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: sha256_hex(&bytes),
                events: vec![serde_json::json!({"kind": "portable-checkpoint-acknowledged", "stream": stream, "prefix": prefix})],
                ..CommitRequest::default()
            },
        )
        .map_err(|_| vec![])?;
    Ok(PortableAck { revision, verified })
}

// --- profiles, advertised ---------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Facility {
    RunnerSnapshot,
    RunnerRestore,
    ImmutableStore,
    EffectReconciliation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileStatus {
    Available,
    Unavailable { missing: Vec<Facility> },
}

/// What each profile needs from the deployment, and whether it has it.
pub fn advertise(present: &BTreeSet<Facility>) -> BTreeMap<Profile, ProfileStatus> {
    let needs = |list: &[Facility]| -> ProfileStatus {
        let missing: Vec<Facility> = list
            .iter()
            .copied()
            .filter(|f| !present.contains(f))
            .collect();
        if missing.is_empty() {
            ProfileStatus::Available
        } else {
            ProfileStatus::Unavailable { missing }
        }
    };
    BTreeMap::from([
        (Profile::ContextOnly, ProfileStatus::Available),
        (
            Profile::WorkspacePresent,
            needs(&[Facility::RunnerSnapshot]),
        ),
        (
            Profile::PortableArtifacts,
            needs(&[
                Facility::RunnerSnapshot,
                Facility::RunnerRestore,
                Facility::ImmutableStore,
            ]),
        ),
    ])
}

// --- effects and destructive compaction -------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectDecision {
    /// The owning system says it did not happen: it may be done again.
    Repeat,
    /// It happened: it is not repeated.
    Skip,
    /// Nobody can say: nothing is repeated until the owner reconciles it.
    Blocked,
}

/// Decide, for each effect the checkpoint left unresolved, what a resumed session
/// may do. Only the owning system's answer lets one be repeated.
pub fn plan_pending_effects(
    checkpoint: &Checkpoint,
    reconciler: &dyn EffectReconciler,
) -> Vec<(String, EffectDecision)> {
    checkpoint
        .coverage
        .unresolved_effects
        .iter()
        .map(|id| {
            let decision = match reconciler.reconcile(id) {
                EffectOutcome::NotApplied => EffectDecision::Repeat,
                EffectOutcome::Applied => EffectDecision::Skip,
                EffectOutcome::Unknown => EffectDecision::Blocked,
            };
            (id.clone(), decision)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MustPreserve {
    CaptureNotDurable { durable_through: u64, needed: u64 },
    NoAcceptableCheckpoint,
}

/// A client may compact destructively only after durable capture through the
/// prefix and an acceptable checkpoint covering it; otherwise it preserves its
/// original input.
pub fn destructive_compaction_allowed(
    store: &NamespaceStore,
    stream: &str,
    prefix: u64,
    durable_capture_through: u64,
) -> Result<(), MustPreserve> {
    if durable_capture_through < prefix {
        return Err(MustPreserve::CaptureNotDurable {
            durable_through: durable_capture_through,
            needed: prefix,
        });
    }
    match load_checkpoint(store, stream).ok().flatten() {
        Some(cp) if cp.prefix >= prefix => Ok(()),
        _ => Err(MustPreserve::NoAcceptableCheckpoint),
    }
}
