//! `watch`: Optional: recompute projections on every ref move (§6).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Optional: recompute projections on every ref move (§6).";

pub fn command() -> Command {
    Command::new("watch").about(ABOUT)
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("watch".into()))
}
