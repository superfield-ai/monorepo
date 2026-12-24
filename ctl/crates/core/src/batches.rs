//! Pending batch proposals, and the record of a composed batch
//! (`forgectl-merge-feature-lands-batch-local`).

use crate::evidence::CandidateBinding;

// Plan: forgectl-dynamic-lanes-and-pending-batches
// Intent: derive interference from live inputs while preserving atomic admission.
// Approach: explicit interference provenance and global barriers before pending-batch composition.
// Status: contract types; the derivation, splitting and barrier logic lives in `crate::lanes`. The singleton queue
// and `batch-compose` both land work: a composed batch lands whole through `merge-feature --batch`, using
// `lanes::TrunkRef` and `lanes::AdmissionRecord`. Splitting and `LiveGraph` still have no caller.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InterferenceEdge {
    pub left: String,
    pub right: String,
    pub reason: Interference,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Interference {
    SharedInterface { path: String },
    Dependency,
    SharedResource { resource: String },
    UnknownFootprint,
    GlobalBarrier { path: String },
}
#[derive(Debug, Clone)]
pub struct PendingBatchIntent {
    pub expected_trunk: String,
    pub candidates: Vec<CandidateBinding>,
    pub graph_revision: String,
    pub edges: Vec<InterferenceEdge>,
}
pub trait PendingBatchComposer {
    type UnadmittedTree;
    type Error;
    fn compose(&self, intent: &PendingBatchIntent) -> Result<Self::UnadmittedTree, Self::Error>;
    fn discard_unadmitted(&self, tree: Self::UnadmittedTree) -> Result<(), Self::Error>;
}

/// Where a composed batch stands. A batch is live until it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchState {
    Composed,
    Landed,
}

impl BatchState {
    pub fn as_str(self) -> &'static str {
        match self {
            BatchState::Composed => "composed",
            BatchState::Landed => "landed",
        }
    }
}

/// One member of a batch, in merge order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchMember {
    pub id: String,
    pub branch: String,
    /// The branch tip the batch merged.
    pub branch_sha: String,
    /// 1-based position in the batch.
    pub position: usize,
    /// The `merge: <id>` commit of this member in the batch chain. It becomes
    /// the member's `merge_commit` when the batch lands.
    pub merge_commit: String,
}

/// The verdict recorded for a batch tip: one `gate-packages` or `gate-lane`
/// line from `batch-record`, or the result of a flowd run from `run-ci --batch`
/// (`forgectl-batch-ci-through-flowd`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchEvidence {
    /// `pass`, `fail`, `void` or `refused`.
    pub verdict: String,
    pub sha: String,
    pub tree: String,
    pub packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
    /// `hand-run` for a `batch-record` line, `flowd` for a `run-ci --batch` run.
    pub source: String,
    pub recorded_at: u64,
    /// The run log id of a `flowd` run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The lane of a `gate-lane` line (`forgectl-landing-accepts-lane-proof`),
    /// `docs` or `code`. Such a record names no packages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
}

/// [`BatchEvidence::source`] of a `run-ci --batch` run.
pub const FLOWD_SOURCE: &str = "flowd";

/// A composed batch: the tested tip, the trunk it expects, and its members.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchRecord {
    pub name: String,
    pub expected_trunk: String,
    pub tip_commit: String,
    pub tip_tree: String,
    pub state: BatchState,
    pub members: Vec<BatchMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<BatchEvidence>,
    pub composed_at: u64,
    /// The admission, once the batch landed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<crate::lanes::AdmissionRecord>,
    /// What merged the members, when it was not plain git. Absent for plain git, so those records keep their bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
}

/// The composer of a record that names none.
pub const PLAIN_GIT: &str = "plain-git";

impl BatchRecord {
    /// What merged the members of this batch.
    pub fn composer(&self) -> &str {
        self.composer.as_deref().unwrap_or(PLAIN_GIT)
    }

    /// The branch that points at the tip.
    pub fn branch(&self) -> String {
        batch_branch(&self.name)
    }

    /// Whether recorded evidence clears this tip: a `pass` for its sha and tree.
    pub fn is_green(&self) -> bool {
        self.evidence.as_ref().is_some_and(|e| {
            e.verdict == "pass" && e.sha == self.tip_commit && e.tree == self.tip_tree
        })
    }

    /// [`Self::is_green`] for a project with or without an executor trust
    /// policy. Under a policy only a flowd run counts, never a hand-run line.
    pub fn is_green_under(&self, trust_policy: bool) -> bool {
        self.is_green()
            && (!trust_policy
                || self
                    .evidence
                    .as_ref()
                    .is_some_and(|e| e.source == FLOWD_SOURCE))
    }

    /// `green`, `red` (a recorded non-pass line) or `untested`.
    pub fn verdict_label(&self) -> &'static str {
        match &self.evidence {
            _ if self.is_green() => "green",
            Some(_) => "red",
            None => "untested",
        }
    }

    pub fn member_ids(&self) -> Vec<String> {
        self.members.iter().map(|m| m.id.clone()).collect()
    }
}

/// `integration/<name>`.
pub fn batch_branch(name: &str) -> String {
    format!("integration/{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record forgectl 0.25.0 wrote has no `lane`: it loads, and it is
    /// written back as it was.
    #[test]
    fn evidence_with_no_lane_loads_and_keeps_its_bytes() {
        let old = r#"{"verdict":"pass","sha":"a","tree":"b","packages":["x"],"source":"hand-run","recorded_at":1}"#;
        let mut evidence: BatchEvidence = serde_json::from_str(old).unwrap();
        assert_eq!(evidence.lane, None);
        assert_eq!(serde_json::to_string(&evidence).unwrap(), old);
        evidence.lane = Some("code".to_string());
        let new = serde_json::to_string(&evidence).unwrap();
        assert_eq!(
            serde_json::from_str::<BatchEvidence>(&new).unwrap(),
            evidence
        );
    }
}
