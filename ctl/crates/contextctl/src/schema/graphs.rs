//! The three relationship structures (architecture §3), kept apart:
//! immutable evidence, live dependencies and configured triggers.

use super::envelope::RevisionEnvelope;
use super::ids::*;
use super::SchemaError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One node of the evidence DAG: a revision, its parents and the commit
/// position the service assigned it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionNode {
    pub revision_id: RevisionId,
    pub record_id: RecordId,
    #[serde(default)]
    pub parents: Vec<RevisionId>,
    pub commit_position: u64,
}

/// Immutable revision-to-revision derivation. A child may cite an older
/// revision of its own record; no edge may point at the future and no path
/// may return to where it started.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EvidenceDag {
    pub nodes: Vec<RevisionNode>,
}

impl EvidenceDag {
    pub fn from_revisions(revisions: &[RevisionEnvelope]) -> Self {
        EvidenceDag {
            nodes: revisions
                .iter()
                .map(|r| RevisionNode {
                    revision_id: r.revision_id.clone(),
                    record_id: r.record_id.clone(),
                    parents: r.derivation.parents.clone(),
                    commit_position: r.commit_position,
                })
                .collect(),
        }
    }

    /// Missing parents, forward references and cycles, by name.
    pub fn validate(&self) -> Result<(), SchemaError> {
        let by_id: BTreeMap<&str, &RevisionNode> = self
            .nodes
            .iter()
            .map(|n| (n.revision_id.as_str(), n))
            .collect();
        for node in &self.nodes {
            for parent in &node.parents {
                let Some(p) = by_id.get(parent.as_str()) else {
                    return Err(SchemaError::MissingParent {
                        revision: node.revision_id.to_string(),
                        parent: parent.to_string(),
                    });
                };
                if p.commit_position >= node.commit_position {
                    return Err(SchemaError::ForwardReference {
                        revision: node.revision_id.to_string(),
                        parent: parent.to_string(),
                    });
                }
            }
        }
        // Positions strictly decrease along every edge, so a cycle is already
        // impossible once the check above passes — unless two nodes share a
        // position, which the uniqueness of positions the service assigns
        // forbids but a hand-made document may not. Walk anyway, so the
        // refusal names the cycle rather than a forward reference.
        let mut state: BTreeMap<&str, u8> = BTreeMap::new();
        for node in &self.nodes {
            let mut path = Vec::new();
            visit(node.revision_id.as_str(), &by_id, &mut state, &mut path)?;
        }
        Ok(())
    }
}

fn visit<'a>(
    id: &'a str,
    by_id: &BTreeMap<&'a str, &'a RevisionNode>,
    state: &mut BTreeMap<&'a str, u8>,
    path: &mut Vec<&'a str>,
) -> Result<(), SchemaError> {
    match state.get(id) {
        Some(2) => return Ok(()),
        Some(1) => {
            let mut through: Vec<String> = path.iter().map(|s| s.to_string()).collect();
            through.push(id.to_string());
            return Err(SchemaError::RevisionCycle { through });
        }
        _ => {}
    }
    state.insert(id, 1);
    path.push(id);
    if let Some(node) = by_id.get(id) {
        for parent in &node.parents {
            visit(parent.as_str(), by_id, state, path)?;
        }
    }
    path.pop();
    state.insert(id, 2);
    Ok(())
}

/// What a live dependency points at: a head, a selector's membership, a
/// schema, a policy or a template — the inputs whose change makes a
/// projection stale (architecture §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyTarget {
    Head { record: Scoped<RecordId> },
    Selector { name: String },
    Schema { name: String },
    Policy { policy: Scoped<PolicyId> },
    Template { template: Scoped<TemplateId> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub dependent: Scoped<ProjectionId>,
    pub on: DependencyTarget,
}

/// Exact current dependencies used for currentness and invalidation. Mutable
/// as heads move; never part of the evidence DAG.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LiveDependencyMap {
    pub subscriptions: Vec<Dependency>,
}

impl LiveDependencyMap {
    pub fn dependents_of(&self, target: &DependencyTarget) -> Vec<&Scoped<ProjectionId>> {
        self.subscriptions
            .iter()
            .filter(|d| &d.on == target)
            .map(|d| &d.dependent)
            .collect()
    }
}

/// The bounds under which a trigger cycle is allowed (architecture §3:
/// "only under causation, depth, work and retry limits").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerLimits {
    pub max_depth: u32,
    pub max_work: u32,
    pub max_retries: u32,
}

/// A configured rule: when `on` changes, schedule `schedules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerRule {
    pub rule_id: String,
    pub on: String,
    pub schedules: String,
    #[serde(default)]
    pub limits: Option<TriggerLimits>,
}

/// Configured rules that schedule further operations. Cycles are legitimate
/// here — a refresh that feeds a refresh — but only when every rule on the
/// cycle carries limits.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TriggerGraph {
    pub rules: Vec<TriggerRule>,
}

impl TriggerGraph {
    /// Refuse a cycle whose rules are not all bounded.
    pub fn validate(&self) -> Result<(), SchemaError> {
        let mut edges: BTreeMap<&str, Vec<&TriggerRule>> = BTreeMap::new();
        for rule in &self.rules {
            edges.entry(rule.on.as_str()).or_default().push(rule);
        }
        let mut done: BTreeSet<&str> = BTreeSet::new();
        for start in edges.keys() {
            if done.contains(start) {
                continue;
            }
            let mut stack: Vec<(&str, Vec<&str>, bool)> = vec![(start, vec![start], true)];
            while let Some((node, path, bounded)) = stack.pop() {
                for rule in edges.get(node).into_iter().flatten() {
                    let next = rule.schedules.as_str();
                    let bounded = bounded && rule.limits.is_some();
                    if let Some(at) = path.iter().position(|p| *p == next) {
                        if !bounded {
                            let mut through: Vec<String> =
                                path[at..].iter().map(|s| s.to_string()).collect();
                            through.push(next.to_string());
                            return Err(SchemaError::UnboundedTriggerCycle { through });
                        }
                        continue;
                    }
                    if path.len() > self.rules.len() {
                        continue;
                    }
                    let mut p = path.clone();
                    p.push(next);
                    stack.push((next, p, bounded));
                }
            }
            done.insert(start);
        }
        Ok(())
    }
}
