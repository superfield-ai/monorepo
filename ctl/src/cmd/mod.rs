//! Command-domain dispatch for the `forgectl` CLI.
//!
//! `Commands` remains at the crate root because it is part of the public Clap
//! surface. Each domain owns the behavior of its variants, while this module
//! keeps the exhaustive hand-off in one small place.

use crate::{CommandOutcome, Commands, Database};

mod barrier;
pub(crate) mod batch;
pub(crate) mod build_output;
mod completion;
pub use dashboard_view::DashboardView;
mod dashboard_view;
mod feature;
pub(crate) mod flake_audit;
mod migrate;
mod plan;
mod pr;
pub(crate) mod recorder;
mod system;
mod workflow;

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    if let Commands::BuildOutput { command } = command {
        return build_output::execute(db, command, now);
    }
    if let Commands::Batch(command) = command {
        return batch::execute(db, command, now);
    }
    if let Commands::FlakeAudit { command } = command {
        return flake_audit::execute(db, command, now);
    }
    if feature::supports(&command) {
        return feature::execute(db, command, agent, now);
    }
    if barrier::supports(&command) {
        return barrier::execute(db, command, agent, now);
    }
    if migrate::supports(&command) {
        return migrate::execute(db, command, agent, now);
    }
    if plan::supports(&command) {
        return plan::execute(db, command, agent, now);
    }
    if pr::supports(&command) {
        return pr::execute(db, command, agent, now);
    }
    if system::supports(&command) {
        return system::execute(db, command, agent, now);
    }
    if workflow::supports(&command) {
        return workflow::execute(db, command, agent, now);
    }
    completion::execute(db, command, agent, now)
}
