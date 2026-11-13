//! Truthful freshness (`ctx-snapshot-freshness`,
//! `docs/contextctl/architecture.md` §5).
//!
//! A read is answered from one pinned snapshot of the namespace store and says
//! `current_at=R`, a position in that namespace's journal, never an
//! unqualified claim about the world. A read admitted after commit `S` was
//! acknowledged must use `R >= S` or be refused. Reads that span namespaces
//! return a [`VersionVector`], not a single position: there is no global
//! serialisation point to claim.
//!
//! A projection section carries a [`DependencyCertificate`]: every exact
//! revision it was built from, every live head it depends on, each selector's
//! membership digest, the policy, template, schema and applicability heads, the
//! external observation leases, the capture frontier, and the certificates of
//! the ancestors it was built from. [`validate`] answers whether it still holds
//! at a snapshot directly from the authoritative state. It never waits for an
//! invalidation dispatcher: a source edit, retraction, purge, membership or
//! policy change is in the same journal as its publication, so a paused
//! dispatcher cannot make a superseded projection look current.
//!
//! The answer is one of four values, kept apart from coverage and from
//! operation state:
//!
//! - [`Freshness::Current`]: every part of the certificate holds at `R`.
//! - [`Freshness::Stale`]: something it depends on is known to have changed.
//! - [`Freshness::Unknown`]: it cannot be told, because evidence expired (an
//!   external observation lease), however unchanged the last digest looks.
//! - [`Freshness::Unavailable`]: it cannot be evaluated here (a selector too
//!   large to evaluate under its bound, evidence not retained, a certificate
//!   that proves nothing).
//!
//! An asynchronous candidate is revalidated at delivery against a fresh `R`
//! ([`deliver`]); its execution input snapshot stays a separate value. A stale
//! candidate may remain as a historical artifact. It satisfies a current read
//! only after regeneration, and a running refresh never upgrades it.

use crate::sha256_hex;
use crate::store::{ContextStore, ObjectPath, StoreSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Deepest chain of ancestor certificates validated before the answer is
/// `Unavailable`: a certificate nesting deeper than this is not evaluated.
pub const MAX_ANCESTOR_DEPTH: usize = 16;

// --- snapshots ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshnessError {
    /// A read admitted after commit `acknowledged` was acknowledged cannot be
    /// answered from an older position.
    BehindAcknowledged { acknowledged: u64, current_at: u64 },
    /// The store could not read its snapshot. The read is refused, never
    /// answered from an empty snapshot.
    Store(String),
}

impl std::fmt::Display for FreshnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FreshnessError::BehindAcknowledged {
                acknowledged,
                current_at,
            } => write!(
                f,
                "this store is at commit {current_at}, behind the acknowledged commit {acknowledged}; \
                 a read after that acknowledgement cannot be served from an older position"
            ),
            FreshnessError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for FreshnessError {}

/// What a read states about its position: never more than `current_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRef {
    pub namespace: String,
    pub current_at: u64,
}

/// A pinned authoritative snapshot: one consistent position of one namespace.
#[derive(Debug, Clone)]
pub struct ReadSnapshot {
    store: StoreSnapshot,
}

/// Pin a snapshot for a read. `acknowledged` is the greatest commit position
/// the caller was told was durable (its `S`); the snapshot is taken at
/// `R >= S`, or the read is refused.
pub fn pin<S: ContextStore + ?Sized>(
    store: &S,
    acknowledged: Option<u64>,
) -> Result<ReadSnapshot, FreshnessError> {
    let snapshot = store
        .snapshot()
        .map_err(|e| FreshnessError::Store(e.to_string()))?;
    if let Some(s) = acknowledged {
        if snapshot.current_at < s {
            return Err(FreshnessError::BehindAcknowledged {
                acknowledged: s,
                current_at: snapshot.current_at,
            });
        }
    }
    Ok(ReadSnapshot { store: snapshot })
}

impl ReadSnapshot {
    pub fn statement(&self) -> SnapshotRef {
        SnapshotRef {
            namespace: self.store.namespace.clone(),
            current_at: self.store.current_at,
        }
    }

    pub fn current_at(&self) -> u64 {
        self.store.current_at
    }

    pub fn head(&self, key: &str) -> Option<&str> {
        self.store.head(key)
    }

    pub fn store(&self) -> &StoreSnapshot {
        &self.store
    }
}

/// How two version vectors relate. `Concurrent` is a real answer: neither
/// namespace's history is ordered against the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorOrder {
    Equal,
    Before,
    After,
    Concurrent,
}

/// The position of each namespace a response was read at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionVector(BTreeMap<String, u64>);

impl VersionVector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a namespace's position; a vector only moves forward.
    pub fn observe(&mut self, namespace: &str, current_at: u64) {
        let e = self.0.entry(namespace.to_string()).or_insert(0);
        *e = (*e).max(current_at);
    }

    pub fn get(&self, namespace: &str) -> Option<u64> {
        self.0.get(namespace).copied()
    }

    pub fn entries(&self) -> &BTreeMap<String, u64> {
        &self.0
    }

    /// Whether every position in `other` is at or behind this vector's.
    pub fn covers(&self, other: &VersionVector) -> bool {
        other
            .0
            .iter()
            .all(|(ns, at)| self.0.get(ns).is_some_and(|mine| mine >= at))
    }

    pub fn compare(&self, other: &VersionVector) -> VectorOrder {
        match (self.covers(other), other.covers(self)) {
            (true, true) => VectorOrder::Equal,
            (true, false) => VectorOrder::After,
            (false, true) => VectorOrder::Before,
            (false, false) => VectorOrder::Concurrent,
        }
    }
}

/// One namespace's part of a cross-namespace response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceFreshness {
    pub namespace: String,
    pub current_at: u64,
    pub freshness: Freshness,
}

/// A response assembled from several namespaces: a version vector and each
/// namespace's own freshness. It claims no position across them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossNamespaceResponse {
    pub vector: VersionVector,
    pub per_namespace: Vec<NamespaceFreshness>,
}

pub fn cross_namespace(parts: Vec<(SnapshotRef, Freshness)>) -> CrossNamespaceResponse {
    let mut vector = VersionVector::new();
    let mut per_namespace = Vec::with_capacity(parts.len());
    for (at, freshness) in parts {
        vector.observe(&at.namespace, at.current_at);
        per_namespace.push(NamespaceFreshness {
            namespace: at.namespace,
            current_at: at.current_at,
            freshness,
        });
    }
    CrossNamespaceResponse {
        vector,
        per_namespace,
    }
}

// --- certificates ------------------------------------------------------

/// An exact revision a section was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactRevision {
    pub kind: String,
    pub id: String,
    pub revision: String,
    pub digest: String,
}

/// A head the section depends on staying where it was; `None` means "absent".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadDependency {
    pub key: String,
    pub revision: Option<String>,
}

/// A selector's exact source-set membership: the heads whose id starts with
/// `scope_prefix` under `kind`, hashed. Evaluated directly, under a bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectorDependency {
    pub selector_id: String,
    pub selector_revision: String,
    pub kind: String,
    pub scope_prefix: String,
    pub membership_digest: String,
    pub max_members: u32,
}

/// An external source observed at `observed_at_commit`, trusted until
/// `valid_until` (unix seconds). Past it the source is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationLease {
    pub source: String,
    pub last_digest: String,
    pub observed_at_commit: u64,
    pub valid_until: u64,
}

/// The frozen prefix of a capture stream a checkpoint covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureFrontier {
    pub stream: String,
    pub captured_through: u64,
}

/// What produced the section and from which permitted inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformerEvidence {
    pub definition_digest: String,
    pub permitted_inputs_digest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyCertificate {
    pub subject: String,
    pub exact: Vec<ExactRevision>,
    pub live_heads: Vec<HeadDependency>,
    pub selectors: Vec<SelectorDependency>,
    pub policies: Vec<HeadDependency>,
    pub templates: Vec<HeadDependency>,
    pub schemas: Vec<HeadDependency>,
    pub applicability: Vec<HeadDependency>,
    pub observations: Vec<ObservationLease>,
    pub capture: Option<CaptureFrontier>,
    pub transformer: Option<TransformerEvidence>,
    /// The certificates of the sections this one was built from, so an invalid
    /// ancestor is found even when it has not been regenerated.
    pub ancestors: Vec<DependencyCertificate>,
}

impl DependencyCertificate {
    pub fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty()
            && self.live_heads.is_empty()
            && self.selectors.is_empty()
            && self.policies.is_empty()
            && self.templates.is_empty()
            && self.schemas.is_empty()
            && self.applicability.is_empty()
            && self.observations.is_empty()
            && self.capture.is_none()
            && self.ancestors.is_empty()
    }
}

/// The membership digest of a selector at a snapshot, or `None` when it has
/// more members than `max_members` and so cannot be evaluated under its bound.
pub fn membership_digest(
    snapshot: &StoreSnapshot,
    kind: &str,
    scope_prefix: &str,
    max_members: u32,
) -> Option<String> {
    let head_prefix = format!("{kind}/{scope_prefix}");
    let mut lines = Vec::new();
    for (key, revision) in snapshot.heads() {
        if key.starts_with(&head_prefix) && key.starts_with(&format!("{kind}/")) {
            if lines.len() as u32 >= max_members {
                return None;
            }
            lines.push(format!("{key}@{revision}"));
        }
    }
    Some(sha256_hex(lines.join("\n").as_bytes()))
}

// --- verdicts ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    HeadMoved {
        subject: String,
        key: String,
        expected: Option<String>,
        actual: Option<String>,
    },
    MembershipChanged {
        subject: String,
        selector: String,
    },
    RevisionPurged {
        subject: String,
        path: String,
    },
    RevisionAltered {
        subject: String,
        path: String,
    },
    RevisionNotRetained {
        subject: String,
        path: String,
    },
    SelectorTooLarge {
        subject: String,
        selector: String,
        bound: u32,
    },
    ObservationExpired {
        subject: String,
        source: String,
        valid_until: u64,
    },
    NoEvidence {
        subject: String,
    },
    TooDeep {
        subject: String,
    },
    InvalidReference {
        subject: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    Current,
    Stale(Vec<Reason>),
    Unknown(Vec<Reason>),
    Unavailable(Vec<Reason>),
}

impl Freshness {
    pub fn is_current(&self) -> bool {
        matches!(self, Freshness::Current)
    }

    pub fn name(&self) -> &'static str {
        match self {
            Freshness::Current => "current",
            Freshness::Stale(_) => "stale",
            Freshness::Unknown(_) => "unknown",
            Freshness::Unavailable(_) => "unavailable",
        }
    }

    pub fn reasons(&self) -> &[Reason] {
        match self {
            Freshness::Current => &[],
            Freshness::Stale(r) | Freshness::Unknown(r) | Freshness::Unavailable(r) => r,
        }
    }

    /// Severity: a known change outranks an inability to evaluate, which
    /// outranks an expired lease.
    fn rank(&self) -> u8 {
        match self {
            Freshness::Current => 0,
            Freshness::Unknown(_) => 1,
            Freshness::Unavailable(_) => 2,
            Freshness::Stale(_) => 3,
        }
    }
}

#[derive(Default)]
struct Findings {
    stale: Vec<Reason>,
    unknown: Vec<Reason>,
    unavailable: Vec<Reason>,
}

impl Findings {
    fn verdict(self) -> Freshness {
        if !self.stale.is_empty() {
            Freshness::Stale(self.stale)
        } else if !self.unavailable.is_empty() {
            Freshness::Unavailable(self.unavailable)
        } else if !self.unknown.is_empty() {
            Freshness::Unknown(self.unknown)
        } else {
            Freshness::Current
        }
    }
}

fn check_heads(
    snapshot: &StoreSnapshot,
    subject: &str,
    deps: &[HeadDependency],
    out: &mut Findings,
) {
    for d in deps {
        let actual = snapshot.head(&d.key).map(str::to_string);
        if actual != d.revision {
            out.stale.push(Reason::HeadMoved {
                subject: subject.to_string(),
                key: d.key.clone(),
                expected: d.revision.clone(),
                actual,
            });
        }
    }
}

fn check(
    snapshot: &StoreSnapshot,
    cert: &DependencyCertificate,
    now: u64,
    depth: usize,
    out: &mut Findings,
) {
    let subject = cert.subject.as_str();
    if depth > MAX_ANCESTOR_DEPTH {
        out.unavailable.push(Reason::TooDeep {
            subject: subject.to_string(),
        });
        return;
    }
    if cert.is_empty() {
        // A certificate that depends on nothing proves nothing.
        out.unavailable.push(Reason::NoEvidence {
            subject: subject.to_string(),
        });
        return;
    }
    for e in &cert.exact {
        let Ok(path) = ObjectPath::revision(&e.kind, &e.id, &e.revision) else {
            out.unavailable.push(Reason::InvalidReference {
                subject: subject.to_string(),
            });
            continue;
        };
        let relative = path.relative();
        if snapshot.is_purged(&relative) {
            out.stale.push(Reason::RevisionPurged {
                subject: subject.to_string(),
                path: relative,
            });
            continue;
        }
        match snapshot.retained_digest(&relative) {
            None => out.unavailable.push(Reason::RevisionNotRetained {
                subject: subject.to_string(),
                path: relative,
            }),
            Some(d) if d != e.digest => out.stale.push(Reason::RevisionAltered {
                subject: subject.to_string(),
                path: relative,
            }),
            Some(_) => {}
        }
    }
    check_heads(snapshot, subject, &cert.live_heads, out);
    check_heads(snapshot, subject, &cert.policies, out);
    check_heads(snapshot, subject, &cert.templates, out);
    check_heads(snapshot, subject, &cert.schemas, out);
    check_heads(snapshot, subject, &cert.applicability, out);
    for s in &cert.selectors {
        match membership_digest(snapshot, &s.kind, &s.scope_prefix, s.max_members) {
            None => out.unavailable.push(Reason::SelectorTooLarge {
                subject: subject.to_string(),
                selector: s.selector_id.clone(),
                bound: s.max_members,
            }),
            Some(d) if d != s.membership_digest => out.stale.push(Reason::MembershipChanged {
                subject: subject.to_string(),
                selector: s.selector_id.clone(),
            }),
            Some(_) => {}
        }
    }
    for o in &cert.observations {
        // An unchanged last digest says nothing once the lease has lapsed.
        if now > o.valid_until {
            out.unknown.push(Reason::ObservationExpired {
                subject: subject.to_string(),
                source: o.source.clone(),
                valid_until: o.valid_until,
            });
        }
    }
    for ancestor in &cert.ancestors {
        check(snapshot, ancestor, now, depth + 1, out);
    }
}

/// Whether `cert` holds at `snapshot`, decided from the snapshot alone. `now`
/// is unix seconds, used only for observation leases.
pub fn validate(snapshot: &ReadSnapshot, cert: &DependencyCertificate, now: u64) -> Freshness {
    let mut out = Findings::default();
    check(snapshot.store(), cert, now, 0, &mut out);
    out.verdict()
}

/// Validity results reusable only at the snapshot they were proven at. A later
/// position needs a fresh validation, or proof that every intervening relevant
/// change was checked; without that proof there is no reuse.
#[derive(Debug, Default)]
pub struct ValidityCache {
    proven: BTreeMap<(String, u64), Freshness>,
}

impl ValidityCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn validate(
        &mut self,
        snapshot: &ReadSnapshot,
        cert: &DependencyCertificate,
        now: u64,
    ) -> (Freshness, bool) {
        let key = (cert.digest(), snapshot.current_at());
        if let Some(hit) = self.proven.get(&key) {
            // Observation leases lapse with the clock, so a cached verdict that
            // depended on one is not reused as current.
            if cert.observations.is_empty() || !hit.is_current() {
                return (hit.clone(), true);
            }
        }
        let verdict = validate(snapshot, cert, now);
        self.proven.insert(key, verdict.clone());
        (verdict, false)
    }
}

// --- asynchronous delivery --------------------------------------------

/// Whether a refresh is running or has failed. Separate from freshness: a
/// running refresh does not upgrade stale content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationStatus {
    Idle,
    RefreshRunning,
    RefreshFailed,
}

/// How much of a capture stream a checkpoint covers. Coverage is not
/// freshness: a checkpoint can be current for a frozen prefix while newer events
/// remain uncompressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub stream: String,
    pub frozen_prefix: u64,
    pub newer_events: u64,
}

#[derive(Debug, Clone)]
pub struct SectionCandidate {
    pub id: String,
    pub required: bool,
    pub certificate: DependencyCertificate,
}

/// An asynchronously generated document and the snapshot it was generated from.
#[derive(Debug, Clone)]
pub struct DocumentCandidate {
    pub input_snapshot: SnapshotRef,
    pub sections: Vec<SectionCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionReport {
    pub id: String,
    pub required: bool,
    pub freshness: Freshness,
}

/// What a delivery may be used for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// Every required section holds at the delivery snapshot. Stale optional
    /// sections, if any, are labeled in the report.
    Current,
    /// A required section does not hold. The candidate is a historical artifact
    /// of its input snapshot; it satisfies a current read only after
    /// regeneration, which must finish by `regenerate_before` if one is set.
    Historical { regenerate_before: Option<u64> },
    /// Regeneration cannot finish inside the deadline.
    RegenerationOverBudget,
}

#[derive(Debug, Clone)]
pub struct DeliveryReport {
    /// The position the candidate was revalidated at.
    pub delivery_snapshot: SnapshotRef,
    /// The position it was generated from. Never conflated with the above.
    pub input_snapshot: SnapshotRef,
    pub freshness: Freshness,
    pub sections: Vec<SectionReport>,
    /// Optional sections that are not current, labeled rather than hidden.
    pub labeled_optional: Vec<String>,
    pub coverage: Option<Coverage>,
    pub operation: OperationStatus,
    pub disposition: Disposition,
}

pub struct DeliverOptions {
    pub acknowledged: Option<u64>,
    pub now: u64,
    pub operation: OperationStatus,
    /// The accepted count of each capture stream now, for coverage.
    pub capture_frontiers: BTreeMap<String, u64>,
    /// Unix seconds by which a regeneration must finish, and its estimated
    /// duration in seconds.
    pub regeneration_deadline: Option<u64>,
    pub regeneration_estimate_secs: u64,
}

impl Default for DeliverOptions {
    fn default() -> Self {
        DeliverOptions {
            acknowledged: None,
            now: 0,
            operation: OperationStatus::Idle,
            capture_frontiers: BTreeMap::new(),
            regeneration_deadline: None,
            regeneration_estimate_secs: 0,
        }
    }
}

/// Revalidate an asynchronous candidate at final delivery: a fresh snapshot at
/// `R >= S`, every section's certificate checked against it, and a report that
/// keeps freshness, coverage and operation status apart.
pub fn deliver<S: ContextStore + ?Sized>(
    store: &S,
    candidate: &DocumentCandidate,
    options: &DeliverOptions,
) -> Result<DeliveryReport, FreshnessError> {
    let snapshot = pin(store, options.acknowledged)?;
    let sections: Vec<SectionReport> = candidate
        .sections
        .iter()
        .map(|s| SectionReport {
            id: s.id.clone(),
            required: s.required,
            freshness: validate(&snapshot, &s.certificate, options.now),
        })
        .collect();
    // The whole is only as fresh as its worst required section.
    let mut whole = Freshness::Current;
    for r in sections.iter().filter(|r| r.required) {
        if r.freshness.rank() > whole.rank() {
            whole = r.freshness.clone();
        }
    }
    let labeled_optional = sections
        .iter()
        .filter(|r| !r.required && !r.freshness.is_current())
        .map(|r| r.id.clone())
        .collect();
    let coverage = candidate.sections.iter().find_map(|s| {
        s.certificate.capture.as_ref().map(|c| {
            let now_count = options
                .capture_frontiers
                .get(&c.stream)
                .copied()
                .unwrap_or(c.captured_through);
            Coverage {
                stream: c.stream.clone(),
                frozen_prefix: c.captured_through,
                newer_events: now_count.saturating_sub(c.captured_through),
            }
        })
    });
    let disposition = if whole.is_current() {
        Disposition::Current
    } else {
        match options.regeneration_deadline {
            Some(deadline) if options.now + options.regeneration_estimate_secs > deadline => {
                Disposition::RegenerationOverBudget
            }
            deadline => Disposition::Historical {
                regenerate_before: deadline,
            },
        }
    };
    Ok(DeliveryReport {
        delivery_snapshot: snapshot.statement(),
        input_snapshot: candidate.input_snapshot.clone(),
        freshness: whole,
        sections,
        labeled_optional,
        coverage,
        operation: options.operation,
        disposition,
    })
}

// --- reads under current access ---------------------------------------

/// The current authority's answer to "may this caller read this object now".
pub trait AccessCheck {
    fn allows(&self, path: &ObjectPath) -> bool;
}

impl<F: Fn(&ObjectPath) -> bool> AccessCheck for F {
    fn allows(&self, path: &ObjectPath) -> bool {
        self(path)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Current policy does not let this caller read it, whatever it once did.
    Denied,
    Purged,
    NotRetained,
    Store(String),
}

/// A historical read: the content of a retained revision, with *current*
/// access and retention applied. Having been readable before, or a delivery
/// receipt, authorizes nothing. It runs on any [`ContextStore`]; a failed
/// read is [`ReadError::Store`], never an absent or purged object.
pub fn historical_read(
    store: &dyn ContextStore,
    path: &ObjectPath,
    access: &dyn AccessCheck,
) -> Result<Vec<u8>, ReadError> {
    let snapshot = store
        .snapshot()
        .map_err(|e| ReadError::Store(e.to_string()))?;
    if snapshot.is_purged(&path.relative()) {
        return Err(ReadError::Purged);
    }
    if !access.allows(path) {
        return Err(ReadError::Denied);
    }
    match store.read_object(path) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(ReadError::NotRetained),
        Err(e) => Err(ReadError::Store(e.to_string())),
    }
}

/// The result of streaming bytes under revocation checks.
#[derive(Debug, PartialEq, Eq)]
pub struct StreamOutcome {
    pub delivered: Vec<u8>,
    /// The chunk index at which admission was refused. Bytes already delivered
    /// are not recalled.
    pub revoked_at_chunk: Option<usize>,
}

/// Stream `bytes` in chunks of at most `chunk_bytes`, asking `admit(index)` for
/// each chunk first. Revocation therefore takes effect within one chunk.
pub fn stream_chunks(
    bytes: &[u8],
    chunk_bytes: usize,
    admit: &dyn Fn(usize) -> bool,
) -> StreamOutcome {
    let mut delivered = Vec::new();
    for (i, chunk) in bytes.chunks(chunk_bytes.max(1)).enumerate() {
        if !admit(i) {
            return StreamOutcome {
                delivered,
                revoked_at_chunk: Some(i),
            };
        }
        delivered.extend_from_slice(chunk);
    }
    StreamOutcome {
        delivered,
        revoked_at_chunk: None,
    }
}

/// Convenience for callers building certificates: the set of head keys a
/// certificate depends on, for deciding whether a change is relevant to it.
pub fn depends_on(cert: &DependencyCertificate) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for h in cert
        .live_heads
        .iter()
        .chain(&cert.policies)
        .chain(&cert.templates)
        .chain(&cert.schemas)
        .chain(&cert.applicability)
    {
        keys.insert(h.key.clone());
    }
    for e in &cert.exact {
        keys.insert(format!("{}/{}", e.kind, e.id));
    }
    for s in &cert.selectors {
        keys.insert(format!("{}/{}*", s.kind, s.scope_prefix));
    }
    for a in &cert.ancestors {
        keys.extend(depends_on(a));
    }
    keys
}
