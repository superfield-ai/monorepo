//! `blame`: Line attribution of a path at a revision (§3).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Line attribution of a path at a revision (§3).";

pub fn command() -> Command {
    Command::new("blame")
        .about(ABOUT)
        .arg(Arg::new("ref").required(true))
        .arg(Arg::new("path").required(true))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("blame".into()))
}
