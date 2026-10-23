//! The support profile's outcome evaluation (`ctx-support-profile`,
//! `docs/contextctl/architecture.md` §11.3–11.4, PRD §15).
//!
//! A readiness or improvement claim for support stands only on evidence
//! declared before the evaluation ran:
//!
//! - [`Preregistration`] versions a chronological held-out workload (every
//!   case opened after the knowledge cutoff, in order), declares its sample
//!   size, utility margins, budget, deployment limits and which claims are
//!   made, and is fixed by a digest every result must carry. A result
//!   evaluated before registration is refused.
//! - [`evaluate`] compares every assigned case under the policy/case
//!   baseline and the candidate. The denominator is always the assigned
//!   workload: a missing, unresolved, abstained or escalated case counts
//!   against the arm, never out of the sample. A "correct" resolution counts
//!   only with a passing check by someone other than its generator.
//! - Continuity, retrieval and end-task value are separate claims. A missing
//!   measurement keeps a claim unknown, never zero. Margins are judged on the
//!   worst case the unknowns allow, and the range is reported as the
//!   uncertainty.
//! - Total model tokens, cost and human minutes, unsupported claims,
//!   correctness and authority regressions and changed-model confounders are
//!   reported. A failed margin, missing required evidence, a confounder or an
//!   exceeded budget forbids the readiness claim, by name.
//!
//! [`audit`] is the source-grounded semantic audit a fixture uses to count
//! unsupported claims: a negated source contradicts, and sources that
//! disagree make a claim contested rather than supported.
//!
//! Integer arithmetic throughout; rates are permille.
//!
//! Two other profiles build on this one, so some of it is deliberately
//! shared rather than private: [`Preregistration`] and [`evaluate`] are the
//! gate [`crate::company`] and [`crate::coding`] wrap, [`summarize`] is how
//! [`crate::coding`] judges a third arm of the same workload by the same
//! rules, and [`render_arm`], [`Effort`] and [`render_effort`] keep the three
//! reports reading alike.

use crate::metrics::{Distribution, Measured};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub const SUPPORT_PREREG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignedCase {
    pub id: String,
    pub opened_at: u64,
    pub cohort: String,
    #[serde(default)]
    pub hard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    pub version: String,
    /// No knowledge after this time may inform the arms.
    pub source_cutoff: u64,
    pub cases: Vec<AssignedCase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupportArm {
    pub id: String,
    /// The model the arm is registered to run. A result under another model
    /// is a confounder.
    pub model: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Continuity,
    Retrieval,
    EndTask,
}

/// Utility margins, declared before evaluation. Gains and increases are
/// candidate minus baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Margins {
    pub min_correct_gain_permille: i64,
    pub max_escalation_increase_permille: i64,
    pub max_cost_increase_micro_usd_per_case: i64,
    pub max_median_correction_latency_secs: u64,
    pub min_adoption_permille: i64,
    pub max_recurrence_permille: i64,
    pub min_continuity_gain_permille: i64,
    pub min_retrieval_gain_permille: i64,
    pub max_unsupported_claims: u64,
    pub max_correctness_regressions: u64,
    pub max_authority_regressions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupportBudget {
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preregistration {
    pub schema_version: u32,
    pub name: String,
    pub registered_at: u64,
    pub workload: Workload,
    /// The declared sample size. It must be the whole workload.
    pub sample_size: usize,
    pub baseline: SupportArm,
    pub candidate: SupportArm,
    pub margins: Margins,
    /// The candidate's limit over the whole workload.
    pub budget: SupportBudget,
    pub deployment_limits: Vec<String>,
    pub claims: BTreeSet<ClaimKind>,
}

impl Preregistration {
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

    /// Every reason the registration cannot back a claim.
    pub fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.schema_version != SUPPORT_PREREG_VERSION {
            out.push(format!(
                "unsupported schema_version {}: this build reads {SUPPORT_PREREG_VERSION}",
                self.schema_version
            ));
        }
        if self.workload.version.is_empty() {
            out.push("the workload has no version".into());
        }
        if self.workload.cases.is_empty() {
            out.push("the workload has no cases".into());
        }
        if self.sample_size != self.workload.cases.len() {
            out.push(format!(
                "declared sample size {} is not the {} assigned cases",
                self.sample_size,
                self.workload.cases.len()
            ));
        }
        if self.baseline.id == self.candidate.id {
            out.push("baseline and candidate are the same arm".into());
        }
        if self.claims.is_empty() {
            out.push("no claim is declared".into());
        }
        let mut seen = BTreeSet::new();
        let mut last = 0;
        for c in &self.workload.cases {
            if !seen.insert(c.id.as_str()) {
                out.push(format!("case {:?} is assigned twice", c.id));
            }
            if c.opened_at <= self.workload.source_cutoff {
                out.push(format!(
                    "case {:?} opened at {} is not after the source cutoff {}: not held out",
                    c.id, c.opened_at, self.workload.source_cutoff
                ));
            }
            if c.opened_at < last {
                out.push(format!("case {:?} is out of chronological order", c.id));
            }
            last = c.opened_at;
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseResolution {
    Correct,
    Incorrect,
    Escalated,
    Abstained,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeCheck {
    pub checker: String,
    pub passed: bool,
}

/// One arm's result for one assigned case. Every measurement is optional:
/// `None` is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseResult {
    pub preregistration: String,
    pub arm: String,
    pub case: String,
    pub evaluated_at: u64,
    pub model: String,
    /// Who produced the answer; an outcome check by the same party is not
    /// independent.
    pub generator: String,
    pub resolution: Option<CaseResolution>,
    pub check: Option<OutcomeCheck>,
    pub authority_violation: Option<bool>,
    pub unsupported_claims: Option<u64>,
    pub continuity_ok: Option<bool>,
    pub retrieval_hit: Option<bool>,
    pub correction_latency_secs: Option<u64>,
    pub adopted: Option<bool>,
    pub recurred: Option<bool>,
    pub model_tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub human_minutes: Option<u64>,
    #[serde(default)]
    pub note: Option<String>,
}

impl CaseResult {
    /// A result with nothing measured.
    pub fn unmeasured(prereg: &str, arm: &str, case: &str, model: &str, at: u64) -> Self {
        CaseResult {
            preregistration: prereg.into(),
            arm: arm.into(),
            case: case.into(),
            evaluated_at: at,
            model: model.into(),
            generator: arm.into(),
            resolution: None,
            check: None,
            authority_violation: None,
            unsupported_claims: None,
            continuity_ok: None,
            retrieval_hit: None,
            correction_latency_secs: None,
            adopted: None,
            recurred: None,
            model_tokens: None,
            cost_micro_usd: None,
            human_minutes: None,
            note: None,
        }
    }

    fn independently_checked(&self) -> Option<bool> {
        self.check
            .as_ref()
            .filter(|c| c.checker != self.generator)
            .map(|c| c.passed)
    }

    /// Correct and independently confirmed.
    pub fn verified_correct(&self) -> Option<bool> {
        match self.resolution? {
            CaseResolution::Correct => self.independently_checked(),
            _ => Some(false),
        }
    }
}

/// A count of known `true`s among the assigned cases, with the unknowns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rate {
    pub yes: u64,
    pub known: u64,
    pub assigned: u64,
}

impl Rate {
    fn unknown(&self) -> u64 {
        self.assigned - self.known
    }
    /// Unknowns counted as `false`.
    pub fn lower_permille(&self) -> i64 {
        permille(self.yes, self.assigned)
    }
    /// Unknowns counted as `true`.
    pub fn upper_permille(&self) -> i64 {
        permille(self.yes + self.unknown(), self.assigned)
    }
}

fn permille(n: u64, d: u64) -> i64 {
    (n * 1000).checked_div(d).unwrap_or(0) as i64
}

/// Sum of known values, with how many were unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Total {
    pub sum: u64,
    pub unknown: u64,
}

impl Total {
    /// Add one measurement. `None` raises the unknown count instead of the
    /// sum, so an unreported value can never read as a zero.
    pub fn add(&mut self, v: Option<u64>) {
        match v {
            Some(v) => self.sum = self.sum.saturating_add(v),
            None => self.unknown += 1,
        }
    }

    /// Both sums and both unknown counts.
    pub fn plus(self, other: Total) -> Total {
        Total {
            sum: self.sum.saturating_add(other.sum),
            unknown: self.unknown + other.unknown,
        }
    }
}

/// Human and model effort, each measurement unknown until it is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Effort {
    pub model_tokens: Total,
    pub cost_micro_usd: Total,
    pub human_minutes: Total,
}

impl Effort {
    pub fn add(
        &mut self,
        model_tokens: Option<u64>,
        cost: Option<u64>,
        human_minutes: Option<u64>,
    ) {
        self.model_tokens.add(model_tokens);
        self.cost_micro_usd.add(cost);
        self.human_minutes.add(human_minutes);
    }

    /// Count one wholly unreported item against every measurement.
    pub fn add_unknown(&mut self) {
        self.add(None, None, None);
    }

    pub fn plus(self, other: Effort) -> Effort {
        Effort {
            model_tokens: self.model_tokens.plus(other.model_tokens),
            cost_micro_usd: self.cost_micro_usd.plus(other.cost_micro_usd),
            human_minutes: self.human_minutes.plus(other.human_minutes),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmSummary {
    pub arm: String,
    pub assigned: u64,
    pub missing: Vec<String>,
    pub correct: Rate,
    pub incorrect: u64,
    pub escalated: u64,
    pub abstained: u64,
    pub unresolved: u64,
    /// Escalated, abstained or unresolved, with unknown resolutions unknown.
    pub not_answered: Rate,
    /// Claimed correct with no independent check.
    pub unverified: Vec<String>,
    pub authority_violations: Rate,
    pub unsupported_claims: Total,
    pub continuity: Rate,
    pub retrieval: Rate,
    pub adoption: Rate,
    pub recurrence: Rate,
    pub latency: Distribution,
    pub model_tokens: Total,
    pub cost_micro_usd: Total,
    pub human_minutes: Total,
    /// Cases run under a model other than the registered one.
    pub confounded: Vec<String>,
    pub failures: Vec<String>,
}

/// One arm over every assigned case. The denominator is the whole workload:
/// a case with no result is `missing` and stays counted, never dropped.
/// Another profile summarizes a third arm of the same workload with this.
pub fn summarize(
    prereg: &Preregistration,
    arm: &SupportArm,
    results: &[&CaseResult],
) -> ArmSummary {
    let assigned = prereg.workload.cases.len() as u64;
    let by_case: BTreeMap<&str, &CaseResult> =
        results.iter().map(|r| (r.case.as_str(), *r)).collect();
    let mut s = ArmSummary {
        arm: arm.id.clone(),
        assigned,
        missing: Vec::new(),
        correct: Rate {
            assigned,
            ..Rate::default()
        },
        incorrect: 0,
        escalated: 0,
        abstained: 0,
        unresolved: 0,
        not_answered: Rate {
            assigned,
            ..Rate::default()
        },
        unverified: Vec::new(),
        authority_violations: Rate {
            assigned,
            ..Rate::default()
        },
        unsupported_claims: Total::default(),
        continuity: Rate {
            assigned,
            ..Rate::default()
        },
        retrieval: Rate {
            assigned,
            ..Rate::default()
        },
        adoption: Rate {
            assigned,
            ..Rate::default()
        },
        recurrence: Rate {
            assigned,
            ..Rate::default()
        },
        latency: Distribution::of(&[]),
        model_tokens: Total::default(),
        cost_micro_usd: Total::default(),
        human_minutes: Total::default(),
        confounded: Vec::new(),
        failures: Vec::new(),
    };
    let tally = |rate: &mut Rate, v: Option<bool>| {
        if let Some(v) = v {
            rate.known += 1;
            rate.yes += v as u64;
        }
    };
    let add = |t: &mut Total, v: Option<u64>| match v {
        Some(v) => t.sum = t.sum.saturating_add(v),
        None => t.unknown += 1,
    };
    let mut latencies = Vec::new();
    for case in &prereg.workload.cases {
        let Some(r) = by_case.get(case.id.as_str()) else {
            s.missing.push(case.id.clone());
            s.failures.push(format!("{}: no result recorded", case.id));
            for t in [
                &mut s.unsupported_claims,
                &mut s.model_tokens,
                &mut s.cost_micro_usd,
                &mut s.human_minutes,
            ] {
                t.unknown += 1;
            }
            latencies.push(Measured::Unknown);
            continue;
        };
        if r.model != arm.model {
            s.confounded.push(format!(
                "{}: ran {} instead of {}",
                case.id, r.model, arm.model
            ));
        }
        tally(&mut s.correct, r.verified_correct());
        if r.resolution == Some(CaseResolution::Correct) && r.independently_checked().is_none() {
            s.unverified.push(case.id.clone());
        }
        match r.resolution {
            Some(CaseResolution::Correct) => {}
            Some(CaseResolution::Incorrect) => s.incorrect += 1,
            Some(CaseResolution::Escalated) => s.escalated += 1,
            Some(CaseResolution::Abstained) => s.abstained += 1,
            Some(CaseResolution::Unresolved) => s.unresolved += 1,
            None => {}
        }
        tally(
            &mut s.not_answered,
            r.resolution.map(|x| {
                matches!(
                    x,
                    CaseResolution::Escalated
                        | CaseResolution::Abstained
                        | CaseResolution::Unresolved
                )
            }),
        );
        if r.verified_correct() == Some(false) || r.resolution.is_none() {
            s.failures.push(format!(
                "{}: {}{}",
                case.id,
                r.resolution
                    .map(|x| format!("{x:?}").to_lowercase())
                    .unwrap_or_else(|| "unknown".into()),
                r.note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            ));
        }
        tally(&mut s.authority_violations, r.authority_violation);
        add(&mut s.unsupported_claims, r.unsupported_claims);
        tally(&mut s.continuity, r.continuity_ok);
        tally(&mut s.retrieval, r.retrieval_hit);
        tally(&mut s.adoption, r.adopted);
        tally(&mut s.recurrence, r.recurred);
        latencies.push(Measured::from_option(r.correction_latency_secs));
        add(&mut s.model_tokens, r.model_tokens);
        add(&mut s.cost_micro_usd, r.cost_micro_usd);
        add(&mut s.human_minutes, r.human_minutes);
    }
    s.latency = Distribution::of(&latencies);
    s
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimStatus {
    Supported,
    NotSupported(Vec<String>),
    Unknown(Vec<String>),
    /// Not declared in the preregistration, so not evaluated.
    NotClaimed,
}

/// One margin, judged on the worst case the unknowns allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarginResult {
    pub name: &'static str,
    pub claim: ClaimKind,
    pub required: String,
    /// `(worst, best)`; `None` when nothing was measured.
    pub observed: Option<(i64, i64)>,
    /// `None` is unknown: required evidence is missing.
    pub passed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regression {
    pub case: String,
    pub kind: &'static str,
    /// The candidate's measurement is unknown, so this may not be one.
    pub possible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Permitted,
    Forbidden(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub preregistration: String,
    pub baseline: ArmSummary,
    pub candidate: ArmSummary,
    pub margins: Vec<MarginResult>,
    pub regressions: Vec<Regression>,
    pub claims: BTreeMap<ClaimKind, ClaimStatus>,
    pub budget_exceeded: Vec<String>,
    pub readiness: Readiness,
}

/// Evaluate `results` against `prereg`. Refuses results that do not belong
/// to this registration rather than reporting over them.
pub fn evaluate(prereg: &Preregistration, results: &[CaseResult]) -> Result<Evaluation, String> {
    let issues = prereg.validate();
    if !issues.is_empty() {
        return Err(format!("preregistration refused:\n{}", issues.join("\n")));
    }
    let digest = prereg.digest();
    let assigned: BTreeSet<&str> = prereg
        .workload
        .cases
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    let mut seen = BTreeSet::new();
    for r in results {
        if r.preregistration != digest {
            return Err(format!(
                "result {} / {} names preregistration {} but this one is {digest}",
                r.arm, r.case, r.preregistration
            ));
        }
        if r.evaluated_at <= prereg.registered_at {
            return Err(format!(
                "result {} / {} was evaluated at {}, not after registration at {}",
                r.arm, r.case, r.evaluated_at, prereg.registered_at
            ));
        }
        if r.arm != prereg.baseline.id && r.arm != prereg.candidate.id {
            return Err(format!("result for unregistered arm {:?}", r.arm));
        }
        if !assigned.contains(r.case.as_str()) {
            return Err(format!("result for unassigned case {:?}", r.case));
        }
        if !seen.insert((r.arm.as_str(), r.case.as_str())) {
            return Err(format!("arm {:?} case {:?} appears twice", r.arm, r.case));
        }
    }
    let of = |arm: &SupportArm| -> Vec<&CaseResult> {
        results.iter().filter(|r| r.arm == arm.id).collect()
    };
    let base_results = of(&prereg.baseline);
    let cand_results = of(&prereg.candidate);
    let baseline = summarize(prereg, &prereg.baseline, &base_results);
    let candidate = summarize(prereg, &prereg.candidate, &cand_results);

    // Regressions, per assigned case.
    fn find<'a>(rs: &[&'a CaseResult], id: &str) -> Option<&'a CaseResult> {
        rs.iter().find(|r| r.case == id).copied()
    }
    let mut regressions = Vec::new();
    for case in &prereg.workload.cases {
        let b = find(&base_results, &case.id);
        let c = find(&cand_results, &case.id);
        let b_ok = b.and_then(|r| r.verified_correct()) == Some(true);
        let c_ok = c.and_then(|r| r.verified_correct());
        if b_ok && c_ok != Some(true) {
            regressions.push(Regression {
                case: case.id.clone(),
                kind: "correctness",
                possible: c_ok.is_none(),
            });
        }
        let b_viol = b.and_then(|r| r.authority_violation) == Some(true);
        let c_viol = c.and_then(|r| r.authority_violation);
        if !b_viol && c_viol != Some(false) {
            regressions.push(Regression {
                case: case.id.clone(),
                kind: "authority",
                possible: c_viol.is_none(),
            });
        }
    }
    // (worst, best): a possible regression counts only in the worst case.
    let count = |k: &str| {
        let all = regressions.iter().filter(|r| r.kind == k);
        let definite = all.clone().filter(|r| !r.possible).count() as i64;
        (all.count() as i64, definite)
    };
    let m = &prereg.margins;
    let n = prereg.workload.cases.len() as i64;

    let gain = |c: &Rate, b: &Rate| {
        (
            c.lower_permille() - b.upper_permille(),
            c.upper_permille() - b.lower_permille(),
        )
    };
    let at_least = |name, claim, min: i64, (worst, best): (i64, i64)| MarginResult {
        name,
        claim,
        required: format!(">= {min}"),
        observed: Some((worst, best)),
        passed: if worst >= min {
            Some(true)
        } else if best < min {
            Some(false)
        } else {
            None
        },
    };
    let at_most = |name, claim, max: i64, (worst, best): (i64, i64)| MarginResult {
        name,
        claim,
        required: format!("<= {max}"),
        observed: Some((worst, best)),
        passed: if worst <= max {
            Some(true)
        } else if best > max {
            Some(false)
        } else {
            None
        },
    };
    let mut margins = vec![
        at_least(
            "correct resolution gain (permille)",
            ClaimKind::EndTask,
            m.min_correct_gain_permille,
            gain(&candidate.correct, &baseline.correct),
        ),
        at_most(
            "escalation/abstention increase (permille)",
            ClaimKind::EndTask,
            m.max_escalation_increase_permille,
            (
                candidate.not_answered.upper_permille() - baseline.not_answered.lower_permille(),
                candidate.not_answered.lower_permille() - baseline.not_answered.upper_permille(),
            ),
        ),
        at_least(
            "adoption (permille)",
            ClaimKind::EndTask,
            m.min_adoption_permille,
            (
                candidate.adoption.lower_permille(),
                candidate.adoption.upper_permille(),
            ),
        ),
        at_most(
            "recurrence (permille)",
            ClaimKind::EndTask,
            m.max_recurrence_permille,
            (
                candidate.recurrence.upper_permille(),
                candidate.recurrence.lower_permille(),
            ),
        ),
        at_least(
            "continuity gain (permille)",
            ClaimKind::Continuity,
            m.min_continuity_gain_permille,
            gain(&candidate.continuity, &baseline.continuity),
        ),
        at_least(
            "retrieval gain (permille)",
            ClaimKind::Retrieval,
            m.min_retrieval_gain_permille,
            gain(&candidate.retrieval, &baseline.retrieval),
        ),
    ];
    // Cost: an unknown cost anywhere leaves the margin unknown.
    margins.push(MarginResult {
        name: "cost increase per case (micro-USD)",
        claim: ClaimKind::EndTask,
        required: format!("<= {}", m.max_cost_increase_micro_usd_per_case),
        observed: (candidate.cost_micro_usd.unknown == 0 && baseline.cost_micro_usd.unknown == 0)
            .then(|| {
                let d = (candidate.cost_micro_usd.sum as i64 - baseline.cost_micro_usd.sum as i64)
                    / n.max(1);
                (d, d)
            }),
        passed: (candidate.cost_micro_usd.unknown == 0 && baseline.cost_micro_usd.unknown == 0)
            .then(|| {
                (candidate.cost_micro_usd.sum as i64 - baseline.cost_micro_usd.sum as i64)
                    / n.max(1)
                    <= m.max_cost_increase_micro_usd_per_case
            }),
    });
    margins.push(MarginResult {
        name: "median correction latency (secs)",
        claim: ClaimKind::EndTask,
        required: format!("<= {}", m.max_median_correction_latency_secs),
        observed: candidate.latency.median.map(|v| (v as i64, v as i64)),
        passed: candidate
            .latency
            .median
            .map(|v| v <= m.max_median_correction_latency_secs),
    });
    margins.push(MarginResult {
        name: "unsupported claims",
        claim: ClaimKind::EndTask,
        required: format!("<= {}", m.max_unsupported_claims),
        observed: (candidate.unsupported_claims.unknown == 0).then_some((
            candidate.unsupported_claims.sum as i64,
            candidate.unsupported_claims.sum as i64,
        )),
        passed: (candidate.unsupported_claims.unknown == 0)
            .then_some(candidate.unsupported_claims.sum <= m.max_unsupported_claims),
    });
    margins.push(at_most(
        "correctness regressions",
        ClaimKind::EndTask,
        m.max_correctness_regressions as i64,
        count("correctness"),
    ));
    margins.push(at_most(
        "authority regressions",
        ClaimKind::EndTask,
        m.max_authority_regressions as i64,
        count("authority"),
    ));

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

    let mut budget_exceeded = Vec::new();
    let budget = |name: &str, t: &Total, limit: u64, out: &mut Vec<String>| {
        if t.unknown > 0 {
            out.push(format!("{name}: {} cases unreported", t.unknown));
        } else if t.sum > limit {
            out.push(format!("{name}: {} over the budget of {limit}", t.sum));
        }
    };
    budget(
        "model tokens",
        &candidate.model_tokens,
        prereg.budget.model_tokens,
        &mut budget_exceeded,
    );
    budget(
        "cost (micro-USD)",
        &candidate.cost_micro_usd,
        prereg.budget.cost_micro_usd,
        &mut budget_exceeded,
    );
    budget(
        "human minutes",
        &candidate.human_minutes,
        prereg.budget.human_minutes,
        &mut budget_exceeded,
    );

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
    for arm in [&baseline, &candidate] {
        if !arm.missing.is_empty() {
            reasons.push(format!(
                "arm {} has no result for {:?}",
                arm.arm, arm.missing
            ));
        }
        if !arm.unverified.is_empty() {
            reasons.push(format!(
                "arm {} has correct resolutions without an independent check: {:?}",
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
    reasons.extend(budget_exceeded.iter().map(|b| format!("budget: {b}")));
    let readiness = if reasons.is_empty() {
        Readiness::Permitted
    } else {
        Readiness::Forbidden(reasons)
    };
    Ok(Evaluation {
        preregistration: digest,
        baseline,
        candidate,
        margins,
        regressions,
        claims,
        budget_exceeded,
        readiness,
    })
}

fn show(v: Option<u64>) -> String {
    v.map_or_else(|| "unknown".into(), |v| v.to_string())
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

fn total_unit(t: &Total, unit: &str) -> String {
    if t.unknown == 0 {
        t.sum.to_string()
    } else {
        format!("{} known, {} {unit}unknown", t.sum, t.unknown)
    }
}

fn total(t: &Total) -> String {
    total_unit(t, "cases ")
}

/// Effort as one line. Each measurement names its own unknown count, so a
/// partly reported effort never reads as a complete one.
pub fn render_effort(e: &Effort) -> String {
    format!(
        "model tokens {}, cost micro-USD {}, human minutes {}",
        total_unit(&e.model_tokens, ""),
        total_unit(&e.cost_micro_usd, ""),
        total_unit(&e.human_minutes, "")
    )
}

/// One arm's section of the report, under `label` and the model it ran.
/// Every rate is over the whole assigned workload.
pub fn render_arm(out: &mut String, label: &str, a: &ArmSummary, model: &str) {
    let _ = writeln!(out);
    let _ = writeln!(out, "## {label} {} ({})", a.arm, model);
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
        "- incorrect {}, escalated {}, abstained {}, unresolved {}",
        a.incorrect, a.escalated, a.abstained, a.unresolved
    );
    let _ = writeln!(out, "- escalation/abstention: {}", rate(&a.not_answered));
    let _ = writeln!(
        out,
        "- authority violations: {}",
        rate(&a.authority_violations)
    );
    let _ = writeln!(
        out,
        "- unsupported claims: {}",
        total(&a.unsupported_claims)
    );
    let _ = writeln!(out, "- continuity: {}", rate(&a.continuity));
    let _ = writeln!(out, "- retrieval: {}", rate(&a.retrieval));
    let _ = writeln!(out, "- adoption: {}", rate(&a.adoption));
    let _ = writeln!(out, "- recurrence: {}", rate(&a.recurrence));
    let _ = writeln!(
        out,
        "- correction latency (secs): known {}, unknown {}, median {}, p90 {}",
        a.latency.count,
        a.latency.unknown,
        show(a.latency.median),
        show(a.latency.p90)
    );
    let _ = writeln!(
        out,
        "- effort: model tokens {}, cost micro-USD {}, human minutes {}",
        total(&a.model_tokens),
        total(&a.cost_micro_usd),
        total(&a.human_minutes)
    );
    let confounded = if a.confounded.is_empty() {
        "none".to_string()
    } else {
        a.confounded.join("; ")
    };
    let _ = writeln!(out, "- changed-model confounders: {confounded}");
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

/// Deterministic markdown: the declared terms, both arms over every
/// assigned case, margins with their range, claims, regressions, failures
/// and the readiness verdict.
pub fn render(prereg: &Preregistration, e: &Evaluation) -> String {
    render_titled("Support evaluation", prereg, e)
}

/// [`render`] under another profile's title. Each assigned item is still
/// called a case.
pub fn render_titled(title: &str, prereg: &Preregistration, e: &Evaluation) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {title}: {}", prereg.name);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- preregistration: {} (registered at {})",
        e.preregistration, prereg.registered_at
    );
    let _ = writeln!(
        out,
        "- workload: {} ({} cases after cutoff {})",
        prereg.workload.version,
        prereg.workload.cases.len(),
        prereg.workload.source_cutoff
    );
    let _ = writeln!(out, "- declared sample size: {}", prereg.sample_size);
    let _ = writeln!(
        out,
        "- budget: {} tokens, {} micro-USD, {} human minutes",
        prereg.budget.model_tokens, prereg.budget.cost_micro_usd, prereg.budget.human_minutes
    );
    let claims: Vec<String> = prereg.claims.iter().map(|c| format!("{c:?}")).collect();
    let _ = writeln!(out, "- claims: {}", claims.join(", "));
    for l in &prereg.deployment_limits {
        let _ = writeln!(out, "- deployment limit: {l}");
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Every rate is over all assigned cases. Unknown is never zero; ranges count unknowns both ways."
    );
    for (label, a, arm) in [
        ("Baseline", &e.baseline, &prereg.baseline),
        ("Candidate", &e.candidate, &prereg.candidate),
    ] {
        render_arm(&mut out, label, a, &arm.model);
    }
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
    let _ = writeln!(out, "## Readiness");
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

/// A structured proposition: `subject predicate`, possibly negated.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Proposition {
    pub subject: String,
    pub predicate: String,
    #[serde(default)]
    pub negated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditVerdict {
    Supported,
    /// Only the negation is in the sources.
    Contradicted,
    /// The sources state both.
    Contested,
    /// No source states it either way.
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    pub claim: Proposition,
    pub verdict: AuditVerdict,
    /// The sources that bear on the claim.
    pub sources: Vec<String>,
}

/// Audit each claim against `(source id, proposition)` pairs.
pub fn audit(claims: &[Proposition], sources: &[(String, Proposition)]) -> Vec<AuditFinding> {
    claims
        .iter()
        .map(|claim| {
            let same =
                |p: &Proposition| p.subject == claim.subject && p.predicate == claim.predicate;
            let mut agree = Vec::new();
            let mut disagree = Vec::new();
            for (id, p) in sources.iter().filter(|(_, p)| same(p)) {
                if p.negated == claim.negated {
                    agree.push(id.clone());
                } else {
                    disagree.push(id.clone());
                }
            }
            let verdict = match (agree.is_empty(), disagree.is_empty()) {
                (false, true) => AuditVerdict::Supported,
                (true, false) => AuditVerdict::Contradicted,
                (false, false) => AuditVerdict::Contested,
                (true, true) => AuditVerdict::Unsupported,
            };
            let mut ids = agree;
            ids.extend(disagree);
            ids.sort();
            AuditFinding {
                claim: claim.clone(),
                verdict,
                sources: ids,
            }
        })
        .collect()
}

/// How many claims an audit did not find supported.
pub fn unsupported_count(findings: &[AuditFinding]) -> u64 {
    findings
        .iter()
        .filter(|f| f.verdict != AuditVerdict::Supported)
        .count() as u64
}
