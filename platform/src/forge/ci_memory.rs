//! Can this change alter this check's result? (forge plan §4.6)

use std::path::PathBuf;

use melt_runtime::forge_jobs::StepReadRecords;
use serde::Deserialize;
use sharp::forge as sharp_forge;
use sharp_forge::{ChangedKind, Equivalence, SourceLanguage};

use super::ci::StoredGreen;
use super::{Component, ForgeError, ProjectRef, Unsupported};
use crate::ci_receipt::{verify_reuse, Binding, TrustedKeys};

// Plan: platform-forge-ci-memory (forge plan §4.6; working defaults 3 and 4); it waits on flowd-reuse-receipt,
//       sharp-forge-select-from-commit and fastenv-step-read-record
// Intent: a check reruns only when protected flowd cannot prove a reuse.
// Approach: Platform never decides a reuse. Protected flowd decides, and signs a new receipt for the new request
//           that names the run it reuses. What Platform can do is forecast, for a reader and for an estimate:
//           which files differ by meaning (`sharp::forge::equal_by_meaning`, for compiled Rust tests only), and
//           which of them the check could see. The forecast is computed from the same commits, and it is never sent to flowd as a claim.
//           The decision reaches Platform in one form only: a reuse receipt that answered a request. `ProtectedReuse` is
//           made from it, by the verifier, as `ProtectedGreen` is made from a run's receipt.
// Status: implemented, compile only, untested. `src/forge_worker.rs` serves `change_effect`, `reached_tests`, flowd's
//         predictions and a `ProtectedReuse` of the head commit as `ci.memory`. It also serves `forecast` for the build of
//         trunk, from the read record of `trunk_build`, when the operator turned that on. No other check has a record or a
//         forecast, because no reply says whether a step is a `cargo test`. `plan_check` has no caller but `flow::walk`.
//         No reuse receipt exists today: flowd signs one only after the owner approved a clean shadow sample, and Platform
//         asks for one only for a project with `reuse_decided_in`. Until both hold, every check still runs.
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

/// A reuse protected flowd signed for one request. Only [`ProtectedReuse::prove`] makes one. It says that no check ran for
/// that request, and it lands nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedReuse {
    commit_oid: String,
    reused_execution: String,
    reused_commit: String,
}

impl ProtectedReuse {
    /// Verify the reuse receipt Platform stored for a request, with the keys trusted now. The dispatcher checked before
    /// that Platform holds the reused run's own receipt (`ci_runs.rs`, `record`).
    pub fn prove(
        project: &ProjectRef,
        stored: &StoredGreen<'_>,
        keys: &TrustedKeys,
        now: u64,
    ) -> Result<ProtectedReuse, ForgeError> {
        let refuse = |why: &str| ForgeError::failed("forge_no_protected_reuse", why);
        let project_id = project.project.to_string();
        let binding = Binding {
            project_id: &project_id,
            commit_sha: stored.commit_oid,
            workflow_digest: stored.manifest,
            policy_version: stored.policy_version,
            prototype_unprotected_ok: false,
        };
        let verified = verify_reuse(stored.receipt, &binding, keys, now).map_err(refuse)?;
        if verified.digest != stored.receipt_digest {
            return Err(refuse("receipt_is_not_the_stored_one"));
        }
        let from = verified.reused.ok_or_else(|| refuse("receipt_malformed"))?;
        Ok(ProtectedReuse {
            commit_oid: verified.source_oid,
            reused_execution: from.execution_id,
            reused_commit: from.source_oid,
        })
    }

    /// The commit whose checks did not run.
    pub fn commit_oid(&self) -> &str {
        &self.commit_oid
    }

    /// flowd's attempt whose result stands for them.
    pub fn reused_execution(&self) -> &str {
        &self.reused_execution
    }

    /// The commit that attempt tested.
    pub fn reused_commit(&self) -> &str {
        &self.reused_commit
    }
}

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

// Plan: platform-forge-ci-memory; the other side is flowd-reuse-receipt (forge plan §4.6: "It starts in shadow: the check
//       still runs, and flowd compares")
// Intent: a reader sees what flowd would have reused, beside what Sharp says of the change.
// Approach: Platform keeps its own copy of `forge_flowd_protocol::forge_host::ReusePredictions`, because it links no ctl
//           crate. The answer says `shadow` and that every check still runs, or `enforce` and that it need not. Any other
//           pair is refused whole. Each run in the log is an attempt that began, so each of its checks ran in both modes.
// Status: implemented, compile only, untested. `forge_worker.rs` serves it as `ci.memory` when the forge is on.
/// The schema of flowd's log.
const PREDICTIONS_SCHEMA: &str = "flowd.reuse-predictions.v1";

/// flowd's log of what it predicted for one project, newest run first. It is never evidence.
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
    /// Where the project stands against the rule that turns a reuse on, as flowd states it.
    #[serde(default)]
    pub approval: Option<ApprovalState>,
}

/// The predictions for one run: of the pinned gate, or of a registered workflow version.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PredictedRun {
    pub execution_id: String,
    pub source_oid: String,
    pub decided_at: u64,
    pub checks: Vec<PredictedCheck>,
    /// The registered workflow version of the run. Empty for the pinned gate.
    #[serde(default)]
    pub workflow_version: String,
    /// Inputs of the run that are named and not pinned.
    #[serde(default)]
    pub not_pinned: Vec<String>,
}

// Plan: platform-forge-ci-memory (forge plan §4.6); checklist "Next, in order" item 2. The other side is
//       `ctl/crates/flowd/src/check_reuse_inputs.rs` and `forge_flowd_protocol::forge_host::InputPrediction`.
// Intent: a reader sees, per run and per step, what flowd predicted, what the step read, and whether that was right.
// Approach: Platform's own copies of flowd's log types, because it links no ctl crate. Every field has a default, so
//           a flowd that states less still reads. Platform adds nothing to a prediction and decides nothing from one.
// Status: prototype. Ran on the forge demo on 23 December 2026, no test.
/// What flowd predicted for one step from the inputs its flow file declares, and what the step then did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct InputPrediction {
    pub declared: Vec<String>,
    pub prediction: String,
    pub because: Vec<String>,
    pub source: Option<EarlierRun>,
    pub changed: Vec<String>,
    pub reads: Option<SeenReads>,
    pub millis: Option<u64>,
    /// `hit`, `miss` or `ran`. `None` until the step ended.
    pub outcome: Option<String>,
    pub miss_cause: Vec<String>,
}

/// What a step was seen to read in its checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SeenReads {
    pub paths: Vec<String>,
    pub path_count: u64,
    pub gaps: Vec<String>,
    pub outside_declared: Vec<String>,
    pub not_in_commit: Vec<String>,
    pub usable: bool,
    pub unusable_because: Vec<String>,
}

/// flowd's statement of the approval rule's state (`docs/engineering-strategy.md`, "Enforce stays off").
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ApprovalState {
    pub enforced: bool,
    pub counted: SampleState,
    pub by_declared_inputs: SampleState,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SampleState {
    pub comparisons: u64,
    pub hits: u64,
    pub misses: u64,
    pub first_at: Option<u64>,
    pub last_at: Option<u64>,
    pub clean_secs: u64,
    pub hit_millis: u64,
}

/// One step of one run in flowd's log, as a page row and an API row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRow {
    pub execution_id: String,
    pub commit: String,
    pub decided_at: u64,
    pub step_id: String,
    /// `reuse` or `run`.
    pub predicted: &'static str,
    /// `hit`, `miss`, `ran`, or `pending` while the step has no result.
    pub outcome: &'static str,
    pub passed: Option<bool>,
    pub millis: Option<u64>,
    /// Why, in one line: the run whose result would have stood, or the first reason to run.
    pub why: String,
    /// What the step opened, in one line.
    pub read: String,
}

/// The counts of a log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogTotals {
    pub runs: u64,
    pub steps: u64,
    pub predicted_reuse: u64,
    pub hits: u64,
    pub misses: u64,
    /// Steps that ran with no reuse predicted.
    pub ran: u64,
    pub pending: u64,
    /// The milliseconds the steps with a hit ran: what a reuse would have saved.
    pub saved_millis: u64,
    /// The milliseconds of every step with a known time.
    pub ran_millis: u64,
}

impl PredictedCheck {
    /// Whether flowd predicted that an earlier result would have stood: by an identical tree or by declared inputs.
    pub fn predicted_reuse(&self) -> bool {
        self.would_reuse.is_some()
            || self
                .inputs
                .as_ref()
                .is_some_and(|i| i.prediction == "reuse")
    }

    fn outcome(&self) -> &'static str {
        match (self.passed, self.predicted_reuse()) {
            (None, _) => "pending",
            (Some(true), true) => "hit",
            (Some(false), true) => "miss",
            (Some(_), false) => "ran",
        }
    }

    fn millis(&self) -> Option<u64> {
        self.inputs.as_ref().and_then(|i| i.millis)
    }
}

impl Predictions {
    /// The counts over the runs flowd answered with.
    pub fn totals(&self) -> LogTotals {
        let mut t = LogTotals {
            runs: self.runs.len() as u64,
            ..LogTotals::default()
        };
        for check in self.runs.iter().flat_map(|r| &r.checks) {
            t.steps += 1;
            t.predicted_reuse += u64::from(check.predicted_reuse());
            let millis = check.millis().unwrap_or(0);
            t.ran_millis += millis;
            match check.outcome() {
                "hit" => {
                    t.hits += 1;
                    t.saved_millis += millis;
                }
                "miss" => t.misses += 1,
                "ran" => t.ran += 1,
                _ => t.pending += 1,
            }
        }
        t
    }

    /// One row for each step of each run, newest run first.
    pub fn step_rows(&self) -> Vec<StepRow> {
        let short = |oid: &str| oid.chars().take(12).collect::<String>();
        let mut rows = Vec::new();
        for run in &self.runs {
            for check in &run.checks {
                let inputs = check.inputs.as_ref();
                let source = check
                    .would_reuse
                    .as_ref()
                    .or_else(|| inputs.and_then(|i| i.source.as_ref()));
                let why = if check.predicted_reuse() {
                    let by = if check.would_reuse.is_some() {
                        "an identical tree"
                    } else {
                        "the same declared inputs"
                    };
                    match source {
                        Some(s) => format!(
                            "{by} as the run of commit {} that passed",
                            short(&s.source_oid)
                        ),
                        None => by.to_string(),
                    }
                } else {
                    let first = inputs
                        .and_then(|i| i.because.first())
                        .or(check.because.first());
                    first.cloned().unwrap_or_default()
                };
                let read = match inputs.and_then(|i| i.reads.as_ref()) {
                    None => "no record".to_string(),
                    Some(r) if r.path_count == 0 && r.unusable_because.is_empty() => {
                        "opened no file".to_string()
                    }
                    Some(r) if r.path_count == 0 => "no record".to_string(),
                    Some(r) => {
                        let shown: Vec<&str> = r.paths.iter().take(4).map(String::as_str).collect();
                        let more = if r.path_count > 4 { ", ..." } else { "" };
                        format!("{} opened: {}{more}", r.path_count, shown.join(", "))
                    }
                };
                rows.push(StepRow {
                    execution_id: run.execution_id.clone(),
                    commit: short(&run.source_oid),
                    decided_at: run.decided_at,
                    step_id: check.step_id.clone(),
                    predicted: if check.predicted_reuse() {
                        "reuse"
                    } else {
                        "run"
                    },
                    outcome: check.outcome(),
                    passed: check.passed,
                    millis: check.millis(),
                    why,
                    read,
                });
            }
        }
        rows
    }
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
    /// The prediction from the step's declared inputs, for a run of a registered workflow version.
    #[serde(default)]
    pub inputs: Option<InputPrediction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EarlierRun {
    pub execution_id: String,
    pub source_oid: String,
}

impl Predictions {
    /// Refuse anything but a log of this project in which every logged check ran.
    pub(super) fn require_log_of(&self, project: &ProjectRef) -> Result<(), ForgeError> {
        let ran = |c: &PredictedCheck| c.decision == "run";
        let known_mode = matches!(
            (self.mode.as_str(), self.every_check_still_runs),
            ("shadow", true) | ("enforce", false)
        );
        let holds = self.schema == PREDICTIONS_SCHEMA
            && self.project_id == project.project.to_string()
            && known_mode
            && self.runs.iter().all(|r| r.checks.iter().all(ran));
        if holds {
            return Ok(());
        }
        Err(ForgeError::failed(
            "forge_plan_reply_unreadable",
            "the predictions are not a log of this project in a known mode",
        ))
    }

    /// `shadow` or `enforce`.
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Whether flowd may answer a request with an earlier result.
    pub fn enforces(&self) -> bool {
        self.mode == "enforce"
    }

    /// The newest run flowd decided for this commit.
    pub fn of_commit(&self, commit_oid: &str) -> Option<&PredictedRun> {
        self.runs.iter().find(|r| r.source_oid == commit_oid)
    }
}

/// Plan one check. It reruns, unless protected flowd's own reuse of this very commit is proven. A reuse covers every
/// check of a request or none, so one proof answers for each of them.
pub fn plan_check(check: &Check, range: &ChangeRange, reuse: Option<ProtectedReuse>) -> CheckPlan {
    if let Some(reuse) = reuse.filter(|r| r.commit_oid == range.head_oid) {
        return CheckPlan::Reuse(reuse);
    }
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
