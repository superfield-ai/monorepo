//! Disposable synthesis connection of the forge candidate, compiled and never run by the Hero Pass
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! It walks the one flow of `docs/prototypes/forge-prototype-plan.md` section 4.9. Two seams are real readers of a
//! bare repository under `data/repos`: the branch and commit reader, and the Sharp-backed engine. Every other seam
//! is unbuilt and refuses. It opens no socket and no database. It writes no object and moves no ref. It cannot
//! push, merge, bill or land. It prints each record of the walk, then the pages, and always exits 2.
use std::collections::BTreeMap;
use std::path::PathBuf;

use superfield_platform::forge::api::{self, Effect, Standing};
use superfield_platform::forge::build_cache;
use superfield_platform::forge::ci_memory::{Check, CheckKind};
use superfield_platform::forge::code::{GitCodeReader, Trunk};
use superfield_platform::forge::flow::{walk, Assumptions, FlowInput, Outcome, Seams};
use superfield_platform::forge::members::Member;
use superfield_platform::forge::pages;
use superfield_platform::forge::queue::SharpEngine;
use superfield_platform::forge::workflows::RegisteredWorkflow;
use superfield_platform::forge::{ProjectRef, RepoRef, ReposRoot};
use uuid::Uuid;

/// Components the walk cannot reach from Platform, and why.
struct Disconnected {
    owner: &'static str,
    seam: &'static str,
    reason: &'static str,
}

const DISCONNECTED: &[Disconnected] = &[
    Disconnected {
        owner: "ctl",
        seam: "forge_core::hosted_plan, forge_ci::hosted_plan_adapter",
        reason: "Platform links no ctl crate. forge::plan_client speaks their HTTP contract, and this walk names no forgectl-hosted-plan program to answer it",
    },
    Disconnected {
        owner: "ctl",
        seam: "forge_flowd_protocol::forge_host, forge_rustc_cache::live_refs",
        reason: "Platform links no ctl crate, so the walk only names these features in its refusals",
    },
    Disconnected {
        owner: "melt",
        seam: "melt_flow::run_port",
        reason: "Platform does not link melt-flow, and the owner has not named melt-flow's consumer",
    },
];

fn main() {
    let tenant = Uuid::nil();
    let project = ProjectRef {
        tenant,
        project: Uuid::nil(),
    };
    let repos = ReposRoot(PathBuf::from("data/repos"));
    let reader = GitCodeReader {
        repos: repos.clone(),
    };
    let engine = SharpEngine { repos };
    let seams = Seams::readers_only(&reader, &engine);
    let flow_file = b"name: gate\nsteps:\n  - id: unit-tests\n    run: cargo test\n";
    let workflow = match RegisteredWorkflow::propose(project, "gate", "ci/gate.yaml", flow_file) {
        Ok(workflow) => workflow,
        Err(e) => {
            eprintln!("the example workflow is refused: {e}");
            std::process::exit(2);
        }
    };
    let input = FlowInput {
        member: Member::Agent {
            agent_id: Uuid::nil(),
            tenant,
        },
        key: "review".to_string(),
        project,
        repo: RepoRef {
            tenant,
            name: "example".to_string(),
        },
        branch: "feature".to_string(),
        ticket_id: "an-example-ticket".to_string(),
        fields: BTreeMap::from([("problem".to_string(), "an example ticket".to_string())]),
        workflow,
        checks: vec![
            Check {
                step_id: "unit-tests".to_string(),
                kind: CheckKind::RustTests,
                last_incarnation: None,
            },
            Check {
                step_id: "docs-guard".to_string(),
                kind: CheckKind::Command,
                last_incarnation: None,
            },
        ],
        // Placeholders that name no commit, so work done on them fails by name.
        assumptions: Assumptions {
            head_oid: "1".repeat(40),
            trunk: Trunk {
                ref_name: "refs/heads/main".to_string(),
                oid: "2".repeat(40),
            },
        },
    };

    let trace = walk(&seams, &input);
    for step in &trace.steps {
        let line = match &step.outcome {
            Outcome::Work {
                what,
                on_assumption: false,
            } => format!("WORK {what}"),
            Outcome::Work { what, .. } => format!("WORK ON AN ASSUMPTION {what}"),
            Outcome::Refused(e) => format!("REFUSED {e}"),
            Outcome::Assumed(what) => format!("ASSUMED {what}"),
            Outcome::NotReached(why) => format!("NOT REACHED {why}"),
        };
        println!("{:?} {}: {line}", step.step, step.seam);
    }
    for (id, text) in &trace.pages {
        println!("\n[{id}]\n{text}");
    }

    let refused = api::OPERATIONS
        .iter()
        .filter(|op| op.standing == Standing::Refused)
        .count();
    let browser_commands = api::OPERATIONS
        .iter()
        .filter(|op| op.effect == Effect::Command && api::offered_to_browser(op))
        .count();
    println!(
        "{} operations, {refused} refused, {browser_commands} commands offered to a browser",
        api::OPERATIONS.len()
    );
    for error in pages::model_errors() {
        println!("page model: {error}");
    }
    if let Err(e) = build_cache::require_storage_price(None) {
        println!("billing: REFUSED {e}");
    }
    for d in DISCONNECTED {
        println!("disconnected {} {}: {}", d.owner, d.seam, d.reason);
    }
    println!(
        "{} refusals; complete: {}. This is a compile-only proposal and proves nothing.",
        trace.refusals().len(),
        trace.complete()
    );
    std::process::exit(2);
}
