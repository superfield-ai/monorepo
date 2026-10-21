//! Agent CLI commands.
//!
//! Agent commands record the lifecycle of Sharp *episodes*, the history of one
//! agent task. An episode lives in a git repository under
//! `refs/sharp/episodes/<id>`, as an append-only tree of `meta.json`,
//! `events/NNNN.json` and `links.json` (`crates/sharp/docs/git-backed-design.md`
//! §9). The commands drive Sharp's `task` verb through the library, so they
//! need no database:
//!
//! - **`episode start`** — open a task and write the episode's first commit.
//! - **`episode touch <path>...`** — add paths to the open task's read set.
//! - **`episode finish`** — close the open task.
//! - **`episode drift <id>`** — compare declared paths with actual writes.
//! - **`episode list`** — list the repository's episodes.
//!
//! Every command takes `--repo <path>`. Without it the repository is
//! discovered from the current directory. Output is one JSON object on
//! stdout, the same object `sharp task` prints.
//!
//! # Architecture
//!
//! Episodes are the observability primitive for the self-improving loop
//! (PRD §5 "Deploying and learning"; architecture §2 Observability row).

use serde_json::{json, Value};
use sharp::gitlib::{self, Repo};
use sharp::task::EPISODES_PREFIX;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The `episode` subcommands, in the order the usage text lists them.
pub const EPISODE_VERBS: [&str; 5] = ["start", "touch", "finish", "drift", "list"];

/// Errors from agent commands.
#[derive(Debug, Error)]
pub enum AgentError {
    /// A Sharp error (no repository, no open task, ref conflict, etc.).
    #[error("sharp error: {0}")]
    Sharp(#[from] sharp::SharpError),

    /// Bad `episode` arguments.
    #[error("{0}")]
    Usage(String),
}

/// A parsed `episode` command: the repository, the verb, and the verb's
/// arguments as `sharp task <verb>` takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeCmd {
    /// `--repo <path>`; `None` discovers the repository from the current directory.
    pub repo: Option<PathBuf>,
    /// One of [`EPISODE_VERBS`].
    pub verb: String,
    /// The arguments after the verb.
    pub args: Vec<String>,
}

/// Parse the arguments after `episode`. Checks the verb's arguments against
/// Sharp's own `task` grammar, so a bad flag fails before anything runs.
pub fn parse_episode(args: &[String]) -> Result<EpisodeCmd, AgentError> {
    let mut repo = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--repo" {
            let p = it
                .next()
                .ok_or_else(|| AgentError::Usage("--repo requires a path".into()))?;
            repo = Some(PathBuf::from(p));
        } else {
            rest.push(a.clone());
        }
    }
    let Some((verb, args)) = rest.split_first() else {
        return Err(AgentError::Usage(format!(
            "episode wants a subcommand: {}",
            EPISODE_VERBS.join("|")
        )));
    };
    if !EPISODE_VERBS.contains(&verb.as_str()) {
        return Err(AgentError::Usage(format!(
            "unknown episode subcommand {verb:?}; expected {}",
            EPISODE_VERBS.join("|")
        )));
    }
    let cmd = EpisodeCmd {
        repo,
        verb: verb.clone(),
        args: args.to_vec(),
    };
    if cmd.verb == "list" {
        if !cmd.args.is_empty() {
            return Err(AgentError::Usage("episode list takes no arguments".into()));
        }
    } else {
        sharp::task::command()
            .try_get_matches_from(task_argv(&cmd))
            .map_err(|e| usage(&cmd, e))?;
    }
    Ok(cmd)
}

/// The verb's arguments as `sharp task`'s own command definition takes them.
fn task_argv(cmd: &EpisodeCmd) -> Vec<String> {
    ["task", cmd.verb.as_str()]
        .into_iter()
        .map(str::to_string)
        .chain(cmd.args.iter().cloned())
        .collect()
}

fn usage(cmd: &EpisodeCmd, e: impl std::fmt::Display) -> AgentError {
    AgentError::Usage(format!("episode {}: {}", cmd.verb, e.to_string().trim()))
}

fn open_repo(repo: Option<&Path>) -> Result<Repo, AgentError> {
    Ok(gitlib::open(repo)?)
}

/// Run a parsed `episode` command and return its JSON output.
pub fn episode_run(cmd: &EpisodeCmd) -> Result<Value, AgentError> {
    let repo = open_repo(cmd.repo.as_deref())?;
    if cmd.verb == "list" {
        return episode_list(&repo);
    }
    let matches = sharp::task::command()
        .try_get_matches_from(task_argv(cmd))
        .map_err(|e| usage(cmd, e))?;
    Ok(sharp::task::run(&matches, &repo)?)
}

/// Every episode in the repository, by id, with its tip commit and its
/// `meta.json`.
pub fn episode_list(repo: &Repo) -> Result<Value, AgentError> {
    let mut episodes = Vec::new();
    for (name, tip) in gitlib::list_refs(repo, EPISODES_PREFIX)? {
        let tree = gitlib::read_commit(repo, tip)?.tree;
        let meta = match gitlib::tree_lookup(repo, tree, "meta.json")? {
            Some(e) => {
                serde_json::from_slice(&gitlib::read_blob(repo, e.id)?).unwrap_or(Value::Null)
            }
            None => Value::Null,
        };
        episodes.push(json!({
            "episode": name.trim_start_matches(EPISODES_PREFIX),
            "ref": name,
            "commit": tip,
            "meta": meta,
        }));
    }
    Ok(json!({ "episodes": episodes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|&x| x.to_string()).collect()
    }

    fn run_in(repo: &Path, s: &[&str]) -> Result<Value, AgentError> {
        let mut a = args(&["--repo", repo.to_str().unwrap()]);
        a.extend(args(s));
        episode_run(&parse_episode(&a)?)
    }

    fn scratch_repo() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("tempdir");
        gitlib::init_bare(dir.path()).expect("init");
        dir
    }

    #[test]
    fn parse_takes_repo_anywhere_and_checks_the_task_grammar() {
        let cmd = parse_episode(&args(&["start", "--agent", "a", "--repo", "/r"])).unwrap();
        assert_eq!(cmd.repo.as_deref(), Some(Path::new("/r")));
        assert_eq!(cmd.verb, "start");
        assert_eq!(cmd.args, args(&["--agent", "a"]));
        assert_eq!(
            parse_episode(&args(&["list"])).unwrap().repo,
            None,
            "no --repo discovers from the current directory"
        );
    }

    #[test]
    fn parse_refuses_bad_episode_arguments() {
        for bad in [
            &[][..],
            &["open", "repo", "title"][..],
            &["finish", "--status", "done"][..],
            &["touch"][..],
            &["drift"][..],
            &["list", "extra"][..],
            &["start", "--repo"][..],
            &["start", "--bogus"][..],
        ] {
            match parse_episode(&args(bad)) {
                Err(AgentError::Usage(_)) => {}
                other => panic!("expected a usage error for {bad:?}, got {other:?}"),
            }
        }
    }

    /// start → touch → finish writes one episode ref with three events, and
    /// list and drift read it back.
    #[test]
    fn episode_lifecycle_writes_git_refs() {
        let dir = scratch_repo();
        let started = run_in(
            dir.path(),
            &["start", "--agent", "claude", "--paths", "src/lib.rs"],
        )
        .expect("start");
        let id = started["episode"].as_str().unwrap().to_string();
        assert_eq!(started["ref"], format!("{EPISODES_PREFIX}{id}"));
        assert_eq!(started["event"], "events/0001.json");

        let touched = run_in(dir.path(), &["touch", "README.md"]).expect("touch");
        assert_eq!(touched["episode"], id.as_str());
        assert_eq!(touched["reads"], json!(["README.md"]));

        let finished = run_in(dir.path(), &["finish", "--status", "failed"]).expect("finish");
        assert_eq!(finished["status"], "failed");
        assert_eq!(finished["event"], "events/0003.json");

        let list = run_in(dir.path(), &["list"]).expect("list");
        let episodes = list["episodes"].as_array().unwrap();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0]["episode"], id.as_str());
        assert_eq!(episodes[0]["commit"], finished["commit"]);
        assert_eq!(episodes[0]["meta"]["agent"], "claude");
        assert_eq!(episodes[0]["meta"]["declared_paths"], json!(["src/lib.rs"]));

        let drift = run_in(dir.path(), &["drift", &id]).expect("drift");
        assert_eq!(drift["episode"], id.as_str());
    }

    #[test]
    fn an_empty_repository_lists_no_episodes() {
        let dir = scratch_repo();
        let list = run_in(dir.path(), &["list"]).expect("list");
        assert_eq!(list, json!({ "episodes": [] }));
    }

    #[test]
    fn task_state_errors_surface_from_sharp() {
        let dir = scratch_repo();
        // Nothing is open yet.
        for verb in [&["finish"][..], &["touch", "a.rs"][..]] {
            match run_in(dir.path(), verb) {
                Err(AgentError::Sharp(sharp::SharpError::Refused(m))) => {
                    assert!(m.contains("no task is open"), "{m}")
                }
                other => panic!("expected a refusal for {verb:?}, got {other:?}"),
            }
        }
        run_in(dir.path(), &["start"]).expect("start");
        match run_in(dir.path(), &["start"]) {
            Err(AgentError::Sharp(sharp::SharpError::Refused(m))) => {
                assert!(m.contains("already open"), "{m}")
            }
            other => panic!("expected a refusal for a second start, got {other:?}"),
        }
        // A failed command wrote no second episode.
        let list = run_in(dir.path(), &["list"]).expect("list");
        assert_eq!(list["episodes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_path_that_is_no_repository_is_an_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("nowhere");
        match run_in(&missing, &["list"]) {
            Err(AgentError::Sharp(_)) => {}
            other => panic!("expected a sharp error, got {other:?}"),
        }
    }
}
