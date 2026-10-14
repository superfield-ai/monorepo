//! `projection`: Speculative merge of a branch over a target: clean, dilemma or stale (§6).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Speculative merge of a branch over a target: clean, dilemma or stale (§6).";

pub fn command() -> Command {
    Command::new("projection")
        .about(ABOUT)
        .arg(Arg::new("branch").required(true))
        .arg(Arg::new("target").long("target").value_name("REF"))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("projection".into()))
}
