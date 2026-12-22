//! Can this change alter this check's result? (forge plan §4.6)

use std::path::PathBuf;

use melt_runtime::forge_jobs::StepReadRecords;
use serde::Deserialize;
use sharp::forge as sharp_forge;
use sharp_forge::{ChangedKind, Equivalence, SourceLanguage};

use super::{Component, ForgeError, ProjectRef, Unsupported};

// Plan: platform-forge-ci-memory (forge plan §4.6; working defaults 3 and 4); it waits on flowd-reuse-receipt,
//       sharp-forge-select-from-commit and fastenv-step-read-record
// Intent: a check reruns only when protected flowd cannot prove a reuse.
// Approach: Platform never decides a reuse. Protected flowd decides, and signs a new receipt for the new request
//           that names the run it reuses. What Platform can do is forecast, for a reader and for an estimate:
//           which files differ by meaning (`sharp::forge::equal_by_meaning`, for compiled Rust tests only), and
//           which of them the check could see. The forecast is computed from the same commits, and it is never sent to flowd as a claim.
// Status: implemented, compile only, untested. `src/forge_worker.rs` serves `change_effect`, `reached_tests` and flowd's
//         shadow predictions as `ci.memory`. It also serves `forecast` for the build of trunk, from the read record of
//         `trunk_build`, when the operator turned that on. No other check has a record or a forecast, because no reply
//         says whether a step is a `cargo test`. `plan_check` has no caller but `flow::walk`. `plan_check` always answers `Rerun`: `ProtectedReuse` has no
//         value, because no reuse receipt exists. Nothing here reaches a run, so every check still runs.
/// What kind of check a workflow step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    /// A `cargo test` selection. Symbol selection may place a change.
    RustTests,
    /// Any other command. Only a complete record of its reads can place a change.
    Command,
}

/// One check of a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub step_id: String,
    pub kind: CheckKind,
    /// The incarnation of the job that last ran it, when one did.
    pub last_incarnation: Option<String>,
}

/// Two commits of one bare repository: the one an earlier result is for, and the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRange {
    pub repo: PathBuf,
    pub base_oid: String,
    pub head_oid: String,
}

/// What the commits alone say about one check. It is a forecast. It lets nothing skip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forecast {
    /// Files that differ in bytes and are equal by meaning.
    pub equal_by_meaning: Vec<String>,
    /// Files that differ by meaning, or that this module cannot compare.
    pub changed: Vec<String>,
    /// Why the check could still see one of [`Forecast::changed`]. Empty with changed files means the check is
    /// known not to read any of them.
    pub may_reach: Vec<String>,
}

impl Forecast {
    /// Whether nothing found here could alter the check's result.
    pub fn looks_unaffected(&self) -> bool {
        self.changed.is_empty() || self.may_reach.is_empty()
    }
}

/// A reuse protected flowd signed for this request. It has no value in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedReuse {}

/// What happens to one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckPlan {
    /// Run the check, because of `why`. The forecast is for a reader.
    Rerun {
        why: Unsupported,
        forecast: Result<Forecast, ForgeError>,
    },
    Reuse(ProtectedReuse),
}

/// What a change is, by Sharp's reading of its two commits. It is for a reader. It lets nothing skip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeEffect {
    /// Rust files that differ in bytes and are equal by meaning. That counts for a compiled test only.
    pub equal_by_meaning: Vec<String>,
    /// Files that differ by meaning, or that Sharp cannot compare.
    pub changed: Vec<String>,
    /// Paths a check may see as new, gone or renamed. A record of opened files says nothing about them.
    pub came_or_went: Vec<String>,
    /// Files whose length differs, or could not be compared. A check sees a length without opening the file.
    pub resized: Vec<String>,
}

/// Read a change. Nothing is compiled and nothing runs.
pub fn change_effect(range: &ChangeRange) -> Result<ChangeEffect, ForgeError> {
    let sources = sharp_forge::changed_sources(&range.repo, &range.base_oid, &range.head_oid)
        .map_err(|e| ForgeError::failed("forge_memory_range_unreadable", e))?;
    let mut out = ChangeEffect::default();
    for source in &sources {
        let equal = match (&source.kind, &source.old, &source.new) {
            (ChangedKind::Modified, Some(old), Some(new)) => matches!(
                sharp_forge::equal_by_meaning(SourceLanguage::of(&source.path), old, new),
                Ok(Equivalence::Equal)
            ),
            _ => false,
        };
        if equal {
            out.equal_by_meaning.push(source.path.clone());
        } else {
            out.changed.push(source.path.clone());
            // A rename is also a change of the path that is gone.
            if let ChangedKind::Renamed { from } = &source.kind {
                out.changed.push(from.clone());
            }
        }
        if source.kind != ChangedKind::Modified {
            out.came_or_went.push(source.path.clone());
        } else if !matches!((&source.old, &source.new), (Some(a), Some(b)) if a.len() == b.len() && a != b)
        {
            // Equal texts are a change of the file's mode.
            out.resized.push(source.path.clone());
        }
    }
    Ok(out)
}

/// The Rust tests Sharp's symbol walk says a change reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached {
    pub tests: Vec<String>,
    /// Whether a documentation test can reach the change.
    pub doctests: bool,
}

/// Ask Sharp which Rust tests a change reaches. It compiles the change in Sharp's sandbox, for up to five minutes. A
/// change Sharp cannot place is an `Err` with its reasons, and it then reaches every test.
pub fn reached_tests(range: &ChangeRange) -> Result<Reached, ForgeError> {
    let request = sharp_forge::SelectionFromCommit {
        repo: range.repo.clone(),
        base_oid: range.base_oid.clone(),
        head_oid: range.head_oid.clone(),
    };
    let runner = sharp::cargo_check::SandboxedCheck::from_env();
    let found = sharp_forge::select_from_commit(&request, "sharp", &runner).map_err(|e| {
        ForgeError::from(
            Unsupported::new(
                "forge_change_not_placed",
                Component::Sharp,
                "sharp-forge-select-from-commit",
            )
            .because(e),
        )
    })?;
    // A walk that left the trait edges out can miss a test.
    if found.fallback || !found.trait_impl_edges {
        return Err(ForgeError::failed(
            "forge_change_not_placed",
            "the selection does not cover every edge",
        ));
    }
    Ok(Reached {
        tests: found.selected_tests,
        doctests: found.doctests,
    })
}

/// Forecast one check over one range. `records` are the kept read records of the runs `check` may name. Without them no
/// command is ever known to miss a change.
pub fn forecast(
    check: &Check,
    range: &ChangeRange,
    records: Option<&StepReadRecords>,
) -> Result<Forecast, ForgeError> {
    let effect = change_effect(range)?;
    let mut out = Forecast::default();
    match check.kind {
        CheckKind::RustTests => {
            out.equal_by_meaning = effect.equal_by_meaning;
            out.changed = effect.changed;
        }
        // Only a compiled test ignores spacing and comments. A formatter, a linter or a guard that reads the source text
        // does not, so for any other command every file that differs in bytes is a change.
        CheckKind::Command => {
            out.changed = effect.changed;
            out.changed.extend(effect.equal_by_meaning);
        }
    }
    if out.changed.is_empty() {
        return Ok(out);
    }
    match check.kind {
        CheckKind::RustTests => match reached_tests(range) {
            Ok(reached) => {
                if !reached.tests.is_empty() {
                    let n = reached.tests.len();
                    out.may_reach.push(format!("{n} tests reach the change"));
                }
                if reached.doctests {
                    out.may_reach
                        .push("a documentation test can reach the change".to_string());
                }
            }
            Err(e) => out.may_reach.push(e.to_string()),
        },
        CheckKind::Command => match &check.last_incarnation {
            None => out
                .may_reach
                .push("the check has no earlier run".to_string()),
            Some(incarnation) => {
                let reads = match records {
                    Some(kept) => kept.complete(incarnation, &check.step_id),
                    None => {
                        melt_runtime::forge_jobs::complete_step_reads(incarnation, &check.step_id)
                    }
                };
                match reads {
                    Ok(reads) => {
                        for path in &out.changed {
                            if reads.contains(path) {
                                out.may_reach.push(format!("the step read {path}"));
                            }
                        }
                        // A record of opened files says nothing about a file that was not there to open.
                        for path in &effect.came_or_went {
                            out.may_reach
                                .push(format!("added, removed or renamed: {path}"));
                        }
                        for path in &effect.resized {
                            out.may_reach
                                .push(format!("its size or mode changed: {path}"));
                        }
                        // Two commits never have the same Git folder, and no diff of their trees shows that.
                        if reads.iter().any(|p| p == ".git" || p.starts_with(".git/")) {
                            out.may_reach
                                .push("the step read the Git folder".to_string());
                        }
                    }
                    Err(r) => out.may_reach.push(format!("{}: {}", r.code, r.message)),
                }
            }
        },
    }
    Ok(out)
}

// Plan: platform-forge-ci-memory; the other side is flowd-reuse-receipt, in shadow (forge plan §4.6: "It starts in
//       shadow: the check still runs, and flowd compares")
// Intent: a reader sees what flowd would have reused, beside what Sharp says of the change.
// Approach: Platform keeps its own copy of `forge_flowd_protocol::forge_host::ReusePredictions`, because it links no ctl
//           crate. An answer that is not shadow, or that does not say every check still runs, is refused whole.
// Status: implemented, compile only, untested. `forge_worker.rs` serves it as `ci.memory` when the forge is on.
/// The schema of flowd's shadow log.
const PREDICTIONS_SCHEMA: &str = "flowd.reuse-predictions.v1";

/// flowd's shadow log of one project, newest run first. It is never evidence.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Predictions {
    schema: String,
    project_id: String,
    mode: String,
    every_check_still_runs: bool,
    pub runs: Vec<PredictedRun>,
    /// True when flowd left older runs out.
    pub more: bool,
    /// Records flowd could not read.
    pub unreadable: u32,
}

/// The predictions for one run of the pinned gate.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PredictedRun {
    pub execution_id: String,
    pub source_oid: String,
    pub decided_at: u64,
    pub checks: Vec<PredictedCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PredictedCheck {
    pub step_id: String,
    pub decision: String,
    pub because: Vec<String>,
    /// The earlier run whose result would have stood for this check.
    pub would_reuse: Option<EarlierRun>,
    /// What running the check said. `None` while it has no result.
    pub passed: Option<bool>,
    /// A reuse was predicted and the check failed.
    pub miss: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EarlierRun {
    pub execution_id: String,
    pub source_oid: String,
}

impl Predictions {
    /// Refuse anything but a shadow log of this project in which every check ran.
    pub(super) fn require_shadow_of(&self, project: &ProjectRef) -> Result<(), ForgeError> {
        let ran = |c: &PredictedCheck| c.decision == "run";
        let holds = self.schema == PREDICTIONS_SCHEMA
            && self.project_id == project.project.to_string()
            && self.mode == "shadow"
            && self.every_check_still_runs
            && self.runs.iter().all(|r| r.checks.iter().all(ran));
        if holds {
            return Ok(());
        }
        Err(ForgeError::failed(
            "forge_plan_reply_unreadable",
            "the predictions are not a shadow log of this project",
        ))
    }

    /// The newest run flowd decided for this commit.
    pub fn of_commit(&self, commit_oid: &str) -> Option<&PredictedRun> {
        self.runs.iter().find(|r| r.source_oid == commit_oid)
    }
}

/// Plan one check. Always `Rerun`.
pub fn plan_check(check: &Check, range: &ChangeRange) -> CheckPlan {
    CheckPlan::Rerun {
        why: Unsupported::new(
            "forge_memory_no_reuse_receipt",
            Component::Ctl,
            "flowd-reuse-receipt",
        ),
        // `flow::walk` has no kept record. The worker asks `forecast` itself, with the ones it has.
        forecast: forecast(check, range, None),
    }
}
