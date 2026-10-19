//! The typed, versioned corpus manifest and its matching rules.
//!
//! A manifest is a JSON file. It names the tasks and the repository snapshot
//! (commit id) of each, the arms, the model, budget and hardware label of each
//! arm, and the run count per arm. [`Manifest::validate`] refuses anything that
//! would make the comparison unfair, and every refusal names the mismatch.
//!
//! Matching rule: the top-level `tasks` list is the corpus. Every arm must
//! list exactly those tasks with exactly those snapshots, and every arm must
//! carry the same model, budget and hardware label as the first arm.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// The only manifest schema this build reads.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Fewer runs per arm than this cannot support a distribution claim.
pub const MIN_RUNS_PER_ARM: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    /// The repository snapshot of the task: a full commit id in hex.
    pub snapshot: String,
}

/// What kind of executor drives an arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArmKind {
    /// Recorded, deterministic runs for tests. Spends nothing.
    Fake,
    /// The forgectl arm, driven through workctl. A gated skeleton only.
    Forgectl,
    /// An external fixture arm such as GitHub. Needs an explicit opt-in.
    ExternalFixture,
    /// The coding profile's real arm (`ctx-continuation-qualification`): one
    /// harness run natively, with a plain maintained handoff, or with
    /// contextctl, as the arm's `coding_role` says. Its executor is supplied
    /// by the caller (workctl), since this crate spawns nothing.
    Coding,
}

/// Which side of the coding comparison an arm of kind `coding` is. The
/// harness, model and tools are the same in all three; only what carries the
/// session across an interruption differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodingRole {
    /// The harness and its native tools; nothing survives the interruption
    /// but the commit the task started from.
    Native,
    /// The harness plus a plain handoff note it maintains outside the
    /// workspace.
    Handoff,
    /// The harness plus contextctl capture, checkpoint and portable recovery.
    Contextctl,
}

/// The spend limit of an arm. Integers only, so reports never print floats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub tokens: u64,
    /// Millionths of a US dollar.
    pub cost_micro_usd: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arm {
    pub id: String,
    pub kind: ArmKind,
    pub model: String,
    pub budget: Budget,
    pub hardware_label: String,
    /// The tasks and snapshots this arm will run. Must equal the corpus.
    pub tasks: Vec<Task>,
    /// The harness (agent CLI and its version) a `coding` arm runs. Every
    /// coding arm of a manifest must name the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Required on a `coding` arm, refused on any other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding_role: Option<CodingRole>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub name: String,
    pub runs_per_arm: u32,
    pub tasks: Vec<Task>,
    pub arms: Vec<Arm>,
}

/// One reason a manifest is refused. `Display` names the mismatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestIssue {
    UnsupportedSchema {
        found: u32,
    },
    Empty {
        what: &'static str,
    },
    TooFewRuns {
        found: u32,
        minimum: u32,
    },
    TooFewArms {
        found: usize,
    },
    DuplicateTask {
        task: String,
    },
    DuplicateArm {
        arm: String,
    },
    BadSnapshot {
        owner: String,
        task: String,
        snapshot: String,
    },
    ArmTaskMismatch {
        arm: String,
        missing: Vec<String>,
        extra: Vec<String>,
    },
    SnapshotMismatch {
        arm: String,
        task: String,
        corpus: String,
        arm_snapshot: String,
    },
    ModelMismatch {
        arm: String,
        first_arm: String,
        first: String,
        found: String,
    },
    BudgetMismatch {
        arm: String,
        first_arm: String,
        first: Budget,
        found: Budget,
    },
    HardwareMismatch {
        arm: String,
        first_arm: String,
        first: String,
        found: String,
    },
    /// A coding arm without a role or harness, or a role on another kind.
    CodingArm {
        arm: String,
        reason: String,
    },
    HarnessMismatch {
        arm: String,
        first_arm: String,
        first: String,
        found: String,
    },
}

impl fmt::Display for ManifestIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ManifestIssue::*;
        match self {
            UnsupportedSchema { found } => write!(
                f,
                "unsupported schema_version {found}: this build reads {MANIFEST_SCHEMA_VERSION}"
            ),
            Empty { what } => write!(f, "the manifest has no {what}"),
            TooFewRuns { found, minimum } => write!(
                f,
                "runs_per_arm is {found}: at least {minimum} runs per arm are required"
            ),
            TooFewArms { found } => {
                write!(f, "the manifest has {found} arm(s): a comparison needs at least 2")
            }
            DuplicateTask { task } => write!(f, "task {task:?} is listed twice"),
            DuplicateArm { arm } => write!(f, "arm {arm:?} is listed twice"),
            BadSnapshot { owner, task, snapshot } => write!(
                f,
                "snapshot mismatch: {owner} task {task:?} has snapshot {snapshot:?}, which is not a full hex commit id"
            ),
            ArmTaskMismatch { arm, missing, extra } => write!(
                f,
                "task mismatch: arm {arm:?} lacks tasks {missing:?} and has extra tasks {extra:?}"
            ),
            SnapshotMismatch { arm, task, corpus, arm_snapshot } => write!(
                f,
                "snapshot mismatch: arm {arm:?} task {task:?} is at {arm_snapshot} but the corpus says {corpus}"
            ),
            ModelMismatch { arm, first_arm, first, found } => write!(
                f,
                "model mismatch: arm {arm:?} uses {found:?} but arm {first_arm:?} uses {first:?}"
            ),
            BudgetMismatch { arm, first_arm, first, found } => write!(
                f,
                "budget mismatch: arm {arm:?} has {} tokens / {} micro-usd but arm {first_arm:?} has {} tokens / {} micro-usd",
                found.tokens, found.cost_micro_usd, first.tokens, first.cost_micro_usd
            ),
            HardwareMismatch { arm, first_arm, first, found } => write!(
                f,
                "hardware mismatch: arm {arm:?} is labelled {found:?} but arm {first_arm:?} is labelled {first:?}"
            ),
            CodingArm { arm, reason } => write!(f, "coding arm {arm:?}: {reason}"),
            HarnessMismatch { arm, first_arm, first, found } => write!(
                f,
                "harness mismatch: arm {arm:?} runs {found:?} but arm {first_arm:?} runs {first:?}"
            ),
        }
    }
}

impl Manifest {
    /// Parse a manifest. A parse error is a refusal, not a panic.
    pub fn parse(text: &str) -> Result<Manifest, String> {
        serde_json::from_str(text).map_err(|e| format!("manifest does not parse: {e}"))
    }

    /// Every reason this manifest is refused, in a fixed order. Empty means
    /// the corpus is matched and may run.
    pub fn validate(&self) -> Vec<ManifestIssue> {
        let mut issues = Vec::new();
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            issues.push(ManifestIssue::UnsupportedSchema {
                found: self.schema_version,
            });
        }
        if self.runs_per_arm < MIN_RUNS_PER_ARM {
            issues.push(ManifestIssue::TooFewRuns {
                found: self.runs_per_arm,
                minimum: MIN_RUNS_PER_ARM,
            });
        }
        if self.tasks.is_empty() {
            issues.push(ManifestIssue::Empty { what: "tasks" });
        }
        if self.arms.len() < 2 {
            issues.push(ManifestIssue::TooFewArms {
                found: self.arms.len(),
            });
        }
        let mut seen = BTreeSet::new();
        for task in &self.tasks {
            if !seen.insert(task.id.as_str()) {
                issues.push(ManifestIssue::DuplicateTask {
                    task: task.id.clone(),
                });
            }
            if !is_commit_id(&task.snapshot) {
                issues.push(ManifestIssue::BadSnapshot {
                    owner: "corpus".into(),
                    task: task.id.clone(),
                    snapshot: task.snapshot.clone(),
                });
            }
        }
        let mut seen_arms = BTreeSet::new();
        for arm in &self.arms {
            if !seen_arms.insert(arm.id.as_str()) {
                issues.push(ManifestIssue::DuplicateArm {
                    arm: arm.id.clone(),
                });
            }
        }
        let corpus: BTreeSet<&str> = self.tasks.iter().map(|t| t.id.as_str()).collect();
        for arm in &self.arms {
            let have: BTreeSet<&str> = arm.tasks.iter().map(|t| t.id.as_str()).collect();
            let missing: Vec<String> = corpus.difference(&have).map(|s| s.to_string()).collect();
            let extra: Vec<String> = have.difference(&corpus).map(|s| s.to_string()).collect();
            if !missing.is_empty() || !extra.is_empty() {
                issues.push(ManifestIssue::ArmTaskMismatch {
                    arm: arm.id.clone(),
                    missing,
                    extra,
                });
            }
            for t in &arm.tasks {
                if let Some(c) = self.tasks.iter().find(|c| c.id == t.id) {
                    if c.snapshot != t.snapshot {
                        issues.push(ManifestIssue::SnapshotMismatch {
                            arm: arm.id.clone(),
                            task: t.id.clone(),
                            corpus: c.snapshot.clone(),
                            arm_snapshot: t.snapshot.clone(),
                        });
                    }
                }
            }
        }
        if let Some(first) = self.arms.first() {
            for arm in self.arms.iter().skip(1) {
                if arm.model != first.model {
                    issues.push(ManifestIssue::ModelMismatch {
                        arm: arm.id.clone(),
                        first_arm: first.id.clone(),
                        first: first.model.clone(),
                        found: arm.model.clone(),
                    });
                }
                if arm.budget != first.budget {
                    issues.push(ManifestIssue::BudgetMismatch {
                        arm: arm.id.clone(),
                        first_arm: first.id.clone(),
                        first: first.budget,
                        found: arm.budget,
                    });
                }
                if arm.hardware_label != first.hardware_label {
                    issues.push(ManifestIssue::HardwareMismatch {
                        arm: arm.id.clone(),
                        first_arm: first.id.clone(),
                        first: first.hardware_label.clone(),
                        found: arm.hardware_label.clone(),
                    });
                }
            }
        }
        issues.extend(self.coding_issues());
        issues
    }

    /// The coding rules: a `coding` arm names its role and harness, no other
    /// kind carries a role, and every coding arm runs the same harness.
    fn coding_issues(&self) -> Vec<ManifestIssue> {
        let mut issues = Vec::new();
        let mut first: Option<&Arm> = None;
        for arm in &self.arms {
            let coding = arm.kind == ArmKind::Coding;
            let bad = |reason: &str| ManifestIssue::CodingArm {
                arm: arm.id.clone(),
                reason: reason.into(),
            };
            if coding && arm.coding_role.is_none() {
                issues.push(bad("names no coding_role"));
            }
            if coding && arm.harness.as_deref().is_none_or(str::is_empty) {
                issues.push(bad("names no harness"));
            }
            if !coding && arm.coding_role.is_some() {
                issues.push(bad("carries a coding_role but is not of kind coding"));
            }
            if !coding {
                continue;
            }
            match first {
                None => first = Some(arm),
                Some(f) if f.harness != arm.harness => {
                    issues.push(ManifestIssue::HarnessMismatch {
                        arm: arm.id.clone(),
                        first_arm: f.id.clone(),
                        first: f.harness.clone().unwrap_or_default(),
                        found: arm.harness.clone().unwrap_or_default(),
                    })
                }
                Some(_) => {}
            }
        }
        issues
    }

    /// Parse then validate; the error text lists every refusal, one per line.
    pub fn load(text: &str) -> Result<Manifest, String> {
        let manifest = Manifest::parse(text)?;
        let issues = manifest.validate();
        if issues.is_empty() {
            Ok(manifest)
        } else {
            let lines: Vec<String> = issues.iter().map(|i| i.to_string()).collect();
            Err(format!("manifest refused:\n{}", lines.join("\n")))
        }
    }

    /// Every (arm, task, run) key in execution order: arms in manifest order,
    /// tasks in corpus order, runs 1..=runs_per_arm.
    pub fn plan(&self) -> Vec<(String, String, u32)> {
        let mut out = Vec::new();
        for arm in &self.arms {
            for task in &self.tasks {
                for run in 1..=self.runs_per_arm {
                    out.push((arm.id.clone(), task.id.clone(), run));
                }
            }
        }
        out
    }
}

/// A full commit id: 40 (sha1) or 64 (sha256) lowercase hex characters.
fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
