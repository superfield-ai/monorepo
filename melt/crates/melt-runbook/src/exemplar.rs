//! The exemplar runbooks: every catalog step of a kind, wired in order, with placeholder commands that fail until an
//! author replaces them. `melt new`, `melt new-upgrade`, and `melt runbook emit` start from these.

use crate::catalog::{required_steps, RequiredStep, RunbookKind, OPERATION_CHECK, OPERATION_GATE};
use crate::model::{Env, Flow, Kind, Step};
use std::collections::BTreeMap;

fn step_for(kind: RunbookKind, c: &RequiredStep) -> Step {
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
            // The design's lifetime for this step. Steps it leaves open get 48 hours.
            c.max_receipt_hours.unwrap_or(48).to_string(),
        );
    }
    let mut needs = c.after.clone();
    if c.after.is_empty() && kind == RunbookKind::Upgrade {
        // The first step of an upgrade environment waits for the last step of the one before it.
        match c.env {
            Env::Stage => needs.push("ci:rehearse".into()),
            Env::Prod => needs.push("stage:report".into()),
            Env::Dev | Env::Ci => {}
        }
    }
    let mut runs_on = vec![format!("env:{}", c.env.name())];
    if c.cutover {
        runs_on.push("role:cutover".into());
    }
    Step {
        id: c.id.clone(),
        run: vec![if c.kind == Kind::Gate {
            format!("melt runbook gate {}", c.id)
        } else {
            format!("melt runbook step {}", c.id)
        }],
        needs,
        runs_on,
        env,
        timeout_minutes: matches!(
            c.id.as_str(),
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

/// A complete, valid runbook of `kind` named `name`. A single-environment kind runs in `env`. An upgrade ignores
/// `env`. The name must declare the kind (`catalog::RunbookKind::of_runbook`), or the result does not validate.
pub fn exemplar_of(kind: RunbookKind, env: Env, name: &str) -> Flow {
    let mut steps: Vec<Step> = required_steps(kind, env)
        .iter()
        .map(|c| step_for(kind, c))
        .collect();
    if kind == RunbookKind::Operation {
        add_operation_run_step(&mut steps, env);
    }
    Flow {
        name: name.to_string(),
        steps,
    }
}

/// An operation's catalog is a gate and a check. The exemplar puts one app-defined run step between them, run on the
/// target host over ssh, with a placeholder command the author replaces.
fn add_operation_run_step(steps: &mut Vec<Step>, env: Env) {
    let gate = format!("{}:{}", env.name(), OPERATION_GATE);
    let check = format!("{}:{}", env.name(), OPERATION_CHECK);
    let id = format!("{}:operate", env.name());
    let cutover = env == Env::Prod;
    let mut runs_on = vec![format!("env:{}", env.name())];
    if cutover {
        runs_on.push("role:cutover".into());
    }
    let run = Step {
        id: id.clone(),
        run: vec![format!("melt runbook step {id}")],
        needs: vec![gate],
        runs_on,
        env: BTreeMap::from([
            ("MELT_STEP_KIND".to_string(), Kind::Run.name().to_string()),
            ("MELT_CMD".to_string(), format!("melt runbook todo {id}")),
            ("MELT_TARGET".to_string(), "host".to_string()),
        ]),
        capabilities: if cutover {
            vec!["cutover".into()]
        } else {
            vec![]
        },
        secrets: if cutover {
            vec!["cutover-token".into()]
        } else {
            vec![]
        },
        ..Step::default()
    };
    let at = steps
        .iter()
        .position(|s| s.id == check)
        .unwrap_or(steps.len());
    if let Some(c) = steps.iter_mut().find(|s| s.id == check) {
        c.needs = vec![id];
    }
    steps.insert(at, run);
}

/// A complete, valid runbook named `name`, of the kind its name declares. A kind other than an upgrade runs on a
/// dev host, the environment those runbooks were first written for.
pub fn exemplar(name: &str) -> Flow {
    exemplar_of(RunbookKind::of_runbook(name), Env::Dev, name)
}

pub fn to_yaml(flow: &Flow) -> Result<String, String> {
    serde_saphyr::to_string(flow).map_err(|e| e.to_string())
}
