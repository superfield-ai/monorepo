//! Disposable synthesis connection of the forge scaffold, compiled and never run by the Hero Pass
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! It walks the one flow of `docs/prototypes/forge-prototype-plan.md` section 4.9 over the only seam
//! implementations that exist: every seam unbuilt, and the Sharp-backed merge engine, which refuses. It opens
//! no socket, repository or database, and it cannot push, merge, bill or land. It prints each refusal with
//! the component that owes the missing piece, and always exits 2.
use std::path::PathBuf;

use superfield_platform::forge::api::{self, Effect, Standing};
use superfield_platform::forge::build_cache;
use superfield_platform::forge::ci_memory::{Check, CheckKind};
use superfield_platform::forge::flow::{walk, Assumptions, FlowInput, Outcome, Seams};
use superfield_platform::forge::members::Member;
use superfield_platform::forge::pages;
use superfield_platform::forge::queue::SharpEngine;
use superfield_platform::forge::workflows::WorkflowDigest;
use superfield_platform::forge::{ProjectRef, RepoRef};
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
        seam: "forge_core::hosted_plan, forge_flowd_protocol::forge_host, forge_rustc_cache::live_refs",
        reason: "Platform links no ctl crate, so these are reached by wire contract only and the walk names them in its refusals",
    },
    Disconnected {
        owner: "melt",
        seam: "melt_flow::run_port",
        reason: "Platform does not link melt-flow, and the owner has not named melt-flow's consumer",
    },
];

fn main() {
    let tenant = Uuid::nil();
    let engine = SharpEngine {
        repos_root: PathBuf::from("data/repos"),
    };
    let seams = Seams::unbuilt(&engine);
    let Some(workflow) = WorkflowDigest::parse(&format!("sha256:{}", "0".repeat(64))) else {
        eprintln!("the placeholder workflow digest does not parse");
        std::process::exit(2);
    };
    let input = FlowInput {
        member: Member::Agent {
            agent_id: Uuid::nil(),
            tenant,
        },
        project: ProjectRef {
            tenant,
            project: Uuid::nil(),
        },
        repo: RepoRef {
            tenant,
            name: "example".to_string(),
        },
        branch: "feature".to_string(),
        title: "an example ticket".to_string(),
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
        assumptions: Assumptions {
            head_oid: "assumed-head".to_string(),
            trunk_oid: "assumed-trunk".to_string(),
            ticket_id: "assumed-ticket".to_string(),
            candidate_oid: "assumed-candidate".to_string(),
        },
    };

    let trace = walk(&seams, &input);
    for step in &trace.steps {
        let mark = if step.on_assumption { " (on an assumption)" } else { "" };
        match &step.outcome {
            Outcome::Answered(what) => println!("{:?} {}{mark}: {what}", step.step, step.seam),
            Outcome::Refused(refusal) => println!("{:?} {}{mark}: REFUSED {refusal}", step.step, step.seam),
            Outcome::NotReached(why) => println!("{:?} {}: NOT REACHED {why}", step.step, step.seam),
        }
    }

    let proposed = api::OPERATIONS
        .iter()
        .filter(|op| op.standing == Standing::Proposed)
        .count();
    let browser_commands = api::OPERATIONS
        .iter()
        .filter(|op| op.effect == Effect::Command && api::offered_to_browser(op))
        .count();
    println!(
        "{} operations, {proposed} proposed, {browser_commands} commands offered to a browser",
        api::OPERATIONS.len()
    );
    for error in pages::model_errors() {
        println!("page model: {error}");
    }
    if let Err(refusal) = build_cache::require_storage_price() {
        println!("billing: REFUSED {refusal}");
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
