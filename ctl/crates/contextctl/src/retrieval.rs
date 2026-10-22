//! Bounded retrieval at a pinned snapshot (`ctx-channel-deliveries`,
//! `docs/contextctl/architecture.md` §§5, 6).
//!
//! A read selects revisions of records from one pinned snapshot, so every
//! result says `current_at=R` and nothing newer leaks in. The order is fixed:
//!
//! 1. **Applicability** is resolved against the read's context *before* any
//!    optional selection. A revision whose applicability cannot be decided from
//!    the context is not guessed at: for mandatory content it is an error, for
//!    optional content an omission with that reason.
//! 2. **Mandatory content is reserved first** against the budget. If it alone
//!    does not fit, the read fails with `Overflow`; optional content never
//!    displaces it.
//! 3. **Optional selection** (exact id, relationship, metadata, text) fills the
//!    remaining budget in a deterministic order, each item carrying why it was
//!    chosen and the revisions it cites. What did not fit, was not applicable or
//!    lay beyond the scan bound is listed as an omission.
//!
//! What a caller may not see is excluded without trace: it is not an omission,
//! and it contributes to no count. Search coverage, capture coverage and
//! confidence are separate fields: a result is [`Completeness::Exhaustive`] only
//! when the scan reached every candidate and no cited evidence is missing, and
//! the baseline selectors report no semantic confidence at all.
//!
//! The baseline is the deterministic assembler's: exact id, relationship,
//! metadata and text, over the namespace store. A provider capability is
//! unavailable until it passes conformance ([`Capabilities`]); asking for an
//! unavailable one is an error, never a quietly weaker read.

use crate::freshness::{ReadSnapshot, SnapshotRef};
use crate::schema::{Applicability, Disclosure, Identifier, RevisionEnvelope};
use crate::sha256_hex;
use crate::store::{CommitRequest, NamespaceStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// What was stored for a revision of a record: the envelope the schema defines,
/// the record's kind, its inline text payload, its relationships and free
/// metadata. Stored as `records/<id>/revisions/<revision>.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionDoc {
    pub envelope: RevisionEnvelope,
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub relationships: Vec<Relationship>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relationship {
    pub kind: String,
    /// The target record id.
    pub target: String,
}

/// Publish `doc` as the next revision of its record. The content digest must be
/// the digest of the text, so what is read back is what was declared.
pub fn publish_revision(
    store: &NamespaceStore,
    doc: &RevisionDoc,
    expected_head: Option<Option<&str>>,
    principal: &str,
) -> Result<u64, StoreError> {
    if doc.envelope.content_digest.as_str() != sha256_hex(doc.text.as_bytes()) {
        return Err(StoreError::InvalidPath(
            "the revision's content digest is not the digest of its text".into(),
        ));
    }
    let path = ObjectPath::revision(
        "records",
        doc.envelope.record_id.as_str(),
        doc.envelope.revision_id.as_str(),
    )?;
    let key = path.head_key();
    let bytes = serde_json::to_vec(doc).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &bytes) {
        store.abort(tx);
        return Err(e);
    }
    let mut expected = BTreeMap::new();
    if let Some(e) = expected_head {
        expected.insert(key, e.map(String::from));
    }
    Ok(store
        .commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: sha256_hex(&bytes),
                expected_heads: expected,
                events: vec![serde_json::json!({
                    "kind": "revision-published",
                    "record": doc.envelope.record_id.as_str(),
                    "revision": doc.envelope.revision_id.as_str(),
                })],
                ..CommitRequest::default()
            },
        )?
        .commit_seq)
}

// --- who is asking and under what circumstances -------------------------

/// A resolved principal's reading scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub principal: String,
    pub audiences: BTreeSet<String>,
}

impl Caller {
    /// Whether `disclosure` admits this caller. No audiences listed means the
    /// record is not audience-restricted.
    pub fn may_see(&self, disclosure: &Disclosure) -> bool {
        disclosure.audiences.is_empty()
            || disclosure
                .audiences
                .iter()
                .any(|a| self.audiences.contains(a))
    }
}

/// The facts a read states about where its output will be used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadContext {
    pub repository: Option<String>,
    pub commit: Option<String>,
    pub product_tier: Option<String>,
    pub environment: Option<String>,
    pub dependency_versions: BTreeMap<String, String>,
    /// Unix seconds the read is evaluated at.
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applies {
    Yes,
    No,
    /// The revision constrains something the context does not state.
    Unresolved,
}

pub fn applies(app: &Applicability, ctx: &ReadContext) -> Applies {
    let mut unresolved = false;
    let mut check = |wanted: &Option<String>, have: &Option<String>| -> bool {
        match (wanted, have) {
            (None, _) => true,
            (Some(_), None) => {
                unresolved = true;
                true
            }
            (Some(w), Some(h)) => w == h,
        }
    };
    let mut ok = check(&app.repository, &ctx.repository)
        && check(&app.commit, &ctx.commit)
        && check(&app.product_tier, &ctx.product_tier)
        && check(&app.environment, &ctx.environment);
    for (dep, wanted) in &app.dependency_versions {
        match ctx.dependency_versions.get(dep) {
            None => unresolved = true,
            Some(have) if have != wanted => ok = false,
            Some(_) => {}
        }
    }
    if app.effective_from.is_some_and(|f| ctx.at < f)
        || app.effective_until.is_some_and(|u| ctx.at > u)
    {
        ok = false;
    }
    if !ok {
        Applies::No
    } else if unresolved {
        Applies::Unresolved
    } else {
        Applies::Yes
    }
}

// --- requests and results ----------------------------------------------

/// How an optional candidate is found. Provider selectors exist only to be
/// refused until a provider has passed conformance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Selector {
    ExactId {
        ids: Vec<String>,
    },
    Relationship {
        from: String,
        kind: Option<String>,
        depth: u32,
    },
    Metadata {
        key: String,
        value: String,
    },
    Text {
        query: String,
    },
    Provider {
        name: String,
    },
}

impl Selector {
    fn capability(&self) -> String {
        match self {
            Selector::ExactId { .. } => "exact_id".into(),
            Selector::Relationship { .. } => "relationship".into(),
            Selector::Metadata { .. } => "metadata".into(),
            Selector::Text { .. } => "text".into(),
            Selector::Provider { name } => format!("provider:{name}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadLimits {
    /// Revisions examined at most per read. Beyond it the result says it is
    /// not exhaustive.
    pub max_scan: usize,
    pub max_results: usize,
    /// Deepest relationship walk and most records it may visit.
    pub max_depth: u32,
    pub max_visited: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        ReadLimits {
            max_scan: 1_000,
            max_results: 50,
            max_depth: 3,
            max_visited: 200,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetrievalRequest {
    pub caller: Caller,
    pub context: ReadContext,
    /// Record ids whose current revision must be in the result.
    pub mandatory: Vec<String>,
    pub selectors: Vec<Selector>,
    /// Bytes of text the result may hold. A byte count is an estimate and is
    /// labeled as one.
    pub budget_bytes: usize,
    pub limits: ReadLimits,
}

/// Why an item is in the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Mandatory,
    ExactId,
    Relationship { from: String, depth: u32 },
    Metadata { key: String },
    Text { matched_terms: usize },
}

/// Where an item's content came from: a revision it cites, and whether the
/// reader can see that revision's evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMapping {
    pub cited_revision: String,
    pub evidence_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievedItem {
    pub record_id: String,
    pub revision_id: String,
    pub content_digest: String,
    pub text: String,
    pub reason: Reason,
    pub sources: Vec<SourceMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmitReason {
    BudgetExhausted,
    ApplicabilityUnresolved,
    ScanBound,
    ResultLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Omission {
    pub record_id: String,
    pub reason: OmitReason,
}

/// How much of the candidate set the search examined. Nothing here says
/// anything about capture or about whether a match is meaningful.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCoverage {
    pub examined: usize,
    pub bound: usize,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialReason {
    SearchBounded,
    EvidenceUnavailable,
    OptionalOmitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Completeness {
    Exhaustive,
    Partial { reasons: Vec<PartialReason> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievalResult {
    pub snapshot: SnapshotRef,
    pub mandatory: Vec<RetrievedItem>,
    pub optional: Vec<RetrievedItem>,
    pub omissions: Vec<Omission>,
    pub search: SearchCoverage,
    /// The baseline selectors have no notion of semantic confidence.
    /// Per-mille, when a provider reports one. The baseline never does.
    pub semantic_confidence: Option<u32>,
    pub completeness: Completeness,
    /// Bytes used out of the budget, labeled as an estimate of tokens.
    pub budget_bytes: usize,
    pub used_bytes: usize,
    pub budget_is_estimate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetrievalError {
    /// A mandatory record is absent, or not visible to this caller (the same
    /// answer for both).
    MissingMandatory,
    /// Mandatory content alone does not fit the budget.
    Overflow {
        needed: usize,
        budget: usize,
    },
    /// A mandatory revision's applicability cannot be decided from the context.
    ApplicabilityUnresolved,
    /// A mandatory revision does not apply to the context.
    NotApplicable,
    /// The requested selector's capability is not available.
    UnsupportedCapability(String),
    Store(String),
}

impl std::fmt::Display for RetrievalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RetrievalError::MissingMandatory => {
                write!(f, "mandatory content is not available to this caller")
            }
            RetrievalError::Overflow { needed, budget } => {
                write!(
                    f,
                    "mandatory content needs {needed} bytes against a budget of {budget}"
                )
            }
            RetrievalError::ApplicabilityUnresolved => {
                write!(
                    f,
                    "applicability of mandatory content cannot be resolved from the read's context"
                )
            }
            RetrievalError::NotApplicable => {
                write!(f, "mandatory content does not apply to the read's context")
            }
            RetrievalError::UnsupportedCapability(c) => {
                write!(f, "capability {c} is not available")
            }
            RetrievalError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for RetrievalError {}

// --- capabilities ------------------------------------------------------

/// The four checks a provider must pass before it may serve a read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Conformance {
    pub scope: bool,
    pub revision: bool,
    pub coverage: bool,
    pub purge: bool,
}

impl Conformance {
    fn failing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (ok, name) in [
            (self.scope, "scope"),
            (self.revision, "revision"),
            (self.coverage, "coverage"),
            (self.purge, "purge"),
        ] {
            if !ok {
                out.push(name);
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStatus {
    Available,
    Unavailable { failing: Vec<&'static str> },
}

/// What this deployment can do. The baseline is always there; a provider is
/// there only if it passed every conformance check.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    providers: BTreeMap<String, ProviderStatus>,
}

pub const BASELINE: &[&str] = &["exact_id", "relationship", "metadata", "text"];

impl Capabilities {
    pub fn register_provider(&mut self, name: &str, conformance: Conformance) {
        let failing = conformance.failing();
        self.providers.insert(
            name.to_string(),
            if failing.is_empty() {
                ProviderStatus::Available
            } else {
                ProviderStatus::Unavailable { failing }
            },
        );
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderStatus> {
        self.providers.get(name)
    }

    pub fn supports(&self, selector: &Selector) -> bool {
        match selector {
            Selector::Provider { name } => {
                matches!(self.providers.get(name), Some(ProviderStatus::Available))
            }
            other => BASELINE.contains(&other.capability().as_str()),
        }
    }
}

// --- the read ----------------------------------------------------------

struct Candidate {
    record_id: String,
    doc: RevisionDoc,
}

fn load_head(
    store: &NamespaceStore,
    snapshot: &ReadSnapshot,
    record_id: &str,
) -> Option<RevisionDoc> {
    let revision = snapshot.head(&format!("records/{record_id}"))?;
    let path = ObjectPath::revision("records", record_id, revision).ok()?;
    let bytes = store.read_object(&path).ok().flatten()?;
    serde_json::from_slice(&bytes).ok()
}

fn terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

fn sources(
    store: &NamespaceStore,
    snapshot: &ReadSnapshot,
    caller: &Caller,
    doc: &RevisionDoc,
) -> Vec<SourceMapping> {
    doc.envelope
        .derivation
        .cites
        .iter()
        .map(|c| {
            let rev = c.id.as_str().to_string();
            // A cited revision is available when some visible record holds it.
            let available = snapshot.store().retained_paths().any(|p| {
                p.ends_with(&format!("/revisions/{rev}.jsonl")) && p.starts_with("records/")
            }) && snapshot
                .store()
                .retained_paths()
                .filter(|p| {
                    p.ends_with(&format!("/revisions/{rev}.jsonl")) && p.starts_with("records/")
                })
                .any(|p| {
                    let id = p.split('/').nth(1).unwrap_or_default();
                    ObjectPath::revision("records", id, &rev)
                        .ok()
                        .and_then(|path| store.read_object(&path).ok().flatten())
                        .and_then(|b| serde_json::from_slice::<RevisionDoc>(&b).ok())
                        .is_some_and(|d| caller.may_see(&d.envelope.disclosure))
                });
            SourceMapping {
                cited_revision: rev,
                evidence_available: available,
            }
        })
        .collect()
}

/// Select content at `snapshot` for `request`.
pub fn retrieve(
    store: &NamespaceStore,
    snapshot: &ReadSnapshot,
    capabilities: &Capabilities,
    request: &RetrievalRequest,
) -> Result<RetrievalResult, RetrievalError> {
    for s in &request.selectors {
        if !capabilities.supports(s) {
            return Err(RetrievalError::UnsupportedCapability(s.capability()));
        }
    }
    // 1 + 2: mandatory content, with applicability resolved first.
    let mut mandatory = Vec::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for id in &request.mandatory {
        let doc = load_head(store, snapshot, id)
            .filter(|d| request.caller.may_see(&d.envelope.disclosure))
            .ok_or(RetrievalError::MissingMandatory)?;
        match applies(&doc.envelope.applicability, &request.context) {
            Applies::No => return Err(RetrievalError::NotApplicable),
            Applies::Unresolved => return Err(RetrievalError::ApplicabilityUnresolved),
            Applies::Yes => {}
        }
        if taken.insert(id.clone()) {
            mandatory.push(RetrievedItem {
                record_id: id.clone(),
                revision_id: doc.envelope.revision_id.as_str().to_string(),
                content_digest: doc.envelope.content_digest.as_str().to_string(),
                sources: sources(store, snapshot, &request.caller, &doc),
                text: doc.text.clone(),
                reason: Reason::Mandatory,
            });
        }
    }
    let reserved: usize = mandatory.iter().map(|m| m.text.len()).sum();
    if reserved > request.budget_bytes {
        return Err(RetrievalError::Overflow {
            needed: reserved,
            budget: request.budget_bytes,
        });
    }

    // The bounded candidate set: visible heads in record-id order.
    let record_ids: Vec<String> = snapshot
        .store()
        .heads()
        .keys()
        .filter_map(|k| k.strip_prefix("records/").map(String::from))
        .collect();
    let mut omissions = Vec::new();
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    let mut examined = 0usize;
    let mut bounded = false;
    for id in &record_ids {
        if examined >= request.limits.max_scan {
            bounded = true;
            break;
        }
        examined += 1;
        let Some(doc) = load_head(store, snapshot, id) else {
            continue;
        };
        if !request.caller.may_see(&doc.envelope.disclosure) {
            continue; // excluded without trace
        }
        match applies(&doc.envelope.applicability, &request.context) {
            Applies::No => continue,
            Applies::Unresolved => {
                if !taken.contains(id) {
                    omissions.push(Omission {
                        record_id: id.clone(),
                        reason: OmitReason::ApplicabilityUnresolved,
                    });
                }
                continue;
            }
            Applies::Yes => {}
        }
        candidates.insert(
            id.clone(),
            Candidate {
                record_id: id.clone(),
                doc,
            },
        );
    }
    // 3: optional selection, in a fixed order.
    let mut picked: Vec<(String, Reason, usize)> = Vec::new(); // id, reason, rank
    let mut seen: BTreeSet<String> = taken.clone();
    for selector in &request.selectors {
        match selector {
            Selector::ExactId { ids } => {
                for id in ids {
                    if candidates.contains_key(id) && seen.insert(id.clone()) {
                        picked.push((id.clone(), Reason::ExactId, 0));
                    }
                }
            }
            Selector::Relationship { from, kind, depth } => {
                let depth = (*depth).min(request.limits.max_depth);
                let mut queue: VecDeque<(String, u32)> = VecDeque::from([(from.clone(), 0)]);
                let mut visited: BTreeSet<String> = BTreeSet::from([from.clone()]);
                while let Some((id, d)) = queue.pop_front() {
                    if d >= depth || visited.len() > request.limits.max_visited {
                        continue;
                    }
                    let Some(c) = candidates.get(&id) else {
                        continue;
                    };
                    for r in &c.doc.relationships {
                        if kind.as_ref().is_some_and(|k| *k != r.kind) {
                            continue;
                        }
                        if visited.insert(r.target.clone()) {
                            queue.push_back((r.target.clone(), d + 1));
                            if candidates.contains_key(&r.target) && seen.insert(r.target.clone()) {
                                picked.push((
                                    r.target.clone(),
                                    Reason::Relationship {
                                        from: from.clone(),
                                        depth: d + 1,
                                    },
                                    (d + 1) as usize,
                                ));
                            }
                        }
                    }
                }
            }
            Selector::Metadata { key, value } => {
                for (id, c) in &candidates {
                    let hit = match key.as_str() {
                        "kind" => c.doc.kind == *value,
                        "domain" => c.doc.envelope.containment.domains.contains(value),
                        k => c.doc.metadata.get(k) == Some(value),
                    };
                    if hit && seen.insert(id.clone()) {
                        picked.push((id.clone(), Reason::Metadata { key: key.clone() }, 0));
                    }
                }
            }
            Selector::Text { query } => {
                let wanted = terms(query);
                let mut scored: Vec<(usize, String)> = Vec::new();
                for (id, c) in &candidates {
                    let have = terms(&c.doc.text);
                    let score: usize = wanted
                        .iter()
                        .map(|w| have.iter().filter(|t| *t == w).count())
                        .sum();
                    if score > 0 {
                        scored.push((score, id.clone()));
                    }
                }
                // Most matches first; ties by record id.
                scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                for (score, id) in scored {
                    if seen.insert(id.clone()) {
                        picked.push((
                            id,
                            Reason::Text {
                                matched_terms: score,
                            },
                            0,
                        ));
                    }
                }
            }
            Selector::Provider { .. } => {} // refused above unless conformant; baseline has none
        }
    }
    let mut optional = Vec::new();
    let mut used = reserved;
    for (id, reason, _rank) in picked {
        let c = &candidates[&id];
        if optional.len() >= request.limits.max_results {
            omissions.push(Omission {
                record_id: id,
                reason: OmitReason::ResultLimit,
            });
            continue;
        }
        if used + c.doc.text.len() > request.budget_bytes {
            omissions.push(Omission {
                record_id: id,
                reason: OmitReason::BudgetExhausted,
            });
            continue;
        }
        used += c.doc.text.len();
        optional.push(RetrievedItem {
            record_id: c.record_id.clone(),
            revision_id: c.doc.envelope.revision_id.as_str().to_string(),
            content_digest: c.doc.envelope.content_digest.as_str().to_string(),
            sources: sources(store, snapshot, &request.caller, &c.doc),
            text: c.doc.text.clone(),
            reason,
        });
    }
    if bounded {
        omissions.push(Omission {
            record_id: String::new(),
            reason: OmitReason::ScanBound,
        });
    }
    let mut reasons = Vec::new();
    if bounded {
        reasons.push(PartialReason::SearchBounded);
    }
    if mandatory
        .iter()
        .chain(&optional)
        .any(|i| i.sources.iter().any(|s| !s.evidence_available))
    {
        reasons.push(PartialReason::EvidenceUnavailable);
    }
    if omissions.iter().any(|o| o.reason != OmitReason::ScanBound) {
        reasons.push(PartialReason::OptionalOmitted);
    }
    Ok(RetrievalResult {
        snapshot: snapshot.statement(),
        mandatory,
        optional,
        omissions,
        search: SearchCoverage {
            examined,
            bound: request.limits.max_scan,
            complete: !bounded,
        },
        semantic_confidence: None,
        completeness: if reasons.is_empty() {
            Completeness::Exhaustive
        } else {
            Completeness::Partial { reasons }
        },
        budget_bytes: request.budget_bytes,
        used_bytes: used,
        budget_is_estimate: true,
    })
}
