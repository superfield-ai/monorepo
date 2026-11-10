//! Authority, applicability and disclosure as pure functions
//! (`ctx-policy-applicability`; architecture §3.1, §10, §12.1).
//!
//! A policy's conditions compile to a restricted, typed, bounded predicate:
//! equality, set membership, time comparison, presence, and bounded logical
//! composition over *named authoritative attributes*. Nothing executes. The
//! attributes come from the service — the authenticated principal, the
//! record's applicability and the read snapshot's clock — never from a
//! caller's free text. Evaluation is three-valued: a missing required
//! attribute is `Unknown`, and `Unknown` cannot satisfy a required allow or
//! an applicability decision. Two mandatory rules that disagree produce a
//! conflict unless the policy names a resolution.
//!
//! Permissions are separate operations — submit, curate, accept, publish,
//! administer, declassify — each decided on its own. A human-controlled
//! transition is an [`ApprovalBinding`]: an independently authenticated human
//! principal bound to the exact proposal candidate and the exact policy
//! revision; imported approval strings are provenance, never approval.
//!
//! Disclosure envelopes are conservative intersections over the supplied
//! inputs. A generated citation is a claim about evidence use and cannot
//! widen an envelope; only an explicit, separately decided declassification
//! grant can.

use super::envelope::{Applicability, Disclosure, PolicyEnvelope, ProposalEnvelope};
use super::ids::{PolicyId, ProposalId, RevisionId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const POLICY_FORMAT_VERSION: u32 = 1;

/// The separately permitted operations (§3.1, §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Submit,
    Curate,
    Accept,
    Publish,
    Administer,
    Declassify,
}

impl Operation {
    pub const ALL: &[Operation] = &[
        Operation::Submit,
        Operation::Curate,
        Operation::Accept,
        Operation::Publish,
        Operation::Administer,
        Operation::Declassify,
    ];
}

/// A typed attribute value. Strings, integers (times are unix seconds) and
/// sets of strings; nothing else is representable, so nothing else can be
/// compared.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttributeValue {
    Text(String),
    Int(i64),
    Set(BTreeSet<String>),
}

/// Who is acting, as authenticated by the service (flowd) — never a label a
/// caller wrote into a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: String,
    pub kind: PrincipalKind,
    #[serde(default)]
    pub roles: BTreeSet<String>,
    #[serde(default)]
    pub entitlements: BTreeSet<String>,
    /// `true` only when this principal was authenticated for the present
    /// request. An imported or historical identity is never authenticated.
    pub authenticated: bool,
    /// The authenticated session that proves the identity, when there is one.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Human,
    Agent,
    Service,
}

impl Principal {
    /// A principal reconstructed from imported author/approval metadata:
    /// historical provenance, so never authenticated (§12.1).
    pub fn imported(id: impl Into<String>, kind: PrincipalKind) -> Self {
        Principal {
            id: id.into(),
            kind,
            roles: BTreeSet::new(),
            entitlements: BTreeSet::new(),
            authenticated: false,
            session_id: None,
        }
    }
}

/// The attribute names a predicate may reference, and only these.
pub const ATTRIBUTE_NAMES: &[&str] = &[
    "principal.id",
    "principal.kind",
    "principal.roles",
    "principal.entitlements",
    "principal.authenticated",
    "applicability.repository",
    "applicability.commit",
    "applicability.product_tier",
    "applicability.environment",
    "applicability.effective_from",
    "applicability.effective_until",
    "time.effective",
    "time.publication",
];

/// The authoritative attribute set a decision is made over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attributes(pub BTreeMap<String, AttributeValue>);

impl Attributes {
    /// Build from the authenticated principal, a record's applicability and
    /// the two clocks §3.1 keeps apart. Absent fields stay absent: a
    /// predicate over them evaluates to `Unknown`.
    pub fn from_context(
        principal: &Principal,
        applicability: &Applicability,
        effective_time: Option<u64>,
        publication_time: Option<u64>,
    ) -> Self {
        let mut m = BTreeMap::new();
        m.insert(
            "principal.id".into(),
            AttributeValue::Text(principal.id.clone()),
        );
        m.insert(
            "principal.kind".into(),
            AttributeValue::Text(
                match principal.kind {
                    PrincipalKind::Human => "human",
                    PrincipalKind::Agent => "agent",
                    PrincipalKind::Service => "service",
                }
                .into(),
            ),
        );
        m.insert(
            "principal.roles".into(),
            AttributeValue::Set(principal.roles.clone()),
        );
        m.insert(
            "principal.entitlements".into(),
            AttributeValue::Set(principal.entitlements.clone()),
        );
        m.insert(
            "principal.authenticated".into(),
            AttributeValue::Text(
                if principal.authenticated {
                    "true"
                } else {
                    "false"
                }
                .into(),
            ),
        );
        let text = |k: &str, v: &Option<String>, m: &mut BTreeMap<String, AttributeValue>| {
            if let Some(v) = v {
                m.insert(k.into(), AttributeValue::Text(v.clone()));
            }
        };
        text(
            "applicability.repository",
            &applicability.repository,
            &mut m,
        );
        text("applicability.commit", &applicability.commit, &mut m);
        text(
            "applicability.product_tier",
            &applicability.product_tier,
            &mut m,
        );
        text(
            "applicability.environment",
            &applicability.environment,
            &mut m,
        );
        for (dep, version) in &applicability.dependency_versions {
            m.insert(
                format!("applicability.dependency.{dep}"),
                AttributeValue::Text(version.clone()),
            );
        }
        if let Some(t) = applicability.effective_from {
            m.insert(
                "applicability.effective_from".into(),
                AttributeValue::Int(t as i64),
            );
        }
        if let Some(t) = applicability.effective_until {
            m.insert(
                "applicability.effective_until".into(),
                AttributeValue::Int(t as i64),
            );
        }
        if let Some(t) = effective_time {
            m.insert("time.effective".into(), AttributeValue::Int(t as i64));
        }
        if let Some(t) = publication_time {
            m.insert("time.publication".into(), AttributeValue::Int(t as i64));
        }
        Attributes(m)
    }

    pub fn get(&self, name: &str) -> Option<&AttributeValue> {
        self.0.get(name)
    }
}

/// Three-valued truth: a missing input is not false, it is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tri {
    True,
    False,
    Unknown,
}

impl Tri {
    fn not(self) -> Tri {
        match self {
            Tri::True => Tri::False,
            Tri::False => Tri::True,
            Tri::Unknown => Tri::Unknown,
        }
    }
    fn and(self, other: Tri) -> Tri {
        match (self, other) {
            (Tri::False, _) | (_, Tri::False) => Tri::False,
            (Tri::True, Tri::True) => Tri::True,
            _ => Tri::Unknown,
        }
    }
    fn or(self, other: Tri) -> Tri {
        match (self, other) {
            (Tri::True, _) | (_, Tri::True) => Tri::True,
            (Tri::False, Tri::False) => Tri::False,
            _ => Tri::Unknown,
        }
    }
}

/// The restricted predicate language of §3.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Predicate {
    Eq {
        attr: String,
        value: AttributeValue,
    },
    In {
        attr: String,
        values: BTreeSet<String>,
    },
    /// The attribute (a time or a set-free integer) is at or before `value`.
    AtOrBefore {
        attr: String,
        value: i64,
    },
    /// The attribute is at or after `value`.
    AtOrAfter {
        attr: String,
        value: i64,
    },
    /// The attribute is present at all.
    Present {
        attr: String,
    },
    Not {
        of: Box<Predicate>,
    },
    All {
        of: Vec<Predicate>,
    },
    Any {
        of: Vec<Predicate>,
    },
}

/// Bounds every compiled predicate must respect; a policy that needs more
/// is not a policy this validator runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredicateLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl Default for PredicateLimits {
    fn default() -> Self {
        PredicateLimits {
            max_depth: 8,
            max_nodes: 64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    UnsupportedFormat {
        version: u32,
        supported: u32,
    },
    UnknownAttribute {
        rule: String,
        attr: String,
    },
    TooDeep {
        rule: String,
        depth: usize,
        limit: usize,
    },
    TooLarge {
        rule: String,
        nodes: usize,
        limit: usize,
    },
    EmptyComposition {
        rule: String,
    },
    DuplicateRule(String),
    NoOperations(String),
    Malformed(String),
    /// Something that is not a predicate: scripts, references, arithmetic.
    NotAPredicate {
        rule: String,
        found: String,
    },
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyError::UnsupportedFormat { version, supported } => {
                write!(f, "policy format {version} is not {supported}")
            }
            PolicyError::UnknownAttribute { rule, attr } => write!(
                f,
                "rule {rule}: {attr:?} is not an authoritative attribute (known: {})",
                ATTRIBUTE_NAMES.join(", ")
            ),
            PolicyError::TooDeep { rule, depth, limit } => {
                write!(f, "rule {rule}: predicate depth {depth} exceeds {limit}")
            }
            PolicyError::TooLarge { rule, nodes, limit } => {
                write!(f, "rule {rule}: predicate has {nodes} nodes, over {limit}")
            }
            PolicyError::EmptyComposition { rule } => {
                write!(f, "rule {rule}: a composition with no operands decides nothing")
            }
            PolicyError::DuplicateRule(id) => write!(f, "rule {id} appears twice"),
            PolicyError::NoOperations(id) => write!(f, "rule {id} names no operation"),
            PolicyError::Malformed(why) => write!(f, "policy rules are malformed: {why}"),
            PolicyError::NotAPredicate { rule, found } => write!(
                f,
                "rule {rule}: {found} is not a predicate; scripts and references cannot run inside the validator"
            ),
        }
    }
}

impl std::error::Error for PolicyError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    Deny,
}

/// How two mandatory rules that disagree are settled; absent means conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    DenyWins,
    AllowWins,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: String,
    pub effect: Effect,
    /// A mandatory rule participates in conflict detection and makes
    /// `Unknown` a refusal; an advisory one only adds an allow or deny.
    #[serde(default)]
    pub mandatory: bool,
    pub operations: BTreeSet<Operation>,
    pub when: Predicate,
}

/// The rules of one [`PolicyEnvelope`], parsed and validated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDocument {
    pub format_version: u32,
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
    #[serde(default)]
    pub conflict_resolution: Option<ConflictResolution>,
}

/// A compiled policy: validated rules bound to the envelope's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPolicy {
    pub policy_id: PolicyId,
    pub policy_revision: RevisionId,
    pub document: PolicyDocument,
}

fn walk(
    p: &Predicate,
    depth: usize,
    nodes: &mut usize,
    max_depth: &mut usize,
) -> Result<(), &'static str> {
    *nodes += 1;
    if depth > *max_depth {
        *max_depth = depth;
    }
    match p {
        Predicate::Not { of } => walk(of, depth + 1, nodes, max_depth),
        Predicate::All { of } | Predicate::Any { of } => {
            if of.is_empty() {
                return Err("empty");
            }
            of.iter()
                .try_for_each(|q| walk(q, depth + 1, nodes, max_depth))
        }
        _ => Ok(()),
    }
}

fn attributes_of<'a>(p: &'a Predicate, out: &mut Vec<&'a str>) {
    match p {
        Predicate::Eq { attr, .. }
        | Predicate::In { attr, .. }
        | Predicate::AtOrBefore { attr, .. }
        | Predicate::AtOrAfter { attr, .. }
        | Predicate::Present { attr } => out.push(attr),
        Predicate::Not { of } => attributes_of(of, out),
        Predicate::All { of } | Predicate::Any { of } => {
            of.iter().for_each(|q| attributes_of(q, out))
        }
    }
}

fn known_attribute(attr: &str) -> bool {
    ATTRIBUTE_NAMES.contains(&attr) || attr.starts_with("applicability.dependency.")
}

/// Compile a policy envelope's `rules` into a validated document.
pub fn compile(
    policy: &PolicyEnvelope,
    limits: PredicateLimits,
) -> Result<CompiledPolicy, PolicyError> {
    if let Some(found) = policy
        .rules
        .get("script")
        .or_else(|| policy.rules.get("exec"))
    {
        return Err(PolicyError::NotAPredicate {
            rule: "(document)".into(),
            found: found.to_string(),
        });
    }
    let document: PolicyDocument = serde_json::from_value(policy.rules.clone())
        .map_err(|e| PolicyError::Malformed(e.to_string()))?;
    if document.format_version != POLICY_FORMAT_VERSION {
        return Err(PolicyError::UnsupportedFormat {
            version: document.format_version,
            supported: POLICY_FORMAT_VERSION,
        });
    }
    let mut seen = BTreeSet::new();
    for rule in &document.rules {
        if !seen.insert(rule.id.clone()) {
            return Err(PolicyError::DuplicateRule(rule.id.clone()));
        }
        if rule.operations.is_empty() {
            return Err(PolicyError::NoOperations(rule.id.clone()));
        }
        let mut nodes = 0;
        let mut depth = 0;
        walk(&rule.when, 1, &mut nodes, &mut depth).map_err(|_| PolicyError::EmptyComposition {
            rule: rule.id.clone(),
        })?;
        if depth > limits.max_depth {
            return Err(PolicyError::TooDeep {
                rule: rule.id.clone(),
                depth,
                limit: limits.max_depth,
            });
        }
        if nodes > limits.max_nodes {
            return Err(PolicyError::TooLarge {
                rule: rule.id.clone(),
                nodes,
                limit: limits.max_nodes,
            });
        }
        let mut attrs = Vec::new();
        attributes_of(&rule.when, &mut attrs);
        if let Some(bad) = attrs.iter().find(|a| !known_attribute(a)) {
            return Err(PolicyError::UnknownAttribute {
                rule: rule.id.clone(),
                attr: bad.to_string(),
            });
        }
    }
    Ok(CompiledPolicy {
        policy_id: policy.policy_id.clone(),
        policy_revision: policy.policy_revision.clone(),
        document,
    })
}

/// Evaluate a predicate over the attributes, three-valued.
pub fn evaluate(p: &Predicate, attrs: &Attributes) -> Tri {
    match p {
        Predicate::Present { attr } => {
            if attrs.get(attr).is_some() {
                Tri::True
            } else {
                Tri::False
            }
        }
        Predicate::Eq { attr, value } => match attrs.get(attr) {
            None => Tri::Unknown,
            Some(v) => {
                if v == value {
                    Tri::True
                } else {
                    Tri::False
                }
            }
        },
        Predicate::In { attr, values } => match attrs.get(attr) {
            None => Tri::Unknown,
            Some(AttributeValue::Text(t)) => {
                if values.contains(t) {
                    Tri::True
                } else {
                    Tri::False
                }
            }
            Some(AttributeValue::Set(s)) => {
                if s.iter().any(|x| values.contains(x)) {
                    Tri::True
                } else {
                    Tri::False
                }
            }
            Some(AttributeValue::Int(i)) => {
                if values.contains(&i.to_string()) {
                    Tri::True
                } else {
                    Tri::False
                }
            }
        },
        Predicate::AtOrBefore { attr, value } => match attrs.get(attr) {
            Some(AttributeValue::Int(i)) => {
                if i <= value {
                    Tri::True
                } else {
                    Tri::False
                }
            }
            _ => Tri::Unknown,
        },
        Predicate::AtOrAfter { attr, value } => match attrs.get(attr) {
            Some(AttributeValue::Int(i)) => {
                if i >= value {
                    Tri::True
                } else {
                    Tri::False
                }
            }
            _ => Tri::Unknown,
        },
        Predicate::Not { of } => evaluate(of, attrs).not(),
        Predicate::All { of } => of
            .iter()
            .fold(Tri::True, |acc, q| acc.and(evaluate(q, attrs))),
        Predicate::Any { of } => of
            .iter()
            .fold(Tri::False, |acc, q| acc.or(evaluate(q, attrs))),
    }
}

/// The outcome of asking a policy about one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Allow,
    Deny,
    /// A required input was missing: not a yes.
    Unknown,
    /// Mandatory rules disagree and the policy names no resolution.
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub operation: Operation,
    pub outcome: Outcome,
    pub matched_rules: Vec<String>,
    pub unknown_rules: Vec<String>,
}

impl Decision {
    pub fn permits(&self) -> bool {
        self.outcome == Outcome::Allow
    }
}

/// Decide `operation` under `policy` for `attrs`. Default deny: with no
/// rule allowing it, the answer is deny. A mandatory rule that evaluates to
/// unknown makes the whole decision unknown. Mandatory allow and mandatory
/// deny both true is a conflict unless the document resolves it.
pub fn decide(policy: &CompiledPolicy, operation: Operation, attrs: &Attributes) -> Decision {
    let mut matched = Vec::new();
    let mut unknown = Vec::new();
    let mut mandatory_allow = false;
    let mut mandatory_deny = false;
    let mut advisory_allow = false;
    let mut advisory_deny = false;
    for rule in policy
        .document
        .rules
        .iter()
        .filter(|r| r.operations.contains(&operation))
    {
        match evaluate(&rule.when, attrs) {
            Tri::True => {
                matched.push(rule.id.clone());
                match (rule.mandatory, rule.effect) {
                    (true, Effect::Allow) => mandatory_allow = true,
                    (true, Effect::Deny) => mandatory_deny = true,
                    (false, Effect::Allow) => advisory_allow = true,
                    (false, Effect::Deny) => advisory_deny = true,
                }
            }
            Tri::Unknown => {
                unknown.push(rule.id.clone());
                if rule.mandatory {
                    return Decision {
                        operation,
                        outcome: Outcome::Unknown,
                        matched_rules: matched,
                        unknown_rules: unknown,
                    };
                }
            }
            Tri::False => {}
        }
    }
    let outcome = if mandatory_allow && mandatory_deny {
        match policy.document.conflict_resolution {
            Some(ConflictResolution::DenyWins) => Outcome::Deny,
            Some(ConflictResolution::AllowWins) => Outcome::Allow,
            None => Outcome::Conflict,
        }
    } else if mandatory_deny || (!mandatory_allow && advisory_deny) {
        Outcome::Deny
    } else if mandatory_allow || advisory_allow {
        Outcome::Allow
    } else {
        Outcome::Deny
    };
    Decision {
        operation,
        outcome,
        matched_rules: matched,
        unknown_rules: unknown,
    }
}

/// Whether a record applies at the read snapshot: every constraint the
/// record declares must hold; a constraint whose attribute is absent is
/// unknown, and unknown does not apply.
pub fn applies(applicability: &Applicability, attrs: &Attributes) -> Tri {
    let mut parts = Vec::new();
    if let Some(repo) = &applicability.repository {
        parts.push(Predicate::Eq {
            attr: "applicability.repository".into(),
            value: AttributeValue::Text(repo.clone()),
        });
    }
    if let Some(commit) = &applicability.commit {
        parts.push(Predicate::Eq {
            attr: "applicability.commit".into(),
            value: AttributeValue::Text(commit.clone()),
        });
    }
    if let Some(tier) = &applicability.product_tier {
        parts.push(Predicate::Eq {
            attr: "applicability.product_tier".into(),
            value: AttributeValue::Text(tier.clone()),
        });
    }
    if let Some(env) = &applicability.environment {
        parts.push(Predicate::Eq {
            attr: "applicability.environment".into(),
            value: AttributeValue::Text(env.clone()),
        });
    }
    for (dep, version) in &applicability.dependency_versions {
        parts.push(Predicate::Eq {
            attr: format!("applicability.dependency.{dep}"),
            value: AttributeValue::Text(version.clone()),
        });
    }
    if let Some(from) = applicability.effective_from {
        parts.push(Predicate::AtOrAfter {
            attr: "time.effective".into(),
            value: from as i64,
        });
    }
    if let Some(until) = applicability.effective_until {
        parts.push(Predicate::AtOrBefore {
            attr: "time.effective".into(),
            value: until as i64,
        });
    }
    if parts.is_empty() {
        return Tri::True;
    }
    evaluate(&Predicate::All { of: parts }, attrs)
}

// --- Human-controlled transitions -------------------------------------

/// An approval of exactly one proposal candidate under exactly one policy
/// revision, by an independently authenticated human principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalBinding {
    pub approver: Principal,
    pub proposal_id: ProposalId,
    /// The candidate digest the approver saw.
    pub candidate_digest: super::envelope::Digest,
    pub policy_id: PolicyId,
    pub policy_revision: RevisionId,
    pub approved_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityError {
    ApproverNotAuthenticated {
        approver: String,
    },
    ApproverNotHuman {
        approver: String,
    },
    ApproverIsSubmitter {
        approver: String,
    },
    ApproverNotPresent {
        approver: String,
    },
    ProposalMismatch {
        bound: String,
        actual: String,
    },
    CandidateMismatch {
        bound: String,
        actual: String,
    },
    PolicyMismatch {
        bound: String,
        actual: String,
    },
    ApprovalNotPermitted {
        approver: String,
        outcome: Outcome,
    },
    /// An approval named only in the proposal's imported metadata.
    ImportedApprovalIgnored {
        approver: String,
    },
    AudienceWidened {
        attempted: BTreeSet<String>,
        permitted: BTreeSet<String>,
    },
    DeclassificationNotPermitted {
        outcome: Outcome,
    },
}

impl std::fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthorityError::ApproverNotAuthenticated { approver } => write!(
                f,
                "approver {approver} is not authenticated for this request; imported or historical identity is provenance, not approval"
            ),
            AuthorityError::ApproverNotHuman { approver } => {
                write!(f, "approver {approver} is not a human principal")
            }
            AuthorityError::ApproverIsSubmitter { approver } => {
                write!(f, "approver {approver} submitted the proposal; approval must be independent")
            }
            AuthorityError::ApproverNotPresent { approver } => write!(
                f,
                "approver {approver} is not among the principals authenticated for this transition"
            ),
            AuthorityError::ProposalMismatch { bound, actual } => {
                write!(f, "approval is bound to proposal {bound}, not {actual}")
            }
            AuthorityError::CandidateMismatch { bound, actual } => {
                write!(f, "approval is bound to candidate {bound}, not {actual}")
            }
            AuthorityError::PolicyMismatch { bound, actual } => {
                write!(f, "approval is bound to policy revision {bound}, not {actual}")
            }
            AuthorityError::ApprovalNotPermitted { approver, outcome } => {
                write!(f, "policy does not permit {approver} to accept: {outcome:?}")
            }
            AuthorityError::ImportedApprovalIgnored { approver } => write!(
                f,
                "{approver} appears only in imported approval metadata, which establishes no present identity"
            ),
            AuthorityError::AudienceWidened { attempted, permitted } => write!(
                f,
                "output audience {attempted:?} exceeds the inputs' envelope {permitted:?}; a citation cannot widen it"
            ),
            AuthorityError::DeclassificationNotPermitted { outcome } => {
                write!(f, "declassification is not permitted: {outcome:?}")
            }
        }
    }
}

impl std::error::Error for AuthorityError {}

/// Verify a human-controlled transition: `binding` approves `proposal`
/// under `policy`, with `authenticated` the principals the service
/// authenticated for this very request. Names in `proposal.approvals` count
/// for nothing on their own.
pub fn verify_approval(
    binding: &ApprovalBinding,
    proposal: &ProposalEnvelope,
    policy: &CompiledPolicy,
    authenticated: &[Principal],
    applicability: &Applicability,
    now: u64,
) -> Result<Decision, AuthorityError> {
    let approver = &binding.approver;
    if !approver.authenticated {
        return Err(AuthorityError::ApproverNotAuthenticated {
            approver: approver.id.clone(),
        });
    }
    if approver.kind != PrincipalKind::Human {
        return Err(AuthorityError::ApproverNotHuman {
            approver: approver.id.clone(),
        });
    }
    let present = authenticated
        .iter()
        .any(|p| p.authenticated && p.id == approver.id && p.session_id == approver.session_id);
    if !present {
        return Err(AuthorityError::ApproverNotPresent {
            approver: approver.id.clone(),
        });
    }
    if proposal.actor.as_deref() == Some(approver.id.as_str()) {
        return Err(AuthorityError::ApproverIsSubmitter {
            approver: approver.id.clone(),
        });
    }
    if binding.proposal_id != proposal.proposal_id {
        return Err(AuthorityError::ProposalMismatch {
            bound: format!("{:?}", binding.proposal_id),
            actual: format!("{:?}", proposal.proposal_id),
        });
    }
    if binding.candidate_digest != proposal.candidate_digest {
        return Err(AuthorityError::CandidateMismatch {
            bound: binding.candidate_digest.as_str().to_string(),
            actual: proposal.candidate_digest.as_str().to_string(),
        });
    }
    if binding.policy_id != policy.policy_id || binding.policy_revision != policy.policy_revision {
        return Err(AuthorityError::PolicyMismatch {
            bound: format!("{:?}@{:?}", binding.policy_id, binding.policy_revision),
            actual: format!("{:?}@{:?}", policy.policy_id, policy.policy_revision),
        });
    }
    let attrs = Attributes::from_context(approver, applicability, Some(now), Some(now));
    let decision = decide(policy, Operation::Accept, &attrs);
    if !decision.permits() {
        return Err(AuthorityError::ApprovalNotPermitted {
            approver: approver.id.clone(),
            outcome: decision.outcome,
        });
    }
    Ok(decision)
}

/// What an imported approval string is worth: an error naming it, so a
/// caller that tries to count it learns why it does not.
pub fn imported_approval(name: &str) -> AuthorityError {
    AuthorityError::ImportedApprovalIgnored {
        approver: name.to_string(),
    }
}

// --- Disclosure envelopes ---------------------------------------------

/// The conservative envelope over supplied inputs: the audiences every
/// input permits, and every restricted citation any input carries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisclosureEnvelope {
    pub audiences: BTreeSet<String>,
    pub restricted_citations: Vec<super::ids::Scoped<RevisionId>>,
    /// How many inputs were supplied; an envelope over none permits nothing.
    pub inputs: usize,
}

/// Intersect the inputs' permissions. No inputs: no audience.
pub fn disclosure_envelope(inputs: &[&Disclosure]) -> DisclosureEnvelope {
    let mut iter = inputs.iter();
    let Some(first) = iter.next() else {
        return DisclosureEnvelope::default();
    };
    let mut audiences = first.audiences.clone();
    let mut citations = first.restricted_citations.clone();
    for d in iter {
        audiences = audiences.intersection(&d.audiences).cloned().collect();
        for c in &d.restricted_citations {
            if !citations.contains(c) {
                citations.push(c.clone());
            }
        }
    }
    DisclosureEnvelope {
        audiences,
        restricted_citations: citations,
        inputs: inputs.len(),
    }
}

/// A separately authorized widening of an envelope: decided under the
/// policy's `declassify` operation for an authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclassificationGrant {
    pub by: Principal,
    pub policy_id: PolicyId,
    pub policy_revision: RevisionId,
    pub added_audiences: BTreeSet<String>,
}

/// Check an output's declared disclosure against its inputs' envelope. A
/// citation list is never consulted: it is a claim, not a right. Only a
/// grant that the policy permits may add audiences.
pub fn check_output_disclosure(
    envelope: &DisclosureEnvelope,
    output: &Disclosure,
    grant: Option<(&DeclassificationGrant, &CompiledPolicy, &Applicability, u64)>,
) -> Result<BTreeSet<String>, AuthorityError> {
    let mut permitted = envelope.audiences.clone();
    if let Some((grant, policy, applicability, now)) = grant {
        if grant.policy_id != policy.policy_id || grant.policy_revision != policy.policy_revision {
            return Err(AuthorityError::PolicyMismatch {
                bound: format!("{:?}@{:?}", grant.policy_id, grant.policy_revision),
                actual: format!("{:?}@{:?}", policy.policy_id, policy.policy_revision),
            });
        }
        let attrs = Attributes::from_context(&grant.by, applicability, Some(now), Some(now));
        let decision = decide(policy, Operation::Declassify, &attrs);
        if !decision.permits() {
            return Err(AuthorityError::DeclassificationNotPermitted {
                outcome: decision.outcome,
            });
        }
        permitted.extend(grant.added_audiences.iter().cloned());
    }
    if !output.audiences.is_subset(&permitted) {
        return Err(AuthorityError::AudienceWidened {
            attempted: output.audiences.clone(),
            permitted,
        });
    }
    Ok(permitted)
}
