//! Outcome feedback and interventions (`ctx-governed-proposals`,
//! `docs/contextctl/architecture.md` §§6, 11.4).
//!
//! Delivery, declared use, observable action, outcome, diagnosis and
//! independent evaluation are six different records. A consumer saying it read
//! a delivery is not evidence it used it; using it is not evidence of the
//! action taken; the action is not the outcome; a diagnosis is a hypothesis
//! about the outcome; and only an independent evaluation says whether a change
//! helped. Each record is immutable and content-addressed, so reporting the
//! same fact twice is one record, never two confirmations.
//!
//! Attribution is allowed to be unknown or weak. Confounders (model, tool,
//! source and environment versions) are recorded with every outcome and
//! evaluation, and an evaluation made under changed confounders cannot claim
//! more than weak attribution however it is labelled.
//!
//! An [`InterventionDoc`] binds a change to its hypothesis, baseline revisions,
//! affected consumers, evaluation plan and withdrawal policy. A failed
//! intervention is withdrawn or superseded and its consumers' derived views
//! are invalidated; the baseline is never restored if it is a revoked
//! revision ([`rollback_plan`]). Evaluators are granted separately from
//! candidate generators, and no model confidence authorizes a high-authority
//! promotion ([`promotion_gate`]).

use crate::proposals::{load_proposal, ProposalDoc};
use contextctl::channel::{load_receipt, ChannelError};
use contextctl::retrieval::Caller;
use contextctl::schema::authority::{Principal, PrincipalKind};
use contextctl::schema::{Digest, ProposalId, ProposalStatus, SchemaVersion};
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, NamespaceStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// --- vocabulary ------------------------------------------------------------

/// Versions that could explain a change in outcome other than the knowledge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confounders {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
    #[serde(default)]
    pub environment: Option<String>,
}

impl Confounders {
    /// The names of everything that differs from `baseline`.
    pub fn changed_from(&self, baseline: &Confounders) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if self.model != baseline.model {
            out.insert("model".to_string());
        }
        if self.environment != baseline.environment {
            out.insert("environment".to_string());
        }
        for (label, a, b) in [
            ("tool", &self.tools, &baseline.tools),
            ("source", &self.sources, &baseline.sources),
        ] {
            let names: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for n in names {
                if a.get(n) != b.get(n) {
                    out.insert(format!("{label}:{n}"));
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    Unknown,
    Weak,
    Supported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeResult {
    Success,
    Failure,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FeedbackBody {
    /// A consumer says it received this delivery. Not use.
    Consumption { delivery: String, consumer: String },
    /// What the consumer says it did with it. A declaration, not observation.
    DeclaredUse {
        consumption: String,
        statement: String,
    },
    /// An action the observer saw, in an external system.
    Action {
        consumption: String,
        action_ref: String,
        observed_by: String,
    },
    Outcome {
        action: String,
        result: OutcomeResult,
        #[serde(default)]
        evidence: Option<Digest>,
        attribution: Attribution,
        confounders: Confounders,
    },
    Diagnosis {
        outcome: String,
        hypothesis: String,
        author: String,
        author_kind: PrincipalKind,
        #[serde(default)]
        model_confidence: Option<u8>,
        attribution: Attribution,
    },
    Evaluation {
        intervention: String,
        evaluator: String,
        verdict: Verdict,
        #[serde(default)]
        evidence: Option<Digest>,
        attribution: Attribution,
        confounders: Confounders,
        /// What differed from the plan's baseline and capped the attribution.
        #[serde(default)]
        confounders_changed: BTreeSet<String>,
        held_out: bool,
        #[serde(default)]
        model_confidence: Option<u8>,
    },
}

impl FeedbackBody {
    pub fn kind(&self) -> &'static str {
        match self {
            FeedbackBody::Consumption { .. } => "consumption",
            FeedbackBody::DeclaredUse { .. } => "declared_use",
            FeedbackBody::Action { .. } => "action",
            FeedbackBody::Outcome { .. } => "outcome",
            FeedbackBody::Diagnosis { .. } => "diagnosis",
            FeedbackBody::Evaluation { .. } => "evaluation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub schema_version: SchemaVersion,
    pub id: String,
    pub recorded_by: String,
    pub recorded_at: u64,
    pub body: FeedbackBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub id: String,
    /// The same fact was already on record: nothing was added.
    pub duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackError {
    NotAuthenticated(String),
    /// A delivery or record that does not exist or is not visible.
    Missing(String),
    WrongKind {
        id: String,
        expected: &'static str,
    },
    NotConsumer(String),
    /// Supported attribution needs evidence, and an unknown result supports none.
    AttributionUnsupported(&'static str),
    /// A diagnosis cannot claim more than the outcome it explains.
    AttributionExceedsOutcome,
    Incomplete(&'static str),
    NotEvaluator {
        principal: String,
        role: String,
    },
    /// The evaluator generated, diagnosed or proposed the change.
    NotIndependent(String),
    NotACandidate(String),
    StaleIntervention {
        saw: String,
        head: String,
    },
    NoFailingEvaluation,
    ProposalMismatch,
    Conflict(String),
    Store(String),
}

impl std::fmt::Display for FeedbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use FeedbackError::*;
        match self {
            NotAuthenticated(p) => write!(f, "{p} is not authenticated for this request"),
            Missing(i) => write!(f, "{i} does not exist or is not visible"),
            WrongKind { id, expected } => write!(f, "{id} is not a {expected} record"),
            NotConsumer(p) => write!(f, "{p} is not the consumer that recorded the delivery"),
            AttributionUnsupported(why) => write!(f, "attribution cannot be supported: {why}"),
            AttributionExceedsOutcome => {
                write!(
                    f,
                    "a diagnosis cannot claim stronger attribution than its outcome"
                )
            }
            Incomplete(what) => write!(f, "an intervention must bind {what}"),
            NotEvaluator { principal, role } => {
                write!(f, "{principal} is not granted the evaluator role {role}")
            }
            NotIndependent(p) => write!(
                f,
                "{p} generated, diagnosed or proposed this change and cannot evaluate it"
            ),
            NotACandidate(s) => write!(f, "intervention is {s}, not a candidate"),
            StaleIntervention { saw, head } => {
                write!(f, "intervention is at {head}, not {saw}")
            }
            NoFailingEvaluation => {
                write!(f, "no independent failing evaluation supports withdrawal")
            }
            ProposalMismatch => write!(f, "that is not this intervention's accepted proposal"),
            Conflict(k) => write!(f, "{k} changed while the record was committing"),
            Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for FeedbackError {}

impl From<StoreError> for FeedbackError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ExpectedHeadMismatch { key, .. } => FeedbackError::Conflict(key),
            other => FeedbackError::Store(other.to_string()),
        }
    }
}

fn authed(p: &Principal) -> Result<(), FeedbackError> {
    if p.authenticated {
        Ok(())
    } else {
        Err(FeedbackError::NotAuthenticated(p.id.clone()))
    }
}

// --- immutable records -------------------------------------------------------

pub fn load_feedback(store: &NamespaceStore, id: &str) -> Result<FeedbackRecord, FeedbackError> {
    let path = ObjectPath::revision("feedback", id, "f1")
        .map_err(|_| FeedbackError::Missing(id.to_string()))?;
    let bytes = store
        .read_object(&path)?
        .ok_or_else(|| FeedbackError::Missing(id.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| FeedbackError::Store(e.to_string()))
}

fn put(
    store: &NamespaceStore,
    recorded_by: &str,
    body: FeedbackBody,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    let content = serde_json::to_vec(&body).map_err(|e| FeedbackError::Store(e.to_string()))?;
    let id = format!("fb-{}", &sha256_hex(&content)[..24]);
    if store.head(&format!("feedback/{id}")).is_some() {
        return Ok(Recorded {
            id,
            duplicate: true,
        });
    }
    let record = FeedbackRecord {
        schema_version: SchemaVersion::default(),
        id: id.clone(),
        recorded_by: recorded_by.to_string(),
        recorded_at: now,
        body,
    };
    let bytes = serde_json::to_vec(&record).map_err(|e| FeedbackError::Store(e.to_string()))?;
    let path = ObjectPath::revision("feedback", &id, "f1")?;
    let key = path.head_key();
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &bytes) {
        store.abort(tx);
        return Err(e.into());
    }
    match store.commit(
        tx,
        CommitRequest {
            principal: recorded_by.to_string(),
            request_digest: sha256_hex(&bytes),
            expected_heads: BTreeMap::from([(key, None)]),
            events: vec![serde_json::json!({
                "kind": "feedback-recorded",
                "feedback": id,
                "type": record.body.kind(),
            })],
            ..CommitRequest::default()
        },
    ) {
        Ok(_) => Ok(Recorded {
            id,
            duplicate: false,
        }),
        // A concurrent writer recorded the same fact first.
        Err(StoreError::ExpectedHeadMismatch { .. }) => Ok(Recorded {
            id,
            duplicate: true,
        }),
        Err(e) => Err(e.into()),
    }
}

fn expect_kind(
    store: &NamespaceStore,
    id: &str,
    expected: &'static str,
) -> Result<FeedbackRecord, FeedbackError> {
    let r = load_feedback(store, id)?;
    if r.body.kind() == expected {
        Ok(r)
    } else {
        Err(FeedbackError::WrongKind {
            id: id.to_string(),
            expected,
        })
    }
}

/// A consumer records that it received `delivery_id`. A delivery the caller
/// may not see is indistinguishable from one that does not exist.
pub fn record_consumption(
    store: &NamespaceStore,
    caller: &Caller,
    consumer: &Principal,
    delivery_id: &str,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(consumer)?;
    let receipt = load_receipt(store, delivery_id).map_err(|e| match e {
        ChannelError::Missing => FeedbackError::Missing(delivery_id.to_string()),
        other => FeedbackError::Store(other.to_string()),
    })?;
    if !caller.may_see(&receipt.disclosure) {
        return Err(FeedbackError::Missing(delivery_id.to_string()));
    }
    put(
        store,
        &consumer.id,
        FeedbackBody::Consumption {
            delivery: delivery_id.to_string(),
            consumer: consumer.id.clone(),
        },
        now,
    )
}

/// The consumer that recorded the delivery says how it used it.
pub fn record_declared_use(
    store: &NamespaceStore,
    consumer: &Principal,
    consumption: &str,
    statement: &str,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(consumer)?;
    let c = expect_kind(store, consumption, "consumption")?;
    let FeedbackBody::Consumption { consumer: by, .. } = &c.body else {
        unreachable!("kind checked");
    };
    if *by != consumer.id {
        return Err(FeedbackError::NotConsumer(consumer.id.clone()));
    }
    put(
        store,
        &consumer.id,
        FeedbackBody::DeclaredUse {
            consumption: consumption.to_string(),
            statement: statement.to_string(),
        },
        now,
    )
}

/// An observer records an action in an external system that followed a
/// consumption.
pub fn record_action(
    store: &NamespaceStore,
    observer: &Principal,
    consumption: &str,
    action_ref: &str,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(observer)?;
    expect_kind(store, consumption, "consumption")?;
    put(
        store,
        &observer.id,
        FeedbackBody::Action {
            consumption: consumption.to_string(),
            action_ref: action_ref.to_string(),
            observed_by: observer.id.clone(),
        },
        now,
    )
}

pub struct OutcomeReport {
    pub action: String,
    pub result: OutcomeResult,
    pub evidence: Option<Digest>,
    pub attribution: Attribution,
    pub confounders: Confounders,
}

/// Record what happened. The result can be unknown and attribution unknown or
/// weak; supported attribution needs evidence and a known result.
pub fn record_outcome(
    store: &NamespaceStore,
    reporter: &Principal,
    report: OutcomeReport,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(reporter)?;
    expect_kind(store, &report.action, "action")?;
    if report.attribution == Attribution::Supported {
        if report.result == OutcomeResult::Unknown {
            return Err(FeedbackError::AttributionUnsupported(
                "the result is unknown",
            ));
        }
        if report.evidence.is_none() {
            return Err(FeedbackError::AttributionUnsupported("no evidence cited"));
        }
    }
    put(
        store,
        &reporter.id,
        FeedbackBody::Outcome {
            action: report.action,
            result: report.result,
            evidence: report.evidence,
            attribution: report.attribution,
            confounders: report.confounders,
        },
        now,
    )
}

pub fn record_diagnosis(
    store: &NamespaceStore,
    author: &Principal,
    outcome: &str,
    hypothesis: &str,
    model_confidence: Option<u8>,
    attribution: Attribution,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(author)?;
    let o = expect_kind(store, outcome, "outcome")?;
    let FeedbackBody::Outcome {
        attribution: outcome_attribution,
        ..
    } = &o.body
    else {
        unreachable!("kind checked");
    };
    if attribution > *outcome_attribution {
        return Err(FeedbackError::AttributionExceedsOutcome);
    }
    put(
        store,
        &author.id,
        FeedbackBody::Diagnosis {
            outcome: outcome.to_string(),
            hypothesis: hypothesis.to_string(),
            author: author.id.clone(),
            author_kind: author.kind,
            model_confidence,
            attribution,
        },
        now,
    )
}

/// Everything from `id` back to the delivery, nearest first.
pub fn lineage(store: &NamespaceStore, id: &str) -> Result<Vec<FeedbackRecord>, FeedbackError> {
    let mut out = Vec::new();
    let mut current = id.to_string();
    loop {
        let r = load_feedback(store, &current)?;
        let next = match &r.body {
            FeedbackBody::Consumption { .. } => None,
            FeedbackBody::DeclaredUse { consumption, .. }
            | FeedbackBody::Action { consumption, .. } => Some(consumption.clone()),
            FeedbackBody::Outcome { action, .. } => Some(action.clone()),
            FeedbackBody::Diagnosis { outcome, .. } => Some(outcome.clone()),
            FeedbackBody::Evaluation { intervention, .. } => {
                let doc = load_intervention(store, intervention)?;
                Some(doc.diagnosis)
            }
        };
        out.push(r);
        match next {
            Some(n) => current = n,
            None => return Ok(out),
        }
    }
}

// --- interventions -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineRef {
    pub record: String,
    pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluationPlan {
    pub metric: String,
    pub held_out_workload: String,
    pub horizon_secs: u64,
    pub baseline_confounders: Confounders,
    /// The role an evaluator must hold: granted separately from generation.
    pub evaluator_role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawalPolicy {
    /// Withdraw on an inconclusive evaluation as well as a failing one.
    pub on_inconclusive: bool,
    pub notify_consumers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InterventionStatus {
    Candidate,
    Promoted { proposal: ProposalId },
    Withdrawn { reason: String },
    Superseded { by: String, reason: String },
}

impl InterventionStatus {
    fn name(&self) -> &'static str {
        match self {
            InterventionStatus::Candidate => "candidate",
            InterventionStatus::Promoted { .. } => "promoted",
            InterventionStatus::Withdrawn { .. } => "withdrawn",
            InterventionStatus::Superseded { .. } => "superseded",
        }
    }
}

/// `interventions/<id>/revisions/i<sequence>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionDoc {
    pub id: String,
    pub sequence: u64,
    pub hypothesis: String,
    pub diagnosis: String,
    pub diagnosis_author: String,
    pub baseline: Vec<BaselineRef>,
    pub affected_consumers: BTreeSet<String>,
    pub plan: EvaluationPlan,
    pub withdrawal: WithdrawalPolicy,
    #[serde(default)]
    pub proposal: Option<ProposalId>,
    pub generated_by: String,
    pub status: InterventionStatus,
    /// Consumers whose derived views a withdrawal or supersession invalidated.
    #[serde(default)]
    pub invalidated_consumers: BTreeSet<String>,
    /// Always false: a failed intervention never restores a baseline by itself.
    #[serde(default)]
    pub baseline_restored: bool,
}

impl InterventionDoc {
    pub fn revision_name(&self) -> String {
        format!("i{}", self.sequence)
    }

    /// Principals that produced the change; none may evaluate it.
    fn generators(&self, proposal_submitter: Option<&str>) -> BTreeSet<String> {
        let mut g = BTreeSet::from([self.generated_by.clone(), self.diagnosis_author.clone()]);
        if let Some(p) = proposal_submitter {
            g.insert(p.to_string());
        }
        g
    }
}

pub fn load_intervention(
    store: &NamespaceStore,
    id: &str,
) -> Result<InterventionDoc, FeedbackError> {
    let head = store
        .head(&format!("interventions/{id}"))
        .ok_or_else(|| FeedbackError::Missing(id.to_string()))?;
    let path = ObjectPath::revision("interventions", id, &head)?;
    let bytes = store
        .read_object(&path)?
        .ok_or_else(|| FeedbackError::Missing(id.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| FeedbackError::Store(e.to_string()))
}

fn write_intervention(
    store: &NamespaceStore,
    doc: &InterventionDoc,
    from: Option<String>,
    principal: &str,
    kind: &str,
) -> Result<(), FeedbackError> {
    let bytes = serde_json::to_vec(doc).map_err(|e| FeedbackError::Store(e.to_string()))?;
    let path = ObjectPath::revision("interventions", &doc.id, &doc.revision_name())?;
    let key = path.head_key();
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &bytes) {
        store.abort(tx);
        return Err(e.into());
    }
    store.commit(
        tx,
        CommitRequest {
            principal: principal.to_string(),
            request_digest: sha256_hex(&bytes),
            expected_heads: BTreeMap::from([(key, from)]),
            events: vec![serde_json::json!({
                "kind": kind,
                "intervention": doc.id,
                "sequence": doc.sequence,
            })],
            ..CommitRequest::default()
        },
    )?;
    Ok(())
}

pub struct InterventionRequest {
    pub id: String,
    pub diagnosis: String,
    pub hypothesis: String,
    pub baseline: Vec<BaselineRef>,
    pub affected_consumers: BTreeSet<String>,
    pub plan: EvaluationPlan,
    pub withdrawal: WithdrawalPolicy,
    pub proposal: Option<ProposalId>,
}

/// Open a candidate intervention. It must bind a hypothesis, a diagnosis, the
/// baseline revisions (which must exist), the affected consumers, an
/// evaluation plan and a withdrawal policy.
pub fn open_intervention(
    store: &NamespaceStore,
    generator: &Principal,
    r: InterventionRequest,
) -> Result<InterventionDoc, FeedbackError> {
    authed(generator)?;
    if r.hypothesis.trim().is_empty() {
        return Err(FeedbackError::Incomplete("a change hypothesis"));
    }
    if r.baseline.is_empty() {
        return Err(FeedbackError::Incomplete("a baseline revision"));
    }
    if r.affected_consumers.is_empty() {
        return Err(FeedbackError::Incomplete("the affected consumers"));
    }
    if r.plan.metric.trim().is_empty()
        || r.plan.held_out_workload.trim().is_empty()
        || r.plan.evaluator_role.trim().is_empty()
        || r.plan.horizon_secs == 0
    {
        return Err(FeedbackError::Incomplete(
            "an evaluation plan with metric, held-out workload, horizon and evaluator role",
        ));
    }
    let d = expect_kind(store, &r.diagnosis, "diagnosis")?;
    let FeedbackBody::Diagnosis { author, .. } = &d.body else {
        unreachable!("kind checked");
    };
    for b in &r.baseline {
        let path = ObjectPath::revision("records", &b.record, &b.revision)?;
        if store.read_object(&path)?.is_none() {
            return Err(FeedbackError::Missing(format!(
                "{}@{}",
                b.record, b.revision
            )));
        }
    }
    let doc = InterventionDoc {
        id: r.id,
        sequence: 1,
        hypothesis: r.hypothesis,
        diagnosis: r.diagnosis,
        diagnosis_author: author.clone(),
        baseline: r.baseline,
        affected_consumers: r.affected_consumers,
        plan: r.plan,
        withdrawal: r.withdrawal,
        proposal: r.proposal,
        generated_by: generator.id.clone(),
        status: InterventionStatus::Candidate,
        invalidated_consumers: BTreeSet::new(),
        baseline_restored: false,
    };
    write_intervention(store, &doc, None, &generator.id, "intervention-opened")?;
    Ok(doc)
}

pub struct EvaluationReport {
    pub intervention: String,
    pub verdict: Verdict,
    pub evidence: Option<Digest>,
    pub attribution: Attribution,
    pub confounders: Confounders,
    pub held_out: bool,
    pub model_confidence: Option<u8>,
}

/// Record an independent evaluation. The evaluator holds the plan's evaluator
/// role, and generated, diagnosed and proposed nothing here. Attribution is
/// clamped: without evidence and a held-out workload it is at most weak, and
/// changed confounders cap it at weak whatever the report says.
pub fn record_evaluation(
    store: &NamespaceStore,
    evaluator: &Principal,
    r: EvaluationReport,
    now: u64,
) -> Result<Recorded, FeedbackError> {
    authed(evaluator)?;
    let doc = load_intervention(store, &r.intervention)?;
    if !evaluator.roles.contains(&doc.plan.evaluator_role) {
        return Err(FeedbackError::NotEvaluator {
            principal: evaluator.id.clone(),
            role: doc.plan.evaluator_role.clone(),
        });
    }
    let proposal_submitter = match &doc.proposal {
        Some(p) => load_proposal(store, p)
            .ok()
            .map(|d: ProposalDoc| d.submitter),
        None => None,
    };
    if doc
        .generators(proposal_submitter.as_deref())
        .contains(&evaluator.id)
    {
        return Err(FeedbackError::NotIndependent(evaluator.id.clone()));
    }
    let changed = r.confounders.changed_from(&doc.plan.baseline_confounders);
    let mut attribution = r.attribution;
    if attribution == Attribution::Supported
        && (!changed.is_empty() || r.evidence.is_none() || !r.held_out)
    {
        attribution = Attribution::Weak;
    }
    put(
        store,
        &evaluator.id,
        FeedbackBody::Evaluation {
            intervention: r.intervention,
            evaluator: evaluator.id.clone(),
            verdict: r.verdict,
            evidence: r.evidence,
            attribution,
            confounders: r.confounders,
            confounders_changed: changed,
            held_out: r.held_out,
            model_confidence: r.model_confidence,
        },
        now,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityLevel {
    Low,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionRefusal {
    NotACandidate(&'static str),
    /// An independent evaluation failed.
    Failed,
    NoIndependentEvaluation,
    /// Only a model's confidence, or an evaluation without evidence, supports it.
    ModelConfidenceOnly,
    /// Evidence exists but attribution is unknown or weak, or not held out.
    WeakAttribution,
}

impl std::fmt::Display for PromotionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromotionRefusal::NotACandidate(s) => write!(f, "the intervention is {s}"),
            PromotionRefusal::Failed => write!(f, "an independent evaluation failed"),
            PromotionRefusal::NoIndependentEvaluation => {
                write!(f, "no independent passing evaluation")
            }
            PromotionRefusal::ModelConfidenceOnly => {
                write!(
                    f,
                    "only model confidence supports it; that is not an acceptance signal"
                )
            }
            PromotionRefusal::WeakAttribution => write!(
                f,
                "attribution is unknown or weak, or the evaluation was not held out"
            ),
        }
    }
}

/// Whether `evaluations` support promoting `doc` at `level`. Evaluations by
/// a generator of the change do not count. Model confidence never counts.
pub fn promotion_gate(
    doc: &InterventionDoc,
    evaluations: &[FeedbackRecord],
    level: AuthorityLevel,
) -> Result<(), PromotionRefusal> {
    if doc.status != InterventionStatus::Candidate {
        return Err(PromotionRefusal::NotACandidate(doc.status.name()));
    }
    let generators = doc.generators(None);
    let mut independent = Vec::new();
    for e in evaluations {
        let FeedbackBody::Evaluation {
            intervention,
            evaluator,
            verdict,
            evidence,
            attribution,
            held_out,
            ..
        } = &e.body
        else {
            continue;
        };
        if *intervention != doc.id || generators.contains(evaluator) {
            continue;
        }
        independent.push((*verdict, evidence.is_some(), *attribution, *held_out));
    }
    if independent.iter().any(|(v, ..)| *v == Verdict::Fail) {
        return Err(PromotionRefusal::Failed);
    }
    let passes: Vec<_> = independent
        .iter()
        .filter(|(v, ..)| *v == Verdict::Pass)
        .collect();
    if passes.is_empty() {
        return Err(PromotionRefusal::NoIndependentEvaluation);
    }
    if level == AuthorityLevel::Low {
        return Ok(());
    }
    if !passes.iter().any(|(_, has_evidence, ..)| *has_evidence) {
        return Err(PromotionRefusal::ModelConfidenceOnly);
    }
    if passes
        .iter()
        .any(|(_, ev, attribution, held)| *ev && *held && *attribution == Attribution::Supported)
    {
        Ok(())
    } else {
        Err(PromotionRefusal::WeakAttribution)
    }
}

/// Record that an accepted proposal promoted the intervention.
pub fn mark_promoted(
    store: &NamespaceStore,
    actor: &Principal,
    id: &str,
    expected_revision: &str,
    proposal: &ProposalDoc,
) -> Result<InterventionDoc, FeedbackError> {
    authed(actor)?;
    let doc = candidate_at(store, id, expected_revision)?;
    if proposal.status() != ProposalStatus::Accepted
        || doc.proposal.as_ref() != Some(&proposal.envelope.proposal_id)
    {
        return Err(FeedbackError::ProposalMismatch);
    }
    let mut next = doc.clone();
    next.sequence += 1;
    next.status = InterventionStatus::Promoted {
        proposal: proposal.envelope.proposal_id.clone(),
    };
    write_intervention(
        store,
        &next,
        Some(doc.revision_name()),
        &actor.id,
        "intervention-promoted",
    )?;
    Ok(next)
}

fn candidate_at(
    store: &NamespaceStore,
    id: &str,
    expected_revision: &str,
) -> Result<InterventionDoc, FeedbackError> {
    let doc = load_intervention(store, id)?;
    if doc.revision_name() != expected_revision {
        return Err(FeedbackError::StaleIntervention {
            saw: expected_revision.to_string(),
            head: doc.revision_name(),
        });
    }
    if !matches!(
        doc.status,
        InterventionStatus::Candidate | InterventionStatus::Promoted { .. }
    ) {
        return Err(FeedbackError::NotACandidate(doc.status.name().to_string()));
    }
    Ok(doc)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    Withdraw,
    SupersedeBy(String),
}

/// A failed intervention is withdrawn or superseded, as a new revision, and
/// its affected consumers' derived views are invalidated. It restores
/// nothing: use [`rollback_plan`] to see which baseline revisions may return.
pub fn fail_intervention(
    store: &NamespaceStore,
    actor: &Principal,
    id: &str,
    expected_revision: &str,
    evaluations: &[FeedbackRecord],
    disposition: Disposition,
    now: u64,
) -> Result<InterventionDoc, FeedbackError> {
    authed(actor)?;
    let _ = now;
    let doc = candidate_at(store, id, expected_revision)?;
    let proposal_submitter = match &doc.proposal {
        Some(p) => load_proposal(store, p)
            .ok()
            .map(|d: ProposalDoc| d.submitter),
        None => None,
    };
    let generators = doc.generators(proposal_submitter.as_deref());
    let failing = evaluations.iter().any(|e| match &e.body {
        FeedbackBody::Evaluation {
            intervention,
            evaluator,
            verdict,
            ..
        } => {
            *intervention == doc.id
                && !generators.contains(evaluator)
                && (*verdict == Verdict::Fail
                    || (*verdict == Verdict::Inconclusive && doc.withdrawal.on_inconclusive))
        }
        _ => false,
    });
    if !failing {
        return Err(FeedbackError::NoFailingEvaluation);
    }
    if let Disposition::SupersedeBy(by) = &disposition {
        let other = load_intervention(store, by)?;
        if other.id == doc.id {
            return Err(FeedbackError::ProposalMismatch);
        }
    }
    let mut next = doc.clone();
    next.sequence += 1;
    next.status = match disposition {
        Disposition::Withdraw => InterventionStatus::Withdrawn {
            reason: "failed independent evaluation".into(),
        },
        Disposition::SupersedeBy(by) => InterventionStatus::Superseded {
            by,
            reason: "failed independent evaluation".into(),
        },
    };
    next.invalidated_consumers = doc.affected_consumers.clone();
    next.baseline_restored = false;
    write_intervention(
        store,
        &next,
        Some(doc.revision_name()),
        &actor.id,
        "intervention-failed",
    )?;
    Ok(next)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackPlan {
    /// Baseline revisions that were never revoked and may be brought back by a
    /// new, authorized proposal.
    pub may_return: Vec<BaselineRef>,
    /// Revoked baseline revisions: never restored.
    pub refused: Vec<BaselineRef>,
    /// Restoring anything is a new proposal. A withdrawal does not do it.
    pub requires_new_proposal: bool,
}

/// What a failed intervention may fall back to. A baseline revision that was
/// revoked stays revoked, even if it measured better.
pub fn rollback_plan(doc: &InterventionDoc, revoked: &BTreeSet<String>) -> RollbackPlan {
    let (refused, may_return): (Vec<_>, Vec<_>) = doc
        .baseline
        .iter()
        .cloned()
        .partition(|b| revoked.contains(&b.revision));
    RollbackPlan {
        may_return,
        refused,
        requires_new_proposal: true,
    }
}
