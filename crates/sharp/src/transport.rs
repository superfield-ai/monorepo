//! `clone <url> [<dir>]`, `fetch [<remote>]`, `push [<remote>] [<ref>]`:
//! transport through the library and Sharp's send-pack
//! (`docs/git-backed-design.md` §3, §10, §16).
//!
//! A remote on this machine (a path or `file://`) is served with no
//! subprocess: objects are copied between object databases and refs move by
//! compare-and-swap. Other URLs go through the library's transport. `push`
//! only ever fast-forwards the remote ref (§2.4): a non-fast-forward is
//! refused with exit 2 before anything is sent, and there is no force push.
//! Every ref moved locally is recorded in the operation log (§8.1).

use std::path::{Path, PathBuf};

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, RefUpdate, Repo};
use crate::ops::{self, RefMove};
use crate::task;

fn updates_json(updates: &[RefUpdate]) -> Value {
    serde_json::to_value(updates).unwrap_or(Value::Null)
}

fn record_moves(repo: &Repo, verb: &str, updates: &[RefUpdate]) -> Result<(), SharpError> {
    let moves: Vec<RefMove> = updates
        .iter()
        .filter(|u| u.mode != "up-to-date")
        .map(|u| RefMove {
            name: u.name.clone(),
            before: u.before,
            after: u.after,
        })
        .collect();
    if moves.is_empty() {
        return Ok(());
    }
    let episode = task::load_current(repo)?.map(|t| t.episode);
    ops::record(repo, verb, &moves, episode.as_deref())
}

// ── clone ───────────────────────────────────────────────────────────────────

pub fn command() -> Command {
    Command::new("clone")
        .about("Clone a remote into a new bare repository (§3)")
        .arg(Arg::new("url").required(true))
        .arg(
            Arg::new("dir")
                .help("Destination; default: the last path segment of <url> without .git"),
        )
}

/// The directory `git clone` would pick: the last segment of the URL, with a
/// trailing `.git` removed.
pub fn default_clone_dir(url: &str) -> PathBuf {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    let name = last.strip_suffix(".git").unwrap_or(last);
    PathBuf::from(if name.is_empty() { "repo" } else { name })
}

/// `clone` needs no open repository, so `cli.rs` calls this directly.
pub fn clone_run(matches: &ArgMatches) -> Result<Value, SharpError> {
    let url = matches
        .get_one::<String>("url")
        .ok_or_else(|| SharpError::Usage("clone needs a url".into()))?;
    let dir = matches
        .get_one::<String>("dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_clone_dir(url));
    let (repo, transfer) = gitlib::clone_bare(url, &dir)?;
    let head = gitlib::head_ref(&repo)?;
    Ok(json!({
        "verb": "clone",
        "url": transfer.url,
        "dir": absolute(&dir),
        "bare": true,
        "local": transfer.local,
        "head": head,
        "objects": transfer.objects,
        "updates": updates_json(&transfer.updates),
    }))
}

fn absolute(p: &Path) -> String {
    std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}

pub fn run(matches: &ArgMatches, _repo: &Repo) -> Result<Value, SharpError> {
    clone_run(matches)
}

// ── fetch ───────────────────────────────────────────────────────────────────

pub fn fetch_command() -> Command {
    Command::new("fetch")
        .about("Fetch every branch of a remote into refs/remotes/<remote>/* (§3)")
        .arg(Arg::new("remote").help("A configured remote name; default: origin"))
}

pub fn fetch_run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let remote = matches
        .get_one::<String>("remote")
        .map(String::as_str)
        .unwrap_or("origin");
    let transfer = gitlib::fetch(repo, remote)?;
    record_moves(repo, "fetch", &transfer.updates)?;
    Ok(json!({
        "verb": "fetch",
        "remote": remote,
        "url": transfer.url,
        "local": transfer.local,
        "objects": transfer.objects,
        "updates": updates_json(&transfer.updates),
    }))
}

// ── push ────────────────────────────────────────────────────────────────────

pub fn push_command() -> Command {
    Command::new("push")
        .about("Fast-forward a remote ref through Sharp's send-pack (§3, §16)")
        .arg(Arg::new("remote").help("A configured remote name, a path, or a URL; default: origin"))
        .arg(Arg::new("ref").help("Branch or full ref to push; default: the branch HEAD names"))
}

/// `main` -> `refs/heads/main`; a full name passes through.
fn full_branch_name(name: &str) -> String {
    if name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

pub fn push_run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let remote = matches
        .get_one::<String>("remote")
        .map(String::as_str)
        .unwrap_or("origin");
    let refname = match matches.get_one::<String>("ref") {
        Some(r) => full_branch_name(r),
        None => gitlib::head_ref(repo)?
            .ok_or_else(|| SharpError::Usage("HEAD is detached; name the ref to push".into()))?,
    };
    // The ref's own object, so an annotated tag pushes its tag object.
    let tip: ObjectId = gitlib::ref_target_direct(repo, &refname)?
        .ok_or_else(|| SharpError::RefNotFound(refname.clone()))?;
    // A configured name resolves through the config; anything else is a URL
    // or a path and gets no tracking ref.
    let (url, tracking) = match gitlib::remote_url(repo, remote, true)? {
        Some(url) => (url, Some(remote.to_string())),
        None if gitlib::local_repo_path(remote).is_some() || remote.contains("://") => {
            (remote.to_string(), None)
        }
        None => {
            return Err(SharpError::Usage(format!(
                "no remote named {remote:?} is configured"
            )))
        }
    };
    let out = gitlib::push(repo, &url, &refname, tip)?;

    let mut updates = Vec::new();
    if let (Some(name), Some(branch)) = (tracking, refname.strip_prefix("refs/heads/")) {
        let local = format!("refs/remotes/{name}/{branch}");
        let before = gitlib::ref_target(repo, &local)?;
        if before != Some(tip) {
            gitlib::update_ref_cas(repo, &local, tip, before, "push")?;
            updates.push(RefUpdate {
                name: local,
                before,
                after: Some(tip),
                mode: if before.is_none() {
                    "new".into()
                } else {
                    "fast-forward".into()
                },
            });
        }
    }
    record_moves(repo, "push", &updates)?;
    // A moved tracking ref makes any projection against it stale (§6.2).
    let mut invalidated = Vec::new();
    for u in &updates {
        invalidated.extend(crate::projection_git::invalidate(repo, &u.name)?);
    }
    Ok(json!({
        "verb": "push",
        "invalidated": invalidated,
        "remote": remote,
        "url": out.url,
        "local": out.local,
        "ref": out.refname,
        "before": out.before,
        "after": out.after,
        "mode": out.mode,
        "objects": out.objects,
        "updates": updates_json(&updates),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_dir_follows_git() {
        assert_eq!(
            default_clone_dir("https://h/o/repo.git"),
            PathBuf::from("repo")
        );
        assert_eq!(default_clone_dir("/srv/git/x.git/"), PathBuf::from("x"));
        assert_eq!(default_clone_dir("git@h:o/y"), PathBuf::from("y"));
        assert_eq!(default_clone_dir("file:///tmp/z.git"), PathBuf::from("z"));
    }

    #[test]
    fn branch_names_expand() {
        assert_eq!(full_branch_name("main"), "refs/heads/main");
        assert_eq!(full_branch_name("refs/tags/v1"), "refs/tags/v1");
    }
}
