//! `show <commit>`: commit metadata, trailers, changed paths and the
//! footprint note (`docs/git-backed-design.md` §5, §10).
//!
//! Changed paths are the tree diff against the first parent (against the
//! empty tree for a root commit), with rename detection. The footprint is the
//! JSON note under `refs/notes/sharp/footprint`, or `null` when the commit
//! has none. [`commit_json`] is shared with `log`.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Map, Value};

use crate::changeset::FOOTPRINT_NOTES;
use crate::error::SharpError;
use crate::gitlib::{self, DiffChange, ObjectId, Repo};

const ABOUT: &str = "Commit metadata, trailers, changed paths and footprint note (§5).";

pub fn command() -> Command {
    Command::new("show").about(ABOUT).arg(
        Arg::new("commit")
            .required(true)
            .help("A commit id or revision"),
    )
}

/// The changes a commit makes relative to its first parent.
pub fn commit_changes(repo: &Repo, commit: &gitlib::Commit) -> Result<Vec<DiffChange>, SharpError> {
    let parent_tree = match commit.parents.first() {
        Some(p) => Some(gitlib::read_commit(repo, *p)?.tree),
        None => None,
    };
    let base = parent_tree.unwrap_or_else(|| gitlib::empty_tree(repo));
    gitlib::diff_trees(repo, base, commit.tree)
}

/// Trailers as a JSON object. A repeated key keeps every value in a list.
pub fn trailers_json(trailers: &[(String, String)]) -> Value {
    let mut map: Map<String, Value> = Map::new();
    for (k, v) in trailers {
        match map.get_mut(k) {
            None => {
                map.insert(k.clone(), Value::String(v.clone()));
            }
            Some(Value::String(prev)) => {
                let prev = std::mem::take(prev);
                map.insert(k.clone(), json!([prev, v]));
            }
            Some(Value::Array(items)) => items.push(Value::String(v.clone())),
            Some(_) => {}
        }
    }
    Value::Object(map)
}

/// The footprint note of `commit`, parsed, or `null`.
pub fn footprint_json(repo: &Repo, commit: ObjectId) -> Result<Value, SharpError> {
    match gitlib::notes_get(repo, FOOTPRINT_NOTES, commit)? {
        Some(bytes) => Ok(serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))),
        None => Ok(Value::Null),
    }
}

/// One commit as JSON: metadata, trailers, and when `with_changes` the
/// changed paths and footprint.
pub fn commit_json(repo: &Repo, id: ObjectId, with_changes: bool) -> Result<Value, SharpError> {
    let c = gitlib::read_commit(repo, id)?;
    let mut v = json!({
        "commit": c.id,
        "tree": c.tree,
        "parents": c.parents,
        "author": c.author,
        "committer": c.committer,
        "time": c.time,
        "summary": c.summary,
        "message": c.message,
        "trailers": trailers_json(&c.trailers),
    });
    if with_changes {
        let changes = commit_changes(repo, &c)?;
        v["changes"] = serde_json::to_value(&changes)?;
        v["footprint"] = footprint_json(repo, id)?;
    }
    Ok(v)
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let rev = matches.get_one::<String>("commit").expect("required");
    let id = gitlib::resolve_commit(repo, rev)?;
    let mut v = commit_json(repo, id, true)?;
    v["ref"] = Value::String(rev.clone());
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_trailer_keys_collect() {
        let t = vec![
            ("Change".to_string(), "a".to_string()),
            ("Co-Authored-By".to_string(), "x".to_string()),
            ("Co-Authored-By".to_string(), "y".to_string()),
        ];
        let v = trailers_json(&t);
        assert_eq!(v["Change"], "a");
        assert_eq!(v["Co-Authored-By"], json!(["x", "y"]));
    }
}
