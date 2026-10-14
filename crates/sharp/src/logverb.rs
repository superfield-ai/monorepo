//! `log`: Revision walk with trailers and changed paths (§3).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Revision walk with trailers and changed paths (§3).";

pub fn command() -> Command {
    Command::new("log")
        .about(ABOUT)
        .arg(Arg::new("ref").help("Tip to walk from, default HEAD"))
        .arg(
            Arg::new("path")
                .last(true)
                .num_args(0..)
                .help("Limit to commits touching these paths"),
        )
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("log".into()))
}
