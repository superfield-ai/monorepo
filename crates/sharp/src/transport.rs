//! `clone <url> [<dir>]`, `fetch [<remote>]`, `push [<remote>] [<ref>]`:
//! transport through the library and Sharp's send-pack
//! (`docs/git-backed-design.md` §3, §16).
//!
//! Not built yet. All three verbs exit 64. `push` must only ever fast-forward
//! the remote ref (§2.4): there is no force push and none may be added.

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

pub fn command() -> Command {
    Command::new("clone")
        .about("Clone a remote repository (§3)")
        .arg(Arg::new("url").required(true))
        .arg(Arg::new("dir"))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("clone".into()))
}

pub fn fetch_command() -> Command {
    Command::new("fetch")
        .about("Fetch from a remote (§3)")
        .arg(Arg::new("remote"))
}

pub fn fetch_run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("fetch".into()))
}

pub fn push_command() -> Command {
    Command::new("push")
        .about("Fast-forward a remote ref through Sharp's send-pack (§3, §16)")
        .arg(Arg::new("remote"))
        .arg(Arg::new("ref"))
}

pub fn push_run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("push".into()))
}
