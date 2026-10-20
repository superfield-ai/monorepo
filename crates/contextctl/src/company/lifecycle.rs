//! One domain's knowledge lifecycle (§§11.2, 11.4): import → delivery →
//! observed failure → evaluated correction → later use, with withdrawal,
//! revocation and stewardship.
//!
//! - Knowledge enters only through a declared authoritative import or a
//!   leased observation. Each change is a new revision of a record, and the
//!   latest revision is the current one. A revoked current revision makes the
//!   record unavailable. Nothing falls back to an older revision.
//! - A delivery goes through a declared consumer channel, at the current
//!   revision, and only while the import is inside both the import's refresh
//!   interval and the channel's freshness window, or the observation's lease
//!   is live.
//! - An observed failure must name a production delivery. It is routed by
//!   topic to the declared authority, with a deadline.
//! - An intervention binds its failures, hypothesis, baseline revision,
//!   affected consumers, evaluation plan and withdrawal policy. Its evaluator
//!   is never its proposer, holds the promotion rule's evaluator role, is an
//!   authenticated human where the rule says so, and the failures must count
//!   enough distinct first-hand events. Acceptance needs the routed authority
//!   and a still-current baseline.
//! - Withdrawing an accepted intervention is a new transition: a new
//!   revision, never a rewrite. It lists the consumers whose derived views
//!   are invalidated. It never restores a revoked revision, even when the
//!   withdrawal policy names one.
//! - Maintenance is charged against the domain's budget per period, and a
//!   charge past any limit is refused by name. [`DomainLedger::stewardship`]
//!   lists what needs a steward now.

use super::profile::{ChallengeRoute, DomainConfig, KnowledgeLevel, MaintenanceBudget};
use crate::schema::authority::{Principal, PrincipalKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "origin")]
pub enum Origin {
    Import { source: String },
    Observation { source: String, expires_at: u64 },
    Intervention { id: String },
    Withdrawal { intervention: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub record: String,
    pub n: u32,
    pub statement: String,
    pub level: KnowledgeLevel,
    pub origin: Origin,
    pub published_at: u64,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub channel: String,
    pub consumer: String,
    pub audience: String,
    pub record: String,
    pub revision: u32,
    pub production: bool,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFailure {
    /// The first-hand event that observed the failure. Reporting it twice is
    /// one failure.
    pub event: String,
    pub delivery: String,
    pub record: String,
    pub topic: String,
    pub outcome: String,
    pub route: ChallengeRoute,
    pub deadline: u64,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "policy")]
pub enum WithdrawalPolicy {
    /// Return to the content of an earlier revision, as a new revision.
    RevertTo { revision: u32 },
    /// Leave the record unavailable until it is re-imported or corrected.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterventionStatus {
    Proposed,
    Evaluated,
    Accepted,
    Rejected,
    Withdrawn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluationRecord {
    pub evaluator: String,
    pub passed: bool,
    pub note: String,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionSpec {
    pub id: String,
    pub record: String,
    /// Failure event ids the correction rests on.
    pub failures: Vec<String>,
    pub hypothesis: String,
    pub proposer: String,
    pub statement: String,
    pub level: KnowledgeLevel,
    pub evaluation_plan: String,
    pub withdrawal: WithdrawalPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intervention {
    pub spec: InterventionSpec,
    pub baseline: u32,
    pub affected_consumers: BTreeSet<String>,
    pub status: InterventionStatus,
    pub evaluation: Option<EvaluationRecord>,
    pub published: Option<u32>,
    pub proposed_at: u64,
    pub accepted_at: Option<u64>,
}

/// A consumer whose view derived from a revision that is no longer valid.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Invalidation {
    pub consumer: String,
    pub record: String,
    pub revision: u32,
    pub because: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawn {
    pub revision: Option<u32>,
    pub invalidated: Vec<Invalidation>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostEntry {
    pub at: u64,
    pub what: String,
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostTotals {
    pub operations: u64,
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

impl CostTotals {
    fn add(&mut self, e: &CostEntry) {
        self.operations += 1;
        self.model_tokens += e.model_tokens;
        self.cost_micro_usd += e.cost_micro_usd;
        self.human_minutes += e.human_minutes;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostReport {
    pub budget: MaintenanceBudget,
    pub period_start: u64,
    pub this_period: CostTotals,
    pub all_time: CostTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "task")]
pub enum StewardshipTask {
    StaleImport {
        source: String,
        age_secs: u64,
    },
    LeaseExpired {
        record: String,
        source: String,
    },
    Unavailable {
        record: String,
    },
    ChallengeOverdue {
        event: String,
        authority_role: String,
    },
    InvalidatedView {
        consumer: String,
        record: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub at: u64,
    pub what: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    UndeclaredSource(String),
    UndeclaredChannel(String),
    UnknownRecord(String),
    UnknownDelivery(String),
    UnknownFailure(String),
    UnknownIntervention(String),
    Unavailable {
        record: String,
    },
    Stale {
        source: String,
        age_secs: u64,
        limit_secs: u64,
    },
    LeaseExpired {
        record: String,
    },
    NotProduction(String),
    WrongStatus {
        id: String,
        status: InterventionStatus,
    },
    NoPromotionRule(KnowledgeLevel),
    NotIndependent {
        evaluator: String,
    },
    NotAuthorized {
        principal: String,
        needs: String,
    },
    InsufficientEvidence {
        have: usize,
        need: usize,
    },
    BaselineMoved {
        baseline: u32,
        current: u32,
    },
    BudgetExceeded {
        limit: &'static str,
        would_be: u64,
        budget: u64,
    },
    LastOwner(String),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use LifecycleError::*;
        match self {
            UndeclaredSource(s) => write!(f, "source {s} is not declared by the domain"),
            UndeclaredChannel(c) => write!(f, "channel {c} is not declared by the domain"),
            UnknownRecord(r) => write!(f, "unknown record {r}"),
            UnknownDelivery(d) => write!(f, "unknown delivery {d}"),
            UnknownFailure(e) => write!(f, "unknown failure event {e}"),
            UnknownIntervention(i) => write!(f, "unknown intervention {i}"),
            Unavailable { record } => write!(f, "{record} has no current unrevoked revision"),
            Stale {
                source,
                age_secs,
                limit_secs,
            } => write!(
                f,
                "import from {source} is {age_secs}s old, past the {limit_secs}s freshness limit"
            ),
            LeaseExpired { record } => write!(f, "the observation lease on {record} has lapsed"),
            NotProduction(d) => write!(f, "delivery {d} was on a test channel"),
            WrongStatus { id, status } => write!(f, "intervention {id} is {status:?}"),
            NoPromotionRule(l) => write!(f, "no promotion rule for {l:?}"),
            NotIndependent { evaluator } => {
                write!(
                    f,
                    "{evaluator} proposed the intervention and cannot evaluate it"
                )
            }
            NotAuthorized { principal, needs } => write!(f, "{principal} needs {needs}"),
            InsufficientEvidence { have, need } => write!(
                f,
                "{have} distinct first-hand failure events, the rule needs {need}"
            ),
            BaselineMoved { baseline, current } => write!(
                f,
                "baseline revision {baseline} is no longer current ({current} is)"
            ),
            BudgetExceeded {
                limit,
                would_be,
                budget,
            } => write!(
                f,
                "maintenance budget exceeded: {limit} would be {would_be}, the budget is {budget}"
            ),
            LastOwner(o) => write!(f, "{o} is the last owner and cannot be removed"),
        }
    }
}

impl std::error::Error for LifecycleError {}

/// The durable state of one domain's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainLedger {
    pub domain: String,
    pub owners: BTreeSet<String>,
    pub revisions: BTreeMap<String, Vec<Revision>>,
    /// Source to the time of its latest import.
    pub imported_at: BTreeMap<String, u64>,
    pub deliveries: Vec<Delivery>,
    pub failures: Vec<ObservedFailure>,
    pub interventions: BTreeMap<String, Intervention>,
    pub invalidated: Vec<Invalidation>,
    pub costs: Vec<CostEntry>,
    pub history: Vec<Transition>,
}

fn authenticated(p: &Principal) -> bool {
    p.authenticated
}

impl DomainLedger {
    pub fn new(cfg: &DomainConfig) -> DomainLedger {
        DomainLedger {
            domain: cfg.id.clone(),
            owners: cfg.owners.clone(),
            revisions: BTreeMap::new(),
            imported_at: BTreeMap::new(),
            deliveries: Vec::new(),
            failures: Vec::new(),
            interventions: BTreeMap::new(),
            invalidated: Vec::new(),
            costs: Vec::new(),
            history: Vec::new(),
        }
    }

    fn log(&mut self, at: u64, what: String) {
        self.history.push(Transition { at, what });
    }

    /// The latest revision of `record`, revoked or not.
    pub fn latest(&self, record: &str) -> Option<&Revision> {
        self.revisions.get(record).and_then(|v| v.last())
    }

    /// The current revision: the latest, unless it is revoked.
    pub fn current(&self, record: &str) -> Option<&Revision> {
        self.latest(record).filter(|r| !r.revoked)
    }

    fn revision(&self, record: &str, n: u32) -> Option<&Revision> {
        self.revisions.get(record)?.iter().find(|r| r.n == n)
    }

    fn publish(
        &mut self,
        record: &str,
        statement: String,
        level: KnowledgeLevel,
        origin: Origin,
        revoked: bool,
        at: u64,
    ) -> u32 {
        let list = self.revisions.entry(record.to_string()).or_default();
        let n = list.last().map_or(1, |r| r.n + 1);
        list.push(Revision {
            record: record.into(),
            n,
            statement,
            level,
            origin,
            published_at: at,
            revoked,
        });
        n
    }

    /// Import an authoritative record from a declared source.
    pub fn import(
        &mut self,
        cfg: &DomainConfig,
        source: &str,
        record: &str,
        statement: &str,
        at: u64,
    ) -> Result<u32, LifecycleError> {
        cfg.import(source)
            .ok_or_else(|| LifecycleError::UndeclaredSource(source.into()))?;
        self.imported_at.insert(source.into(), at);
        let n = self.publish(
            record,
            statement.into(),
            KnowledgeLevel::Authoritative,
            Origin::Import {
                source: source.into(),
            },
            false,
            at,
        );
        self.log(at, format!("import {record}@{n} from {source}"));
        Ok(n)
    }

    /// Record an observation under its source's lease.
    pub fn observe(
        &mut self,
        cfg: &DomainConfig,
        source: &str,
        record: &str,
        statement: &str,
        at: u64,
    ) -> Result<u32, LifecycleError> {
        let lease = cfg
            .lease(source)
            .ok_or_else(|| LifecycleError::UndeclaredSource(source.into()))?;
        let n = self.publish(
            record,
            statement.into(),
            KnowledgeLevel::Observation,
            Origin::Observation {
                source: source.into(),
                expires_at: at + lease.lease_secs,
            },
            false,
            at,
        );
        self.log(at, format!("observe {record}@{n} from {source}"));
        Ok(n)
    }

    /// Why the current revision of `record` may not be served on a channel
    /// with `window` seconds of freshness at `at`, if it may not.
    fn freshness(
        &self,
        cfg: &DomainConfig,
        rev: &Revision,
        window: u64,
        at: u64,
    ) -> Result<(), LifecycleError> {
        match &rev.origin {
            Origin::Import { source } => {
                let limit = cfg
                    .import(source)
                    .map_or(window, |i| i.refresh_secs.min(window));
                let age = at.saturating_sub(self.imported_at.get(source).copied().unwrap_or(0));
                if age > limit {
                    return Err(LifecycleError::Stale {
                        source: source.clone(),
                        age_secs: age,
                        limit_secs: limit,
                    });
                }
            }
            Origin::Observation { expires_at, .. } if at >= *expires_at => {
                return Err(LifecycleError::LeaseExpired {
                    record: rev.record.clone(),
                })
            }
            _ => {}
        }
        Ok(())
    }

    /// Deliver the current revision of `record` to `consumer` on `channel`.
    pub fn deliver(
        &mut self,
        cfg: &DomainConfig,
        channel: &str,
        consumer: &str,
        record: &str,
        at: u64,
    ) -> Result<Delivery, LifecycleError> {
        let ch = cfg
            .channel(channel)
            .ok_or_else(|| LifecycleError::UndeclaredChannel(channel.into()))?
            .clone();
        if !self.revisions.contains_key(record) {
            return Err(LifecycleError::UnknownRecord(record.into()));
        }
        let rev = self
            .current(record)
            .ok_or_else(|| LifecycleError::Unavailable {
                record: record.into(),
            })?
            .clone();
        self.freshness(cfg, &rev, ch.freshness_secs, at)?;
        let d = Delivery {
            id: format!("{}-d{}", self.domain, self.deliveries.len() + 1),
            channel: ch.id.clone(),
            consumer: consumer.into(),
            audience: ch.audience.clone(),
            record: record.into(),
            revision: rev.n,
            production: ch.production,
            at,
        };
        self.deliveries.push(d.clone());
        self.log(
            at,
            format!("deliver {record}@{} to {consumer} on {channel}", rev.n),
        );
        Ok(d)
    }

    /// An observed failure after a production delivery, routed to its
    /// authority.
    pub fn report_failure(
        &mut self,
        cfg: &DomainConfig,
        delivery: &str,
        event: &str,
        topic: &str,
        outcome: &str,
        at: u64,
    ) -> Result<ObservedFailure, LifecycleError> {
        if let Some(f) = self.failures.iter().find(|f| f.event == event) {
            return Ok(f.clone());
        }
        let d = self
            .deliveries
            .iter()
            .find(|d| d.id == delivery)
            .ok_or_else(|| LifecycleError::UnknownDelivery(delivery.into()))?;
        if !d.production {
            return Err(LifecycleError::NotProduction(delivery.into()));
        }
        let route = cfg.route(topic).clone();
        let f = ObservedFailure {
            event: event.into(),
            delivery: delivery.into(),
            record: d.record.clone(),
            topic: topic.into(),
            outcome: outcome.into(),
            deadline: at + route.deadline_secs,
            route,
            at,
        };
        self.failures.push(f.clone());
        self.log(
            at,
            format!(
                "failure {event} on {} routed to {}",
                f.record, f.route.authority_role
            ),
        );
        Ok(f)
    }

    pub fn propose(&mut self, spec: InterventionSpec, at: u64) -> Result<(), LifecycleError> {
        let baseline = self
            .latest(&spec.record)
            .ok_or_else(|| LifecycleError::UnknownRecord(spec.record.clone()))?
            .n;
        for e in &spec.failures {
            if !self
                .failures
                .iter()
                .any(|f| &f.event == e && f.record == spec.record)
            {
                return Err(LifecycleError::UnknownFailure(e.clone()));
            }
        }
        if let WithdrawalPolicy::RevertTo { revision } = spec.withdrawal {
            if self.revision(&spec.record, revision).is_none() {
                return Err(LifecycleError::UnknownRecord(format!(
                    "{}@{revision}",
                    spec.record
                )));
            }
        }
        let affected = self
            .deliveries
            .iter()
            .filter(|d| d.record == spec.record && d.production)
            .map(|d| d.consumer.clone())
            .collect();
        self.log(at, format!("propose {} on {}", spec.id, spec.record));
        self.interventions.insert(
            spec.id.clone(),
            Intervention {
                spec,
                baseline,
                affected_consumers: affected,
                status: InterventionStatus::Proposed,
                evaluation: None,
                published: None,
                proposed_at: at,
                accepted_at: None,
            },
        );
        Ok(())
    }

    fn intervention(&self, id: &str) -> Result<&Intervention, LifecycleError> {
        self.interventions
            .get(id)
            .ok_or_else(|| LifecycleError::UnknownIntervention(id.into()))
    }

    fn expect(i: &Intervention, status: InterventionStatus) -> Result<(), LifecycleError> {
        if i.status == status {
            Ok(())
        } else {
            Err(LifecycleError::WrongStatus {
                id: i.spec.id.clone(),
                status: i.status,
            })
        }
    }

    /// An independent evaluation under the domain's promotion rule.
    pub fn evaluate(
        &mut self,
        cfg: &DomainConfig,
        id: &str,
        evaluator: &Principal,
        passed: bool,
        note: &str,
        at: u64,
    ) -> Result<(), LifecycleError> {
        let i = self.intervention(id)?;
        Self::expect(i, InterventionStatus::Proposed)?;
        let rule = cfg
            .promotion(i.spec.level)
            .ok_or(LifecycleError::NoPromotionRule(i.spec.level))?;
        if evaluator.id == i.spec.proposer {
            return Err(LifecycleError::NotIndependent {
                evaluator: evaluator.id.clone(),
            });
        }
        if !authenticated(evaluator) || !evaluator.roles.contains(&rule.evaluator_role) {
            return Err(LifecycleError::NotAuthorized {
                principal: evaluator.id.clone(),
                needs: format!("an authenticated {} role", rule.evaluator_role),
            });
        }
        if rule.requires_human && evaluator.kind != PrincipalKind::Human {
            return Err(LifecycleError::NotAuthorized {
                principal: evaluator.id.clone(),
                needs: "to be a human: the rule does not accept a model's judgement".into(),
            });
        }
        let events: BTreeSet<&String> = i.spec.failures.iter().collect();
        if events.len() < rule.min_independent_evidence {
            return Err(LifecycleError::InsufficientEvidence {
                have: events.len(),
                need: rule.min_independent_evidence,
            });
        }
        let i = self.interventions.get_mut(id).expect("checked above");
        i.evaluation = Some(EvaluationRecord {
            evaluator: evaluator.id.clone(),
            passed,
            note: note.into(),
            at,
        });
        i.status = if passed {
            InterventionStatus::Evaluated
        } else {
            InterventionStatus::Rejected
        };
        self.log(
            at,
            format!(
                "evaluate {id}: {} by {}",
                if passed { "passed" } else { "failed" },
                evaluator.id
            ),
        );
        Ok(())
    }

    /// Publish a passed intervention as a new revision.
    pub fn accept(
        &mut self,
        cfg: &DomainConfig,
        id: &str,
        by: &Principal,
        at: u64,
    ) -> Result<u32, LifecycleError> {
        let i = self.intervention(id)?;
        Self::expect(i, InterventionStatus::Evaluated)?;
        let topic = self
            .failures
            .iter()
            .find(|f| i.spec.failures.contains(&f.event))
            .map(|f| f.topic.clone())
            .unwrap_or_else(|| "*".into());
        let role = cfg.route(&topic).authority_role.clone();
        if !authenticated(by) || !by.roles.contains(&role) {
            return Err(LifecycleError::NotAuthorized {
                principal: by.id.clone(),
                needs: format!("the authenticated {role} role"),
            });
        }
        let latest = self.latest(&i.spec.record).map_or(0, |r| r.n);
        if latest != i.baseline {
            return Err(LifecycleError::BaselineMoved {
                baseline: i.baseline,
                current: latest,
            });
        }
        let (record, statement, level) = (
            i.spec.record.clone(),
            i.spec.statement.clone(),
            i.spec.level,
        );
        let n = self.publish(
            &record,
            statement,
            level,
            Origin::Intervention { id: id.into() },
            false,
            at,
        );
        let i = self.interventions.get_mut(id).expect("checked above");
        i.status = InterventionStatus::Accepted;
        i.published = Some(n);
        i.accepted_at = Some(at);
        self.log(at, format!("accept {id} as {record}@{n} by {}", by.id));
        Ok(n)
    }

    fn may_steward(&self, cfg: &DomainConfig, by: &Principal, record: &str) -> bool {
        authenticated(by)
            && (self.owners.contains(&by.id)
                || self.failures.iter().any(|f| {
                    f.record == record && by.roles.contains(&cfg.route(&f.topic).authority_role)
                }))
    }

    fn invalidate(&mut self, record: &str, revision: u32, because: &str) -> Vec<Invalidation> {
        let consumers: BTreeSet<String> = self
            .deliveries
            .iter()
            .filter(|d| d.record == record && d.revision == revision && d.production)
            .map(|d| d.consumer.clone())
            .collect();
        let out: Vec<Invalidation> = consumers
            .into_iter()
            .map(|consumer| Invalidation {
                consumer,
                record: record.into(),
                revision,
                because: because.into(),
            })
            .collect();
        self.invalidated.extend(out.iter().cloned());
        out
    }

    /// Withdraw an accepted intervention that failed in use.
    pub fn withdraw(
        &mut self,
        cfg: &DomainConfig,
        id: &str,
        by: &Principal,
        reason: &str,
        at: u64,
    ) -> Result<Withdrawn, LifecycleError> {
        let i = self.intervention(id)?.clone();
        Self::expect(&i, InterventionStatus::Accepted)?;
        if !self.may_steward(cfg, by, &i.spec.record) {
            return Err(LifecycleError::NotAuthorized {
                principal: by.id.clone(),
                needs: "domain ownership or the routed authority role".into(),
            });
        }
        let record = i.spec.record.clone();
        let published = i.published.expect("an accepted intervention is published");
        let mut note = format!("withdrawn: {reason}");
        let mut revision = None;
        if self.latest(&record).map(|r| r.n) == Some(published) {
            let origin = Origin::Withdrawal {
                intervention: id.into(),
            };
            let target = match i.spec.withdrawal {
                WithdrawalPolicy::RevertTo { revision } => self.revision(&record, revision),
                WithdrawalPolicy::Unavailable => None,
            };
            revision = Some(match target {
                Some(t) if !t.revoked => {
                    let (statement, level) = (t.statement.clone(), t.level);
                    note.push_str(&format!("; content of revision {} republished", t.n));
                    self.publish(&record, statement, level, origin, false, at)
                }
                Some(t) => {
                    note.push_str(&format!(
                        "; revision {} is revoked and is not restored: unavailable",
                        t.n
                    ));
                    self.publish(&record, String::new(), t.level, origin, true, at)
                }
                None => {
                    note.push_str("; unavailable until re-imported or corrected");
                    self.publish(&record, String::new(), i.spec.level, origin, true, at)
                }
            });
        } else {
            note.push_str("; a later revision is current and stands");
        }
        let invalidated = self.invalidate(&record, published, &format!("{id} withdrawn"));
        self.interventions
            .get_mut(id)
            .expect("checked above")
            .status = InterventionStatus::Withdrawn;
        self.log(at, format!("withdraw {id} by {}: {note}", by.id));
        Ok(Withdrawn {
            revision,
            invalidated,
            note,
        })
    }

    /// Revoke the current revision of `record`, as its authority would.
    pub fn revoke(
        &mut self,
        cfg: &DomainConfig,
        record: &str,
        by: &Principal,
        at: u64,
    ) -> Result<Vec<Invalidation>, LifecycleError> {
        if !self.may_steward(cfg, by, record) {
            return Err(LifecycleError::NotAuthorized {
                principal: by.id.clone(),
                needs: "domain ownership or the routed authority role".into(),
            });
        }
        let rev = self
            .revisions
            .get_mut(record)
            .and_then(|v| v.last_mut())
            .ok_or_else(|| LifecycleError::UnknownRecord(record.into()))?;
        rev.revoked = true;
        let n = rev.n;
        self.log(at, format!("revoke {record}@{n} by {}", by.id));
        Ok(self.invalidate(record, n, "revoked"))
    }

    /// Hand stewardship from one owner to another.
    pub fn transfer(
        &mut self,
        from: &str,
        to: &str,
        by: &Principal,
        at: u64,
    ) -> Result<(), LifecycleError> {
        if !(authenticated(by) && by.kind == PrincipalKind::Human && self.owners.contains(&by.id)) {
            return Err(LifecycleError::NotAuthorized {
                principal: by.id.clone(),
                needs: "to be an authenticated human owner".into(),
            });
        }
        if !self.owners.contains(from) {
            return Err(LifecycleError::NotAuthorized {
                principal: from.into(),
                needs: "to be an owner to hand over".into(),
            });
        }
        if from == to {
            return Ok(());
        }
        self.owners.insert(to.into());
        self.owners.remove(from);
        self.log(at, format!("stewardship {from} -> {to} by {}", by.id));
        Ok(())
    }

    /// Remove an owner without a successor. The last owner cannot leave.
    pub fn remove_owner(
        &mut self,
        owner: &str,
        by: &Principal,
        at: u64,
    ) -> Result<(), LifecycleError> {
        if !(authenticated(by) && self.owners.contains(&by.id)) {
            return Err(LifecycleError::NotAuthorized {
                principal: by.id.clone(),
                needs: "to be an authenticated owner".into(),
            });
        }
        if self.owners.len() == 1 && self.owners.contains(owner) {
            return Err(LifecycleError::LastOwner(owner.into()));
        }
        self.owners.remove(owner);
        self.log(at, format!("owner {owner} removed by {}", by.id));
        Ok(())
    }

    fn period_start(budget: &MaintenanceBudget, at: u64) -> u64 {
        at - at % budget.period_secs
    }

    /// Charge one maintenance operation against the period's budget.
    pub fn charge(&mut self, cfg: &DomainConfig, entry: CostEntry) -> Result<(), LifecycleError> {
        let b = &cfg.budget;
        let start = Self::period_start(b, entry.at);
        let mut t = CostTotals::default();
        for e in self
            .costs
            .iter()
            .filter(|e| Self::period_start(b, e.at) == start)
        {
            t.add(e);
        }
        t.add(&entry);
        for (limit, would_be, budget) in [
            ("operations", t.operations, b.max_operations),
            ("model tokens", t.model_tokens, b.model_tokens),
            ("cost (micro-USD)", t.cost_micro_usd, b.cost_micro_usd),
            ("human minutes", t.human_minutes, b.human_minutes),
        ] {
            if would_be > budget {
                return Err(LifecycleError::BudgetExceeded {
                    limit,
                    would_be,
                    budget,
                });
            }
        }
        self.costs.push(entry);
        Ok(())
    }

    pub fn cost_report(&self, cfg: &DomainConfig, now: u64) -> CostReport {
        let start = Self::period_start(&cfg.budget, now);
        let mut this_period = CostTotals::default();
        let mut all_time = CostTotals::default();
        for e in &self.costs {
            all_time.add(e);
            if Self::period_start(&cfg.budget, e.at) == start {
                this_period.add(e);
            }
        }
        CostReport {
            budget: cfg.budget.clone(),
            period_start: start,
            this_period,
            all_time,
        }
    }

    /// What needs a steward at `now`.
    pub fn stewardship(&self, cfg: &DomainConfig, now: u64) -> Vec<StewardshipTask> {
        let mut out = BTreeSet::new();
        for (source, at) in &self.imported_at {
            if let Some(i) = cfg.import(source) {
                let age = now.saturating_sub(*at);
                if age > i.refresh_secs {
                    out.insert(StewardshipTask::StaleImport {
                        source: source.clone(),
                        age_secs: age,
                    });
                }
            }
        }
        for (record, revs) in &self.revisions {
            let Some(last) = revs.last() else { continue };
            if last.revoked {
                out.insert(StewardshipTask::Unavailable {
                    record: record.clone(),
                });
            } else if let Origin::Observation { source, expires_at } = &last.origin {
                if now >= *expires_at {
                    out.insert(StewardshipTask::LeaseExpired {
                        record: record.clone(),
                        source: source.clone(),
                    });
                }
            }
        }
        for f in &self.failures {
            let handled = self.interventions.values().any(|i| {
                i.spec.failures.contains(&f.event)
                    && !matches!(i.status, InterventionStatus::Rejected)
            });
            if !handled && now > f.deadline {
                out.insert(StewardshipTask::ChallengeOverdue {
                    event: f.event.clone(),
                    authority_role: f.route.authority_role.clone(),
                });
            }
        }
        for inv in &self.invalidated {
            let redelivered = self.deliveries.iter().any(|d| {
                d.consumer == inv.consumer && d.record == inv.record && d.revision > inv.revision
            });
            if !redelivered {
                out.insert(StewardshipTask::InvalidatedView {
                    consumer: inv.consumer.clone(),
                    record: inv.record.clone(),
                });
            }
        }
        out.into_iter().collect()
    }
}
