//! `diff <a> <b> [--patch] [--context N] [-- <path>...]`: tree diff between
//! two revisions as JSON, with per-file unified patches on request
//! (`docs/git-backed-design.md` §3, §10).
//!
//! `<a>` and `<b>` name commits, tags or trees. Rename detection is on. A
//! patch is the `@@` hunks of the library's line diff; a binary side gives
//! `"binary": true` and no patch. Submodule pointers list as changes with no
//! patch.

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, DiffChange, ObjectId, Repo};
use crate::logverb::path_matches;

const ABOUT: &str = "Tree diff between two revisions as JSON (§3).";

pub fn command() -> Command {
    Command::new("diff")
        .about(ABOUT)
        .arg(Arg::new("a").required(true).help("Old revision or tree"))
        .arg(Arg::new("b").required(true).help("New revision or tree"))
        .arg(
            Arg::new("path")
                .last(true)
                .num_args(0..)
                .help("Limit to these paths"),
        )
        .arg(
            Arg::new("patch")
                .long("patch")
                .short('p')
                .action(ArgAction::SetTrue)
                .help("Include per-file unified patches"),
        )
        .arg(
            Arg::new("context")
                .long("context")
                .short('U')
                .value_name("N")
                .default_value("3")
                .value_parser(clap::value_parser!(u32))
                .help("Context lines around each hunk"),
        )
}

fn patch_header(change: &DiffChange) -> String {
    match &change.kind {
        ChangeKind::Added => format!("--- /dev/null\n+++ b/{}\n", change.path),
        ChangeKind::Deleted => format!("--- a/{}\n+++ /dev/null\n", change.path),
        ChangeKind::Modified => format!("--- a/{p}\n+++ b/{p}\n", p = change.path),
        ChangeKind::Renamed { from } => format!("--- a/{from}\n+++ b/{}\n", change.path),
    }
}

/// One change as JSON, with its patch when asked for.
pub fn change_json(
    repo: &Repo,
    tree_a: ObjectId,
    tree_b: ObjectId,
    change: &DiffChange,
    patch: bool,
    context: u32,
) -> Result<Value, SharpError> {
    let mut v = serde_json::to_value(change)?;
    let old_path = match &change.kind {
        ChangeKind::Renamed { from } => from.as_str(),
        _ => change.path.as_str(),
    };
    let old_mode = match change.old_id {
        Some(_) => gitlib::tree_lookup(repo, tree_a, old_path)?.map(|e| e.mode),
        None => None,
    };
    let new_mode = match change.new_id {
        Some(_) => gitlib::tree_lookup(repo, tree_b, &change.path)?.map(|e| e.mode),
        None => None,
    };
    v["old_mode"] = json!(old_mode);
    v["new_mode"] = json!(new_mode);
    if patch {
        let submodule =
            old_mode.as_deref() == Some("160000") || new_mode.as_deref() == Some("160000");
        if submodule {
            v["patch"] = Value::Null;
            v["binary"] = Value::Bool(false);
        } else if change.old_id == change.new_id {
            // A mode-only change has an empty patch.
            v["patch"] = Value::String(patch_header(change));
            v["binary"] = Value::Bool(false);
        } else {
            match gitlib::diff_blobs_unified(repo, change.old_id, change.new_id, context)? {
                Some(hunks) => {
                    v["patch"] = Value::String(format!("{}{hunks}", patch_header(change)));
                    v["binary"] = Value::Bool(false);
                }
                None => {
                    v["patch"] = Value::Null;
                    v["binary"] = Value::Bool(true);
                }
            }
        }
    }
    Ok(v)
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let a = matches.get_one::<String>("a").expect("required");
    let b = matches.get_one::<String>("b").expect("required");
    let patch = matches.get_flag("patch");
    let context = *matches.get_one::<u32>("context").expect("default");
    let filters: Vec<String> = matches
        .get_many::<String>("path")
        .map(|p| p.map(|s| s.trim_matches('/').to_string()).collect())
        .unwrap_or_default();
    diff(repo, a, b, patch, context, &filters)
}

/// The library entry behind `diff`: what changed from `a` to `b`, limited to `filters` when there are any.
pub fn diff(
    repo: &Repo,
    a: &str,
    b: &str,
    patch: bool,
    context: u32,
    filters: &[String],
) -> Result<Value, SharpError> {
    let tree_a = gitlib::resolve_tree(repo, a)?;
    let tree_b = gitlib::resolve_tree(repo, b)?;
    let mut changes = Vec::new();
    for change in gitlib::diff_trees(repo, tree_a, tree_b)? {
        if !filters.is_empty() {
            let hit = filters.iter().any(|f| {
                path_matches(f, &change.path)
                    || matches!(&change.kind, ChangeKind::Renamed { from } if path_matches(f, from))
            });
            if !hit {
                continue;
            }
        }
        changes.push(change_json(repo, tree_a, tree_b, &change, patch, context)?);
    }
    Ok(json!({
        "a": a,
        "b": b,
        "tree_a": tree_a,
        "tree_b": tree_b,
        "paths": filters,
        "patch": patch,
        "count": changes.len(),
        "changes": changes,
    }))
}
