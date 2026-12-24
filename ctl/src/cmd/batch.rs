//! `batch-compose`, `show-batch`, `batch-record`, and the `--batch` forms of
//! `merge-feature` and `check-merge-ready` (`forgectl-merge-feature-lands-batch-local`).
//! The rules are `forge_workflow::batch`; this is the command surface and the
//! per-member cleanup the single landing shares.

use crate::{send_gate, CommandOutcome, Database};
use clap::Subcommand;
use forge_workflow::batch::{self as rules, LandError};
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum BatchCommands {
    /// Compose a batch: merge each feature onto trunk in the order given and
    /// point `integration/<NAME>` at the tip. Run again to recompose.
    BatchCompose {
        name: String,
        /// A member feature. Repeat it; members merge in this order.
        #[arg(long = "feature", value_name = "ID", required = true)]
        members: Vec<String>,
    },
    /// Print a batch: members, shas, tip, tree, expected trunk, evidence, state.
    ShowBatch {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Record a hand-run `gate-packages` or `gate-lane` line for the batch tip.
    BatchRecord {
        name: String,
        /// The evidence file the gate wrote; its last `gate-packages` or `gate-lane` line counts.
        #[arg(long)]
        evidence: PathBuf,
    },
    /// Split the failed candidate of a queued ticket on a plan with shared
    /// records: run smaller candidates through flowd until the ticket at
    /// fault is known. That ticket leaves the queue. Nothing lands.
    QueueSplit {
        ticket: String,
        /// The most flowd runs to spend. Without it, the project's split budget
        /// applies. A project that has none needs this flag.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        budget: Option<u32>,
        /// Let each run go on after its first failure.
        #[arg(long)]
        no_fail_fast: bool,
        /// The `sharp` program that merges the tickets. Needed for a candidate
        /// Sharp composed, and refused for one plain git composed.
        #[arg(long, value_name = "PROGRAM")]
        sharp: Option<PathBuf>,
    },
}

pub(crate) fn execute(db: &mut Database, command: BatchCommands, now: u64) -> CommandOutcome {
    match command {
        BatchCommands::BatchCompose { name, members } => {
            let dir = rules::repo_dir(db);
            match rules::compose_batch(db, &name, &members, now, dir.as_deref()) {
                Ok(record) => {
                    println!(
                        "Composed batch {} ({}): {} member(s), tip {}",
                        record.name,
                        record.branch(),
                        record.members.len(),
                        record.tip_commit
                    );
                    db.put_batch(record);
                    CommandOutcome::changed()
                }
                Err(why) => {
                    eprintln!("batch-compose: {why}");
                    CommandOutcome::refused()
                }
            }
        }
        BatchCommands::ShowBatch { name, json } => {
            let Some(record) = db.batch(&name) else {
                eprintln!("{name}: no batch of that name");
                return CommandOutcome::refused();
            };
            if json {
                let mut value = serde_json::to_value(record).unwrap_or_default();
                value["verdict"] = record.verdict_label().into();
                value["branch"] = record.branch().into();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                );
                return CommandOutcome::ok();
            }
            println!("Batch: {} ({})", record.name, record.branch());
            println!("  State: {}", record.state.as_str());
            println!("  Expected trunk: {}", record.expected_trunk);
            println!("  Tip: {} tree {}", record.tip_commit, record.tip_tree);
            match &record.evidence {
                Some(e) => println!(
                    "  Evidence: {} ({}) {} sha={} {}",
                    record.verdict_label(),
                    e.source,
                    e.verdict,
                    e.sha,
                    match &e.lane {
                        Some(lane) => format!("lane={lane}"),
                        None => format!("packages={}", e.packages.join(",")),
                    }
                ),
                None => println!("  Evidence: untested"),
            }
            for m in &record.members {
                println!(
                    "  {}. {} {} at {} (merge {})",
                    m.position, m.id, m.branch, m.branch_sha, m.merge_commit
                );
            }
            if let Some(admission) = &record.landed {
                println!(
                    "  Landed: {} -> {} ({})",
                    admission.expected_trunk,
                    admission.new_trunk,
                    admission.order.join(", ")
                );
            }
            CommandOutcome::ok()
        }
        BatchCommands::QueueSplit {
            ticket,
            budget,
            no_fail_fast,
            sharp,
        } => {
            use forge_workflow::hosted_queue::{
                split_failed, CandidateComposer, PlainGit, SharpProgram,
            };
            let composer: Box<dyn CandidateComposer> = match sharp {
                None => Box::new(PlainGit),
                Some(path) => match std::fs::canonicalize(&path) {
                    // The split composes with Sharp's own gate. `gate_by_caller` is the hosted queue's alone.
                    Ok(program) => Box::new(SharpProgram {
                        program,
                        gate_by_caller: false,
                    }),
                    Err(e) => {
                        eprintln!("queue-split: no_sharp_program: {}: {e}", path.display());
                        return CommandOutcome::refused();
                    }
                },
            };
            let Some(budget) = budget.or(db.queue_split_budget) else {
                eprintln!(
                    "queue-split: no_split_budget: this project sets no split budget. Pass --budget <N>."
                );
                return CommandOutcome::refused();
            };
            let options = forge_workflow::CiOptions { no_fail_fast };
            let dir = rules::repo_dir(db).map_or_else(|| PathBuf::from("."), PathBuf::from);
            match split_failed(db, composer.as_ref(), &ticket, budget, options, &dir, now) {
                Ok(split) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&split).unwrap_or_default()
                    );
                    CommandOutcome::changed()
                }
                Err(why) => {
                    eprintln!("queue-split: {}: {why}", why.code());
                    CommandOutcome::refused()
                }
            }
        }
        BatchCommands::BatchRecord { name, evidence } => {
            let text = match std::fs::read_to_string(&evidence) {
                Ok(text) => text,
                Err(e) => {
                    eprintln!("batch-record: cannot read {}: {e}", evidence.display());
                    return CommandOutcome::refused();
                }
            };
            let outcome = rules::record_batch_evidence(db, &name, &text, now);
            match outcome.result {
                Ok(line) => {
                    println!("{line}");
                    CommandOutcome::changed()
                }
                Err(why) => {
                    eprintln!("batch-record: {why}");
                    if outcome.stored {
                        CommandOutcome::refused().and_changed()
                    } else {
                        CommandOutcome::refused()
                    }
                }
            }
        }
    }
}

/// `check-merge-ready --batch <NAME>`: the reasons `merge-feature --batch`
/// would refuse with, in the same words. Exit 0 either way, like the single form.
pub(super) fn check_batch(db: &Database, name: &str) -> CommandOutcome {
    if db.batch(name).is_none() {
        println!("{name}: no batch of that name");
        return CommandOutcome::refused();
    }
    let lines = rules::batch_refusals(db, name);
    if lines.is_empty() {
        println!("{name}: READY to merge");
    }
    for line in lines {
        println!("{line}");
    }
    if let Some(e) = db.batch(name).and_then(|b| b.evidence.as_ref()) {
        if let Some(lane) = &e.lane {
            println!("{name}: evidence: {} lane={lane}", e.verdict);
        }
    }
    CommandOutcome::ok()
}

/// The words flowd's refusal starts with when its ledger has no passing run
/// for the sha it was sent (`forge_flowd::gate::workflow_mismatch_reason`).
const NO_PASSING_RUN: &str = "passing run for";

/// `merge-feature --batch <NAME> [--no-push]`: land the batch whole. With a
/// push, flowd checks its ledger for the tip sha and moves the remote trunk
/// from the expected trunk to the tip commit first
/// (`forgectl-batch-ci-through-flowd`); then the local trunk follows.
pub(super) fn merge_batch(
    db: &mut Database,
    name: &str,
    no_push: bool,
    now: u64,
) -> CommandOutcome {
    let refusals = rules::batch_refusals(db, name);
    if !refusals.is_empty() {
        for line in refusals {
            eprintln!("{line}");
        }
        return CommandOutcome::refused();
    }
    let record = db.batch(name).cloned().expect("batch_refusals found it");
    let members = record.member_ids();
    let trunk = db.effective_default_branch().to_string();
    let args = if no_push {
        serde_json::json!({"no_push": true, "batch": name, "members": members})
    } else {
        let mut args = super::completion::merge_push_args(
            db,
            Some(&record.tip_commit),
            &record.branch(),
            &record.expected_trunk,
            &trunk,
        );
        args["batch"] = name.into();
        args["members"] = members.clone().into();
        args["land_commit"] = true.into();
        args
    };
    let pushed = match send_gate(db.config(), "merge-feature", name, args) {
        Ok(output) => (!no_push).then_some(output),
        Err(failure) => {
            eprintln!("{}", failure.message());
            // flowd holds no passing run for the tip: the batch is not ready,
            // which is exit 6 like every other `NOT ready`, not a permission
            // refusal.
            if !no_push && failure.message().contains(NO_PASSING_RUN) {
                eprintln!(
                    "{name}: NOT ready — no passing flowd run for the tip; run `forgectl run-ci {name} --batch`"
                );
                return CommandOutcome::refused();
            }
            return CommandOutcome::with_code(failure.exit_code());
        }
    };
    let admissions: Vec<_> = members
        .iter()
        .map(|id| (id.clone(), super::flake_audit::Admission::of(db, id)))
        .collect();
    let new_trunk = match rules::promote_batch(db, name) {
        Ok(tip) => tip,
        Err(LandError::Refused(why)) => {
            eprintln!("{why}");
            if let Some(output) = &pushed {
                eprintln!(
                    "{name}: flowd already answered: {output}. The local trunk did not follow; run `git fetch` and fast-forward {trunk} by hand."
                );
            }
            return CommandOutcome::refused();
        }
    };
    let landed = rules::complete_batch(db, name, &new_trunk);
    for (member, (id, branch)) in record.members.iter().zip(&landed) {
        super::completion::finish_landing(db, id, branch, Some(&member.branch_sha), &trunk);
    }
    let _ = forge_git::run("git", &["branch", "-D", &record.branch()]);
    for (id, admission) in &admissions {
        super::completion::flake_audits_after_merge(db, id, admission, now);
    }
    let named = members.iter().chain(std::iter::once(&record.name));
    super::build_output::release_landed(db, named, now);
    db.save_features_with_flake_audits(&members);
    println!(
        "Landed batch {name} on {trunk}: {} ({} member(s)), trunk now {new_trunk}",
        members.join(", "),
        members.len()
    );
    if let Some(output) = pushed {
        // flowd did not push: the landing stands on the local trunk, and
        // `forgectl backup` retries the push (`merge-lands-without-push-credential`).
        if output.starts_with(forge_core::bound::wire::PUSH_PENDING_MARKER) {
            if let Err(e) = forge_git::record_pending_push(&trunk, &new_trunk, &output) {
                eprintln!("could not record the pending push: {e}");
            }
        }
        println!("{output}");
    }
    CommandOutcome::changed()
}
