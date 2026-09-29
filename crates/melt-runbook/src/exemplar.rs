//! The exemplar upgrade runbook: every catalog step, wired into the promotion chain, with placeholder commands
//! that fail until an author replaces them. `melt new` and `melt new-upgrade` start from this.

use crate::catalog::{CatalogStep, CATALOG};
use crate::model::{Env, Flow, Kind, Step};
use std::collections::BTreeMap;

fn receipt_hours(id: &str) -> &'static str {
    match id {
        "stage:baseline" | "stage:preflight-live" | "prod:baseline" | "prod:preflight-live" => "2",
        _ => "48",
    }
}

fn step_for(c: &CatalogStep) -> Step {
    let mut env = BTreeMap::new();
    env.insert("MELT_STEP_KIND".to_string(), c.kind.name().to_string());
    if c.kind != Kind::Gate {
        // A placeholder that exits non-zero with a message. An unedited exemplar cannot pass by accident.
        env.insert(
            "MELT_CMD".to_string(),
            format!("melt runbook todo {}", c.id),
        );
    }
    if c.kind == Kind::Receipt {
        env.insert(
            "MELT_DEPENDS_ON".to_string(),
            "app:crates/** app:Cargo.lock".to_string(),
        );
        env.insert(
            "MELT_TTL_HOURS".to_string(),
            receipt_hours(c.id).to_string(),
        );
    }
    let mut needs: Vec<String> = c.after.iter().map(|s| s.to_string()).collect();
    if c.after.is_empty() {
        // The first step of an environment waits for the last step of the one before it.
        match c.env {
            Env::Ci => {}
            Env::Stage => needs.push("ci:rehearse".into()),
            Env::Prod => needs.push("stage:report".into()),
        }
    }
    let mut runs_on = vec![format!("env:{}", c.env.name())];
    if c.cutover {
        runs_on.push("role:cutover".into());
    }
    Step {
        id: c.id.to_string(),
        run: vec![if c.kind == Kind::Gate {
            format!("melt runbook gate {}", c.id)
        } else {
            format!("melt runbook step {}", c.id)
        }],
        needs,
        runs_on,
        env,
        timeout_minutes: matches!(
            c.id,
            "stage:rehearse-twin" | "stage:rehearse-rollback" | "ci:rehearse"
        )
        .then_some(45),
        capabilities: if c.cutover {
            vec!["cutover".into()]
        } else {
            vec![]
        },
        secrets: if c.cutover {
            vec!["cutover-token".into()]
        } else {
            vec![]
        },
        if_condition: c.on_failure.then(|| "failure()".to_string()),
    }
}

/// A complete, valid upgrade runbook named `name`.
pub fn exemplar(name: &str) -> Flow {
    Flow {
        name: name.to_string(),
        steps: CATALOG.iter().map(step_for).collect(),
    }
}

pub fn to_yaml(flow: &Flow) -> Result<String, String> {
    serde_saphyr::to_string(flow).map_err(|e| e.to_string())
}
