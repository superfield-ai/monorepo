//! The support challenge lifecycle (`docs/contextctl/architecture.md` §11.3).
//!
//! A challenge links originating support cases to a claimed discrepancy in a
//! target record, with an owner, the target's authority, a deadline and the
//! external case-system reference. Its stages are kept apart on purpose:
//!
//! `Open` -> `Verified` -> `Accepted` -> `Published` -> `Delivered` ->
//! `OutcomeVerified`, or `Rejected` from any open stage.
//!
//! - *Verified* needs independent first-hand evidence. Copies, reports
//!   written from a consumed delivery, synthetic re-imports and unknown
//!   ancestry never count, and independent contradicting evidence holds the
//!   challenge open. This mirrors `contextctl-governance`'s evidence cluster
//!   for a crate flowd can link.
//! - *Accepted* needs an owner and an authenticated human holding the target
//!   authority's role, and the correction's audience must fit the disclosure
//!   envelope of every originating case. Cross-customer synthesis that would
//!   widen it needs a declassification grant the policy permits.
//! - *Delivered* means a production consumer received the published
//!   revision. A test channel is recorded and moves nothing.
//! - *OutcomeVerified* needs the support system's adoption report from a
//!   production consumer and a verifier who is not the owner.
//! - Recurrence after publication, delivery, verification or rejection
//!   reopens the challenge with a new generation.
//!
//! Nothing here runs. Investigation and refresh are queued as
//! [`SupportOp`]s, and a passed deadline yields an [`Escalation`]: flowd owns
//! both durably (`forge_flowd::context_support`).

use crate::schema::authority::{
    check_output_disclosure, disclosure_envelope, AuthorityError, CompiledPolicy,
    DeclassificationGrant, Principal, PrincipalKind,
};
use crate::schema::{Applicability, Disclosure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A support case that observed the discrepancy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginatingCase {
    pub case_id: String,
    /// The case in the external support system.
    pub external_ref: String,
    pub customer: String,
    pub observed_at: u64,
    pub disclosure: Disclosure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceOrigin {
    FirstHand { event: String },
    Copy { of: String },
    ConsumedDelivery { delivery: String },
    SyntheticReimport { of: String },
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stance {
    Supports,
    Contradicts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeEvidence {
    pub id: String,
    pub origin: EvidenceOrigin,
    pub stance: Stance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Stage {
    Open,
    Verified,
    Accepted {
        proposal: String,
    },
    Published {
        revision: String,
    },
    Delivered {
        revision: String,
    },
    OutcomeVerified {
        revision: String,
        by: String,
        at: u64,
    },
    Rejected {
        by: String,
        reason: String,
    },
}

impl Stage {
    pub fn name(&self) -> &'static str {
        match self {
            Stage::Open => "open",
            Stage::Verified => "verified",
            Stage::Accepted { .. } => "accepted",
            Stage::Published { .. } => "published",
            Stage::Delivered { .. } => "delivered",
            Stage::OutcomeVerified { .. } => "outcome_verified",
            Stage::Rejected { .. } => "rejected",
        }
    }

    pub fn is_closed(&self) -> bool {
        matches!(self, Stage::OutcomeVerified { .. } | Stage::Rejected { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub at: u64,
    pub from: String,
    pub to: String,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportOpKind {
    Investigate,
    Refresh,
}

/// Work a challenge needs, for flowd to run durably.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportOp {
    pub kind: SupportOpKind,
    pub challenge: String,
    pub target: String,
    /// Bumped on every reopening, so a reopened investigation is new work.
    pub generation: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escalation {
    pub challenge: String,
    pub to: String,
    pub stage: String,
    pub deadline: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChallengeError {
    WrongStage {
        expected: &'static str,
        found: &'static str,
    },
    InsufficientEvidence {
        independent: usize,
        required: usize,
        derivative: usize,
        unknown: usize,
    },
    Contradicted {
        events: Vec<String>,
    },
    NoOwner,
    NotTargetAuthority {
        principal: String,
        authority: String,
    },
    Disclosure(AuthorityError),
    RevisionMismatch {
        published: String,
        found: String,
    },
    NotProductionDelivered {
        consumer: String,
    },
    NoAdoption,
    VerifierNotIndependent {
        verifier: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub id: String,
    /// The record whose content is challenged.
    pub target: String,
    pub claim: String,
    pub owner: Option<String>,
    /// The role that accepts changes to the target.
    pub target_authority: String,
    pub deadline: u64,
    pub external_case_ref: String,
    pub cases: Vec<OriginatingCase>,
    pub evidence: Vec<ChallengeEvidence>,
    pub stage: Stage,
    pub generation: u32,
    pub reopened: u32,
    pub production_deliveries: BTreeSet<String>,
    pub test_deliveries: BTreeSet<String>,
    /// Consumer to the time the support system reported adoption.
    pub adoptions: BTreeMap<String, u64>,
    pub history: Vec<Transition>,
    escalated_for: Option<u64>,
    outbox: Vec<SupportOp>,
}

/// What opens a challenge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeSpec {
    pub id: String,
    pub target: String,
    pub claim: String,
    pub owner: Option<String>,
    pub target_authority: String,
    pub deadline: u64,
    pub external_case_ref: String,
    pub case: OriginatingCase,
}

impl Challenge {
    pub fn open(spec: ChallengeSpec, at: u64) -> Challenge {
        let mut c = Challenge {
            id: spec.id,
            target: spec.target,
            claim: spec.claim,
            owner: spec.owner,
            target_authority: spec.target_authority,
            deadline: spec.deadline,
            external_case_ref: spec.external_case_ref,
            cases: vec![spec.case],
            evidence: Vec::new(),
            stage: Stage::Open,
            generation: 0,
            reopened: 0,
            production_deliveries: BTreeSet::new(),
            test_deliveries: BTreeSet::new(),
            adoptions: BTreeMap::new(),
            history: Vec::new(),
            escalated_for: None,
            outbox: Vec::new(),
        };
        c.history.push(Transition {
            at,
            from: String::new(),
            to: "open".into(),
            note: "opened".into(),
        });
        c.queue(SupportOpKind::Investigate, &c.target.clone());
        c
    }

    fn queue(&mut self, kind: SupportOpKind, target: &str) {
        self.outbox.push(SupportOp {
            kind,
            challenge: self.id.clone(),
            target: target.into(),
            generation: self.generation,
        });
    }

    fn move_to(&mut self, stage: Stage, at: u64, note: &str) {
        self.history.push(Transition {
            at,
            from: self.stage.name().into(),
            to: stage.name().into(),
            note: note.into(),
        });
        self.stage = stage;
    }

    fn expect(&self, expected: &'static str) -> Result<(), ChallengeError> {
        if self.stage.name() == expected {
            Ok(())
        } else {
            Err(ChallengeError::WrongStage {
                expected,
                found: self.stage.name(),
            })
        }
    }

    /// The earliest observation among the originating cases.
    pub fn first_observed(&self) -> u64 {
        self.cases.iter().map(|c| c.observed_at).min().unwrap_or(0)
    }

    pub fn add_case(&mut self, case: OriginatingCase) {
        if !self.cases.iter().any(|c| c.case_id == case.case_id) {
            self.cases.push(case);
        }
    }

    pub fn add_evidence(&mut self, evidence: ChallengeEvidence) {
        if !self.evidence.iter().any(|e| e.id == evidence.id) {
            self.evidence.push(evidence);
        }
    }

    pub fn assign_owner(&mut self, owner: &str, deadline: u64, at: u64) {
        self.owner = Some(owner.into());
        self.deadline = deadline;
        self.history.push(Transition {
            at,
            from: self.stage.name().into(),
            to: self.stage.name().into(),
            note: format!("owner {owner}, deadline {deadline}"),
        });
    }

    /// Distinct first-hand events per stance.
    fn first_hand(&self, stance: Stance) -> BTreeSet<String> {
        self.evidence
            .iter()
            .filter(|e| e.stance == stance)
            .filter_map(|e| match &e.origin {
                EvidenceOrigin::FirstHand { event } => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    /// Verify the discrepancy from at least `required` independent events.
    pub fn verify(&mut self, required: usize, at: u64) -> Result<(), ChallengeError> {
        self.expect("open")?;
        let contradicting = self.first_hand(Stance::Contradicts);
        if !contradicting.is_empty() {
            return Err(ChallengeError::Contradicted {
                events: contradicting.into_iter().collect(),
            });
        }
        let independent = self.first_hand(Stance::Supports).len();
        if independent < required {
            let unknown = self
                .evidence
                .iter()
                .filter(|e| e.origin == EvidenceOrigin::Unknown)
                .count();
            let derivative = self
                .evidence
                .iter()
                .filter(|e| {
                    !matches!(
                        e.origin,
                        EvidenceOrigin::FirstHand { .. } | EvidenceOrigin::Unknown
                    )
                })
                .count();
            return Err(ChallengeError::InsufficientEvidence {
                independent,
                required,
                derivative,
                unknown,
            });
        }
        self.move_to(
            Stage::Verified,
            at,
            &format!("{independent} independent events"),
        );
        Ok(())
    }

    /// Accept the correction as `proposal`. `audiences` is who the
    /// correction will be visible to.
    pub fn accept(
        &mut self,
        by: &Principal,
        proposal: &str,
        audiences: &BTreeSet<String>,
        declassification: Option<(&DeclassificationGrant, &CompiledPolicy, &Applicability, u64)>,
        at: u64,
    ) -> Result<(), ChallengeError> {
        self.expect("verified")?;
        if self.owner.is_none() {
            return Err(ChallengeError::NoOwner);
        }
        if !(by.authenticated
            && by.kind == PrincipalKind::Human
            && by.roles.contains(&self.target_authority))
        {
            return Err(ChallengeError::NotTargetAuthority {
                principal: by.id.clone(),
                authority: self.target_authority.clone(),
            });
        }
        let inputs: Vec<&Disclosure> = self.cases.iter().map(|c| &c.disclosure).collect();
        let envelope = disclosure_envelope(&inputs);
        let output = Disclosure {
            audiences: audiences.clone(),
            restricted_citations: Vec::new(),
        };
        check_output_disclosure(&envelope, &output, declassification)
            .map_err(ChallengeError::Disclosure)?;
        self.move_to(
            Stage::Accepted {
                proposal: proposal.into(),
            },
            at,
            &format!("accepted by {}", by.id),
        );
        Ok(())
    }

    /// The accepted correction is published as `revision`. Every dependent
    /// projection is queued for refresh.
    pub fn publish(
        &mut self,
        revision: &str,
        dependents: &[&str],
        at: u64,
    ) -> Result<(), ChallengeError> {
        self.expect("accepted")?;
        for d in dependents {
            self.queue(SupportOpKind::Refresh, d);
        }
        self.move_to(
            Stage::Published {
                revision: revision.into(),
            },
            at,
            "published",
        );
        Ok(())
    }

    fn published_revision(&self) -> Option<&str> {
        match &self.stage {
            Stage::Published { revision } | Stage::Delivered { revision } => Some(revision),
            _ => None,
        }
    }

    /// A consumer received `revision`. Only a production consumer moves the
    /// challenge to delivered.
    pub fn record_delivery(
        &mut self,
        consumer: &str,
        revision: &str,
        production: bool,
        at: u64,
    ) -> Result<(), ChallengeError> {
        let Some(published) = self.published_revision().map(String::from) else {
            return Err(ChallengeError::WrongStage {
                expected: "published",
                found: self.stage.name(),
            });
        };
        if published != revision {
            return Err(ChallengeError::RevisionMismatch {
                published,
                found: revision.into(),
            });
        }
        if !production {
            self.test_deliveries.insert(consumer.into());
            return Ok(());
        }
        self.production_deliveries.insert(consumer.into());
        if self.stage.name() == "published" {
            self.move_to(
                Stage::Delivered {
                    revision: published,
                },
                at,
                &format!("delivered to {consumer}"),
            );
        }
        Ok(())
    }

    /// The support system reports that `consumer` runs the correction.
    pub fn record_adoption(&mut self, consumer: &str, at: u64) -> Result<(), ChallengeError> {
        self.expect("delivered")?;
        if !self.production_deliveries.contains(consumer) {
            return Err(ChallengeError::NotProductionDelivered {
                consumer: consumer.into(),
            });
        }
        self.adoptions.insert(consumer.into(), at);
        Ok(())
    }

    /// The support system's independent check that the original error no
    /// longer occurs where the correction was adopted.
    pub fn verify_outcome(&mut self, by: &Principal, at: u64) -> Result<(), ChallengeError> {
        self.expect("delivered")?;
        if self.adoptions.is_empty() {
            return Err(ChallengeError::NoAdoption);
        }
        if !by.authenticated || self.owner.as_deref() == Some(by.id.as_str()) {
            return Err(ChallengeError::VerifierNotIndependent {
                verifier: by.id.clone(),
            });
        }
        let revision = self.published_revision().unwrap_or_default().to_string();
        self.move_to(
            Stage::OutcomeVerified {
                revision,
                by: by.id.clone(),
                at,
            },
            at,
            "outcome verified",
        );
        Ok(())
    }

    pub fn reject(&mut self, by: &str, reason: &str, at: u64) -> Result<(), ChallengeError> {
        if self.stage.is_closed() {
            return Err(ChallengeError::WrongStage {
                expected: "open",
                found: self.stage.name(),
            });
        }
        self.move_to(
            Stage::Rejected {
                by: by.into(),
                reason: reason.into(),
            },
            at,
            reason,
        );
        Ok(())
    }

    /// The same error was observed again. After publication, delivery,
    /// verification or rejection that reopens the challenge. Returns whether
    /// it reopened.
    pub fn report_recurrence(&mut self, case: OriginatingCase, at: u64) -> bool {
        self.add_case(case);
        let reopen = matches!(
            self.stage,
            Stage::Published { .. }
                | Stage::Delivered { .. }
                | Stage::OutcomeVerified { .. }
                | Stage::Rejected { .. }
        );
        if reopen {
            self.generation += 1;
            self.reopened += 1;
            self.production_deliveries.clear();
            self.test_deliveries.clear();
            self.adoptions.clear();
            self.escalated_for = None;
            self.move_to(Stage::Open, at, "recurrence reopened the investigation");
            self.queue(SupportOpKind::Investigate, &self.target.clone());
        }
        reopen
    }

    /// An escalation when the deadline has passed on an open challenge,
    /// once per deadline.
    pub fn escalate_if_due(&mut self, now: u64) -> Option<Escalation> {
        if self.stage.is_closed()
            || now < self.deadline
            || self.escalated_for == Some(self.deadline)
        {
            return None;
        }
        self.escalated_for = Some(self.deadline);
        let reason = match &self.owner {
            None => "no owner".to_string(),
            Some(o) => format!("owner {o} missed the deadline"),
        };
        self.history.push(Transition {
            at: now,
            from: self.stage.name().into(),
            to: self.stage.name().into(),
            note: format!("escalated to {}: {reason}", self.target_authority),
        });
        Some(Escalation {
            challenge: self.id.clone(),
            to: self.target_authority.clone(),
            stage: self.stage.name().into(),
            deadline: self.deadline,
            reason,
        })
    }

    /// Seconds from the first credible observation to the verified outcome;
    /// `None` while unverified.
    pub fn correction_latency(&self) -> Option<u64> {
        match &self.stage {
            Stage::OutcomeVerified { at, .. } => Some(at.saturating_sub(self.first_observed())),
            _ => None,
        }
    }
}

/// Every challenge of one support namespace, serializable whole so flowd
/// can carry it across a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeBook {
    challenges: BTreeMap<String, Challenge>,
    /// Operations taken but not yet admitted downstream.
    queued: Vec<SupportOp>,
}

impl ChallengeBook {
    /// Open a challenge, or add the case to the open one with the same id.
    pub fn open(&mut self, spec: ChallengeSpec, at: u64) -> &mut Challenge {
        let id = spec.id.clone();
        if let Some(c) = self.challenges.get_mut(&id) {
            c.add_case(spec.case);
        } else {
            self.challenges
                .insert(id.clone(), Challenge::open(spec, at));
        }
        self.challenges.get_mut(&id).expect("just inserted")
    }

    pub fn get(&self, id: &str) -> Option<&Challenge> {
        self.challenges.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Challenge> {
        self.challenges.get_mut(id)
    }

    pub fn challenges(&self) -> impl Iterator<Item = &Challenge> {
        self.challenges.values()
    }

    /// Take every queued operation, oldest first.
    pub fn take_operations(&mut self) -> Vec<SupportOp> {
        let mut out = std::mem::take(&mut self.queued);
        for c in self.challenges.values_mut() {
            out.append(&mut c.outbox);
        }
        out
    }

    /// Return operations the caller could not admit; they are offered again.
    pub fn requeue(&mut self, ops: Vec<SupportOp>) {
        self.queued.extend(ops);
    }

    pub fn escalate_due(&mut self, now: u64) -> Vec<Escalation> {
        self.challenges
            .values_mut()
            .filter_map(|c| c.escalate_if_due(now))
            .collect()
    }
}
