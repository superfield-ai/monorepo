use crate::*;
use forge_core::GateVerdict;

pub(super) fn supports(command: &Commands) -> bool {
    matches!(command, Commands::Pr { .. })
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    let Commands::Pr { command: pr_cmd } = command else {
        return CommandOutcome::failed();
    };

    match pr_cmd {
        PrCommands::List => {
            println!("Showing {} open features in the plan", db.features.len());
            println!();

            for (id, feature) in &db.features {
                let problem_first_line = feature.problem.lines().next().unwrap_or("").trim();
                let truncated = if problem_first_line.len() > 60 {
                    format!("{}...", &problem_first_line[..57])
                } else {
                    problem_first_line.to_string()
                };
                println!(
                    "{}\t{}\t[{}]\t{}",
                    id, truncated, feature.branch_name, feature.status
                );
            }
            CommandOutcome::ok()
        }
        PrCommands::Checks { id } => {
            if let Some(feature) = db.features.get(&id) {
                let ci_status = if feature.ci_tests_executed == 0 && feature.ci_tests_collected == 0
                {
                    "unavailable"
                } else if feature.ci_checks_green {
                    "green"
                } else {
                    "failing"
                };

                let review_status = match feature.review_verdict {
                    GateVerdict::Pass | GateVerdict::Advisory => "green",
                    GateVerdict::Fail | GateVerdict::Blocker => "failing",
                    GateVerdict::None => "unavailable",
                };

                println!("CI: {}", ci_status);
                println!("Review: {}", review_status);
                CommandOutcome::ok()
            } else {
                println!("Feature not found");
                CommandOutcome::failed()
            }
        }
        PrCommands::Merge { id, no_push } => {
            super::execute(db, Commands::MergeFeature { id, no_push }, agent, now)
        }
    }
}
