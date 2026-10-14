//! `task start | touch | finish | drift | redact` and the open-task file
//! (`docs/git-backed-design.md` §9).
//!
//! The verb is not built yet and exits 64. The helpers for the open task file
//! `<git-dir>/sharp/task/current.json` are built here because `read`, `tree`
//! and `write-changeset` already consume it: `read` and `tree` append to its
//! read set, `write-changeset` takes the read set and provenance from it.

use std::path::PathBuf;

use clap::{Arg, ArgMatches, Command};

use crate::error::SharpError;
use crate::gitlib::Repo;

/// The open task, as stored in `<git-dir>/sharp/task/current.json`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CurrentTask {
    pub episode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Declared paths (§12).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Paths read so far through `sharp read`, `sharp tree` and `task touch`.
    #[serde(default)]
    pub reads: Vec<String>,
    /// Anything else a harness stores, preserved on rewrite.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Where the open task file lives.
pub fn current_path(repo: &Repo) -> PathBuf {
    repo.sharp_dir().join("task").join("current.json")
}

/// The open task, if there is one.
pub fn load_current(repo: &Repo) -> Result<Option<CurrentTask>, SharpError> {
    let path = current_path(repo);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Rewrite the open task file atomically.
pub fn save_current(repo: &Repo, task: &CurrentTask) -> Result<(), SharpError> {
    let path = current_path(repo);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(task)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Append `path` to the open task's read set. Returns `true` when a task was
/// open and the path was recorded (duplicates are not re-added).
pub fn record_read(repo: &Repo, path: &str) -> Result<bool, SharpError> {
    let Some(mut task) = load_current(repo)? else {
        return Ok(false);
    };
    if !task.reads.iter().any(|p| p == path) {
        task.reads.push(path.to_string());
        save_current(repo, &task)?;
    }
    Ok(true)
}

pub fn command() -> Command {
    Command::new("task")
        .about("Open, annotate and close a task; report drift; redact an event (§9)")
        .subcommand_required(true)
        .subcommand(
            Command::new("start")
                .about("Open a task and write the episode's first commit")
                .arg(Arg::new("change").long("change").value_name("ID"))
                .arg(Arg::new("agent").long("agent"))
                .arg(Arg::new("model").long("model"))
                .arg(Arg::new("harness").long("harness"))
                .arg(
                    Arg::new("paths")
                        .long("paths")
                        .num_args(1..)
                        .value_name("PATH"),
                ),
        )
        .subcommand(
            Command::new("touch")
                .about("Add paths to the open task's read set")
                .arg(Arg::new("paths").num_args(1..).required(true)),
        )
        .subcommand(
            Command::new("finish")
                .about("Close the open task")
                .arg(Arg::new("status").long("status").value_parser([
                    "completed",
                    "failed",
                    "abandoned",
                ]))
                .arg(Arg::new("promoted").long("promoted").value_name("COMMIT")),
        )
        .subcommand(
            Command::new("drift")
                .about("Compare declared paths with actual writes (§12)")
                .arg(Arg::new("id").required(true)),
        )
        .subcommand(
            Command::new("redact")
                .about("Replace one episode event with a redaction record")
                .arg(Arg::new("id").required(true))
                .arg(Arg::new("event").required(true)),
        )
}

pub fn run(matches: &ArgMatches, _repo: &Repo) -> Result<serde_json::Value, SharpError> {
    let sub = matches.subcommand_name().unwrap_or("task");
    Err(SharpError::NotImplemented(format!("task {sub}")))
}
