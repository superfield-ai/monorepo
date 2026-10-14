//! `dilemma <branch>` and `resolve <term> <file>`: materialise conflict terms
//! and record a memoized resolution (`docs/git-backed-design.md` §6.1).
//!
//! Not built yet. Both verbs exit 64.

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

pub fn command() -> Command {
    Command::new("dilemma")
        .about("Print the conflict terms of a branch's projection with all three sides (§6.1)")
        .arg(Arg::new("branch").required(true))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("dilemma".into()))
}

pub fn resolve_command() -> Command {
    Command::new("resolve")
        .about("Record a resolved file for a term id and recompute the projection (§6.1)")
        .arg(Arg::new("term").required(true))
        .arg(Arg::new("file").required(true))
}

pub fn resolve_run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("resolve".into()))
}
