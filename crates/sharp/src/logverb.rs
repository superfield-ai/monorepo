//! `log [<ref>] [--not <rev>] [--max N] [-- <path>...]`: revision walk with
//! trailers and changed paths (`docs/git-backed-design.md` §3, §10).
//!
//! The walk is topological, newest first, from `<ref>` (default `HEAD`),
//! stopping at anything reachable from `--not`. Each commit carries the same
//! fields as `show`. With paths, only commits whose first-parent diff touches
//! one of them are listed; a path that names a directory matches everything
//! under it. There is no history simplification: a merge commit is diffed
//! against its first parent only.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, DiffChange, Repo};
use crate::show;

const ABOUT: &str = "Revision walk with trailers and changed paths (§3).";

pub fn command() -> Command {
    Command::new("log")
        .about(ABOUT)
        .arg(Arg::new("ref").help("Tip to walk from, default HEAD"))
        .arg(
            Arg::new("not")
                .long("not")
                .value_name("REV")
                .action(clap::ArgAction::Append)
                .help("Stop at commits reachable from REV (repeatable)"),
        )
        .arg(
            Arg::new("max")
                .long("max")
                .short('n')
                .value_name("N")
                .value_parser(clap::value_parser!(usize))
                .help("List at most N commits"),
        )
        .arg(
            Arg::new("path")
                .last(true)
                .num_args(0..)
                .help("Limit to commits touching these paths"),
        )
}

/// Whether `path` equals `filter` or lies under it as a directory.
pub fn path_matches(filter: &str, path: &str) -> bool {
    let filter = filter.trim_matches('/');
    filter.is_empty()
        || path == filter
        || path
            .strip_prefix(filter)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn touches(changes: &[DiffChange], filters: &[String]) -> bool {
    changes.iter().any(|c| {
        filters.iter().any(|f| {
            path_matches(f, &c.path)
                || matches!(&c.kind, ChangeKind::Renamed { from } if path_matches(f, from))
        })
    })
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let rev = matches
        .get_one::<String>("ref")
        .map(String::as_str)
        .unwrap_or("HEAD");
    let filters: Vec<String> = matches
        .get_many::<String>("path")
        .map(|p| p.map(|s| s.trim_matches('/').to_string()).collect())
        .unwrap_or_default();
    let max = matches.get_one::<usize>("max").copied();
    let not: Vec<String> = matches
        .get_many::<String>("not")
        .map(|n| n.cloned().collect())
        .unwrap_or_default();
    log(repo, rev, &not, max, &filters)
}

/// The library entry behind `log`: at most `max` commits from `rev`, stopping at what `not` reaches, limited to
/// the ones that touch `filters` when there are any.
pub fn log(
    repo: &Repo,
    rev: &str,
    not: &[String],
    max: Option<usize>,
    filters: &[String],
) -> Result<Value, SharpError> {
    let tip = gitlib::resolve_commit(repo, rev)?;
    let mut exclude = Vec::new();
    for n in not {
        exclude.push(gitlib::resolve_commit(repo, n)?);
    }
    let walk = gitlib::rev_walk(repo, &[tip], &exclude)?;
    let mut commits = Vec::new();
    for id in walk {
        if max.is_some_and(|m| commits.len() >= m) {
            break;
        }
        let c = gitlib::read_commit(repo, id)?;
        let changes = show::commit_changes(repo, &c)?;
        if !filters.is_empty() && !touches(&changes, filters) {
            continue;
        }
        let mut v = show::commit_json(repo, id, false)?;
        v["changes"] = serde_json::to_value(&changes)?;
        v["footprint"] = show::footprint_json(repo, id)?;
        commits.push(v);
    }
    Ok(json!({
        "ref": rev,
        "tip": tip,
        "not": exclude,
        "paths": filters,
        "count": commits.len(),
        "commits": commits,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_filters_match_children_only() {
        assert!(path_matches("src", "src/main.rs"));
        assert!(path_matches("src/", "src/main.rs"));
        assert!(path_matches("src/main.rs", "src/main.rs"));
        assert!(!path_matches("src", "srcs/main.rs"));
        assert!(!path_matches("src/main.rs", "src/main.rs.bak"));
        assert!(path_matches("", "anything"));
    }
}
