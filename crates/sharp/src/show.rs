//! `show`: Commit metadata, trailers, changed paths and footprint note (§5).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Commit metadata, trailers, changed paths and footprint note (§5).";

pub fn command() -> Command {
    Command::new("show").about(ABOUT).arg(
        Arg::new("commit")
            .required(true)
            .help("A commit id or revision"),
    )
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("show".into()))
}
