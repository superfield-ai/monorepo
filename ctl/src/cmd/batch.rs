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
    /// Record a hand-run `gate-packages` line for the batch tip.
    BatchRecord {
        name: String,
        /// The evidence file `scripts/gate-packages.sh --evidence` wrote; its last line counts.
        #[arg(long)]
        evidence: PathBuf,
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
                    "  Evidence: {} ({}) {} sha={} packages={}",
                    record.verdict_label(),
                    e.source,
                    e.verdict,
                    e.sha,
                    e.packages.join(",")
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
    CommandOutcome::ok()
}

/// `merge-feature --batch <NAME> --no-push`: land the batch whole.
pub(super) fn merge_batch(
    db: &mut Database,
    name: &str,
    no_push: bool,
    now: u64,
) -> CommandOutcome {
    if !no_push {
        eprintln!(
            "{name}: NOT ready — batch-push-not-built: a batch lands on the local trunk only; pass --no-push"
        );
        return CommandOutcome::refused();
    }
    let refusals = rules::batch_refusals(db, name);
    if !refusals.is_empty() {
        for line in refusals {
            eprintln!("{line}");
        }
        return CommandOutcome::refused();
    }
    let record = db.batch(name).cloned().expect("batch_refusals found it");
    let members = record.member_ids();
    if let Err(failure) = send_gate(
        db.config(),
        "merge-feature",
        name,
        serde_json::json!({"no_push": true, "batch": name, "members": members}),
    ) {
        eprintln!("{}", failure.message());
        return CommandOutcome::with_code(failure.exit_code());
    }
    let admissions: Vec<_> = members
        .iter()
        .map(|id| (id.clone(), super::flake_audit::Admission::of(db, id)))
        .collect();
    let new_trunk = match rules::promote_batch(db, name) {
        Ok(tip) => tip,
        Err(LandError::Refused(why)) => {
            eprintln!("{why}");
            return CommandOutcome::refused();
        }
    };
    let trunk = db.effective_default_branch().to_string();
    let landed = rules::complete_batch(db, name, &new_trunk);
    for (member, (id, branch)) in record.members.iter().zip(&landed) {
        super::completion::finish_landing(db, id, branch, Some(&member.branch_sha), &trunk);
    }
    let _ = forge_git::run("git", &["branch", "-D", &record.branch()]);
    for (id, admission) in &admissions {
        super::completion::flake_audits_after_merge(db, id, admission, now);
    }
    for id in members.iter().chain(std::iter::once(&record.name)) {
        super::build_output::release_feature(db, id, now);
    }
    db.save_features_with_flake_audits(&members);
    println!(
        "Landed batch {name} on {trunk}: {} ({} member(s)), trunk now {new_trunk}",
        members.join(", "),
        members.len()
    );
    CommandOutcome::changed()
}
