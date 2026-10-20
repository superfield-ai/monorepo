//! Governed proposals (`ctx-governed-proposals`, `docs/contextctl/architecture.md`
//! §§3, 6, 10): submit, accept, reject, withdraw and supersede a candidate
//! change to a record, each a new immutable revision of the proposal under a
//! guarded head.
//!
//! A proposal names the record it changes, the exact revisions it was written
//! against, the evidence behind it, the policy revision that governs its target
//! and the approvals that policy requires. Nothing in that request is
//! authority: the principal, the policy and the heads come from the service's
//! own state, and an imported status or approval string is provenance that
//! counts for nothing ([`import_proposal`]).
//!
//! Acceptance rechecks everything at commit, not at submission: the proposal is
//! still pending at the revision the caller saw, the governing policy is still
//! the revision the proposal was bound to, the bases are still the heads they
//! were written against, the inputs still admit the output's audience, and the
//! approvals are exactly the ones required. The commit itself carries the head
//! preconditions, so a base, proposal or policy that moves between the check and
//! the commit refuses the acceptance as a conflict rather than racing it.
//!
//! The submitter and the executor that generated a candidate can never supply
//! an approval or a declassification grant for it. Fixed sections, human-
//! controlled foundations and declassification need human approvals. Only a
//! target that explicitly delegates evidence kinds to an automatic rule can be
//! accepted without humans, and only from attested inputs, with enough
//! independent evidence, and, for high authority, with an independent
//! evaluation that a model's own confidence cannot stand in for.

use crate::cluster::EvidenceCluster;
use crate::feedback::{promotion_gate, AuthorityLevel, FeedbackRecord, InterventionDoc};
use contextctl::retrieval::RevisionDoc;
use contextctl::schema::authority::{
    check_output_disclosure, compile, decide, disclosure_envelope, verify_approval,
    ApprovalBinding, Attributes, AuthorityError, CompiledPolicy, DeclassificationGrant, Operation,
    PredicateLimits, Principal, PrincipalKind,
};
use contextctl::schema::{
    Applicability, AuthorityClass, Containment, Derivation, Digest, Disclosure, Identifier,
    NamespaceId, PayloadRef, PolicyEnvelope, PolicyId, ProposalEnvelope, ProposalId,
    ProposalStatus, Provenance, RecordId, RevisionEnvelope, RevisionId, SchemaVersion, Scoped,
};
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, NamespaceStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// --- the request ---------------------------------------------------------

/// How a target record is governed. Fixed, foundation and declassification
/// targets are human-controlled: no automatic rule can accept them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetClass {
    Ordinary,
    /// A literal or reference section: trusted assembly writes it, and a
    /// change needs template administration.
    FixedSection,
    /// A human-controlled foundation.
    HumanFoundation,
    /// The change widens who may see content.
    Declassification,
    /// Automatic acceptance is delegated for these evidence kinds only.
    Delegated {
        evidence_kinds: BTreeSet<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSpec {
    pub record: RecordId,
    #[serde(default)]
    pub section: Option<String>,
    pub class: TargetClass,
    /// The policy and exact revision that govern acceptance.
    pub policy_id: PolicyId,
    pub policy_revision: RevisionId,
    /// Fewest independent originating events the evidence cluster must hold.
    #[serde(default)]
    pub min_independent_origins: usize,
    /// High authority: automatic acceptance additionally needs an independent
    /// evaluation.
    #[serde(default)]
    pub high_authority: bool,
}

/// One cited piece of evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub record: RecordId,
    pub revision: RevisionId,
    pub kind: String,
}

/// An input actually supplied to the transformation that produced the
/// candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRef {
    pub record: RecordId,
    pub revision: RevisionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateOrigin {
    Human,
    /// Produced by a confined executor; `attested_inputs` is true only when
    /// the service enforced and recorded the supplied inputs.
    Generated {
        executor: String,
        attested_inputs: bool,
    },
    /// An arbitrary external agent or an import: ambient knowledge the
    /// service cannot observe. Its source list is an assertion.
    External,
}

#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub proposal_id: ProposalId,
    pub target: TargetSpec,
    /// The head of every record the candidate was written against (`None`: the
    /// record must not exist). Must include the target record.
    pub expected_bases: BTreeMap<String, Option<String>>,
    pub new_revision: RevisionId,
    pub candidate_text: String,
    pub candidate_authority: AuthorityClass,
    pub applicability: Applicability,
    pub evidence: Vec<EvidenceItem>,
    pub cluster: Option<EvidenceCluster>,
    pub inputs: Vec<InputRef>,
    pub output_disclosure: Disclosure,
    pub declassification: Option<DeclassificationGrant>,
    pub origin: CandidateOrigin,
    /// The roles whose independent approval is required, one distinct approver
    /// each.
    pub required_approvals: BTreeSet<String>,
}

/// What an import claimed, kept as provenance only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedClaims {
    pub status: ProposalStatus,
    pub approvals: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub sequence: u64,
    pub status: ProposalStatus,
    pub actor: String,
    pub reason: Option<String>,
    pub at: u64,
}

/// The persisted proposal: `proposals/<id>/revisions/r<sequence>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalDoc {
    pub envelope: ProposalEnvelope,
    pub sequence: u64,
    pub target: TargetSpec,
    pub bases: BTreeMap<String, Option<String>>,
    pub new_revision: RevisionId,
    pub candidate_authority: AuthorityClass,
    pub applicability: Applicability,
    pub evidence: Vec<EvidenceItem>,
    pub cluster: Option<EvidenceCluster>,
    pub inputs: Vec<InputRef>,
    pub output_disclosure: Disclosure,
    pub declassification: Option<DeclassificationGrant>,
    pub origin: CandidateOrigin,
    pub submitter: String,
    #[serde(default)]
    pub superseded_by: Option<ProposalId>,
    #[serde(default)]
    pub imported: Option<ImportedClaims>,
    #[serde(default)]
    pub published_revision: Option<RevisionId>,
    pub history: Vec<Transition>,
}

impl ProposalDoc {
    pub fn status(&self) -> ProposalStatus {
        self.envelope.status
    }

    pub fn revision_name(&self) -> String {
        format!("r{}", self.sequence)
    }

    /// Principals that wrote or generated the candidate; none may approve it.
    fn generators(&self) -> BTreeSet<String> {
        let mut g = BTreeSet::from([self.submitter.clone()]);
        if let CandidateOrigin::Generated { executor, .. } = &self.origin {
            g.insert(executor.clone());
        }
        g
    }
}

// --- errors --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalError {
    Missing,
    /// The proposal has left `pending`; terminal states do not transition.
    NotPending(ProposalStatus),
    /// The caller's view of the proposal is not its head.
    StaleProposal {
        saw: String,
        head: String,
    },
    /// A base moved after the candidate was written.
    StaleBase {
        record: String,
        expected: Option<String>,
        actual: Option<String>,
    },
    /// The head moved between check and commit.
    Conflict(String),
    /// The governing policy is no longer the revision the proposal is bound to.
    PolicyChanged {
        bound: String,
        current: Option<String>,
    },
    PolicyMissing(String),
    NotAuthenticated(String),
    NotPermitted {
        principal: String,
        operation: Operation,
    },
    Authority(AuthorityError),
    /// The submitter or generating executor tried to approve, or to grant
    /// declassification for, its own candidate.
    SelfApproval(String),
    ApprovalsRequired {
        required: usize,
        supplied: usize,
    },
    ApprovalRolesUnmatched,
    DuplicateApprover(String),
    ApproverNeedsAdministration(String),
    ApproverNeedsDeclassification(String),
    /// A human-controlled target cannot be accepted automatically.
    HumanTransitionRequired(&'static str),
    AutomaticNotDelegated(String),
    UnattestedInputs,
    InsufficientIndependentEvidence {
        required: usize,
        found: usize,
    },
    EvaluationRequired(String),
    InputUnavailable(String),
    DeclassificationRequired,
    NoEvidence,
    Invalid(String),
    CandidateUnavailable,
    Store(String),
}

impl std::fmt::Display for ProposalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use ProposalError::*;
        match self {
            Missing => write!(f, "no such proposal"),
            NotPending(s) => write!(f, "proposal is {s:?}, not pending"),
            StaleProposal { saw, head } => write!(f, "proposal is at {head}, not {saw}"),
            StaleBase {
                record,
                expected,
                actual,
            } => write!(
                f,
                "base of {record} moved: expected {expected:?}, head is {actual:?}"
            ),
            Conflict(k) => write!(f, "{k} changed while the transition was committing"),
            PolicyChanged { bound, current } => write!(
                f,
                "proposal is bound to policy revision {bound}; the policy is now {current:?}"
            ),
            PolicyMissing(p) => write!(f, "policy {p} is not stored"),
            NotAuthenticated(p) => write!(f, "{p} is not authenticated for this request"),
            NotPermitted {
                principal,
                operation,
            } => write!(f, "policy does not permit {principal} to {operation:?}"),
            Authority(e) => write!(f, "{e}"),
            SelfApproval(p) => write!(
                f,
                "{p} submitted or generated this candidate and cannot approve or declassify it"
            ),
            ApprovalsRequired { required, supplied } => write!(
                f,
                "exactly {required} approvals are required, {supplied} supplied"
            ),
            ApprovalRolesUnmatched => {
                write!(
                    f,
                    "the approvers do not fill the required roles one for one"
                )
            }
            DuplicateApprover(p) => write!(f, "{p} approved twice; approvals must be independent"),
            ApproverNeedsAdministration(p) => {
                write!(f, "{p} lacks template administration for a fixed section")
            }
            ApproverNeedsDeclassification(p) => {
                write!(f, "{p} lacks the declassify permission")
            }
            HumanTransitionRequired(why) => {
                write!(f, "{why} needs the authorized human transition")
            }
            AutomaticNotDelegated(k) => {
                write!(
                    f,
                    "automatic acceptance is not delegated for evidence kind {k:?}"
                )
            }
            UnattestedInputs => write!(
                f,
                "the inputs were not attested by the service, so automatic acceptance is refused"
            ),
            InsufficientIndependentEvidence { required, found } => write!(
                f,
                "{found} independent originating events, {required} required; copies do not count"
            ),
            EvaluationRequired(why) => {
                write!(f, "high authority needs an independent evaluation: {why}")
            }
            InputUnavailable(i) => write!(f, "input {i} is unavailable or withdrawn"),
            DeclassificationRequired => write!(f, "this target needs a declassification grant"),
            NoEvidence => write!(f, "a proposal cites no evidence"),
            Invalid(w) => write!(f, "invalid proposal: {w}"),
            CandidateUnavailable => write!(f, "the candidate bytes are unavailable"),
            Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for ProposalError {}

impl From<StoreError> for ProposalError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ExpectedHeadMismatch { key, .. } => ProposalError::Conflict(key),
            other => ProposalError::Store(other.to_string()),
        }
    }
}

impl From<AuthorityError> for ProposalError {
    fn from(e: AuthorityError) -> Self {
        ProposalError::Authority(e)
    }
}

// --- reading the service's own state -------------------------------------

/// Where the disclosure of a supplied input is read from, at the time of the
/// check. `None`: the input is gone or withdrawn.
pub trait DisclosureSource {
    fn disclosure(&self, input: &InputRef) -> Option<Disclosure>;
}

impl<F: Fn(&InputRef) -> Option<Disclosure>> DisclosureSource for F {
    fn disclosure(&self, input: &InputRef) -> Option<Disclosure> {
        self(input)
    }
}

/// The namespace store's own record revisions, minus anything purged.
pub struct StoreDisclosure<'a>(pub &'a NamespaceStore);

impl DisclosureSource for StoreDisclosure<'_> {
    fn disclosure(&self, input: &InputRef) -> Option<Disclosure> {
        let path =
            ObjectPath::revision("records", input.record.as_str(), input.revision.as_str()).ok()?;
        if self.0.is_purged(&path.relative()) {
            return None;
        }
        let doc: RevisionDoc = serde_json::from_slice(&self.0.read_object(&path).ok()??).ok()?;
        Some(doc.envelope.disclosure)
    }
}

/// Store a policy revision and advance its head.
pub fn publish_policy(
    store: &NamespaceStore,
    policy: &PolicyEnvelope,
    expected_head: Option<&str>,
    principal: &str,
) -> Result<u64, ProposalError> {
    let body = serde_json::to_vec(policy).map_err(|e| ProposalError::Invalid(e.to_string()))?;
    let path = ObjectPath::revision(
        "policies",
        policy.policy_id.as_str(),
        policy.policy_revision.as_str(),
    )?;
    let key = path.head_key();
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &body) {
        store.abort(tx);
        return Err(e.into());
    }
    Ok(store
        .commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: sha256_hex(&body),
                expected_heads: BTreeMap::from([(key, expected_head.map(String::from))]),
                events: vec![serde_json::json!({
                    "kind": "policy-published",
                    "policy": policy.policy_id.as_str(),
                    "revision": policy.policy_revision.as_str(),
                })],
                ..CommitRequest::default()
            },
        )?
        .commit_seq)
}

/// The governing policy at its head.
pub fn load_policy(
    store: &NamespaceStore,
    id: &PolicyId,
) -> Result<(CompiledPolicy, String), ProposalError> {
    let head = store
        .head(&format!("policies/{}", id.as_str()))
        .ok_or_else(|| ProposalError::PolicyMissing(id.as_str().into()))?;
    let path = ObjectPath::revision("policies", id.as_str(), &head)?;
    let bytes = store
        .read_object(&path)?
        .ok_or_else(|| ProposalError::PolicyMissing(id.as_str().into()))?;
    let envelope: PolicyEnvelope =
        serde_json::from_slice(&bytes).map_err(|e| ProposalError::Invalid(e.to_string()))?;
    let compiled = compile(&envelope, PredicateLimits::default())
        .map_err(|e| ProposalError::Invalid(e.to_string()))?;
    Ok((compiled, head))
}

fn head_key(id: &str) -> String {
    format!("proposals/{id}")
}

/// The proposal at its head, with the head's revision name.
pub fn load_proposal(
    store: &NamespaceStore,
    id: &ProposalId,
) -> Result<ProposalDoc, ProposalError> {
    let head = store
        .head(&head_key(id.as_str()))
        .ok_or(ProposalError::Missing)?;
    let path = ObjectPath::revision("proposals", id.as_str(), &head)?;
    let bytes = store.read_object(&path)?.ok_or(ProposalError::Missing)?;
    serde_json::from_slice(&bytes).map_err(|e| ProposalError::Store(e.to_string()))
}

fn scoped(ns: &NamespaceId, r: &RevisionId) -> Scoped<RevisionId> {
    Scoped::new(ns.clone(), r.clone())
}

fn authenticated(p: &Principal) -> Result<(), ProposalError> {
    if p.authenticated {
        Ok(())
    } else {
        Err(ProposalError::NotAuthenticated(p.id.clone()))
    }
}

fn permits(
    policy: &CompiledPolicy,
    who: &Principal,
    op: Operation,
    applicability: &Applicability,
    now: u64,
) -> bool {
    let attrs = Attributes::from_context(who, applicability, Some(now), Some(now));
    decide(policy, op, &attrs).permits()
}

fn current_heads(
    store: &NamespaceStore,
    doc: &ProposalDoc,
) -> Result<BTreeMap<String, Option<String>>, ProposalError> {
    for (record, expected) in &doc.bases {
        let actual = store.head(&format!("records/{record}"));
        if actual != *expected {
            return Err(ProposalError::StaleBase {
                record: record.clone(),
                expected: expected.clone(),
                actual,
            });
        }
    }
    Ok(doc.bases.clone())
}

fn check_policy_is_bound(
    store: &NamespaceStore,
    doc: &ProposalDoc,
) -> Result<(CompiledPolicy, String), ProposalError> {
    let (policy, head) = load_policy(store, &doc.target.policy_id)?;
    if head != doc.target.policy_revision.as_str() {
        return Err(ProposalError::PolicyChanged {
            bound: doc.target.policy_revision.as_str().into(),
            current: Some(head),
        });
    }
    Ok((policy, head))
}

/// The output's disclosure checked against its inputs as they are now. A
/// citation list is never consulted; only a granted declassification widens.
fn check_disclosure(
    doc: &ProposalDoc,
    policy: &CompiledPolicy,
    source: &dyn DisclosureSource,
    now: u64,
) -> Result<(), ProposalError> {
    let mut found = Vec::new();
    for i in &doc.inputs {
        found.push(
            source
                .disclosure(i)
                .ok_or_else(|| ProposalError::InputUnavailable(i.record.as_str().into()))?,
        );
    }
    let refs: Vec<&Disclosure> = found.iter().collect();
    let envelope = disclosure_envelope(&refs);
    let grant = doc
        .declassification
        .as_ref()
        .map(|g| (g, policy, &doc.applicability, now));
    check_output_disclosure(&envelope, &doc.output_disclosure, grant)?;
    Ok(())
}

// --- writing a transition -------------------------------------------------

struct Write<'a> {
    doc: &'a ProposalDoc,
    /// The head this transition moves from (`None`: the first revision).
    from: Option<String>,
    principal: &'a str,
    events: Vec<serde_json::Value>,
    /// Further preconditions: head key and the head it must still be.
    also_expected: BTreeMap<String, Option<String>>,
    /// A revision to publish atomically with the transition.
    publish: Option<RevisionDoc>,
    candidate: Option<&'a str>,
    /// A second proposal revision written in the same commit.
    sibling: Option<(&'a ProposalDoc, String)>,
}

fn write(store: &NamespaceStore, w: Write<'_>) -> Result<u64, ProposalError> {
    let body = serde_json::to_vec(w.doc).map_err(|e| ProposalError::Invalid(e.to_string()))?;
    let path = ObjectPath::revision(
        "proposals",
        w.doc.envelope.proposal_id.as_str(),
        &w.doc.revision_name(),
    )?;
    let mut expected = w.also_expected;
    expected.insert(path.head_key(), w.from);
    let mut tx = store.begin()?;
    let stage = |tx: &mut contextctl::store::Transaction, p: ObjectPath, b: &[u8]| {
        store.stage_object(tx, p, b).map(|_| ())
    };
    let mut result = stage(&mut tx, path, &body);
    if result.is_ok() {
        if let Some((other, from)) = &w.sibling {
            let other_body =
                serde_json::to_vec(other).map_err(|e| ProposalError::Invalid(e.to_string()))?;
            let p = ObjectPath::revision(
                "proposals",
                other.envelope.proposal_id.as_str(),
                &other.revision_name(),
            )?;
            expected.insert(p.head_key(), Some(from.clone()));
            result = stage(&mut tx, p, &other_body);
        }
    }
    if result.is_ok() {
        if let Some(rev) = &w.publish {
            let rb = serde_json::to_vec(rev).map_err(|e| ProposalError::Invalid(e.to_string()))?;
            let p = ObjectPath::revision(
                "records",
                rev.envelope.record_id.as_str(),
                rev.envelope.revision_id.as_str(),
            )?;
            result = stage(&mut tx, p, &rb);
        }
    }
    if result.is_ok() {
        if let Some(text) = w.candidate {
            result = store.stage_artifact(&mut tx, text.as_bytes()).map(|_| ());
        }
    }
    if let Err(e) = result {
        store.abort(tx);
        return Err(e.into());
    }
    Ok(store
        .commit(
            tx,
            CommitRequest {
                principal: w.principal.to_string(),
                request_digest: sha256_hex(&body),
                expected_heads: expected,
                events: w.events,
                ..CommitRequest::default()
            },
        )?
        .commit_seq)
}

fn transition(
    doc: &ProposalDoc,
    status: ProposalStatus,
    actor: &str,
    reason: Option<String>,
    at: u64,
) -> ProposalDoc {
    let mut next = doc.clone();
    next.sequence += 1;
    next.envelope.status = status;
    next.envelope.reason = reason.clone();
    next.envelope.actor = Some(actor.to_string());
    next.history.push(Transition {
        sequence: next.sequence,
        status,
        actor: actor.to_string(),
        reason,
        at,
    });
    next
}

fn event(kind: &str, doc: &ProposalDoc) -> serde_json::Value {
    serde_json::json!({
        "kind": kind,
        "proposal": doc.envelope.proposal_id.as_str(),
        "target": doc.target.record.as_str(),
        "sequence": doc.sequence,
    })
}

// --- submit ----------------------------------------------------------------

/// Submit a candidate. The submitter must be authenticated and permitted to
/// submit under the governing policy at exactly the revision named; the bases
/// must be the current heads; the output's audience must fit its inputs'
/// envelope; and the evidence is cited. The proposal starts `pending` with no
/// approvals.
pub fn submit(
    store: &NamespaceStore,
    submitter: &Principal,
    request: SubmitRequest,
    disclosure: &dyn DisclosureSource,
    now: u64,
) -> Result<ProposalDoc, ProposalError> {
    submit_inner(store, submitter, request, disclosure, now, None)
}

/// Bring in a proposal from outside, with its claimed status and approvals.
/// The claims are recorded as provenance. The proposal is pending, its origin
/// is external, and an imported approval is never an approval.
pub fn import_proposal(
    store: &NamespaceStore,
    importer: &Principal,
    mut request: SubmitRequest,
    claimed: ImportedClaims,
    disclosure: &dyn DisclosureSource,
    now: u64,
) -> Result<ProposalDoc, ProposalError> {
    request.origin = CandidateOrigin::External;
    submit_inner(store, importer, request, disclosure, now, Some(claimed))
}

fn submit_inner(
    store: &NamespaceStore,
    submitter: &Principal,
    r: SubmitRequest,
    disclosure: &dyn DisclosureSource,
    now: u64,
    imported: Option<ImportedClaims>,
) -> Result<ProposalDoc, ProposalError> {
    authenticated(submitter)?;
    let (policy, head) = load_policy(store, &r.target.policy_id)?;
    if head != r.target.policy_revision.as_str() {
        return Err(ProposalError::PolicyChanged {
            bound: r.target.policy_revision.as_str().into(),
            current: Some(head),
        });
    }
    if !permits(&policy, submitter, Operation::Submit, &r.applicability, now) {
        return Err(ProposalError::NotPermitted {
            principal: submitter.id.clone(),
            operation: Operation::Submit,
        });
    }
    if r.evidence.is_empty() {
        return Err(ProposalError::NoEvidence);
    }
    if !r.expected_bases.contains_key(r.target.record.as_str()) {
        return Err(ProposalError::Invalid(
            "expected bases must name the target record".into(),
        ));
    }
    let human_only = !matches!(r.target.class, TargetClass::Delegated { .. });
    if human_only && r.required_approvals.is_empty() {
        return Err(ProposalError::Invalid(
            "a target that is not delegated needs at least one required approval".into(),
        ));
    }
    if matches!(r.target.class, TargetClass::Declassification) && r.declassification.is_none() {
        return Err(ProposalError::DeclassificationRequired);
    }
    let ns = store.namespace().clone();
    let candidate_digest = Digest::of(r.candidate_text.as_bytes());
    let mut generators = BTreeSet::from([submitter.id.clone()]);
    if let CandidateOrigin::Generated { executor, .. } = &r.origin {
        generators.insert(executor.clone());
    }
    if let Some(g) = &r.declassification {
        authenticated(&g.by)?;
        if g.by.kind != PrincipalKind::Human || generators.contains(&g.by.id) {
            return Err(ProposalError::SelfApproval(g.by.id.clone()));
        }
    }
    let doc = ProposalDoc {
        envelope: ProposalEnvelope {
            schema_version: SchemaVersion::default(),
            proposal_id: r.proposal_id.clone(),
            target: Scoped::new(ns.clone(), r.target.record.clone()),
            base_revisions: r
                .expected_bases
                .values()
                .flatten()
                .filter_map(|b| RevisionId::new(b.clone()).ok())
                .collect(),
            candidate_digest,
            evidence: r
                .evidence
                .iter()
                .map(|e| scoped(&ns, &e.revision))
                .collect(),
            required_approvals: r.required_approvals.clone(),
            approvals: BTreeSet::new(),
            status: ProposalStatus::Pending,
            reason: None,
            actor: Some(submitter.id.clone()),
        },
        sequence: 1,
        target: r.target,
        bases: r.expected_bases,
        new_revision: r.new_revision,
        candidate_authority: r.candidate_authority,
        applicability: r.applicability,
        evidence: r.evidence,
        cluster: r.cluster,
        inputs: r.inputs,
        output_disclosure: r.output_disclosure,
        declassification: r.declassification,
        origin: r.origin,
        submitter: submitter.id.clone(),
        superseded_by: None,
        imported,
        published_revision: None,
        history: vec![Transition {
            sequence: 1,
            status: ProposalStatus::Pending,
            actor: submitter.id.clone(),
            reason: None,
            at: now,
        }],
    };
    current_heads(store, &doc)?;
    check_disclosure(&doc, &policy, disclosure, now)?;
    let mut also = BTreeMap::new();
    for (record, base) in &doc.bases {
        also.insert(format!("records/{record}"), base.clone());
    }
    also.insert(
        format!("policies/{}", doc.target.policy_id.as_str()),
        Some(doc.target.policy_revision.as_str().to_string()),
    );
    write(
        store,
        Write {
            doc: &doc,
            from: None,
            principal: &submitter.id,
            events: vec![event("proposal-submitted", &doc)],
            also_expected: also,
            publish: None,
            candidate: Some(&r.candidate_text),
            sibling: None,
        },
    )?;
    Ok(doc)
}

// --- accept ------------------------------------------------------------------

/// Who accepts. A human route carries bindings; the automatic route names the
/// service principal a delegated rule runs as.
pub enum Acceptance {
    Humans {
        bindings: Vec<ApprovalBinding>,
        /// The principals the service authenticated for this very request.
        authenticated: Vec<Principal>,
    },
    Automatic {
        service: Principal,
    },
}

/// Independent evaluation evidence for a high-authority automatic acceptance.
pub struct EvaluationEvidence<'a> {
    pub intervention: &'a InterventionDoc,
    pub evaluations: &'a [FeedbackRecord],
}

pub struct AcceptRequest<'a> {
    pub proposal_id: ProposalId,
    /// The proposal revision the caller saw (`r1`, `r2`, ...).
    pub expected_revision: String,
    pub acceptance: Acceptance,
    pub disclosure: &'a dyn DisclosureSource,
    pub evaluation: Option<EvaluationEvidence<'a>>,
    pub now: u64,
}

/// Match required roles to distinct approvers, one for one.
fn assign(roles: &[&String], approvers: &[&BTreeSet<String>], used: &mut Vec<bool>) -> bool {
    let Some((first, rest)) = roles.split_first() else {
        return true;
    };
    for (i, has) in approvers.iter().enumerate() {
        if !used[i] && has.contains(*first) {
            used[i] = true;
            if assign(rest, approvers, used) {
                return true;
            }
            used[i] = false;
        }
    }
    false
}

fn check_evidence(doc: &ProposalDoc) -> Result<(), ProposalError> {
    let found = doc
        .cluster
        .as_ref()
        .map(|c| c.summarize().independent_confirmations())
        .unwrap_or(0);
    if found < doc.target.min_independent_origins {
        return Err(ProposalError::InsufficientIndependentEvidence {
            required: doc.target.min_independent_origins,
            found,
        });
    }
    Ok(())
}

/// Accept a pending proposal. Everything is checked again here, against the
/// service's present state, and the acceptance commits together with the
/// publication of the candidate as the target's next revision.
pub fn accept(
    store: &NamespaceStore,
    req: AcceptRequest<'_>,
) -> Result<ProposalDoc, ProposalError> {
    let doc = load_proposal(store, &req.proposal_id)?;
    if doc.revision_name() != req.expected_revision {
        return Err(ProposalError::StaleProposal {
            saw: req.expected_revision,
            head: doc.revision_name(),
        });
    }
    if doc.status() != ProposalStatus::Pending {
        return Err(ProposalError::NotPending(doc.status()));
    }
    let (policy, policy_head) = check_policy_is_bound(store, &doc)?;
    current_heads(store, &doc)?;
    check_disclosure(&doc, &policy, req.disclosure, req.now)?;
    check_evidence(&doc)?;
    let generators = doc.generators();
    let approvers: Vec<String> = match &req.acceptance {
        Acceptance::Humans {
            bindings,
            authenticated: present,
        } => {
            // A human route with nobody approving is never an acceptance.
            let required = doc.envelope.required_approvals.len().max(1);
            if bindings.len() != required {
                return Err(ProposalError::ApprovalsRequired {
                    required,
                    supplied: bindings.len(),
                });
            }
            let mut seen = BTreeSet::new();
            for b in bindings {
                if generators.contains(&b.approver.id) {
                    return Err(ProposalError::SelfApproval(b.approver.id.clone()));
                }
                if !seen.insert(b.approver.id.clone()) {
                    return Err(ProposalError::DuplicateApprover(b.approver.id.clone()));
                }
                verify_approval(
                    b,
                    &doc.envelope,
                    &policy,
                    present,
                    &doc.applicability,
                    req.now,
                )?;
                match doc.target.class {
                    TargetClass::FixedSection
                        if !permits(
                            &policy,
                            &b.approver,
                            Operation::Administer,
                            &doc.applicability,
                            req.now,
                        ) =>
                    {
                        return Err(ProposalError::ApproverNeedsAdministration(
                            b.approver.id.clone(),
                        ));
                    }
                    TargetClass::Declassification
                        if !permits(
                            &policy,
                            &b.approver,
                            Operation::Declassify,
                            &doc.applicability,
                            req.now,
                        ) =>
                    {
                        return Err(ProposalError::ApproverNeedsDeclassification(
                            b.approver.id.clone(),
                        ));
                    }
                    _ => {}
                }
            }
            let roles: Vec<&String> = doc.envelope.required_approvals.iter().collect();
            let have: Vec<&BTreeSet<String>> = bindings.iter().map(|b| &b.approver.roles).collect();
            if !assign(&roles, &have, &mut vec![false; have.len()]) {
                return Err(ProposalError::ApprovalRolesUnmatched);
            }
            bindings.iter().map(|b| b.approver.id.clone()).collect()
        }
        Acceptance::Automatic { service } => {
            authenticated(service)?;
            let TargetClass::Delegated { evidence_kinds } = &doc.target.class else {
                return Err(ProposalError::HumanTransitionRequired(
                    match doc.target.class {
                        TargetClass::FixedSection => "a fixed section",
                        TargetClass::HumanFoundation => "a human-controlled foundation",
                        TargetClass::Declassification => "declassification",
                        _ => "this target",
                    },
                ));
            };
            if !matches!(
                doc.origin,
                CandidateOrigin::Generated {
                    attested_inputs: true,
                    ..
                }
            ) {
                return Err(ProposalError::UnattestedInputs);
            }
            if service.kind != PrincipalKind::Service || generators.contains(&service.id) {
                return Err(ProposalError::SelfApproval(service.id.clone()));
            }
            if !permits(
                &policy,
                service,
                Operation::Accept,
                &doc.applicability,
                req.now,
            ) {
                return Err(ProposalError::NotPermitted {
                    principal: service.id.clone(),
                    operation: Operation::Accept,
                });
            }
            if let Some(e) = doc
                .evidence
                .iter()
                .find(|e| !evidence_kinds.contains(&e.kind))
            {
                return Err(ProposalError::AutomaticNotDelegated(e.kind.clone()));
            }
            if doc.target.high_authority {
                let Some(ev) = &req.evaluation else {
                    return Err(ProposalError::EvaluationRequired(
                        "no evaluation was supplied".into(),
                    ));
                };
                promotion_gate(ev.intervention, ev.evaluations, AuthorityLevel::High)
                    .map_err(|e| ProposalError::EvaluationRequired(e.to_string()))?;
            }
            vec![service.id.clone()]
        }
    };
    let ns = store.namespace().clone();
    let text = {
        let bytes = store
            .read_artifact(&doc.envelope.candidate_digest)?
            .ok_or(ProposalError::CandidateUnavailable)?;
        String::from_utf8(bytes).map_err(|_| ProposalError::CandidateUnavailable)?
    };
    let base_doc = doc
        .bases
        .get(doc.target.record.as_str())
        .cloned()
        .flatten()
        .and_then(|rev| {
            let path = ObjectPath::revision("records", doc.target.record.as_str(), &rev).ok()?;
            let bytes = store.read_object(&path).ok()??;
            serde_json::from_slice::<RevisionDoc>(&bytes).ok()
        });
    let transformation = match &doc.origin {
        CandidateOrigin::Generated { executor, .. } => {
            format!(
                "proposal:{}:generated-by:{executor}",
                doc.envelope.proposal_id.as_str()
            )
        }
        _ => format!("proposal:{}", doc.envelope.proposal_id.as_str()),
    };
    let revision = RevisionDoc {
        envelope: RevisionEnvelope {
            schema_version: SchemaVersion::default(),
            record_id: doc.target.record.clone(),
            revision_id: doc.new_revision.clone(),
            content_digest: Digest::of(text.as_bytes()),
            payload: PayloadRef::Retained {
                bytes: text.len() as u64,
            },
            authority_class: doc.candidate_authority.clone(),
            policy_refs: vec![doc.target.policy_id.clone()],
            applicability: doc.applicability.clone(),
            disclosure: doc.output_disclosure.clone(),
            containment: base_doc
                .as_ref()
                .map(|b| b.envelope.containment.clone())
                .unwrap_or_else(Containment::default),
            derivation: Derivation {
                parents: doc
                    .bases
                    .get(doc.target.record.as_str())
                    .cloned()
                    .flatten()
                    .and_then(|r| RevisionId::new(r).ok())
                    .into_iter()
                    .collect(),
                cites: doc
                    .evidence
                    .iter()
                    .map(|e| scoped(&ns, &e.revision))
                    .collect(),
                transformation: Some(transformation),
            },
            provenance: Provenance {
                principal: Some(approvers.join(",")),
                producer: Some(doc.submitter.clone()),
                observed_at: None,
                recorded_at: Some(req.now),
            },
            commit_position: 0,
        },
        kind: base_doc
            .as_ref()
            .map(|b| b.kind.clone())
            .unwrap_or_else(|| "note".into()),
        text,
        relationships: base_doc
            .as_ref()
            .map(|b| b.relationships.clone())
            .unwrap_or_default(),
        metadata: BTreeMap::new(),
    };
    let mut next = transition(
        &doc,
        ProposalStatus::Accepted,
        &approvers.join(","),
        None,
        req.now,
    );
    next.envelope.approvals = approvers.iter().cloned().collect();
    next.published_revision = Some(doc.new_revision.clone());
    let mut also = BTreeMap::new();
    for (record, base) in &doc.bases {
        also.insert(format!("records/{record}"), base.clone());
    }
    also.insert(
        format!("policies/{}", doc.target.policy_id.as_str()),
        Some(policy_head),
    );
    write(
        store,
        Write {
            doc: &next,
            from: Some(doc.revision_name()),
            principal: &approvers.join(","),
            events: vec![event("proposal-accepted", &next)],
            also_expected: also,
            publish: Some(revision),
            candidate: None,
            sibling: None,
        },
    )?;
    Ok(next)
}

// --- reject, withdraw, supersede -----------------------------------------------

fn pending_at(
    store: &NamespaceStore,
    id: &ProposalId,
    expected_revision: &str,
) -> Result<ProposalDoc, ProposalError> {
    let doc = load_proposal(store, id)?;
    if doc.revision_name() != expected_revision {
        return Err(ProposalError::StaleProposal {
            saw: expected_revision.into(),
            head: doc.revision_name(),
        });
    }
    if doc.status() != ProposalStatus::Pending {
        return Err(ProposalError::NotPending(doc.status()));
    }
    Ok(doc)
}

fn finish(
    store: &NamespaceStore,
    doc: &ProposalDoc,
    next: &ProposalDoc,
    kind: &str,
    sibling: Option<(&ProposalDoc, String)>,
) -> Result<(), ProposalError> {
    let mut also = BTreeMap::new();
    also.insert(
        format!("policies/{}", doc.target.policy_id.as_str()),
        Some(doc.target.policy_revision.as_str().to_string()),
    );
    write(
        store,
        Write {
            doc: next,
            from: Some(doc.revision_name()),
            principal: next.envelope.actor.as_deref().unwrap_or("unknown"),
            events: vec![event(kind, next)],
            also_expected: also,
            publish: None,
            candidate: None,
            sibling,
        },
    )?;
    Ok(())
}

/// Reject a pending proposal. The actor must be authenticated, independent of
/// the submitter and permitted to accept under the bound policy revision.
pub fn reject(
    store: &NamespaceStore,
    actor: &Principal,
    id: &ProposalId,
    expected_revision: &str,
    reason: &str,
    now: u64,
) -> Result<ProposalDoc, ProposalError> {
    authenticated(actor)?;
    let doc = pending_at(store, id, expected_revision)?;
    let (policy, _) = check_policy_is_bound(store, &doc)?;
    if doc.generators().contains(&actor.id) {
        return Err(ProposalError::SelfApproval(actor.id.clone()));
    }
    if !permits(&policy, actor, Operation::Accept, &doc.applicability, now) {
        return Err(ProposalError::NotPermitted {
            principal: actor.id.clone(),
            operation: Operation::Accept,
        });
    }
    let next = transition(
        &doc,
        ProposalStatus::Rejected,
        &actor.id,
        Some(reason.into()),
        now,
    );
    finish(store, &doc, &next, "proposal-rejected", None)?;
    Ok(next)
}

/// Withdraw a pending proposal: its submitter, or an administrator.
pub fn withdraw(
    store: &NamespaceStore,
    actor: &Principal,
    id: &ProposalId,
    expected_revision: &str,
    reason: &str,
    now: u64,
) -> Result<ProposalDoc, ProposalError> {
    authenticated(actor)?;
    let doc = pending_at(store, id, expected_revision)?;
    if actor.id != doc.submitter {
        let (policy, _) = check_policy_is_bound(store, &doc)?;
        if !permits(
            &policy,
            actor,
            Operation::Administer,
            &doc.applicability,
            now,
        ) {
            return Err(ProposalError::NotPermitted {
                principal: actor.id.clone(),
                operation: Operation::Administer,
            });
        }
    }
    let next = transition(
        &doc,
        ProposalStatus::Withdrawn,
        &actor.id,
        Some(reason.into()),
        now,
    );
    finish(store, &doc, &next, "proposal-withdrawn", None)?;
    Ok(next)
}

/// The two proposals a supersession names, each at the revision the caller saw.
#[derive(Debug, Clone, Copy)]
pub struct Supersession<'a> {
    pub id: &'a ProposalId,
    pub expected_revision: &'a str,
    pub successor: &'a ProposalId,
    pub expected_successor_revision: &'a str,
    pub reason: &'a str,
}

/// Supersede a pending proposal by another pending one against the same
/// target, in one commit. The actor is the old proposal's submitter, the new
/// proposal's submitter, or an administrator.
pub fn supersede(
    store: &NamespaceStore,
    actor: &Principal,
    s: &Supersession<'_>,
    now: u64,
) -> Result<ProposalDoc, ProposalError> {
    let Supersession {
        id,
        expected_revision,
        successor,
        expected_successor_revision,
        reason,
    } = *s;
    authenticated(actor)?;
    if id == successor {
        return Err(ProposalError::Invalid(
            "a proposal cannot supersede itself".into(),
        ));
    }
    let doc = pending_at(store, id, expected_revision)?;
    let new = pending_at(store, successor, expected_successor_revision)?;
    if doc.target.record != new.target.record || doc.target.section != new.target.section {
        return Err(ProposalError::Invalid(
            "the successor targets something else".into(),
        ));
    }
    if actor.id != doc.submitter && actor.id != new.submitter {
        let (policy, _) = check_policy_is_bound(store, &doc)?;
        if !permits(
            &policy,
            actor,
            Operation::Administer,
            &doc.applicability,
            now,
        ) {
            return Err(ProposalError::NotPermitted {
                principal: actor.id.clone(),
                operation: Operation::Administer,
            });
        }
    }
    let mut next = transition(
        &doc,
        ProposalStatus::Superseded,
        &actor.id,
        Some(reason.into()),
        now,
    );
    next.superseded_by = Some(successor.clone());
    // The successor is re-written unchanged apart from a history note, so its
    // head is part of this commit's precondition: it must still be pending.
    let mut successor_next = new.clone();
    successor_next.sequence += 1;
    successor_next.history.push(Transition {
        sequence: successor_next.sequence,
        status: ProposalStatus::Pending,
        actor: actor.id.clone(),
        reason: Some(format!("supersedes {}", id.as_str())),
        at: now,
    });
    finish(
        store,
        &doc,
        &next,
        "proposal-superseded",
        Some((&successor_next, new.revision_name())),
    )?;
    Ok(next)
}
