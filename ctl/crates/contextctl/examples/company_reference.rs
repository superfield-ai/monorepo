//! The company-domain profile's reference integration (`examples/company/`).
//!
//! Reads the reference profile and knowledge graph, expands the overview for
//! each reader, decides each subject, then runs the finance domain's journey:
//! import → delivery → observed failures → evaluated correction → later use →
//! withdrawal, ending with the stewardship tasks and the maintenance cost.
//! Every step prints one JSON line.

use contextctl::company::lifecycle::{CostEntry, DomainLedger, InterventionSpec, WithdrawalPolicy};
use contextctl::company::overlap::{decide, expand, KnowledgeGraph, Reader};
use contextctl::company::profile::{CompanyProfile, KnowledgeLevel};
use contextctl::schema::authority::{Principal, PrincipalKind};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Reference {
    profile: serde_json::Value,
    graph: KnowledgeGraph,
    readers: BTreeMap<String, Reader>,
}

fn human(id: &str, role: &str) -> Principal {
    Principal {
        id: id.into(),
        kind: PrincipalKind::Human,
        roles: BTreeSet::from([role.to_string()]),
        entitlements: BTreeSet::new(),
        authenticated: true,
        session_id: Some(format!("s-{id}")),
    }
}

fn step<T: serde::Serialize, E: std::fmt::Display>(name: &str, r: Result<T, E>) -> T {
    match r {
        Ok(v) => {
            println!("{}", json!({"step": name, "ok": v}));
            v
        }
        Err(e) => panic!("{name}: {e}"),
    }
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "examples/company/reference.json".into());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let r: Reference = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    let profile =
        CompanyProfile::from_json(&r.profile.to_string()).unwrap_or_else(|e| panic!("{e}"));
    println!(
        "{}",
        json!({"profile": profile.name, "version": profile.version})
    );

    for (name, reader) in &r.readers {
        let expansion = expand(&profile, &r.graph, "travel-overview", reader);
        println!(
            "{}",
            json!({"reader": name, "expansion": expansion.map_err(|e| e.to_string())})
        );
        for subject in ["expense_codes", "remote_stipend"] {
            println!(
                "{}",
                json!({"reader": name, "subject": subject, "decision": decide(&profile, &r.graph, subject, reader)})
            );
        }
    }

    let cfg = profile.domain("finance").expect("finance domain").clone();
    let mut l = DomainLedger::new(&cfg);
    step(
        "import",
        l.import(&cfg, "erp-policy-register", "per_diem", "per diem is 60", 0),
    );
    let d1 = step(
        "deliver",
        l.deliver(&cfg, "employee-assistant", "assistant", "per_diem", 100),
    );
    let d2 = step(
        "deliver",
        l.deliver(&cfg, "finance-desk", "desk", "per_diem", 200),
    );
    step(
        "observed failure",
        l.report_failure(
            &cfg,
            &d1.id,
            "claim-881",
            "per_diem",
            "rejected: 75 is the 2026 rate",
            1_000,
        ),
    );
    step(
        "observed failure",
        l.report_failure(
            &cfg,
            &d2.id,
            "claim-902",
            "per_diem",
            "audit flagged 60",
            1_100,
        ),
    );
    step(
        "propose",
        l.propose(
            InterventionSpec {
                id: "i1".into(),
                record: "per_diem".into(),
                failures: vec!["claim-881".into(), "claim-902".into()],
                hypothesis: "the register lags the 2026 per-diem change".into(),
                proposer: "agent-a".into(),
                statement: "per diem is 75".into(),
                level: KnowledgeLevel::Authoritative,
                evaluation_plan: "replay both claims against the 2026 rate card".into(),
                withdrawal: WithdrawalPolicy::RevertTo { revision: 1 },
            },
            1_200,
        ),
    );
    step(
        "evaluate",
        l.evaluate(
            &cfg,
            "i1",
            &human("reviewer-b", "finance-reviewer"),
            true,
            "replayed",
            1_300,
        ),
    );
    step(
        "accept",
        l.accept(
            &cfg,
            "i1",
            &human("controller", "finance-controller"),
            1_400,
        ),
    );
    step(
        "later use",
        l.deliver(&cfg, "employee-assistant", "assistant", "per_diem", 2_000),
    );
    step(
        "charge",
        l.charge(
            &cfg,
            CostEntry {
                at: 2_000,
                what: "diagnosis, evaluation and acceptance".into(),
                model_tokens: 5_000,
                cost_micro_usd: 2_500,
                human_minutes: 45,
            },
        ),
    );
    step(
        "withdraw",
        l.withdraw(
            &cfg,
            "i1",
            &human("fin-owner", "none"),
            "75 applies to executives only",
            3_000,
        ),
    );
    println!(
        "{}",
        json!({"stewardship": l.stewardship(&cfg, 3_100), "cost": l.cost_report(&cfg, 3_100)})
    );
}
