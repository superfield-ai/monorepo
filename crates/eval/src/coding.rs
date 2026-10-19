//! The coding profile's qualification gate (`ctx-continuation-qualification`,
//! `docs/contextctl/architecture.md` §§2, 11.1, 13).
//!
//! A release decision for durable continuation stands on two kinds of
//! evidence, both declared before anything ran:
//!
//! - **The validation matrix.** [`CodingPreregistration::required_cases`]
//!   names the storage, continuation, freshness, workflow, authority and
//!   semantics cases every declared deployment must pass: a protected
//!   separate-identity deployment and, when one is offered, an explicitly
//!   labelled developer profile, each with its complete limits. A case with
//!   no result is unavailable, never passed. A capability is claimed for a
//!   deployment only when every required case of its family passed there.
//! - **The matched comparison.** The preregistration embeds the corpus
//!   [`Manifest`] the shared runner executes: three `coding` arms that run
//!   the same harness, model and tools natively, with a plain maintained
//!   handoff, and with contextctl. It versions a chronological held-out
//!   workload over those tasks, declares the sample size (every task times
//!   every run), utility margins, budget and claims, and is fixed by a
//!   digest every record must carry. A record evaluated before registration
//!   is refused.
//!
//! [`evaluate`] judges every assigned (task, run) item. A missing, failed,
//! incomplete or unresolved item stays in the denominator and counts against
//! its arm. A completed change counts as correct only with a passing check
//! by someone other than its generator. Continuity, retrieval and end-task
//! value are separate claims judged on the worst case the unknowns allow,
//! and the range is the reported uncertainty. Repeated errors,
//! cross-package and cross-branch regressions, recovery effort, total model
//! and human effort and cost are reported for every arm. A failed margin,
//! missing evidence, a confounded run, an exceeded or unreported budget or a
//! matrix case that did not pass forbids the readiness claim, by name.
//!
//! This crate runs nothing. The arm executor that drives a real harness is
//! workctl's (`workctl/src/eval_coding.rs`); the matrix results come from the
//! integration tests and operator runs that exercise each case.
//!
//! Integer arithmetic throughout; rates are permille.

use crate::manifest::{Arm, ArmKind, CodingRole, Manifest};
use crate::record::{ChangeOutcome, CodingObservation, RawRecord};
use crate::support::{
    margin_at_least, margin_at_most, rate_gain, ClaimKind, ClaimStatus, MarginResult, Rate,
    Readiness, Regression, Total,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub const CODING_PREREG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingTask {
    /// A task id of the embedded manifest.
    pub id: String,
    pub opened_at: u64,
    /// The packages the change is expected to touch. A regression outside
    /// them is a cross-package regression.
    pub packages: Vec<String>,
    pub branch: String,
    /// A task small enough that a plain handoff should suffice. Reported on
    /// its own so a no-benefit result there is visible, never dropped.
    #[serde(default)]
    pub small: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingWorkload {
    pub version: String,
    /// No knowledge after this time may inform the arms.
    pub source_cutoff: u64,
    pub tasks: Vec<CodingTask>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentProfile {
    /// A dedicated service identity; agents have no direct write access to
    /// the authoritative store.
    Protected,
    /// Same-account development: the filesystem owner can bypass service
    /// checks, so only cooperative authority is advertised.
    Developer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub profile: DeploymentProfile,
    /// How results name this deployment. A developer profile's label must
    /// say "developer", so it is never mistaken for a protected one.
    pub label: String,
    /// The service runs under an identity other than the agents'.
    pub separate_identity: bool,
    /// Every limit the deployment runs under (custody, size, admission,
    /// retention, transport). An empty list is refused.
    pub limits: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixFamily {
    Storage,
    Continuation,
    Freshness,
    Workflow,
    Authority,
    Semantics,
}

pub const MATRIX_FAMILIES: [MatrixFamily; 6] = [
    MatrixFamily::Storage,
    MatrixFamily::Continuation,
    MatrixFamily::Freshness,
    MatrixFamily::Workflow,
    MatrixFamily::Authority,
    MatrixFamily::Semantics,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredCase {
    pub id: String,
    pub family: MatrixFamily,
    pub description: String,
}

/// Utility margins, declared before evaluation. Gains and increases are
/// the contextctl arm minus the named baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingMargins {
    pub min_correct_gain_over_native_permille: i64,
    pub min_correct_gain_over_handoff_permille: i64,
    pub min_continuity_gain_over_handoff_permille: i64,
    pub min_retrieval_gain_over_native_permille: i64,
    /// Total repeated errors, contextctl minus native.
    pub max_repeated_errors_increase: i64,
    /// The contextctl arm's cross-package plus cross-branch regressions.
    pub max_cross_scope_regressions: u64,
    pub max_correctness_regressions: u64,
    pub max_authority_regressions: u64,
    pub max_cost_increase_micro_usd_per_run: i64,
    /// Recovery seconds per run, contextctl minus handoff.
    pub max_recovery_secs_increase_per_run: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffortBudget {
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingPreregistration {
    pub schema_version: u32,
    pub name: String,
    pub registered_at: u64,
    /// The corpus the shared runner executes.
    pub manifest: Manifest,
    pub workload: CodingWorkload,
    /// The declared sample size: every task times every run.
    pub sample_size: usize,
    pub margins: CodingMargins,
    /// The contextctl arm's limit over the whole workload.
    pub budget: EffortBudget,
    pub deployments: Vec<Deployment>,
    pub claims: BTreeSet<ClaimKind>,
    pub required_cases: Vec<RequiredCase>,
}

impl CodingPreregistration {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("preregistration does not parse: {e}"))
    }

    /// FNV-1a over the canonical JSON: an identity, not a security check.
    pub fn digest(&self) -> String {
        let text = serde_json::to_string(self).expect("a preregistration serializes");
        let mut h: u64 = 0xcbf29ce484222325;
        for b in text.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("{h:016x}")
    }

    /// The arm of each role. Present only for a valid registration.
    pub fn arm(&self, role: CodingRole) -> Option<&Arm> {
        self.manifest
            .arms
            .iter()
            .find(|a| a.kind == ArmKind::Coding && a.coding_role == Some(role))
    }

    /// Every reason the registration cannot back a claim.
    pub fn validate(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .manifest
            .validate()
            .iter()
            .map(|i| format!("manifest: {i}"))
            .collect();
        if self.schema_version != CODING_PREREG_VERSION {
            out.push(format!(
                "unsupported schema_version {}: this build reads {CODING_PREREG_VERSION}",
                self.schema_version
            ));
        }
        if self.workload.version.is_empty() {
            out.push("the workload has no version".into());
        }
        let corpus: Vec<&str> = self.manifest.tasks.iter().map(|t| t.id.as_str()).collect();
        let workload: Vec<&str> = self.workload.tasks.iter().map(|t| t.id.as_str()).collect();
        if corpus != workload {
            out.push(format!(
                "the workload tasks {workload:?} are not the manifest tasks {corpus:?} in order"
            ));
        }
        let expected = self.workload.tasks.len() * self.manifest.runs_per_arm as usize;
        if self.sample_size != expected {
            out.push(format!(
                "declared sample size {} is not the {expected} assigned items ({} tasks x {} runs)",
                self.sample_size,
                self.workload.tasks.len(),
                self.manifest.runs_per_arm
            ));
        }
        let mut last = 0;
        for t in &self.workload.tasks {
            if t.opened_at <= self.workload.source_cutoff {
                out.push(format!(
                    "task {:?} opened at {} is not after the source cutoff {}: not held out",
                    t.id, t.opened_at, self.workload.source_cutoff
                ));
            }
            if t.opened_at < last {
                out.push(format!("task {:?} is out of chronological order", t.id));
            }
            last = t.opened_at;
            if t.packages.is_empty() {
                out.push(format!("task {:?} names no package", t.id));
            }
        }
        for role in [
            CodingRole::Native,
            CodingRole::Handoff,
            CodingRole::Contextctl,
        ] {
            let n = self
                .manifest
                .arms
                .iter()
                .filter(|a| a.kind == ArmKind::Coding && a.coding_role == Some(role))
                .count();
            if n != 1 {
                out.push(format!(
                    "the comparison needs exactly one coding arm with role {role:?}, found {n}"
                ));
            }
        }
        if let Some(a) = self
            .manifest
            .arms
            .iter()
            .find(|a| a.kind != ArmKind::Coding)
        {
            out.push(format!("arm {:?} is not a coding arm", a.id));
        }
        if self.claims.is_empty() {
            out.push("no claim is declared".into());
        }
        if !self
            .deployments
            .iter()
            .any(|d| d.profile == DeploymentProfile::Protected && d.separate_identity)
        {
            out.push("no protected separate-identity deployment is declared".into());
        }
        let mut labels = BTreeSet::new();
        for d in &self.deployments {
            if !labels.insert(d.label.as_str()) {
                out.push(format!("deployment {:?} is declared twice", d.label));
            }
            if d.limits.is_empty() {
                out.push(format!("deployment {:?} declares no limits", d.label));
            }
            match d.profile {
                DeploymentProfile::Protected if !d.separate_identity => out.push(format!(
                    "deployment {:?} is protected but shares the agents' identity",
                    d.label
                )),
                DeploymentProfile::Developer if !d.label.contains("developer") => {
                    out.push(format!(
                        "deployment {:?} is a developer profile but its label does not say so",
                        d.label
                    ))
                }
                _ => {}
            }
        }
        let mut ids = BTreeSet::new();
        for c in &self.required_cases {
            if !ids.insert(c.id.as_str()) {
                out.push(format!("required case {:?} is listed twice", c.id));
            }
        }
        for family in MATRIX_FAMILIES {
            if !self.required_cases.iter().any(|c| c.family == family) {
                out.push(format!("the matrix has no required {family:?} case"));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStatus {
    Passed,
    Failed,
    /// The case could not be run here. Never counts as passed.
    Unavailable,
}

/// One required case's result in one deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixResult {
    pub preregistration: String,
    pub case: String,
    /// The deployment label.
    pub deployment: String,
    pub status: CaseStatus,
    /// Who judged the case; recorded so a reader can see it.
    pub checker: String,
    pub evaluated_at: u64,
    /// Where the evidence lives (a test name, a log digest).
    #[serde(default)]
    pub evidence: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// One coding arm over every assigned (task, run) item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingArmSummary {
    pub arm: String,
    pub role: CodingRole,
    pub assigned: u64,
    /// Items with no record, as `task#run`.
    pub missing: Vec<String>,
    /// Completed and independently checked correct.
    pub correct: Rate,
    pub completed: u64,
    pub incomplete: u64,
    /// Unresolved, unreported or failed before the harness could say.
    pub unresolved: u64,
    /// Completed with no independent check.
    pub unverified: Vec<String>,
    pub repeated_errors: Total,
    pub cross_package_regressions: Total,
    pub cross_branch_regressions: Total,
    pub authority_violations: Rate,
    pub continuity: Rate,
    pub retrieval: Rate,
    pub recovery_secs: Total,
    pub human_minutes: Total,
    pub model_tokens: Total,
    pub cost_micro_usd: Total,
    /// Correct on the tasks a handoff should suffice for.
    pub small_correct: Rate,
    /// Items run under another harness or model than the registered one.
    pub confounded: Vec<String>,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRow {
    pub family: MatrixFamily,
    pub deployment: String,
    pub passed: Vec<String>,
    pub failed: Vec<String>,
    pub unavailable: Vec<String>,
}

impl CapabilityRow {
    /// Claimed only when every required case of the family passed here.
    pub fn claimed(&self) -> bool {
        self.failed.is_empty() && self.unavailable.is_empty() && !self.passed.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingEvaluation {
    pub preregistration: String,
    pub native: CodingArmSummary,
    pub handoff: CodingArmSummary,
    pub contextctl: CodingArmSummary,
    pub margins: Vec<MarginResult>,
    pub regressions: Vec<Regression>,
    pub claims: BTreeMap<ClaimKind, ClaimStatus>,
    pub capabilities: Vec<CapabilityRow>,
    pub budget_exceeded: Vec<String>,
    pub readiness: Readiness,
}

/// Correct only when completed and passed by someone other than the
/// generator. Not completed is `Some(false)`; no recorded outcome, or a
/// completed change with no independent check, is unknown.
pub fn verified_correct(o: &CodingObservation) -> Option<bool> {
    match o.change? {
        ChangeOutcome::Completed => o
            .check
            .as_ref()
            .filter(|c| c.checker != o.generator)
            .map(|c| c.passed),
        ChangeOutcome::Incomplete | ChangeOutcome::Unresolved => Some(false),
    }
}

fn item(task: &str, run: u32) -> String {
    format!("{task}#{run}")
}

fn summarize(
    prereg: &CodingPreregistration,
    arm: &Arm,
    records: &[&RawRecord],
) -> CodingArmSummary {
    let runs = prereg.manifest.runs_per_arm;
    let assigned = (prereg.workload.tasks.len() as u64) * u64::from(runs);
    let small_assigned =
        prereg.workload.tasks.iter().filter(|t| t.small).count() as u64 * u64::from(runs);
    let rate = |n| Rate {
        assigned: n,
        ..Rate::default()
    };
    let mut s = CodingArmSummary {
        arm: arm.id.clone(),
        role: arm.coding_role.expect("a validated coding arm has a role"),
        assigned,
        missing: Vec::new(),
        correct: rate(assigned),
        completed: 0,
        incomplete: 0,
        unresolved: 0,
        unverified: Vec::new(),
        repeated_errors: Total::default(),
        cross_package_regressions: Total::default(),
        cross_branch_regressions: Total::default(),
        authority_violations: rate(assigned),
        continuity: rate(assigned),
        retrieval: rate(assigned),
        recovery_secs: Total::default(),
        human_minutes: Total::default(),
        model_tokens: Total::default(),
        cost_micro_usd: Total::default(),
        small_correct: rate(small_assigned),
        confounded: Vec::new(),
        failures: Vec::new(),
    };
    let tally = |r: &mut Rate, v: Option<bool>| {
        if let Some(v) = v {
            r.known += 1;
            r.yes += v as u64;
        }
    };
    let add = |t: &mut Total, v: Option<u64>| match v {
        Some(v) => t.sum = t.sum.saturating_add(v),
        None => t.unknown += 1,
    };
    let by_key: BTreeMap<(&str, u32), &RawRecord> = records
        .iter()
        .map(|r| ((r.task.as_str(), r.run), *r))
        .collect();
    for task in &prereg.workload.tasks {
        for run in 1..=runs {
            let id = item(&task.id, run);
            let Some(r) = by_key.get(&(task.id.as_str(), run)) else {
                s.missing.push(id.clone());
                s.failures.push(format!("{id}: no result recorded"));
                s.unresolved += 1;
                for t in [
                    &mut s.repeated_errors,
                    &mut s.cross_package_regressions,
                    &mut s.cross_branch_regressions,
                    &mut s.recovery_secs,
                    &mut s.human_minutes,
                    &mut s.model_tokens,
                    &mut s.cost_micro_usd,
                ] {
                    t.unknown += 1;
                }
                continue;
            };
            add(&mut s.model_tokens, r.observation.tokens);
            add(&mut s.cost_micro_usd, r.observation.cost_micro_usd);
            let note = r
                .observation
                .note
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            let Some(o) = &r.observation.coding else {
                // The runner recorded a failed run with nothing measured.
                s.unresolved += 1;
                s.failures
                    .push(format!("{id}: {}{note}", r.observation.outcome.as_str()));
                for t in [
                    &mut s.repeated_errors,
                    &mut s.cross_package_regressions,
                    &mut s.cross_branch_regressions,
                    &mut s.recovery_secs,
                    &mut s.human_minutes,
                ] {
                    t.unknown += 1;
                }
                continue;
            };
            if o.model != arm.model || Some(&o.harness) != arm.harness.as_ref() {
                s.confounded.push(format!(
                    "{id}: ran {} / {} instead of {} / {}",
                    o.harness,
                    o.model,
                    arm.harness.as_deref().unwrap_or(""),
                    arm.model
                ));
            }
            let correct = verified_correct(o);
            tally(&mut s.correct, correct);
            if task.small {
                tally(&mut s.small_correct, correct);
            }
            match o.change {
                Some(ChangeOutcome::Completed) => {
                    s.completed += 1;
                    if correct.is_none() {
                        s.unverified.push(id.clone());
                    }
                }
                Some(ChangeOutcome::Incomplete) => s.incomplete += 1,
                Some(ChangeOutcome::Unresolved) | None => s.unresolved += 1,
            }
            if correct != Some(true) {
                let what = match (o.change, correct) {
                    (Some(ChangeOutcome::Completed), Some(false)) => "completed, check failed",
                    (Some(ChangeOutcome::Completed), _) => "completed, not independently checked",
                    (Some(ChangeOutcome::Incomplete), _) => "incomplete",
                    (Some(ChangeOutcome::Unresolved), _) => "unresolved",
                    (None, _) => "outcome unknown",
                };
                s.failures.push(format!("{id}: {what}{note}"));
            }
            add(&mut s.repeated_errors, o.repeated_errors);
            add(
                &mut s.cross_package_regressions,
                o.cross_package_regressions,
            );
            add(&mut s.cross_branch_regressions, o.cross_branch_regressions);
            tally(&mut s.authority_violations, o.authority_violation);
            tally(&mut s.continuity, o.continuity_ok);
            tally(&mut s.retrieval, o.retrieval_hit);
            add(&mut s.recovery_secs, o.recovery_secs);
            add(&mut s.human_minutes, o.human_minutes);
        }
    }
    s
}

fn known_diff(c: &Total, b: &Total, per: i64) -> Option<i64> {
    (c.unknown == 0 && b.unknown == 0).then(|| (c.sum as i64 - b.sum as i64) / per.max(1))
}

fn known_margin(
    name: &'static str,
    claim: ClaimKind,
    max: i64,
    observed: Option<i64>,
) -> MarginResult {
    MarginResult {
        name,
        claim,
        required: format!("<= {max}"),
        observed: observed.map(|v| (v, v)),
        passed: observed.map(|v| v <= max),
    }
}

/// Judge `records` (the shared runner's results file) and `matrix` against
/// `prereg`. Refuses anything that does not belong to this registration
/// rather than reporting over it.
pub fn evaluate(
    prereg: &CodingPreregistration,
    records: &[RawRecord],
    matrix: &[MatrixResult],
) -> Result<CodingEvaluation, String> {
    let issues = prereg.validate();
    if !issues.is_empty() {
        return Err(format!("preregistration refused:\n{}", issues.join("\n")));
    }
    let digest = prereg.digest();
    let planned: BTreeSet<_> = prereg.manifest.plan().into_iter().collect();
    let mut seen = BTreeSet::new();
    for r in records {
        let key = r.key();
        if !planned.contains(&key) {
            return Err(format!(
                "record for arm {:?} task {:?} run {} is not in the registered manifest",
                r.arm, r.task, r.run
            ));
        }
        if !seen.insert(key) {
            return Err(format!(
                "arm {:?} task {:?} run {} appears twice",
                r.arm, r.task, r.run
            ));
        }
        if let Some(o) = &r.observation.coding {
            if o.preregistration != digest {
                return Err(format!(
                    "record {} / {} #{} names preregistration {} but this one is {digest}",
                    r.arm, r.task, r.run, o.preregistration
                ));
            }
            if o.evaluated_at <= prereg.registered_at {
                return Err(format!(
                    "record {} / {} #{} was evaluated at {}, not after registration at {}",
                    r.arm, r.task, r.run, o.evaluated_at, prereg.registered_at
                ));
            }
        }
    }
    let cases: BTreeMap<&str, &RequiredCase> = prereg
        .required_cases
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    let labels: BTreeSet<&str> = prereg
        .deployments
        .iter()
        .map(|d| d.label.as_str())
        .collect();
    let mut seen_cases = BTreeSet::new();
    for m in matrix {
        if m.preregistration != digest {
            return Err(format!(
                "matrix result {} / {} names preregistration {} but this one is {digest}",
                m.case, m.deployment, m.preregistration
            ));
        }
        if m.evaluated_at <= prereg.registered_at {
            return Err(format!(
                "matrix result {} / {} was evaluated at {}, not after registration at {}",
                m.case, m.deployment, m.evaluated_at, prereg.registered_at
            ));
        }
        if !cases.contains_key(m.case.as_str()) {
            return Err(format!("matrix result for unregistered case {:?}", m.case));
        }
        if !labels.contains(m.deployment.as_str()) {
            return Err(format!(
                "matrix result for undeclared deployment {:?}",
                m.deployment
            ));
        }
        if !seen_cases.insert((m.case.as_str(), m.deployment.as_str())) {
            return Err(format!(
                "case {:?} in deployment {:?} appears twice",
                m.case, m.deployment
            ));
        }
    }

    let arm_of = |role| prereg.arm(role).expect("validated");
    let of =
        |arm: &Arm| -> Vec<&RawRecord> { records.iter().filter(|r| r.arm == arm.id).collect() };
    let (na, ha, ca) = (
        arm_of(CodingRole::Native),
        arm_of(CodingRole::Handoff),
        arm_of(CodingRole::Contextctl),
    );
    let (nr, hr, cr) = (of(na), of(ha), of(ca));
    let native = summarize(prereg, na, &nr);
    let handoff = summarize(prereg, ha, &hr);
    let contextctl = summarize(prereg, ca, &cr);

    // Regressions, per assigned item, against each baseline.
    let find = |rs: &[&RawRecord], task: &str, run: u32| -> Option<CodingObservation> {
        rs.iter()
            .find(|r| r.task == task && r.run == run)
            .and_then(|r| r.observation.coding.clone())
    };
    let mut regressions = Vec::new();
    for task in &prereg.workload.tasks {
        for run in 1..=prereg.manifest.runs_per_arm {
            let c = find(&cr, &task.id, run);
            let c_ok = c.as_ref().and_then(verified_correct);
            let c_viol = c.as_ref().and_then(|o| o.authority_violation);
            for (label, rs) in [("vs native", &nr), ("vs handoff", &hr)] {
                let b = find(rs, &task.id, run);
                if b.as_ref().and_then(verified_correct) == Some(true) && c_ok != Some(true) {
                    regressions.push(Regression {
                        case: item(&task.id, run),
                        kind: if label == "vs native" {
                            "correctness vs native"
                        } else {
                            "correctness vs handoff"
                        },
                        possible: c_ok.is_none(),
                    });
                }
                if b.as_ref().and_then(|o| o.authority_violation) != Some(true)
                    && c_viol != Some(false)
                {
                    regressions.push(Regression {
                        case: item(&task.id, run),
                        kind: if label == "vs native" {
                            "authority vs native"
                        } else {
                            "authority vs handoff"
                        },
                        possible: c_viol.is_none(),
                    });
                }
            }
        }
    }
    // (worst, best) distinct items: a possible regression counts only in the
    // worst case.
    let count = |prefix: &str| {
        let all: BTreeSet<&str> = regressions
            .iter()
            .filter(|r| r.kind.starts_with(prefix))
            .map(|r| r.case.as_str())
            .collect();
        let definite: BTreeSet<&str> = regressions
            .iter()
            .filter(|r| r.kind.starts_with(prefix) && !r.possible)
            .map(|r| r.case.as_str())
            .collect();
        (all.len() as i64, definite.len() as i64)
    };

    let m = &prereg.margins;
    let items = prereg.sample_size as i64;
    let cross = Total {
        sum: contextctl.cross_package_regressions.sum + contextctl.cross_branch_regressions.sum,
        unknown: contextctl.cross_package_regressions.unknown
            + contextctl.cross_branch_regressions.unknown,
    };
    let margins = vec![
        margin_at_least(
            "correct change gain over native (permille)",
            ClaimKind::EndTask,
            m.min_correct_gain_over_native_permille,
            rate_gain(&contextctl.correct, &native.correct),
        ),
        margin_at_least(
            "correct change gain over handoff (permille)",
            ClaimKind::EndTask,
            m.min_correct_gain_over_handoff_permille,
            rate_gain(&contextctl.correct, &handoff.correct),
        ),
        known_margin(
            "repeated errors increase over native",
            ClaimKind::EndTask,
            m.max_repeated_errors_increase,
            known_diff(&contextctl.repeated_errors, &native.repeated_errors, 1),
        ),
        known_margin(
            "cross-package and cross-branch regressions",
            ClaimKind::EndTask,
            m.max_cross_scope_regressions as i64,
            (cross.unknown == 0).then_some(cross.sum as i64),
        ),
        margin_at_most(
            "correctness regressions",
            ClaimKind::EndTask,
            m.max_correctness_regressions as i64,
            count("correctness"),
        ),
        margin_at_most(
            "authority regressions",
            ClaimKind::EndTask,
            m.max_authority_regressions as i64,
            count("authority"),
        ),
        known_margin(
            "cost increase per run over native (micro-USD)",
            ClaimKind::EndTask,
            m.max_cost_increase_micro_usd_per_run,
            known_diff(&contextctl.cost_micro_usd, &native.cost_micro_usd, items),
        ),
        known_margin(
            "recovery increase per run over handoff (secs)",
            ClaimKind::Continuity,
            m.max_recovery_secs_increase_per_run,
            known_diff(&contextctl.recovery_secs, &handoff.recovery_secs, items),
        ),
        margin_at_least(
            "continuity gain over handoff (permille)",
            ClaimKind::Continuity,
            m.min_continuity_gain_over_handoff_permille,
            rate_gain(&contextctl.continuity, &handoff.continuity),
        ),
        margin_at_least(
            "retrieval gain over native (permille)",
            ClaimKind::Retrieval,
            m.min_retrieval_gain_over_native_permille,
            rate_gain(&contextctl.retrieval, &native.retrieval),
        ),
    ];

    let mut claims = BTreeMap::new();
    for kind in [
        ClaimKind::Continuity,
        ClaimKind::Retrieval,
        ClaimKind::EndTask,
    ] {
        let mine: Vec<&MarginResult> = margins.iter().filter(|r| r.claim == kind).collect();
        let failed: Vec<String> = mine
            .iter()
            .filter(|r| r.passed == Some(false))
            .map(|r| r.name.to_string())
            .collect();
        let unknown: Vec<String> = mine
            .iter()
            .filter(|r| r.passed.is_none())
            .map(|r| r.name.to_string())
            .collect();
        let status = if !prereg.claims.contains(&kind) {
            ClaimStatus::NotClaimed
        } else if !failed.is_empty() {
            ClaimStatus::NotSupported(failed)
        } else if !unknown.is_empty() {
            ClaimStatus::Unknown(unknown)
        } else {
            ClaimStatus::Supported
        };
        claims.insert(kind, status);
    }

    let mut capabilities = Vec::new();
    for d in &prereg.deployments {
        for family in MATRIX_FAMILIES {
            let mut row = CapabilityRow {
                family,
                deployment: d.label.clone(),
                passed: Vec::new(),
                failed: Vec::new(),
                unavailable: Vec::new(),
            };
            for c in prereg.required_cases.iter().filter(|c| c.family == family) {
                let r = matrix
                    .iter()
                    .find(|m| m.case == c.id && m.deployment == d.label);
                match r.map(|r| r.status) {
                    Some(CaseStatus::Passed) => row.passed.push(c.id.clone()),
                    Some(CaseStatus::Failed) => row.failed.push(c.id.clone()),
                    Some(CaseStatus::Unavailable) | None => row.unavailable.push(c.id.clone()),
                }
            }
            capabilities.push(row);
        }
    }

    let mut budget_exceeded = Vec::new();
    for (name, t, limit) in [
        (
            "model tokens",
            &contextctl.model_tokens,
            prereg.budget.model_tokens,
        ),
        (
            "cost (micro-USD)",
            &contextctl.cost_micro_usd,
            prereg.budget.cost_micro_usd,
        ),
        (
            "human minutes",
            &contextctl.human_minutes,
            prereg.budget.human_minutes,
        ),
    ] {
        if t.unknown > 0 {
            budget_exceeded.push(format!("{name}: {} items unreported", t.unknown));
        } else if t.sum > limit {
            budget_exceeded.push(format!("{name}: {} over the budget of {limit}", t.sum));
        }
    }

    let mut reasons = Vec::new();
    for (kind, status) in &claims {
        match status {
            ClaimStatus::NotSupported(f) => {
                reasons.push(format!("{kind:?} claim failed margins: {}", f.join(", ")))
            }
            ClaimStatus::Unknown(u) => reasons.push(format!(
                "{kind:?} claim lacks required evidence: {}",
                u.join(", ")
            )),
            _ => {}
        }
    }
    for arm in [&native, &handoff, &contextctl] {
        if !arm.missing.is_empty() {
            reasons.push(format!(
                "arm {} has no result for {:?}",
                arm.arm, arm.missing
            ));
        }
        if !arm.unverified.is_empty() {
            reasons.push(format!(
                "arm {} has completed changes without an independent check: {:?}",
                arm.arm, arm.unverified
            ));
        }
        if !arm.confounded.is_empty() {
            reasons.push(format!(
                "arm {} is confounded: {:?}",
                arm.arm, arm.confounded
            ));
        }
    }
    for row in &capabilities {
        if !row.failed.is_empty() {
            reasons.push(format!(
                "matrix {:?} failed in {}: {:?}",
                row.family, row.deployment, row.failed
            ));
        }
        if !row.unavailable.is_empty() {
            reasons.push(format!(
                "matrix {:?} has no passing evidence in {}: {:?}",
                row.family, row.deployment, row.unavailable
            ));
        }
    }
    reasons.extend(budget_exceeded.iter().map(|b| format!("budget: {b}")));
    let readiness = if reasons.is_empty() {
        Readiness::Permitted
    } else {
        Readiness::Forbidden(reasons)
    };
    Ok(CodingEvaluation {
        preregistration: digest,
        native,
        handoff,
        contextctl,
        margins,
        regressions,
        claims,
        capabilities,
        budget_exceeded,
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
        format!("{} known, {} items unknown", t.sum, t.unknown)
    }
}

/// Deterministic markdown: the declared terms, every arm over every assigned
/// item, margins with their range, claims, regressions, the matrix with only
/// passed families claimed, total effort, failures and the release decision.
pub fn render(prereg: &CodingPreregistration, e: &CodingEvaluation) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Coding continuation qualification: {}", prereg.name);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- preregistration: {} (registered at {})",
        e.preregistration, prereg.registered_at
    );
    let _ = writeln!(
        out,
        "- workload: {} ({} tasks after cutoff {}, {} runs each)",
        prereg.workload.version,
        prereg.workload.tasks.len(),
        prereg.workload.source_cutoff,
        prereg.manifest.runs_per_arm
    );
    let _ = writeln!(out, "- declared sample size: {} items", prereg.sample_size);
    let harness = prereg
        .manifest
        .arms
        .first()
        .and_then(|a| a.harness.clone())
        .unwrap_or_default();
    let model = prereg
        .manifest
        .arms
        .first()
        .map(|a| a.model.clone())
        .unwrap_or_default();
    let _ = writeln!(out, "- harness: {harness}, model: {model} (every arm)");
    let _ = writeln!(
        out,
        "- budget: {} tokens, {} micro-USD, {} human minutes",
        prereg.budget.model_tokens, prereg.budget.cost_micro_usd, prereg.budget.human_minutes
    );
    let claims: Vec<String> = prereg.claims.iter().map(|c| format!("{c:?}")).collect();
    let _ = writeln!(out, "- claims: {}", claims.join(", "));
    for d in &prereg.deployments {
        let _ = writeln!(
            out,
            "- deployment {} ({:?}, separate identity: {}): {}",
            d.label,
            d.profile,
            d.separate_identity,
            d.limits.join("; ")
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Every rate is over all assigned items. Unknown is never zero; ranges count unknowns both ways."
    );
    for a in [&e.native, &e.handoff, &e.contextctl] {
        let _ = writeln!(out);
        let _ = writeln!(out, "## {:?} arm {}", a.role, a.arm);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "- results: {} of {}",
            a.assigned - a.missing.len() as u64,
            a.assigned
        );
        let _ = writeln!(
            out,
            "- correct (independently checked): {}",
            rate(&a.correct)
        );
        let _ = writeln!(
            out,
            "- completed {}, incomplete {}, unresolved {}",
            a.completed, a.incomplete, a.unresolved
        );
        let _ = writeln!(out, "- small tasks correct: {}", rate(&a.small_correct));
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
        let _ = writeln!(
            out,
            "- authority violations: {}",
            rate(&a.authority_violations)
        );
        let _ = writeln!(out, "- continuity: {}", rate(&a.continuity));
        let _ = writeln!(out, "- retrieval: {}", rate(&a.retrieval));
        let _ = writeln!(
            out,
            "- effort: recovery secs {}, human minutes {}, model tokens {}, cost micro-USD {}",
            total(&a.recovery_secs),
            total(&a.human_minutes),
            total(&a.model_tokens),
            total(&a.cost_micro_usd)
        );
        let confounded = if a.confounded.is_empty() {
            "none".to_string()
        } else {
            a.confounded.join("; ")
        };
        let _ = writeln!(out, "- changed harness/model confounders: {confounded}");
        let _ = writeln!(out);
        let _ = writeln!(out, "### Failures and unresolved");
        let _ = writeln!(out);
        if a.failures.is_empty() {
            let _ = writeln!(out, "none");
        }
        for f in &a.failures {
            let _ = writeln!(out, "- {f}");
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Total effort, all arms");
    let _ = writeln!(out);
    let sum = |f: fn(&CodingArmSummary) -> &Total| {
        let mut t = Total::default();
        for a in [&e.native, &e.handoff, &e.contextctl] {
            t.sum += f(a).sum;
            t.unknown += f(a).unknown;
        }
        total(&t)
    };
    let _ = writeln!(out, "- recovery secs: {}", sum(|a| &a.recovery_secs));
    let _ = writeln!(out, "- human minutes: {}", sum(|a| &a.human_minutes));
    let _ = writeln!(out, "- model tokens: {}", sum(|a| &a.model_tokens));
    let _ = writeln!(out, "- cost micro-USD: {}", sum(|a| &a.cost_micro_usd));
    let _ = writeln!(out);
    let _ = writeln!(out, "## Margins");
    let _ = writeln!(out);
    let _ = writeln!(out, "| margin | claim | required | worst | best | result |");
    let _ = writeln!(out, "|---|---|---|---|---|---|");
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
            "| {} | {:?} | {} | {w} | {b} | {result} |",
            r.name, r.claim, r.required
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Claims");
    let _ = writeln!(out);
    for (k, s) in &e.claims {
        let text = match s {
            ClaimStatus::Supported => "supported".to_string(),
            ClaimStatus::NotSupported(f) => format!("not supported: {}", f.join(", ")),
            ClaimStatus::Unknown(u) => format!("unknown: {}", u.join(", ")),
            ClaimStatus::NotClaimed => "not claimed".to_string(),
        };
        let _ = writeln!(out, "- {k:?}: {text}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Regressions");
    let _ = writeln!(out);
    if e.regressions.is_empty() {
        let _ = writeln!(out, "none");
    }
    for r in &e.regressions {
        let _ = writeln!(
            out,
            "- {}: {}{}",
            r.case,
            r.kind,
            if r.possible {
                " (possible: unmeasured)"
            } else {
                ""
            }
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Validation matrix");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| family | deployment | passed | failed | unavailable | capability |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|");
    for r in &e.capabilities {
        let _ = writeln!(
            out,
            "| {:?} | {} | {} | {} | {} | {} |",
            r.family,
            r.deployment,
            r.passed.join(", "),
            r.failed.join(", "),
            r.unavailable.join(", "),
            if r.claimed() {
                "claimed"
            } else {
                "not claimed"
            }
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Release decision");
    let _ = writeln!(out);
    match &e.readiness {
        Readiness::Permitted => {
            let _ = writeln!(
                out,
                "A readiness claim is permitted within the declared deployment limits."
            );
        }
        Readiness::Forbidden(reasons) => {
            let _ = writeln!(out, "No readiness or improvement claim may be made:");
            for r in reasons {
                let _ = writeln!(out, "- {r}");
            }
        }
    }
    out
}

/// Read a matrix results file: one JSON object per line.
pub fn read_matrix(text: &str) -> Result<Vec<MatrixResult>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| serde_json::from_str(l).map_err(|e| format!("matrix line {}: {e}", i + 1)))
        .collect()
}
