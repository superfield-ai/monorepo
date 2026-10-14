//! `land`: Gate, compare-and-swap and push a clean projection, or land the landable prefix (§7, §8).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str =
    "Gate, compare-and-swap and push a clean projection, or land the landable prefix (§7, §8).";

pub fn command() -> Command {
    Command::new("land")
        .about(ABOUT)
        .arg(Arg::new("branch").required(true))
        .arg(Arg::new("target").long("target").value_name("REF"))
        .arg(
            Arg::new("no-push")
                .long("no-push")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("fission")
                .long("fission")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue),
        )
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("land".into()))
}
