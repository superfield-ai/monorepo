//! `admit`: Compare a task's declared paths with in-flight footprints (§12).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Compare a task's declared paths with in-flight footprints (§12).";

pub fn command() -> Command {
    Command::new("admit")
        .about(ABOUT)
        .arg(Arg::new("task").required(true))
        .arg(
            Arg::new("paths")
                .long("paths")
                .num_args(1..)
                .value_name("PATH"),
        )
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("admit".into()))
}
