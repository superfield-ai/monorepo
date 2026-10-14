//! `blame <ref> <path>`: line attribution of a path at a revision
//! (`docs/git-backed-design.md` §3, §10).
//!
//! One entry per line of the file at `<ref>`, each naming the commit that
//! introduced it, that commit's author and time, the line's number in the
//! introducing commit's version, and the line's text. Whole-file renames are
//! followed. The read is recorded in the open task like `read`.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, Repo};
use crate::task;

const ABOUT: &str = "Line attribution of a path at a revision (§3).";

pub fn command() -> Command {
    Command::new("blame")
        .about(ABOUT)
        .arg(Arg::new("ref").required(true).help("Commit, branch or tag"))
        .arg(Arg::new("path").required(true).help("Path inside the tree"))
}

/// Split `bytes` into lines without their terminators, as git counts them.
pub fn split_lines(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        out.push(String::from_utf8_lossy(line).into_owned());
    }
    out
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let rev = matches.get_one::<String>("ref").expect("required");
    let path = matches.get_one::<String>("path").expect("required");
    let path = path.trim_matches('/');
    let commit = gitlib::resolve_commit(repo, rev)?;
    let tree = gitlib::read_commit(repo, commit)?.tree;
    let entry = gitlib::tree_lookup(repo, tree, path)?
        .ok_or_else(|| SharpError::ObjectNotFound(format!("{rev}:{path}")))?;
    if entry.mode == "040000" {
        return Err(SharpError::Usage(format!("{path} is a directory")));
    }
    let bytes = gitlib::read_blob(repo, entry.id)?;
    if gitlib::is_binary(&bytes) {
        return Err(SharpError::Refused(format!(
            "{path} is binary; nothing to blame"
        )));
    }
    let text = split_lines(&bytes);
    let lines = gitlib::blame(repo, commit, path)?;
    let recorded = task::record_read(repo, path)?;
    let rows: Vec<Value> = lines
        .iter()
        .map(|l| {
            json!({
                "line": l.line,
                "commit": l.commit,
                "author": l.author,
                "time": l.time,
                "source_line": l.source_line,
                "source_path": l.source_path,
                "content": text.get(l.line as usize - 1),
            })
        })
        .collect();
    Ok(json!({
        "ref": rev,
        "commit": commit,
        "path": path,
        "id": entry.id,
        "count": rows.len(),
        "lines": rows,
        "recorded": recorded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_like_git() {
        assert_eq!(split_lines(b"a\nb\n"), vec!["a", "b"]);
        assert_eq!(split_lines(b"a\r\nb"), vec!["a", "b"]);
        assert!(split_lines(b"").is_empty());
    }
}
