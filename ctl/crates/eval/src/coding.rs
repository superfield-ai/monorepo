//! The coding profile's continuation evaluation (`ctx-continuation-evaluation`,
//! `docs/contextctl/architecture.md` §11.1, PRD §15).
//!
//! The question is whether contextctl's continuation release helps real coding
//! work. `ctx-continuation-qualification` showed the custody and recovery
//! boundaries survive end to end; survival is not value. Value needs a
//! comparison, and a comparison needs three arms over one workload:
//!
//! - **baseline** — the same capable harness and its native tools, with no
//!   contextctl. Each session starts from the workspace and whatever it can
//!   rediscover.
//! - **handoff** — the same harness and tools plus a plain maintained handoff:
//!   the note a careful human or model writes for the next session. This is
//!   the cheap thing contextctl has to beat, so it carries its own margin
//!   rather than being a column in the report.
//! - **candidate** — the same harness and the same native tools with
//!   contextctl in the loop.
//!
//! The task-level gate is [`crate::support`]'s, so everything it enforces
//! holds here: a versioned chronological held-out workload, a declared sample
//! size that is the whole workload, utility margins, a budget, deployment
//! limits and declared claims, all fixed by a digest before evaluation;
//! independent outcome checks; every assigned task in the denominator;
//! unknowns judged at their worst and reported as uncertainty; separate
//! continuity, retrieval and end-task claims; and correctness and authority
//! regressions.
//!
//! What this module adds, all declared before evaluation in
//! [`CodingPreregistration`]:
//! - [`DeclaredHarness`]: the one harness, version and set of native tools
//!   every arm runs. A task whose run had another harness, another version,
//!   other tools, or contextctl in an arm the registration did not give it to
//!   is a confounder, and forbids an improvement claim because it could
//!   explain the difference.
//! - The coding outcomes criterion 4 asks for, per arm and over the whole
//!   workload: completed-change correctness and its false-completion rate,
//!   repeated errors, cross-package and cross-branch regressions, lost work
//!   and recovery effort against a recovery budget.
//! - [`DeclaredCapability`]: each capability claim is bound before evaluation
//!   to the assigned tasks it rests on. It is supported only when every one of
//!   them passed, so a capability claim can never reach past the cases that
//!   actually passed.
//!
//! Total effort is the candidate's task effort plus its recovery effort. An
//! unreported measurement is unknown, never zero, and leaves what rests on it
//! unknown. Every reason a release or improvement claim is refused is named in
//! [`Readiness::Forbidden`]; [`render`] publishes the losses, the critical
//! correctness and authority regressions, the total recovery effort and that
//! decision.

use crate::support::{
    self, ArmSummary, CaseResult, ClaimKind, ClaimStatus, Effort, Evaluation, MarginResult,
    Preregistration, Rate, Readiness, SupportArm, Total,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub const CODING_PREREG_VERSION: u32 = 1;

/// The one harness every arm runs, with the native tools every arm has. The
/// comparison is only about contextctl when nothing else differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredHarness {
    pub name: String,
    pub version: String,
    /// The harness's own tools. Every arm, including the baseline, has these.
    pub native_tools: BTreeSet<String>,
}

/// A capability claim, bound to the assigned tasks it rests on before the
/// evaluation runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredCapability {
    pub id: String,
    pub statement: String,
    /// Assigned tasks that must all pass for the claim to stand.
    pub cases: Vec<String>,
}

/// The candidate's limit on recovery effort over the whole workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryBudget {
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

/// Coding margins, declared before evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingMargins {
    /// Verified-correct gain over the plain maintained-handoff arm. The gate's
    /// own margin is the gain over the native baseline.
    pub min_correct_gain_over_handoff_permille: i64,
    /// Changes reported complete that no independent check confirmed, over the
    /// whole workload.
    pub max_false_completion_permille: i64,
    pub max_repeated_errors: u64,
    pub max_cross_package_regressions: u64,
    pub max_cross_branch_regressions: u64,
    pub max_lost_work_items: u64,
    pub recovery_budget: RecoveryBudget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingPreregistration {
    pub schema_version: u32,
    /// The task-level gate. Its baseline is the harness and its native tools
    /// with no contextctl; its candidate is the same harness with contextctl.
    pub gate: Preregistration,
    /// The plain maintained-handoff arm, over the same workload.
    pub handoff: SupportArm,
    pub harness: DeclaredHarness,
    pub margins: CodingMargins,
    /// May be empty: then no capability is claimed.
    pub capabilities: Vec<DeclaredCapability>,
}

impl CodingPreregistration {
    /// FNV-1a over the canonical JSON, like the gate's.
    pub fn digest(&self) -> String {
        let text = serde_json::to_string(self).expect("a preregistration serializes");
        let mut h: u64 = 0xcbf29ce484222325;
        for b in text.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("{h:016x}")
    }

    /// Every arm the registration declares, baseline first.
    pub fn arms(&self) -> [&SupportArm; 3] {
        [&self.gate.baseline, &self.handoff, &self.gate.candidate]
    }

    pub fn validate(&self) -> Vec<String> {
        let mut out = self.gate.validate();
        if self.schema_version != CODING_PREREG_VERSION {
            out.push(format!(
                "unsupported coding schema_version {}: this build reads {CODING_PREREG_VERSION}",
                self.schema_version
            ));
        }
        for other in [&self.gate.baseline, &self.gate.candidate] {
            if self.handoff.id == other.id {
                out.push(format!(
                    "the maintained-handoff arm and {} are the same arm: a handoff baseline must be its own arm",
                    other.id
                ));
            }
        }
        if self.harness.name.is_empty() || self.harness.version.is_empty() {
            out.push("the harness is not declared by name and version".into());
        }
        if self.harness.native_tools.is_empty() {
            out.push(
                "no native tool is declared: the arms must share the harness's own tools".into(),
            );
        }
        let assigned: BTreeSet<&str> = self
            .gate
            .workload
            .cases
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        let mut ids = BTreeSet::new();
        for c in &self.capabilities {
            if !ids.insert(c.id.as_str()) {
                out.push(format!("capability {:?} is declared twice", c.id));
            }
            if c.statement.is_empty() {
                out.push(format!("capability {:?} states nothing", c.id));
            }
            if c.cases.is_empty() {
                out.push(format!(
                    "capability {:?} rests on no assigned task: it could not be earned",
                    c.id
                ));
            }
            for case in &c.cases {
                if !assigned.contains(case.as_str()) {
                    out.push(format!(
                        "capability {:?} rests on {case:?}, which is not assigned",
                        c.id
                    ));
                }
            }
        }
        out
    }
}

/// What the coding run observed for one arm and one assigned task, beside the
/// gate's own [`CaseResult`]. Every measurement is optional: `None` is
/// unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingObservation {
    pub preregistration: String,
    pub arm: String,
    pub case: String,
    /// The harness this run actually had.
    pub harness: String,
    pub harness_version: String,
    pub native_tools: BTreeSet<String>,
    /// Whether contextctl was in the loop. Only the candidate arm may have it.
    pub contextctl: bool,
    /// The arm reported the change complete.
    pub reported_complete: Option<bool>,
    /// Errors the arm made again that were already on record before the task.
    pub repeated_errors: Option<u64>,
    /// Regressions the change caused outside the task's own package.
    pub cross_package_regressions: Option<u64>,
    /// Regressions the change caused on another branch.
    pub cross_branch_regressions: Option<u64>,
    /// Work done again because it was lost between sessions.
    pub lost_work_items: Option<u64>,
    pub recovery_model_tokens: Option<u64>,
    pub recovery_cost_micro_usd: Option<u64>,
    pub recovery_human_minutes: Option<u64>,
    #[serde(default)]
    pub note: Option<String>,
}

impl CodingObservation {
    /// An observation with nothing measured, under the registered harness.
    pub fn unmeasured(
        prereg: &str,
        harness: &DeclaredHarness,
        arm: &str,
        case: &str,
        contextctl: bool,
    ) -> Self {
        CodingObservation {
            preregistration: prereg.into(),
            arm: arm.into(),
            case: case.into(),
            harness: harness.name.clone(),
            harness_version: harness.version.clone(),
            native_tools: harness.native_tools.clone(),
            contextctl,
            reported_complete: None,
            repeated_errors: None,
            cross_package_regressions: None,
            cross_branch_regressions: None,
            lost_work_items: None,
            recovery_model_tokens: None,
            recovery_cost_micro_usd: None,
            recovery_human_minutes: None,
            note: None,
        }
    }
}

/// Every arm's results for every assigned task, including the handoff arm's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingResults {
    pub tasks: Vec<CaseResult>,
    pub observations: Vec<CodingObservation>,
}

/// One arm's coding outcomes over the whole assigned workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingArm {
    pub arm: String,
    /// Assigned tasks with no coding observation.
    pub missing: Vec<String>,
    /// Tasks the arm reported the change complete for.
    pub reported_complete: Rate,
    /// Reported complete and independently confirmed correct. The denominator
    /// is the tasks this arm reported complete, and is reported with it; the
    /// margin is on `false_completion`, whose denominator is the workload.
    pub completed_change_correct: Rate,
    /// Reported complete without an independent confirmation, over the whole
    /// assigned workload.
    pub false_completion: Rate,
    pub repeated_errors: Total,
    pub cross_package_regressions: Total,
    pub cross_branch_regressions: Total,
    pub lost_work_items: Total,
    pub recovery: Effort,
    /// Tasks whose harness, version, native tools or contextctl assignment
    /// were not the registered ones.
    pub confounded: Vec<String>,
    /// Tasks that passed every coding check.
    pub passed: Vec<String>,
    /// Tasks that did not pass, and why.
    pub failures: Vec<String>,
}

/// Whether one task passed for one arm: independently verified correct,
/// reported complete, with no repeated error, no cross-package or
/// cross-branch regression and no lost work. Any unknown keeps it unknown.
fn passed(result: Option<&CaseResult>, obs: Option<&CodingObservation>) -> Option<bool> {
    let (r, o) = (result?, obs?);
    let mut unknown = false;
    for v in [r.verified_correct(), o.reported_complete] {
        match v {
            Some(false) => return Some(false),
            None => unknown = true,
            Some(true) => {}
        }
    }
    for v in [
        o.repeated_errors,
        o.cross_package_regressions,
        o.cross_branch_regressions,
        o.lost_work_items,
    ] {
        match v {
            Some(0) => {}
            Some(_) => return Some(false),
            None => unknown = true,
        }
    }
    (!unknown).then_some(true)
}

fn summarize_coding(
    prereg: &CodingPreregistration,
    arm: &SupportArm,
    tasks: &BTreeMap<&str, &CaseResult>,
    observations: &BTreeMap<&str, &CodingObservation>,
) -> CodingArm {
    let assigned = prereg.gate.workload.cases.len() as u64;
    let h = &prereg.harness;
    let with_contextctl = arm.id == prereg.gate.candidate.id;
    let mut s = CodingArm {
        arm: arm.id.clone(),
        missing: Vec::new(),
        reported_complete: Rate {
            assigned,
            ..Rate::default()
        },
        completed_change_correct: Rate::default(),
        false_completion: Rate {
            assigned,
            ..Rate::default()
        },
        repeated_errors: Total::default(),
        cross_package_regressions: Total::default(),
        cross_branch_regressions: Total::default(),
        lost_work_items: Total::default(),
        recovery: Effort::default(),
        confounded: Vec::new(),
        passed: Vec::new(),
        failures: Vec::new(),
    };
    for case in &prereg.gate.workload.cases {
        let id = case.id.as_str();
        let Some(o) = observations.get(id) else {
            s.missing.push(case.id.clone());
            s.failures.push(format!("{id}: no coding observation"));
            for t in [
                &mut s.repeated_errors,
                &mut s.cross_package_regressions,
                &mut s.cross_branch_regressions,
                &mut s.lost_work_items,
            ] {
                t.unknown += 1;
            }
            s.recovery.add_unknown();
            continue;
        };
        if o.harness != h.name || o.harness_version != h.version {
            s.confounded.push(format!(
                "{id}: ran harness {} {} instead of {} {}",
                o.harness, o.harness_version, h.name, h.version
            ));
        }
        if o.native_tools != h.native_tools {
            let missing: Vec<&str> = h
                .native_tools
                .difference(&o.native_tools)
                .map(String::as_str)
                .collect();
            let extra: Vec<&str> = o
                .native_tools
                .difference(&h.native_tools)
                .map(String::as_str)
                .collect();
            s.confounded.push(format!(
                "{id}: native tools differ from the registered set (missing {missing:?}, extra {extra:?})"
            ));
        }
        if o.contextctl != with_contextctl {
            s.confounded.push(format!(
                "{id}: ran {} contextctl, which the registration gives {} this arm",
                if o.contextctl { "with" } else { "without" },
                if with_contextctl {
                    "to"
                } else {
                    "to no arm but"
                },
            ));
        }
        let verified = tasks.get(id).and_then(|r| r.verified_correct());
        if let Some(complete) = o.reported_complete {
            s.reported_complete.known += 1;
            s.reported_complete.yes += complete as u64;
            if complete {
                s.completed_change_correct.assigned += 1;
                if let Some(v) = verified {
                    s.completed_change_correct.known += 1;
                    s.completed_change_correct.yes += v as u64;
                }
            }
            match (complete, verified) {
                (false, _) => s.false_completion.known += 1,
                (true, Some(v)) => {
                    s.false_completion.known += 1;
                    s.false_completion.yes += !v as u64;
                }
                (true, None) => {}
            }
        }
        s.repeated_errors.add(o.repeated_errors);
        s.cross_package_regressions.add(o.cross_package_regressions);
        s.cross_branch_regressions.add(o.cross_branch_regressions);
        s.lost_work_items.add(o.lost_work_items);
        s.recovery.add(
            o.recovery_model_tokens,
            o.recovery_cost_micro_usd,
            o.recovery_human_minutes,
        );
        match passed(tasks.get(id).copied(), Some(o)) {
            Some(true) => s.passed.push(case.id.clone()),
            other => s.failures.push(format!(
                "{id}: {}{}",
                if other.is_none() {
                    "not measured through"
                } else {
                    "did not pass"
                },
                o.note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            )),
        }
    }
    s
}

/// One declared capability's standing after the evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityClaim {
    pub id: String,
    pub statement: String,
    pub status: ClaimStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingEvaluation {
    pub preregistration: String,
    /// The task-level gate over the native baseline and the candidate.
    pub gate: Evaluation,
    /// The plain maintained-handoff arm, judged by the same rules.
    pub handoff: ArmSummary,
    pub baseline_coding: CodingArm,
    pub handoff_coding: CodingArm,
    pub candidate_coding: CodingArm,
    pub margins: Vec<MarginResult>,
    pub capabilities: Vec<CapabilityClaim>,
    pub confounders: Vec<String>,
    /// Each arm's task effort plus its recovery effort, baseline first.
    pub total_effort_by_arm: [(String, Effort); 3],
    /// The candidate's task effort plus its recovery effort.
    pub total_effort: Effort,
    pub recovery_exceeded: Vec<String>,
    /// The measured release decision.
    pub readiness: Readiness,
}

/// A margin judged on the worst case the unknowns allow. `None` means the
/// unknowns alone decide it, which is not evidence.
fn at_most(name: &'static str, max: i64, worst: i64, best: i64) -> MarginResult {
    MarginResult {
        name,
        claim: ClaimKind::EndTask,
        required: format!("<= {max}"),
        observed: Some((worst, best)),
        passed: if worst <= max {
            Some(true)
        } else if best > max {
            Some(false)
        } else {
            None
        },
    }
}

fn at_least(name: &'static str, min: i64, worst: i64, best: i64) -> MarginResult {
    MarginResult {
        name,
        claim: ClaimKind::EndTask,
        required: format!(">= {min}"),
        observed: Some((worst, best)),
        passed: if worst >= min {
            Some(true)
        } else if best < min {
            Some(false)
        } else {
            None
        },
    }
}

/// A counted total: unknown anywhere leaves the margin unknown, since an
/// unreported count could be any number.
fn counted(name: &'static str, max: u64, t: &Total) -> MarginResult {
    let observed = (t.unknown == 0).then_some((t.sum as i64, t.sum as i64));
    MarginResult {
        name,
        claim: ClaimKind::EndTask,
        required: format!("<= {max}"),
        observed,
        passed: observed.map(|(v, _)| v <= max as i64),
    }
}

/// Evaluate a coding run of all three arms against `prereg`. Refuses results
/// that do not belong to this registration rather than reporting over them.
pub fn evaluate(
    prereg: &CodingPreregistration,
    results: &CodingResults,
) -> Result<CodingEvaluation, String> {
    let issues = prereg.validate();
    if !issues.is_empty() {
        return Err(format!("preregistration refused:\n{}", issues.join("\n")));
    }
    let digest = prereg.digest();
    let gate_digest = prereg.gate.digest();
    let assigned: BTreeSet<&str> = prereg
        .gate
        .workload
        .cases
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    let arms: BTreeSet<&str> = prereg.arms().iter().map(|a| a.id.as_str()).collect();

    let mut seen = BTreeSet::new();
    for r in &results.tasks {
        if r.preregistration != gate_digest {
            return Err(format!(
                "task result {} / {} names preregistration {} but the gate is {gate_digest}",
                r.arm, r.case, r.preregistration
            ));
        }
        if r.evaluated_at <= prereg.gate.registered_at {
            return Err(format!(
                "task result {} / {} was evaluated at {}, not after registration at {}",
                r.arm, r.case, r.evaluated_at, prereg.gate.registered_at
            ));
        }
        if !arms.contains(r.arm.as_str()) {
            return Err(format!("task result for unregistered arm {:?}", r.arm));
        }
        if !assigned.contains(r.case.as_str()) {
            return Err(format!("task result for unassigned task {:?}", r.case));
        }
        if !seen.insert((r.arm.as_str(), r.case.as_str())) {
            return Err(format!(
                "arm {:?} task {:?} appears twice in the task results",
                r.arm, r.case
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for o in &results.observations {
        if o.preregistration != digest {
            return Err(format!(
                "observation {} / {} names preregistration {} but this one is {digest}",
                o.arm, o.case, o.preregistration
            ));
        }
        if !arms.contains(o.arm.as_str()) {
            return Err(format!("observation for unregistered arm {:?}", o.arm));
        }
        if !assigned.contains(o.case.as_str()) {
            return Err(format!("observation for unassigned task {:?}", o.case));
        }
        if !seen.insert((o.arm.as_str(), o.case.as_str())) {
            return Err(format!(
                "arm {:?} task {:?} appears twice in the observations",
                o.arm, o.case
            ));
        }
    }

    // The gate sees only its own two arms; the handoff arm is summarized by
    // the same rules beside them.
    let gate_results: Vec<CaseResult> = results
        .tasks
        .iter()
        .filter(|r| r.arm == prereg.gate.baseline.id || r.arm == prereg.gate.candidate.id)
        .cloned()
        .collect();
    let gate = support::evaluate(&prereg.gate, &gate_results)?;
    let handoff_results: Vec<&CaseResult> = results
        .tasks
        .iter()
        .filter(|r| r.arm == prereg.handoff.id)
        .collect();
    let handoff = support::summarize(&prereg.gate, &prereg.handoff, &handoff_results);

    let by_arm = |arm: &SupportArm| -> (
        BTreeMap<&str, &CaseResult>,
        BTreeMap<&str, &CodingObservation>,
    ) {
        (
            results
                .tasks
                .iter()
                .filter(|r| r.arm == arm.id)
                .map(|r| (r.case.as_str(), r))
                .collect(),
            results
                .observations
                .iter()
                .filter(|o| o.arm == arm.id)
                .map(|o| (o.case.as_str(), o))
                .collect(),
        )
    };
    let coding = |arm: &SupportArm| {
        let (t, o) = by_arm(arm);
        summarize_coding(prereg, arm, &t, &o)
    };
    let baseline_coding = coding(&prereg.gate.baseline);
    let handoff_coding = coding(&prereg.handoff);
    let candidate_coding = coding(&prereg.gate.candidate);

    let c = &candidate_coding;
    let m = &prereg.margins;
    let margins = vec![
        at_least(
            "correct resolution gain over maintained handoff (permille)",
            m.min_correct_gain_over_handoff_permille,
            gate.candidate.correct.lower_permille() - handoff.correct.upper_permille(),
            gate.candidate.correct.upper_permille() - handoff.correct.lower_permille(),
        ),
        at_most(
            "false completion (permille)",
            m.max_false_completion_permille,
            c.false_completion.upper_permille(),
            c.false_completion.lower_permille(),
        ),
        counted("repeated errors", m.max_repeated_errors, &c.repeated_errors),
        counted(
            "cross-package regressions",
            m.max_cross_package_regressions,
            &c.cross_package_regressions,
        ),
        counted(
            "cross-branch regressions",
            m.max_cross_branch_regressions,
            &c.cross_branch_regressions,
        ),
        counted("lost work items", m.max_lost_work_items, &c.lost_work_items),
    ];

    let task_effort = |a: &ArmSummary| Effort {
        model_tokens: a.model_tokens,
        cost_micro_usd: a.cost_micro_usd,
        human_minutes: a.human_minutes,
    };
    let total_effort_by_arm = [
        (
            prereg.gate.baseline.id.clone(),
            baseline_coding.recovery.plus(task_effort(&gate.baseline)),
        ),
        (
            prereg.handoff.id.clone(),
            handoff_coding.recovery.plus(task_effort(&handoff)),
        ),
        (
            prereg.gate.candidate.id.clone(),
            c.recovery.plus(task_effort(&gate.candidate)),
        ),
    ];
    let total_effort = total_effort_by_arm[2].1;

    let mut recovery_exceeded = Vec::new();
    let b = &m.recovery_budget;
    for (name, t, limit) in [
        ("model tokens", c.recovery.model_tokens, b.model_tokens),
        (
            "cost (micro-USD)",
            c.recovery.cost_micro_usd,
            b.cost_micro_usd,
        ),
        ("human minutes", c.recovery.human_minutes, b.human_minutes),
    ] {
        if t.unknown > 0 {
            recovery_exceeded.push(format!("{name}: {} tasks unreported", t.unknown));
        } else if t.sum > limit {
            recovery_exceeded.push(format!("{name}: {} over the budget of {limit}", t.sum));
        }
    }

    // Capabilities: supported only when every task they rest on passed.
    let (cand_tasks, cand_obs) = by_arm(&prereg.gate.candidate);
    let capabilities: Vec<CapabilityClaim> = prereg
        .capabilities
        .iter()
        .map(|d| {
            let mut failed = Vec::new();
            let mut unknown = Vec::new();
            for case in &d.cases {
                match passed(
                    cand_tasks.get(case.as_str()).copied(),
                    cand_obs.get(case.as_str()).copied(),
                ) {
                    Some(true) => {}
                    Some(false) => failed.push(case.clone()),
                    None => unknown.push(case.clone()),
                }
            }
            let status = if !failed.is_empty() {
                ClaimStatus::NotSupported(failed)
            } else if !unknown.is_empty() {
                ClaimStatus::Unknown(unknown)
            } else {
                ClaimStatus::Supported
            };
            CapabilityClaim {
                id: d.id.clone(),
                statement: d.statement.clone(),
                status,
            }
        })
        .collect();

    let mut confounders: Vec<String> = Vec::new();
    for a in [&baseline_coding, &handoff_coding, &candidate_coding] {
        confounders.extend(a.confounded.iter().map(|c| format!("{}: {c}", a.arm)));
    }
    confounders.extend(
        gate.candidate
            .confounded
            .iter()
            .chain(&gate.baseline.confounded)
            .chain(&handoff.confounded)
            .map(|c| format!("model {c}")),
    );

    let mut reasons = match &gate.readiness {
        Readiness::Permitted => Vec::new(),
        Readiness::Forbidden(r) => r.clone(),
    };
    if !handoff.missing.is_empty() {
        reasons.push(format!(
            "the maintained-handoff arm {} has no result for {:?}",
            handoff.arm, handoff.missing
        ));
    }
    if !handoff.unverified.is_empty() {
        reasons.push(format!(
            "the maintained-handoff arm {} has correct resolutions without an independent check: {:?}",
            handoff.arm, handoff.unverified
        ));
    }
    for a in [&baseline_coding, &handoff_coding, &candidate_coding] {
        if !a.missing.is_empty() {
            reasons.push(format!(
                "arm {} has no coding observation for {:?}",
                a.arm, a.missing
            ));
        }
    }
    reasons.extend(confounders.iter().map(|c| format!("confounder {c}")));
    for r in &margins {
        match r.passed {
            Some(false) => reasons.push(format!(
                "coding margin {:?} failed: required {}, observed {}",
                r.name,
                r.required,
                r.observed
                    .map_or("unknown".into(), |(w, b)| format!("{w}..{b}"))
            )),
            None => reasons.push(format!(
                "coding margin {:?} lacks required evidence",
                r.name
            )),
            Some(true) => {}
        }
    }
    reasons.extend(
        recovery_exceeded
            .iter()
            .map(|b| format!("recovery budget: {b}")),
    );
    for c in &capabilities {
        match &c.status {
            ClaimStatus::NotSupported(f) => reasons.push(format!(
                "capability {:?} rests on tasks that did not pass: {f:?}",
                c.id
            )),
            ClaimStatus::Unknown(u) => reasons.push(format!(
                "capability {:?} rests on tasks that were not measured through: {u:?}",
                c.id
            )),
            _ => {}
        }
    }
    let readiness = if reasons.is_empty() {
        Readiness::Permitted
    } else {
        Readiness::Forbidden(reasons)
    };
    Ok(CodingEvaluation {
        preregistration: digest,
        gate,
        handoff,
        baseline_coding,
        handoff_coding,
        candidate_coding,
        margins,
        total_effort_by_arm,
        capabilities,
        confounders,
        total_effort,
        recovery_exceeded,
        readiness,
    })
}

fn rate(r: &Rate) -> String {
    format!(
        "{} of {} known ({} unknown), {}..{} permille",
        r.yes,
        r.known,
        r.assigned - r.known,
        r.lower_permille(),
        r.upper_permille()
    )
}

fn total(t: &Total) -> String {
    if t.unknown == 0 {
        t.sum.to_string()
    } else {
        format!("{} known, {} tasks unknown", t.sum, t.unknown)
    }
}

fn render_coding_arm(out: &mut String, a: &CodingArm, assigned: usize) {
    let _ = writeln!(out);
    let _ = writeln!(out, "### {}", a.arm);
    let _ = writeln!(out);
    let _ = writeln!(out, "- reported complete: {}", rate(&a.reported_complete));
    let _ = writeln!(
        out,
        "- completed-change correctness (of the {} reported complete): {}",
        a.completed_change_correct.assigned,
        rate(&a.completed_change_correct)
    );
    let _ = writeln!(out, "- false completion: {}", rate(&a.false_completion));
    let _ = writeln!(out, "- repeated errors: {}", total(&a.repeated_errors));
    let _ = writeln!(
        out,
        "- cross-package regressions: {}",
        total(&a.cross_package_regressions)
    );
    let _ = writeln!(
        out,
        "- cross-branch regressions: {}",
        total(&a.cross_branch_regressions)
    );
    let _ = writeln!(out, "- lost work: {}", total(&a.lost_work_items));
    let _ = writeln!(
        out,
        "- recovery effort: {}",
        support::render_effort(&a.recovery)
    );
    let _ = writeln!(out, "- passed: {} of {assigned}", a.passed.len());
    let _ = writeln!(out);
    let _ = writeln!(out, "Did not pass:");
    let _ = writeln!(out);
    if a.failures.is_empty() {
        let _ = writeln!(out, "none");
    }
    for f in &a.failures {
        let _ = writeln!(out, "- {f}");
    }
}

/// Deterministic markdown: the gate's report over the native baseline and the
/// candidate, then the maintained-handoff arm, the coding outcomes of all
/// three, the coding margins, the capability claims, the total recovery and
/// total effort, and the measured release decision.
pub fn render(prereg: &CodingPreregistration, e: &CodingEvaluation) -> String {
    let mut out = support::render_titled("Coding evaluation", &prereg.gate, &e.gate);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "The readiness above is the task-level gate's, over the native baseline and the \
         candidate only. The release decision at the end of this report is the whole one: it \
         adds the maintained-handoff arm, the coding margins, the recovery budget and the \
         capability claims, so it can hold where the gate alone permits."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "# Coding arms ({})", e.preregistration);
    let _ = writeln!(out);
    let h = &prereg.harness;
    let tools: Vec<&str> = h.native_tools.iter().map(String::as_str).collect();
    let _ = writeln!(out, "- harness: {} {}", h.name, h.version);
    let _ = writeln!(out, "- native tools, every arm: {}", tools.join(", "));
    let _ = writeln!(
        out,
        "- {}: the harness and its native tools, no contextctl",
        prereg.gate.baseline.id
    );
    let _ = writeln!(
        out,
        "- {}: the same harness and tools plus a plain maintained handoff",
        prereg.handoff.id
    );
    let _ = writeln!(
        out,
        "- {}: the same harness and tools with contextctl",
        prereg.gate.candidate.id
    );
    support::render_arm(
        &mut out,
        "Maintained handoff",
        &e.handoff,
        &prereg.handoff.model,
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Coding outcomes");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Every rate is over all {} assigned tasks unless its denominator says otherwise. Unknown is never zero.",
        prereg.gate.workload.cases.len()
    );
    for a in [&e.baseline_coding, &e.handoff_coding, &e.candidate_coding] {
        render_coding_arm(&mut out, a, prereg.gate.workload.cases.len());
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Coding margins");
    let _ = writeln!(out);
    let _ = writeln!(out, "| margin | required | worst | best | result |");
    let _ = writeln!(out, "|---|---|---|---|---|");
    for r in &e.margins {
        let (w, b) = r
            .observed
            .map_or(("unknown".into(), "unknown".into()), |(w, b)| {
                (w.to_string(), b.to_string())
            });
        let result = match r.passed {
            Some(true) => "pass",
            Some(false) => "fail",
            None => "unknown",
        };
        let _ = writeln!(
            out,
            "| {} | {} | {w} | {b} | {result} |",
            r.name, r.required
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Effort");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- total recovery effort, candidate: {}",
        support::render_effort(&e.candidate_coding.recovery)
    );
    let _ = writeln!(
        out,
        "- total recovery effort, maintained handoff: {}",
        support::render_effort(&e.handoff_coding.recovery)
    );
    let _ = writeln!(
        out,
        "- total recovery effort, baseline: {}",
        support::render_effort(&e.baseline_coding.recovery)
    );
    for (arm, total) in &e.total_effort_by_arm {
        let _ = writeln!(
            out,
            "- total effort (tasks and recovery), {arm}: {}",
            support::render_effort(total)
        );
    }
    for b in &e.recovery_exceeded {
        let _ = writeln!(out, "- over the recovery budget: {b}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Capability claims");
    let _ = writeln!(out);
    if e.capabilities.is_empty() {
        let _ = writeln!(out, "none declared, so none is claimed");
    }
    for c in &e.capabilities {
        let text = match &c.status {
            ClaimStatus::Supported => "claimed: every task it rests on passed".to_string(),
            ClaimStatus::NotSupported(f) => format!("not claimed: {} did not pass", f.join(", ")),
            ClaimStatus::Unknown(u) => {
                format!("not claimed: {} were not measured through", u.join(", "))
            }
            ClaimStatus::NotClaimed => "not claimed".to_string(),
        };
        let _ = writeln!(out, "- {} ({}): {text}", c.id, c.statement);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Confounders");
    let _ = writeln!(out);
    if e.confounders.is_empty() {
        let _ = writeln!(out, "none");
    }
    for c in &e.confounders {
        let _ = writeln!(out, "- {c}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Release decision");
    let _ = writeln!(out);
    match &e.readiness {
        Readiness::Permitted => {
            let _ = writeln!(
                out,
                "decision: release, within the declared deployment limits. Every declared margin passed."
            );
        }
        Readiness::Forbidden(reasons) => {
            let _ = writeln!(
                out,
                "decision: hold. No coding readiness or improvement claim may be made:"
            );
            for r in reasons {
                let _ = writeln!(out, "- {r}");
            }
        }
    }
    out
}
