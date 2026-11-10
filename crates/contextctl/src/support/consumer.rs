//! The consumer contract of the support profile
//! (`docs/contextctl/architecture.md` §11.3).
//!
//! Three rules:
//! - **Freshness before consequence.** [`check_before`] compares the policy
//!   revisions a resolution used with the store's current states. A
//!   consequential response or action on a changed or revoked policy must
//!   re-resolve; a consumer that cannot read current state hands off. Only an
//!   informational reply may run on what it holds, inside the exposure window
//!   the consumer declared.
//! - **The support system authorizes actions.** A passed check yields
//!   [`ActionEvidence`] and nothing more. [`perform_action`] asks the support
//!   system's [`ActionAuthorizer`], which makes its own final check against
//!   its action state, and records the policy versions the action ran under.
//!   Nothing here can mint an authorization.
//! - **Delivery is not adoption.** [`AdoptionLedger`] keeps what was
//!   delivered to a consumer apart from what the support system reports that
//!   consumer actually runs. Contextctl cannot revoke delivered text or
//!   certify that a model followed it.

use super::applicability::{PolicyState, Resolution, Resolved};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How much a reply or step can affect the customer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Consequence {
    Informational,
    ConsequentialResponse,
    Action,
}

/// The consumer's declared freshness contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessContract {
    /// How long an informational reply may run on a resolution without
    /// re-reading current state. Consequential steps get no window.
    pub informational_window_secs: u64,
}

/// What the store reported as current, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentRead {
    pub at: u64,
    pub policies: BTreeMap<String, PolicyState>,
}

/// The versions a check passed under: input to the support system's own
/// authorization, never an authorization itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionEvidence {
    pub topic: String,
    pub governing: String,
    pub policy_versions: BTreeMap<String, String>,
    pub checked_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "gate", rename_all = "snake_case")]
pub enum Gate {
    Proceed(ActionEvidence),
    /// A policy changed or was revoked since resolution: resolve again.
    Revalidate {
        changed: Vec<String>,
    },
    /// No decision may be acted on: hand the case to a person.
    Handoff {
        reason: String,
    },
}

fn evidence(r: &Resolved, at: u64) -> ActionEvidence {
    ActionEvidence {
        topic: r.topic.clone(),
        governing: r.governing.clone(),
        policy_versions: r.policy_versions.clone(),
        checked_at: at,
    }
}

/// The check a consumer must pass before a step of `consequence`.
/// `current` is `None` when the consumer could not read current state.
pub fn check_before(
    consequence: Consequence,
    resolution: &Resolution,
    resolved_at: u64,
    current: Option<&CurrentRead>,
    contract: &FreshnessContract,
    now: u64,
) -> Gate {
    let r = match resolution {
        Resolution::Resolved(r) => r,
        Resolution::Handoff(h) => {
            return Gate::Handoff {
                reason: format!("unresolved: {h:?}"),
            }
        }
        Resolution::Unavailable(u) => {
            return Gate::Handoff {
                reason: format!("unavailable: {u:?}"),
            }
        }
    };
    let Some(current) = current else {
        if consequence == Consequence::Informational
            && now.saturating_sub(resolved_at) <= contract.informational_window_secs
        {
            return Gate::Proceed(evidence(r, resolved_at));
        }
        return Gate::Handoff {
            reason: "current policy state could not be read".into(),
        };
    };
    let changed: Vec<String> = r
        .policy_versions
        .iter()
        .filter(|(p, rev)| {
            current
                .policies
                .get(*p)
                .is_none_or(|s| s.revoked || &s.revision != *rev)
        })
        .map(|(p, _)| p.clone())
        .collect();
    if changed.is_empty() {
        Gate::Proceed(evidence(r, current.at))
    } else {
        Gate::Revalidate { changed }
    }
}

/// An action the consumer proposes. The support system decides it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedAction {
    pub case_id: String,
    pub kind: String,
    pub evidence: ActionEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum AuthorizationDecision {
    Authorized { by: String },
    Refused { by: String, reason: String },
}

/// The support system's action owner. It runs its own final check against
/// its action state; contextctl only supplies the evidence.
pub trait ActionAuthorizer {
    fn authorize(&self, action: &ProposedAction) -> AuthorizationDecision;
}

/// What happened to one proposed action, with the versions it ran under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub case_id: String,
    pub kind: String,
    pub policy_versions: BTreeMap<String, String>,
    pub decision: AuthorizationDecision,
}

/// Pass a gate's evidence to the action owner. A gate that did not proceed
/// never reaches it.
pub fn perform_action(
    gate: &Gate,
    case_id: &str,
    kind: &str,
    owner: &dyn ActionAuthorizer,
) -> Result<ActionRecord, Gate> {
    let Gate::Proceed(evidence) = gate else {
        return Err(gate.clone());
    };
    let action = ProposedAction {
        case_id: case_id.into(),
        kind: kind.into(),
        evidence: evidence.clone(),
    };
    let decision = owner.authorize(&action);
    Ok(ActionRecord {
        case_id: case_id.into(),
        kind: kind.into(),
        policy_versions: evidence.policy_versions.clone(),
        decision,
    })
}

/// One consumer's standing for one policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AdoptionState {
    NotDelivered,
    /// Delivered, but the support system reports no adoption of it.
    DeliveredNotAdopted {
        delivered: String,
    },
    /// The consumer runs the current revision.
    Adopted {
        revision: String,
        at: u64,
    },
    /// The consumer runs an older revision than the current one.
    AdoptedStale {
        adopted: String,
        current: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptionError {
    /// The support system reported adopting a revision never delivered.
    NotDelivered {
        consumer: String,
        policy: String,
        revision: String,
    },
}

/// Delivery and adoption, kept apart per consumer and policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionLedger {
    delivered: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    adopted: BTreeMap<String, BTreeMap<String, (String, u64)>>,
}

impl AdoptionLedger {
    pub fn record_delivery(&mut self, consumer: &str, policy: &str, revision: &str) {
        let revs = self
            .delivered
            .entry(consumer.into())
            .or_default()
            .entry(policy.into())
            .or_default();
        if !revs.iter().any(|r| r == revision) {
            revs.push(revision.into());
        }
    }

    /// The support system's report that `consumer` now runs `revision`.
    pub fn record_adoption(
        &mut self,
        consumer: &str,
        policy: &str,
        revision: &str,
        at: u64,
    ) -> Result<(), AdoptionError> {
        let delivered = self
            .delivered
            .get(consumer)
            .and_then(|p| p.get(policy))
            .is_some_and(|revs| revs.iter().any(|r| r == revision));
        if !delivered {
            return Err(AdoptionError::NotDelivered {
                consumer: consumer.into(),
                policy: policy.into(),
                revision: revision.into(),
            });
        }
        self.adopted
            .entry(consumer.into())
            .or_default()
            .insert(policy.into(), (revision.into(), at));
        Ok(())
    }

    pub fn state(&self, consumer: &str, policy: &str, current: &str) -> AdoptionState {
        if let Some((rev, at)) = self.adopted.get(consumer).and_then(|p| p.get(policy)) {
            return if rev == current {
                AdoptionState::Adopted {
                    revision: rev.clone(),
                    at: *at,
                }
            } else {
                AdoptionState::AdoptedStale {
                    adopted: rev.clone(),
                    current: current.into(),
                }
            };
        }
        match self
            .delivered
            .get(consumer)
            .and_then(|p| p.get(policy))
            .and_then(|revs| revs.last())
        {
            Some(rev) => AdoptionState::DeliveredNotAdopted {
                delivered: rev.clone(),
            },
            None => AdoptionState::NotDelivered,
        }
    }
}
