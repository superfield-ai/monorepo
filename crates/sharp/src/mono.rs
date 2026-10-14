//! `mono`: Maintain the monorepo projection: members, ref, build (§11).
//!
//! Not built yet. Running it exits 64 (`docs/git-backed-design.md` §10).

use clap::{ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

const ABOUT: &str = "Maintain the monorepo projection: members, ref, build (§11).";

pub fn command() -> Command {
    Command::new("mono")
        .about(ABOUT)
        .subcommand_required(true)
        .subcommand(Command::new("members").about("List members from .sharp/mono.toml"))
        .subcommand(Command::new("ref").about("Print refs/sharp/mono/main"))
        .subcommand(Command::new("build").about("Rebuild the view commit"))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("mono".into()))
}
