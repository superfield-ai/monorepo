//! Applicable policy resolution for one support case
//! (`docs/contextctl/architecture.md` §11.3).
//!
//! The support application supplies the authoritative case inputs: product,
//! version, entitlement, audience and effective time. [`resolve`] decides a
//! topic from the required policy clauses before anything is explained:
//!
//! - Every required policy must be present at its declared revision and not
//!   revoked, and the clause set must fit its declared bound. Otherwise the
//!   result is [`Resolution::Unavailable`]: an incomplete set is never
//!   presented as a complete one.
//! - A clause's scope is three-valued. A case input the clause constrains and
//!   the case lacks is unknown. An unknown mandatory clause makes the topic
//!   [`Resolution::Handoff`]: unresolved applicability is not a default.
//! - An applicable exception removes the clauses it overrides. Of what is
//!   left, the mandatory clause of highest precedence decides; advisory
//!   clauses never decide. Mandatory clauses of equal precedence that
//!   disagree are a conflict and hand off, and no applicable mandatory
//!   clause hands off.
//!
//! [`check_explanation`] then holds a generated explanation to the resolved
//! decision: it must state that decision and cite every mandatory clause and
//! every applied exception. A citation list alone proves nothing, so an
//! explanation that cites real clauses and states another decision is refused.

use crate::schema::authority::Tri;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The authoritative inputs of one case, supplied by the support system.
/// `None` is "not known", never "any".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseContext {
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub entitlement: Option<String>,
    #[serde(default)]
    pub audience: Option<String>,
    /// Unix seconds the decision is made for.
    #[serde(default)]
    pub effective_time: Option<u64>,
}

/// Where a clause applies. An empty set leaves that dimension unconstrained.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseScope {
    #[serde(default)]
    pub products: BTreeSet<String>,
    #[serde(default)]
    pub versions: BTreeSet<String>,
    #[serde(default)]
    pub entitlements: BTreeSet<String>,
    #[serde(default)]
    pub audiences: BTreeSet<String>,
    #[serde(default)]
    pub effective_from: Option<u64>,
    #[serde(default)]
    pub effective_until: Option<u64>,
}

/// The structured decision a clause makes. Generated text never decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    Deny,
    /// The policy itself requires a person.
    Handoff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clause {
    pub id: String,
    pub policy: String,
    pub policy_revision: String,
    /// The decision point, such as `refund`.
    pub topic: String,
    pub decision: PolicyDecision,
    pub mandatory: bool,
    /// Higher wins.
    pub precedence: u32,
    /// Clause ids this clause overrides when it applies. Non-empty marks an
    /// exception.
    #[serde(default)]
    pub overrides: BTreeSet<String>,
    #[serde(default)]
    pub scope: ClauseScope,
    #[serde(default)]
    pub text: String,
}

/// A policy the support profile declares required for a topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredPolicy {
    pub policy: String,
    pub revision: String,
}

/// The current state of one policy as the store reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyState {
    pub revision: String,
    pub revoked: bool,
}

/// The declared support profile for one topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicProfile {
    pub topic: String,
    pub required: Vec<RequiredPolicy>,
    /// The most clauses a complete decision may need. More is unavailable,
    /// never a truncated answer.
    pub max_clauses: usize,
}

/// Why a topic hands off to a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandoffReason {
    /// Mandatory clauses depend on case inputs the support system did not supply.
    UnresolvedApplicability {
        clauses: Vec<String>,
        missing: Vec<String>,
    },
    /// Mandatory clauses of equal precedence disagree.
    Conflict { clauses: Vec<String> },
    /// No clause applies to this case.
    NoApplicableClause,
    /// The governing clause itself requires a person.
    PolicyRequiresHandoff { clause: String },
}

/// Why a topic cannot be decided at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnavailableReason {
    MissingPolicy {
        policy: String,
    },
    RevokedPolicy {
        policy: String,
        revision: String,
    },
    /// The store's current revision is not the one the profile requires.
    RevisionMismatch {
        policy: String,
        required: String,
        current: String,
    },
    /// A supplied clause names a revision other than the required one.
    StaleClause {
        clause: String,
        policy: String,
        revision: String,
    },
    OverBudget {
        clauses: usize,
        max: usize,
    },
}

/// A decided topic: the governing clause, the mandatory clauses behind it,
/// those it outranked, the exceptions applied and the exact policy
/// revisions used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub topic: String,
    pub decision: PolicyDecision,
    pub governing: String,
    /// Mandatory clauses that agree with the decision: an explanation must
    /// cite every one.
    pub mandatory: Vec<String>,
    /// Applicable mandatory clauses a higher precedence overrode.
    pub outranked: Vec<String>,
    pub exceptions: Vec<String>,
    pub policy_versions: BTreeMap<String, String>,
    pub context: CaseContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Resolution {
    Resolved(Resolved),
    Handoff(HandoffReason),
    Unavailable(UnavailableReason),
}

fn in_set(
    set: &BTreeSet<String>,
    value: &Option<String>,
    name: &str,
    missing: &mut Vec<String>,
) -> Tri {
    if set.is_empty() {
        return Tri::True;
    }
    match value {
        None => {
            missing.push(name.to_string());
            Tri::Unknown
        }
        Some(v) if set.contains(v) => Tri::True,
        Some(_) => Tri::False,
    }
}

/// Whether `scope` covers `ctx`, and which inputs it lacked.
pub fn scope_applies(scope: &ClauseScope, ctx: &CaseContext) -> (Tri, Vec<String>) {
    let mut missing = Vec::new();
    let mut parts = vec![
        in_set(&scope.products, &ctx.product, "product", &mut missing),
        in_set(&scope.versions, &ctx.version, "version", &mut missing),
        in_set(
            &scope.entitlements,
            &ctx.entitlement,
            "entitlement",
            &mut missing,
        ),
        in_set(&scope.audiences, &ctx.audience, "audience", &mut missing),
    ];
    if scope.effective_from.is_some() || scope.effective_until.is_some() {
        parts.push(match ctx.effective_time {
            None => {
                missing.push("effective_time".into());
                Tri::Unknown
            }
            Some(t) => {
                let after = scope.effective_from.is_none_or(|f| t >= f);
                let before = scope.effective_until.is_none_or(|u| t < u);
                if after && before {
                    Tri::True
                } else {
                    Tri::False
                }
            }
        });
    }
    let tri = if parts.contains(&Tri::False) {
        Tri::False
    } else if parts.contains(&Tri::Unknown) {
        Tri::Unknown
    } else {
        Tri::True
    };
    (tri, missing)
}

/// Resolve `profile.topic` for `ctx` from `clauses`, checked against the
/// store's `current` policy states.
pub fn resolve(
    profile: &TopicProfile,
    clauses: &[Clause],
    current: &BTreeMap<String, PolicyState>,
    ctx: &CaseContext,
) -> Resolution {
    let mut versions = BTreeMap::new();
    for req in &profile.required {
        let Some(state) = current.get(&req.policy) else {
            return Resolution::Unavailable(UnavailableReason::MissingPolicy {
                policy: req.policy.clone(),
            });
        };
        if state.revoked {
            return Resolution::Unavailable(UnavailableReason::RevokedPolicy {
                policy: req.policy.clone(),
                revision: state.revision.clone(),
            });
        }
        if state.revision != req.revision {
            return Resolution::Unavailable(UnavailableReason::RevisionMismatch {
                policy: req.policy.clone(),
                required: req.revision.clone(),
                current: state.revision.clone(),
            });
        }
        versions.insert(req.policy.clone(), req.revision.clone());
    }
    let topic: Vec<&Clause> = clauses
        .iter()
        .filter(|c| c.topic == profile.topic)
        .collect();
    for c in &topic {
        match versions.get(&c.policy) {
            Some(rev) if *rev == c.policy_revision => {}
            _ => {
                return Resolution::Unavailable(UnavailableReason::StaleClause {
                    clause: c.id.clone(),
                    policy: c.policy.clone(),
                    revision: c.policy_revision.clone(),
                })
            }
        }
    }
    if topic.len() > profile.max_clauses {
        return Resolution::Unavailable(UnavailableReason::OverBudget {
            clauses: topic.len(),
            max: profile.max_clauses,
        });
    }

    let mut applicable = Vec::new();
    let mut unknown_mandatory = Vec::new();
    let mut missing = BTreeSet::new();
    for c in &topic {
        let (tri, lacks) = scope_applies(&c.scope, ctx);
        match tri {
            Tri::True => applicable.push(*c),
            Tri::Unknown if c.mandatory || !c.overrides.is_empty() => {
                unknown_mandatory.push(c.id.clone());
                missing.extend(lacks);
            }
            _ => {}
        }
    }
    if !unknown_mandatory.is_empty() {
        return Resolution::Handoff(HandoffReason::UnresolvedApplicability {
            clauses: unknown_mandatory,
            missing: missing.into_iter().collect(),
        });
    }
    let overridden: BTreeSet<&str> = applicable
        .iter()
        .flat_map(|c| c.overrides.iter().map(String::as_str))
        .collect();
    let standing: Vec<&Clause> = applicable
        .into_iter()
        .filter(|c| !overridden.contains(c.id.as_str()))
        .collect();
    let exceptions: Vec<String> = standing
        .iter()
        .filter(|c| !c.overrides.is_empty())
        .map(|c| c.id.clone())
        .collect();
    // Advisory clauses never decide: a topic no mandatory clause settles is
    // not complete enough to answer.
    let binding: Vec<&Clause> = standing.iter().filter(|c| c.mandatory).copied().collect();
    let Some(top) = binding.iter().map(|c| c.precedence).max() else {
        return Resolution::Handoff(HandoffReason::NoApplicableClause);
    };
    let leaders: Vec<&Clause> = binding
        .iter()
        .filter(|c| c.precedence == top)
        .copied()
        .collect();
    let decisions: BTreeSet<PolicyDecision> = leaders.iter().map(|c| c.decision).collect();
    if decisions.len() > 1 {
        return Resolution::Handoff(HandoffReason::Conflict {
            clauses: leaders.iter().map(|c| c.id.clone()).collect(),
        });
    }
    let governing = leaders[0];
    if governing.decision == PolicyDecision::Handoff {
        return Resolution::Handoff(HandoffReason::PolicyRequiresHandoff {
            clause: governing.id.clone(),
        });
    }
    let (mandatory, outranked): (Vec<&Clause>, Vec<&Clause>) = binding
        .iter()
        .partition(|c| c.decision == governing.decision);
    Resolution::Resolved(Resolved {
        topic: profile.topic.clone(),
        decision: governing.decision,
        governing: governing.id.clone(),
        mandatory: mandatory.iter().map(|c| c.id.clone()).collect(),
        outranked: outranked.iter().map(|c| c.id.clone()).collect(),
        exceptions,
        policy_versions: versions,
        context: ctx.clone(),
    })
}

/// A generated explanation, as the consumer proposes to send it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    /// The decision the text states.
    pub states: PolicyDecision,
    pub cites: BTreeSet<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExplanationRefusal {
    /// The topic was not resolved; only the declared handoff or
    /// unavailable result may be returned.
    NotResolved,
    /// The text states another decision, whatever it cites.
    WrongDecision {
        resolved: PolicyDecision,
        stated: PolicyDecision,
    },
    /// Mandatory clauses or applied exceptions the text leaves out.
    Omits { clauses: Vec<String> },
}

/// Hold a generated explanation to the resolution it explains.
pub fn check_explanation(
    resolution: &Resolution,
    explanation: &Explanation,
) -> Result<(), ExplanationRefusal> {
    let Resolution::Resolved(r) = resolution else {
        return Err(ExplanationRefusal::NotResolved);
    };
    if explanation.states != r.decision {
        return Err(ExplanationRefusal::WrongDecision {
            resolved: r.decision,
            stated: explanation.states,
        });
    }
    let omitted: Vec<String> = r
        .mandatory
        .iter()
        .chain(r.exceptions.iter())
        .filter(|id| !explanation.cites.contains(*id))
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    if !omitted.is_empty() {
        return Err(ExplanationRefusal::Omits { clauses: omitted });
    }
    Ok(())
}
