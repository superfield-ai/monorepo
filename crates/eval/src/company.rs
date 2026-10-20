//! The company-domain profile's outcome evaluation (`ctx-company-profile`,
//! `docs/contextctl/architecture.md` §§11.2, 11.4).
//!
//! The question is whether held-out company decisions got better after
//! knowledge interventions, and at what maintenance cost. The decision-level
//! gate is [`crate::support`]'s: a chronological held-out workload, declared
//! sample size, margins, budget, deployment limits and claims, independent
//! outcome checks, every assigned decision in the denominator, unknowns
//! judged at their worst, separate continuity/retrieval/end-task claims and
//! correctness and authority regressions. Here a decision is a case, the
//! baseline arm is the knowledge before the interventions and the candidate
//! arm is the knowledge after them.
//!
//! What this module adds, all declared before evaluation in
//! [`CompanyPreregistration`]:
//! - The interventions under test. Each needs an evaluator other than its
//!   proposer, and must have been observed, evaluated and accepted before
//!   the held-out cutoff, or it leaks the workload into the candidate. A
//!   failed evaluation must not be applied to the candidate arm.
//! - Correction quality (independently passed interventions over all
//!   declared ones, unknowns at their worst) and correction latency.
//! - Total human/model maintenance cost against a maintenance budget, and
//!   total effort (maintenance plus the candidate's decision effort). An
//!   unreported cost is unknown and forbids the claim.
//! - Confounders: any change between the arms other than the interventions
//!   (model, tool, source, environment) is reported, and forbids an
//!   improvement claim because it could explain the difference.
//!
//! Every reason is named in [`Readiness::Forbidden`].

use crate::metrics::{Distribution, Measured};
use crate::support::{self, CaseResult, Evaluation, Preregistration, Rate, Readiness, Total};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;

pub const COMPANY_PREREG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredIntervention {
    pub id: String,
    pub proposer: String,
    pub hypothesis: String,
    /// When the failure that motivated it was observed.
    pub failure_observed_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceBudget {
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanyPreregistration {
    pub schema_version: u32,
    /// The decision-level gate. Its cases are the held-out decisions.
    pub gate: Preregistration,
    pub interventions: Vec<DeclaredIntervention>,
    pub maintenance_budget: MaintenanceBudget,
    pub min_correction_quality_permille: i64,
    pub max_median_correction_latency_secs: u64,
}

impl CompanyPreregistration {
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

    pub fn validate(&self) -> Vec<String> {
        let mut out = self.gate.validate();
        if self.schema_version != COMPANY_PREREG_VERSION {
            out.push(format!(
                "unsupported company schema_version {}: this build reads {COMPANY_PREREG_VERSION}",
                self.schema_version
            ));
        }
        if self.interventions.is_empty() {
            out.push("no intervention is declared: there is nothing to compare".into());
        }
        let mut ids = BTreeSet::new();
        for i in &self.interventions {
            if !ids.insert(i.id.as_str()) {
                out.push(format!("intervention {:?} is declared twice", i.id));
            }
            if i.failure_observed_at > self.gate.workload.source_cutoff {
                out.push(format!(
                    "intervention {:?} rests on a failure observed after the cutoff {}: not held out",
                    i.id, self.gate.workload.source_cutoff
                ));
            }
        }
        out
    }
}

/// What happened to one declared intervention. `None` is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionOutcome {
    pub preregistration: String,
    pub id: String,
    pub evaluator: Option<String>,
    pub evaluation_passed: Option<bool>,
    pub evaluated_at: Option<u64>,
    pub accepted_at: Option<u64>,
    /// Whether the candidate arm ran with this intervention applied.
    pub applied_to_candidate: bool,
    #[serde(default)]
    pub withdrawn: bool,
    /// Failure observed to correction accepted.
    pub correction_latency_secs: Option<u64>,
    pub model_tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub human_minutes: Option<u64>,
}

impl InterventionOutcome {
    pub fn unmeasured(prereg: &str, id: &str) -> Self {
        InterventionOutcome {
            preregistration: prereg.into(),
            id: id.into(),
            evaluator: None,
            evaluation_passed: None,
            evaluated_at: None,
            accepted_at: None,
            applied_to_candidate: false,
            withdrawn: false,
            correction_latency_secs: None,
            model_tokens: None,
            cost_micro_usd: None,
            human_minutes: None,
        }
    }
}

/// A change between the arms that is not one of the interventions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedChange {
    /// `model`, `tool`, `source` or `environment`.
    pub kind: String,
    pub name: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanyResults {
    pub decisions: Vec<CaseResult>,
    pub interventions: Vec<InterventionOutcome>,
    #[serde(default)]
    pub changes: Vec<ObservedChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Effort {
    pub model_tokens: Total,
    pub cost_micro_usd: Total,
    pub human_minutes: Total,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyEvaluation {
    pub preregistration: String,
    pub gate: Evaluation,
    /// Independently passed interventions over all declared ones.
    pub correction_quality: Rate,
    pub correction_latency: Distribution,
    pub withdrawn: Vec<String>,
    pub maintenance: Effort,
    /// Maintenance plus the candidate arm's decision effort.
    pub total_effort: Effort,
    pub confounders: Vec<String>,
    pub intervention_issues: Vec<String>,
    pub readiness: Readiness,
}

fn add(t: &mut Total, v: Option<u64>) {
    match v {
        Some(v) => t.sum = t.sum.saturating_add(v),
        None => t.unknown += 1,
    }
}

fn plus(a: Total, b: Total) -> Total {
    Total {
        sum: a.sum.saturating_add(b.sum),
        unknown: a.unknown + b.unknown,
    }
}

/// Evaluate held-out decisions before and after the declared interventions.
pub fn evaluate(
    prereg: &CompanyPreregistration,
    results: &CompanyResults,
) -> Result<CompanyEvaluation, String> {
    let issues = prereg.validate();
    if !issues.is_empty() {
        return Err(format!("preregistration refused:\n{}", issues.join("\n")));
    }
    let digest = prereg.digest();
    let declared: BTreeSet<&str> = prereg.interventions.iter().map(|i| i.id.as_str()).collect();
    let mut seen = BTreeSet::new();
    for o in &results.interventions {
        if o.preregistration != digest {
            return Err(format!(
                "intervention outcome {} names preregistration {} but this one is {digest}",
                o.id, o.preregistration
            ));
        }
        if !declared.contains(o.id.as_str()) {
            return Err(format!("outcome for undeclared intervention {:?}", o.id));
        }
        if !seen.insert(o.id.as_str()) {
            return Err(format!("intervention {:?} appears twice", o.id));
        }
    }
    let gate = support::evaluate(&prereg.gate, &results.decisions)?;
    let cutoff = prereg.gate.workload.source_cutoff;

    let mut quality = Rate {
        assigned: prereg.interventions.len() as u64,
        ..Rate::default()
    };
    let mut latencies = Vec::new();
    let mut maintenance = Effort::default();
    let mut intervention_issues = Vec::new();
    let mut withdrawn = Vec::new();
    for d in &prereg.interventions {
        let Some(o) = results.interventions.iter().find(|o| o.id == d.id) else {
            intervention_issues.push(format!("{}: no outcome recorded", d.id));
            latencies.push(Measured::Unknown);
            for t in [
                &mut maintenance.model_tokens,
                &mut maintenance.cost_micro_usd,
                &mut maintenance.human_minutes,
            ] {
                t.unknown += 1;
            }
            continue;
        };
        let independent = o.evaluator.as_deref().filter(|e| *e != d.proposer);
        match (independent, o.evaluation_passed) {
            (Some(_), Some(p)) => {
                quality.known += 1;
                quality.yes += p as u64;
            }
            (None, _) => intervention_issues.push(format!(
                "{}: not evaluated by anyone other than its proposer {}",
                d.id, d.proposer
            )),
            (Some(_), None) => {
                intervention_issues.push(format!("{}: evaluation result unknown", d.id))
            }
        }
        for (what, at) in [("evaluated", o.evaluated_at), ("accepted", o.accepted_at)] {
            match at {
                Some(t) if t > cutoff => intervention_issues.push(format!(
                    "{}: {what} at {t}, after the held-out cutoff {cutoff}: the candidate saw the workload's time",
                    d.id
                )),
                None if o.applied_to_candidate => intervention_issues.push(format!(
                    "{}: applied to the candidate but its {what} time is unknown",
                    d.id
                )),
                _ => {}
            }
        }
        if o.applied_to_candidate && o.evaluation_passed != Some(true) {
            intervention_issues.push(format!(
                "{}: applied to the candidate without a passing evaluation",
                d.id
            ));
        }
        if o.withdrawn {
            withdrawn.push(d.id.clone());
            if o.applied_to_candidate {
                intervention_issues.push(format!(
                    "{}: withdrawn but still applied to the candidate",
                    d.id
                ));
            }
        }
        latencies.push(Measured::from_option(o.correction_latency_secs));
        add(&mut maintenance.model_tokens, o.model_tokens);
        add(&mut maintenance.cost_micro_usd, o.cost_micro_usd);
        add(&mut maintenance.human_minutes, o.human_minutes);
    }
    let correction_latency = Distribution::of(&latencies);
    let total_effort = Effort {
        model_tokens: plus(maintenance.model_tokens, gate.candidate.model_tokens),
        cost_micro_usd: plus(maintenance.cost_micro_usd, gate.candidate.cost_micro_usd),
        human_minutes: plus(maintenance.human_minutes, gate.candidate.human_minutes),
    };

    let mut confounders: Vec<String> = results
        .changes
        .iter()
        .map(|c| format!("{} {}: {} -> {}", c.kind, c.name, c.before, c.after))
        .collect();
    confounders.extend(
        gate.candidate
            .confounded
            .iter()
            .chain(&gate.baseline.confounded)
            .map(|c| format!("model {c}")),
    );

    let mut reasons = match &gate.readiness {
        Readiness::Permitted => Vec::new(),
        Readiness::Forbidden(r) => r.clone(),
    };
    reasons.extend(
        intervention_issues
            .iter()
            .map(|i| format!("intervention {i}")),
    );
    let min_q = prereg.min_correction_quality_permille;
    if quality.lower_permille() < min_q {
        reasons.push(if quality.upper_permille() < min_q {
            format!(
                "correction quality {} permille is under the margin {min_q}",
                quality.upper_permille()
            )
        } else {
            format!(
                "correction quality is unknown in the worst case ({}..{} permille, margin {min_q})",
                quality.lower_permille(),
                quality.upper_permille()
            )
        });
    }
    let max_l = prereg.max_median_correction_latency_secs;
    match (correction_latency.median, correction_latency.unknown) {
        (Some(m), _) if m > max_l => reasons.push(format!(
            "median correction latency {m}s is over the margin {max_l}s"
        )),
        (_, u) if u > 0 => reasons.push(format!(
            "correction latency is unknown for {u} interventions"
        )),
        _ => {}
    }
    let b = &prereg.maintenance_budget;
    for (name, t, limit) in [
        ("model tokens", maintenance.model_tokens, b.model_tokens),
        (
            "cost (micro-USD)",
            maintenance.cost_micro_usd,
            b.cost_micro_usd,
        ),
        ("human minutes", maintenance.human_minutes, b.human_minutes),
    ] {
        if t.unknown > 0 {
            reasons.push(format!(
                "maintenance {name}: {} interventions unreported",
                t.unknown
            ));
        } else if t.sum > limit {
            reasons.push(format!(
                "maintenance {name}: {} over the budget of {limit}",
                t.sum
            ));
        }
    }
    reasons.extend(
        results
            .changes
            .iter()
            .map(|c| format!("confounder {} {} changed between the arms", c.kind, c.name)),
    );
    let readiness = if reasons.is_empty() {
        Readiness::Permitted
    } else {
        Readiness::Forbidden(reasons)
    };
    Ok(CompanyEvaluation {
        preregistration: digest,
        gate,
        correction_quality: quality,
        correction_latency,
        withdrawn,
        maintenance,
        total_effort,
        confounders,
        intervention_issues,
        readiness,
    })
}

fn total(t: &Total) -> String {
    if t.unknown == 0 {
        t.sum.to_string()
    } else {
        format!("{} known, {} unknown", t.sum, t.unknown)
    }
}

fn effort(e: &Effort) -> String {
    format!(
        "model tokens {}, cost micro-USD {}, human minutes {}",
        total(&e.model_tokens),
        total(&e.cost_micro_usd),
        total(&e.human_minutes)
    )
}

/// Deterministic markdown: the decision-level report, then interventions,
/// maintenance cost, confounders and the company readiness verdict.
pub fn render(prereg: &CompanyPreregistration, e: &CompanyEvaluation) -> String {
    let mut out = support::render_titled("Company evaluation", &prereg.gate, &e.gate);
    let _ = writeln!(out);
    let _ = writeln!(out, "# Interventions ({})", e.preregistration);
    let _ = writeln!(out);
    for d in &prereg.interventions {
        let _ = writeln!(out, "- {} by {}: {}", d.id, d.proposer, d.hypothesis);
    }
    let q = &e.correction_quality;
    let _ = writeln!(
        out,
        "- correction quality: {} of {} known ({} unknown), {}..{} permille, margin {}",
        q.yes,
        q.known,
        q.assigned - q.known,
        q.lower_permille(),
        q.upper_permille(),
        prereg.min_correction_quality_permille
    );
    let l = &e.correction_latency;
    let _ = writeln!(
        out,
        "- correction latency (secs): known {}, unknown {}, median {}, margin {}",
        l.count,
        l.unknown,
        l.median.map_or("unknown".into(), |m| m.to_string()),
        prereg.max_median_correction_latency_secs
    );
    let w = if e.withdrawn.is_empty() {
        "none".to_string()
    } else {
        e.withdrawn.join(", ")
    };
    let _ = writeln!(out, "- withdrawn: {w}");
    let _ = writeln!(out, "- maintenance: {}", effort(&e.maintenance));
    let _ = writeln!(
        out,
        "- total effort (maintenance and candidate decisions): {}",
        effort(&e.total_effort)
    );
    let c = if e.confounders.is_empty() {
        "none".to_string()
    } else {
        e.confounders.join("; ")
    };
    let _ = writeln!(out, "- confounders: {c}");
    for i in &e.intervention_issues {
        let _ = writeln!(out, "- issue: {i}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Company readiness");
    let _ = writeln!(out);
    match &e.readiness {
        Readiness::Permitted => {
            let _ = writeln!(
                out,
                "An improvement claim is permitted within the declared deployment limits."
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
