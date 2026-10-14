//! `diff`: Tree diff between two revisions as JSON (§3).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Tree diff between two revisions as JSON (§3).";

pub fn command() -> Command {
    Command::new("diff")
        .about(ABOUT)
        .arg(Arg::new("a").required(true))
        .arg(Arg::new("b").required(true))
        .arg(Arg::new("path").last(true).num_args(0..))
        .arg(
            Arg::new("patch")
                .long("patch")
                .action(ArgAction::SetTrue)
                .help("Include per-file patches"),
        )
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("diff".into()))
}
