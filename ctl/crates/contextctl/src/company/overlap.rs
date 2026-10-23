//! Overlapping domains (§11.2): shared record IDs, governed relationships,
//! scoped overview-to-evidence expansion and visible cross-domain conflicts.
//!
//! - A record has one ID however many domains carry it. Two domains that
//!   both hold guidance on a subject do so as distinct records, and their
//!   disagreement is a conflict, not a choice made by whichever read first.
//! - A relationship is traversed only when it is governed: approved by an
//!   owner of every domain on both ends. An ungoverned link is reported, not
//!   followed.
//! - [`expand`] walks from a broad overview to specific evidence. Each step
//!   needs the reader's own audience grant for the record reached. The
//!   overview's audience is never inherited, so expansion cannot broaden
//!   rights. A record the reader may not see is counted, never named, and is
//!   not walked through.
//! - [`decide`] returns the guidance for a subject, or the open conflict
//!   between domains. A conflict stays open until [`KnowledgeGraph::resolve`]
//!   records a resolution by an authenticated human holding the overlap's
//!   arbiter role or owning every domain involved. A resolution applies only
//!   to the exact set of records it saw; new conflicting guidance reopens it.

use super::profile::CompanyProfile;
use crate::schema::authority::{Principal, PrincipalKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Overview,
    Guidance,
    Evidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedRecord {
    pub id: String,
    pub kind: RecordKind,
    pub domains: BTreeSet<String>,
    /// The audience a reader must hold to see this record.
    pub audience: String,
    #[serde(default)]
    pub revoked: bool,
    /// What guidance is about, and what it says. Evidence and overviews may
    /// leave both empty.
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub decision: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// An overview expands to a more specific record.
    Expands,
    /// Evidence supports guidance.
    Supports,
    /// `from` replaces `to`.
    Supersedes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relationship {
    pub from: String,
    pub to: String,
    pub kind: RelationKind,
    /// Principal ids that approved the relationship.
    #[serde(default)]
    pub approvals: BTreeSet<String>,
}

/// Who reads, from which domain, with which audience grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reader {
    pub principal: String,
    pub audiences: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictResolution {
    pub subject: String,
    pub winner: String,
    /// Exactly the records in conflict when the resolution was made.
    pub records: BTreeSet<String>,
    pub by: String,
    pub at: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeGraph {
    pub records: BTreeMap<String, SharedRecord>,
    pub relationships: Vec<Relationship>,
    pub resolutions: Vec<ConflictResolution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum Withheld {
    Revoked { record: String },
    Ungoverned { from: String, to: String },
    Missing { record: String },
}

/// A conflict between guidance records on one subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub subject: String,
    /// Record id to `(domains, decision)`.
    pub positions: BTreeMap<String, (BTreeSet<String>, String)>,
    /// Records the reader may not see that take part. Counted, not named.
    pub hidden: usize,
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expansion {
    pub reached: Vec<String>,
    pub withheld: Vec<Withheld>,
    /// Records the reader holds no grant for.
    pub not_authorized: usize,
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum Decision {
    Decided {
        decision: String,
        records: Vec<String>,
        resolved_by: Option<String>,
    },
    /// The domains disagree and no authorized resolution applies.
    Conflicted {
        conflict: Conflict,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlapError {
    UnknownRecord(String),
    NotAuthorized(String),
    NotAnOverview(String),
    NoConflict(String),
    NotInConflict { subject: String, record: String },
    NotArbiter { principal: String, reason: String },
}

impl std::fmt::Display for OverlapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OverlapError::UnknownRecord(r) => write!(f, "unknown record {r}"),
            OverlapError::NotAuthorized(r) => write!(f, "reader holds no grant for {r}"),
            OverlapError::NotAnOverview(r) => write!(f, "{r} is not an overview"),
            OverlapError::NoConflict(s) => write!(f, "no open conflict on {s}"),
            OverlapError::NotInConflict { subject, record } => {
                write!(f, "{record} is not a position in the conflict on {subject}")
            }
            OverlapError::NotArbiter { principal, reason } => {
                write!(f, "{principal} cannot resolve: {reason}")
            }
        }
    }
}

impl std::error::Error for OverlapError {}

impl KnowledgeGraph {
    pub fn insert(&mut self, record: SharedRecord) {
        self.records.insert(record.id.clone(), record);
    }

    /// Approved by an owner of every domain on both ends.
    pub fn governed(&self, profile: &CompanyProfile, rel: &Relationship) -> bool {
        let (Some(a), Some(b)) = (self.records.get(&rel.from), self.records.get(&rel.to)) else {
            return false;
        };
        a.domains.union(&b.domains).all(|d| {
            profile
                .domain(d)
                .is_some_and(|c| c.owners.iter().any(|o| rel.approvals.contains(o)))
        })
    }

    /// The live guidance on `subject`: not revoked and not superseded by a
    /// governed, unrevoked successor.
    fn live_guidance(&self, profile: &CompanyProfile, subject: &str) -> Vec<&SharedRecord> {
        self.records
            .values()
            .filter(|r| r.kind == RecordKind::Guidance && !r.revoked)
            .filter(|r| r.subject.as_deref() == Some(subject))
            .filter(|r| {
                !self.relationships.iter().any(|rel| {
                    rel.kind == RelationKind::Supersedes
                        && rel.to == r.id
                        && self.governed(profile, rel)
                        && self.records.get(&rel.from).is_some_and(|s| !s.revoked)
                })
            })
            .collect()
    }

    /// The conflict on `subject` as `reader` may see it, if the live
    /// guidance disagrees.
    pub fn conflict(
        &self,
        profile: &CompanyProfile,
        subject: &str,
        reader: &Reader,
    ) -> Option<Conflict> {
        let live = self.live_guidance(profile, subject);
        let decisions: BTreeSet<&str> = live.iter().filter_map(|r| r.decision.as_deref()).collect();
        if decisions.len() < 2 {
            return None;
        }
        let ids: BTreeSet<String> = live.iter().map(|r| r.id.clone()).collect();
        let mut positions = BTreeMap::new();
        let mut hidden = 0;
        for r in &live {
            if reader.audiences.contains(&r.audience) {
                positions.insert(
                    r.id.clone(),
                    (r.domains.clone(), r.decision.clone().unwrap_or_default()),
                );
            } else {
                hidden += 1;
            }
        }
        let resolved_by = self
            .applied_resolution(subject, &ids)
            .map(|res| res.by.clone());
        Some(Conflict {
            subject: subject.into(),
            positions,
            hidden,
            resolved_by,
        })
    }

    /// The latest resolution made over exactly `records`.
    fn applied_resolution(
        &self,
        subject: &str,
        records: &BTreeSet<String>,
    ) -> Option<&ConflictResolution> {
        self.resolutions
            .iter()
            .rev()
            .find(|res| res.subject == subject && &res.records == records)
    }

    /// Record a resolution of the open conflict on `subject` in favour of
    /// `winner`.
    pub fn resolve(
        &mut self,
        profile: &CompanyProfile,
        subject: &str,
        winner: &str,
        by: &Principal,
        at: u64,
    ) -> Result<(), OverlapError> {
        let live = self.live_guidance(profile, subject);
        let decisions: BTreeSet<&str> = live.iter().filter_map(|r| r.decision.as_deref()).collect();
        if decisions.len() < 2 {
            return Err(OverlapError::NoConflict(subject.into()));
        }
        if !live.iter().any(|r| r.id == winner) {
            return Err(OverlapError::NotInConflict {
                subject: subject.into(),
                record: winner.into(),
            });
        }
        let domains: BTreeSet<String> = live.iter().flat_map(|r| r.domains.clone()).collect();
        let refuse = |reason: String| OverlapError::NotArbiter {
            principal: by.id.clone(),
            reason,
        };
        if !(by.authenticated && by.kind == PrincipalKind::Human) {
            return Err(refuse("not an authenticated human".into()));
        }
        let owns_all = domains
            .iter()
            .all(|d| profile.domain(d).is_some_and(|c| c.owners.contains(&by.id)));
        let list: Vec<&String> = domains.iter().collect();
        let arbitrates_all = list.iter().enumerate().all(|(i, a)| {
            list[i + 1..].iter().all(|b| {
                profile
                    .overlap(a, b)
                    .is_some_and(|o| by.roles.contains(&o.arbiter_role))
            })
        });
        if !(owns_all || (list.len() > 1 && arbitrates_all)) {
            return Err(refuse(format!(
                "neither owns every domain nor holds the arbiter role for {list:?}"
            )));
        }
        let records = live.iter().map(|r| r.id.clone()).collect();
        self.resolutions.push(ConflictResolution {
            subject: subject.into(),
            winner: winner.into(),
            records,
            by: by.id.clone(),
            at,
        });
        Ok(())
    }
}

/// Walk from `overview` to the specific records it expands to, as `reader`.
pub fn expand(
    profile: &CompanyProfile,
    graph: &KnowledgeGraph,
    overview: &str,
    reader: &Reader,
) -> Result<Expansion, OverlapError> {
    let root = graph
        .records
        .get(overview)
        .ok_or_else(|| OverlapError::UnknownRecord(overview.into()))?;
    if root.kind != RecordKind::Overview {
        return Err(OverlapError::NotAnOverview(overview.into()));
    }
    if !reader.audiences.contains(&root.audience) {
        return Err(OverlapError::NotAuthorized(overview.into()));
    }
    let mut out = Expansion {
        reached: Vec::new(),
        withheld: Vec::new(),
        not_authorized: 0,
        conflicts: Vec::new(),
    };
    let mut seen = BTreeSet::from([overview.to_string()]);
    let mut queue = VecDeque::from([overview.to_string()]);
    let mut subjects = BTreeSet::new();
    while let Some(at) = queue.pop_front() {
        for rel in graph.relationships.iter().filter(|r| {
            r.from == at && matches!(r.kind, RelationKind::Expands | RelationKind::Supports)
        }) {
            if !seen.insert(rel.to.clone()) {
                continue;
            }
            let Some(next) = graph.records.get(&rel.to) else {
                out.withheld.push(Withheld::Missing {
                    record: rel.to.clone(),
                });
                continue;
            };
            // Rights first: a record the reader cannot see is not named.
            if !reader.audiences.contains(&next.audience) {
                out.not_authorized += 1;
                continue;
            }
            if !graph.governed(profile, rel) {
                out.withheld.push(Withheld::Ungoverned {
                    from: rel.from.clone(),
                    to: rel.to.clone(),
                });
                continue;
            }
            if next.revoked {
                out.withheld.push(Withheld::Revoked {
                    record: next.id.clone(),
                });
                continue;
            }
            if let Some(s) = &next.subject {
                subjects.insert(s.clone());
            }
            out.reached.push(next.id.clone());
            queue.push_back(next.id.clone());
        }
        // Evidence also supports from the other side: guidance reached from
        // an overview carries the evidence that supports it.
        for rel in graph
            .relationships
            .iter()
            .filter(|r| r.to == at && r.kind == RelationKind::Supports)
        {
            if seen.contains(&rel.from) {
                continue;
            }
            if let Some(ev) = graph.records.get(&rel.from) {
                if ev.kind == RecordKind::Evidence {
                    seen.insert(rel.from.clone());
                    if !reader.audiences.contains(&ev.audience) {
                        out.not_authorized += 1;
                    } else if !graph.governed(profile, rel) {
                        out.withheld.push(Withheld::Ungoverned {
                            from: rel.from.clone(),
                            to: rel.to.clone(),
                        });
                    } else if ev.revoked {
                        out.withheld.push(Withheld::Revoked {
                            record: ev.id.clone(),
                        });
                    } else {
                        out.reached.push(ev.id.clone());
                    }
                }
            }
        }
    }
    for s in subjects {
        if let Some(c) = graph.conflict(profile, &s, reader) {
            if c.resolved_by.is_none() {
                out.conflicts.push(c);
            }
        }
    }
    Ok(out)
}

/// The guidance on `subject` for `reader`, or why there is none.
pub fn decide(
    profile: &CompanyProfile,
    graph: &KnowledgeGraph,
    subject: &str,
    reader: &Reader,
) -> Decision {
    let live = graph.live_guidance(profile, subject);
    if let Some(conflict) = graph.conflict(profile, subject, reader) {
        let ids: BTreeSet<String> = live.iter().map(|r| r.id.clone()).collect();
        let Some(res) = graph.applied_resolution(subject, &ids) else {
            return Decision::Conflicted { conflict };
        };
        return match graph.records.get(&res.winner) {
            Some(w) if reader.audiences.contains(&w.audience) => Decision::Decided {
                decision: w.decision.clone().unwrap_or_default(),
                records: vec![w.id.clone()],
                resolved_by: Some(res.by.clone()),
            },
            _ => Decision::Unavailable {
                reason: format!("the resolved guidance on {subject} is not visible to this reader"),
            },
        };
    }
    let visible: Vec<&&SharedRecord> = live
        .iter()
        .filter(|r| reader.audiences.contains(&r.audience))
        .collect();
    if let Some(first) = visible.first() {
        return Decision::Decided {
            decision: first.decision.clone().unwrap_or_default(),
            records: visible.iter().map(|r| r.id.clone()).collect(),
            resolved_by: None,
        };
    }
    let any = graph
        .records
        .values()
        .any(|r| r.kind == RecordKind::Guidance && r.subject.as_deref() == Some(subject));
    let reason = if !live.is_empty() {
        format!("no guidance on {subject} is visible to this reader")
    } else if any {
        format!("every guidance record on {subject} is revoked or superseded")
    } else {
        format!("no guidance on {subject}")
    };
    Decision::Unavailable { reason }
}
