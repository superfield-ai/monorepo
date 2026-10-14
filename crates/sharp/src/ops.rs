//! The operation log and `undo` (`docs/git-backed-design.md` §8.1).
//!
//! Every verb that moves a ref calls [`record`]. The log lives at
//! `refs/sharp/ops`: a linear chain of commits whose tree holds one file naming
//! the refs moved, each with its id before and after, the verb and the episode.
//!
//! `record` is a stub today: it validates its input and returns. The `undo`
//! verb exits 64. Another agent fills both in.

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::{ObjectId, Repo};

/// The ref that holds the operation log.
pub const OPS_REF: &str = "refs/sharp/ops";

/// One ref move inside an operation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RefMove {
    pub name: String,
    pub before: Option<ObjectId>,
    pub after: Option<ObjectId>,
}

/// Append one operation to the log (§8.1). Called after the ref moves have
/// been applied by compare-and-swap.
///
/// Stub: does not write yet. The contract is fixed so callers compile.
pub fn record(
    repo: &Repo,
    verb: &str,
    moves: &[RefMove],
    episode: Option<&str>,
) -> Result<(), SharpError> {
    // TODO(ops): build a tree with one JSON file describing `moves`, `verb`
    // and `episode`; write a commit with the current OPS_REF tip as parent;
    // move OPS_REF by compare-and-swap through gitlib::update_ref_cas, retrying
    // on RefCasFailed.
    let _ = (repo, verb, moves, episode);
    Ok(())
}

pub fn command() -> Command {
    Command::new("undo")
        .about("Reverse the last operation, or every operation of an episode (§8.1)")
        .arg(Arg::new("episode").long("episode").value_name("ID"))
}

pub fn run(_matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    Err(SharpError::NotImplemented("undo".into()))
}
