//! The support profile's reference integration (`examples/support/`).
//!
//! Reads a reference configuration, resolves every case before any
//! explanation is generated and prints the resolution with the gate a
//! consequential action must pass. Action authorization stays with the
//! support system.

use contextctl::support::applicability::{resolve, CaseContext, Clause, PolicyState, TopicProfile};
use contextctl::support::consumer::{check_before, Consequence, CurrentRead, FreshnessContract};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Case {
    name: String,
    context: CaseContext,
}

#[derive(Deserialize)]
struct Reference {
    profile: TopicProfile,
    current: BTreeMap<String, PolicyState>,
    freshness: FreshnessContract,
    clauses: Vec<Clause>,
    cases: Vec<Case>,
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "examples/support/reference.json".into());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let r: Reference = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    let now = 2000;
    let current = CurrentRead {
        at: now,
        policies: r.current.clone(),
    };
    for case in &r.cases {
        let resolution = resolve(&r.profile, &r.clauses, &r.current, &case.context);
        let gate = check_before(
            Consequence::Action,
            &resolution,
            now,
            Some(&current),
            &r.freshness,
            now,
        );
        println!(
            "{}",
            serde_json::json!({"case": case.name, "resolution": resolution, "gate": gate})
        );
    }
}
