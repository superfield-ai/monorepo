//! `admit <task> [--paths ...] [--target <ref>]`: compare a task's declared
//! paths with in-flight footprints (`docs/git-backed-design.md` §12).
//!
//! Declared paths come from `--paths`, else from the open task when `<task>`
//! is its episode, else from `.sharp/tasks/<task>.toml` (`paths = [...]`) in
//! the target tip's tree or the working directory. In flight is every commit
//! reachable from `refs/heads/*` or `refs/sharp/projections/*` but not from
//! the target, plus the open task's declarations. The verdict is `admit` when
//! nothing overlaps, `deny` when something does, `unknown` when the task
//! declares nothing (there is nothing to compare, so it is treated as
//! dependent by a careful planner).

use std::collections::BTreeSet;

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::changeset;
use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::projection_git::{self, PROJECTION_PREFIX};
use crate::task;

const ABOUT: &str = "Compare a task's declared paths with in-flight footprints (§12).";

pub fn command() -> Command {
    Command::new("admit")
        .about(ABOUT)
        .arg(
            Arg::new("task")
                .required(true)
                .help("Task id: an episode id or .sharp/tasks/<id>.toml"),
        )
        .arg(
            Arg::new("paths")
                .long("paths")
                .num_args(1..)
                .value_name("PATH")
                .help("Declared paths; default: the task's own"),
        )
        .arg(
            Arg::new("target")
                .long("target")
                .value_name("REF")
                .help("Target branch; default: main, else master"),
        )
}

/// `paths = ["a", "b"]` from a tiny TOML subset; a bare `paths = "a"` works too.
pub fn parse_task_toml(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut collecting = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if collecting {
            buf.push_str(line);
            if line.contains(']') {
                collecting = false;
                out.extend(list_items(&buf));
                buf.clear();
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "paths" {
            continue;
        }
        let value = value.trim();
        if value.starts_with('[') {
            if value.contains(']') {
                out.extend(list_items(value));
            } else {
                buf.push_str(value);
                collecting = true;
            }
        } else {
            let v = value.trim_matches(|c| c == '"' || c == '\'');
            if !v.is_empty() {
                out.push(v.to_string());
            }
        }
    }
    out
}

fn list_items(s: &str) -> Vec<String> {
    s.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|p| {
            p.trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim_matches('/')
                .to_string()
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// Declared paths of `task` from `.sharp/tasks/<task>.toml` in `tree`, else
/// in the working directory when there is one.
fn declared_from_file(
    repo: &Repo,
    tree: ObjectId,
    task_id: &str,
) -> Result<Option<Vec<String>>, SharpError> {
    let rel = format!(".sharp/tasks/{task_id}.toml");
    if let Some(e) = gitlib::tree_lookup(repo, tree, &rel)? {
        if e.mode != "040000" {
            let text = String::from_utf8_lossy(&gitlib::read_blob(repo, e.id)?).into_owned();
            return Ok(Some(parse_task_toml(&text)));
        }
    }
    if let Some(wd) = gitlib::work_dir(repo) {
        if let Ok(text) = std::fs::read_to_string(wd.join(&rel)) {
            return Ok(Some(parse_task_toml(&text)));
        }
    }
    Ok(None)
}

/// Does a declared path touch an actual path, in either direction?
fn touches(declared: &str, actual: &str) -> bool {
    task::declared_covers(declared, actual) || task::declared_covers(actual, declared)
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let task_id = matches.get_one::<String>("task").expect("required");
    let target = projection_git::target_or_default(repo, matches.get_one::<String>("target"))?;
    let paths = matches
        .get_many::<String>("paths")
        .map(|ps| ps.cloned().collect());
    admit(repo, task_id, &target, paths)
}

/// The library entry behind `admit`. `paths` is what the task declares. `None` reads the open task or
/// `.sharp/tasks/<task>.toml`.
pub fn admit(
    repo: &Repo,
    task_id: &str,
    target: &str,
    paths: Option<Vec<String>>,
) -> Result<Value, SharpError> {
    let target_ref = projection_git::full_ref(target);
    let target_tip = gitlib::ref_target(repo, &target_ref)?
        .ok_or_else(|| SharpError::RefNotFound(target_ref.clone()))?;
    let target_tree = gitlib::read_commit(repo, target_tip)?.tree;
    let open = task::load_current(repo)?;

    let (declared, source): (Vec<String>, &str) = if let Some(ps) = paths {
        (
            ps.iter().map(|p| p.trim_matches('/').to_string()).collect(),
            "args",
        )
    } else if let Some(t) = open.as_ref().filter(|t| t.episode == task_id) {
        (t.paths.clone(), "open task")
    } else if let Some(ps) = declared_from_file(repo, target_tree, task_id)? {
        (ps, ".sharp/tasks")
    } else {
        return Err(SharpError::Usage(format!(
            "task {task_id} is not the open task and .sharp/tasks/{task_id}.toml is absent; give --paths"
        )));
    };

    // In flight: every tip but the target, minus what the target reaches.
    let mut tips: Vec<(String, ObjectId)> = Vec::new();
    for prefix in ["refs/heads/", PROJECTION_PREFIX] {
        for (name, id) in gitlib::list_refs(repo, prefix)? {
            if name != target_ref {
                tips.push((name, id));
            }
        }
    }
    let tip_ids: Vec<ObjectId> = tips.iter().map(|(_, id)| *id).collect();
    let in_flight = if tip_ids.is_empty() {
        Vec::new()
    } else {
        gitlib::rev_walk(repo, &tip_ids, &[target_tip])?
    };

    let mut overlaps: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for c in &in_flight {
        // A projection commit (§6) is the merge of its branch over the
        // target, not a changeset: its diff against its parent, the branch
        // tip, is the target's own change set. Only a deferred changeset
        // (§12) carries a conflict note and still counts.
        if let Some(note) = projection_git::load_note(repo, *c)? {
            if note.status != "deferred" {
                continue;
            }
        }
        let fp = changeset::footprint_of(repo, *c)?;
        let commit = gitlib::read_commit(repo, *c)?;
        let refs: Vec<&str> = tips
            .iter()
            .filter(|(_, id)| id == c)
            .map(|(n, _)| n.as_str())
            .collect();
        let episode = commit
            .trailers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Episode"))
            .map(|(_, v)| v.clone());
        for d in &declared {
            for w in &fp.writes {
                if touches(d, w) && seen.insert((d.clone(), w.clone())) {
                    overlaps.push(json!({
                        "declared": d, "path": w, "commit": c, "refs": refs, "episode": episode,
                    }));
                }
            }
        }
    }
    // The open task, when it is another task, declares in-flight paths too.
    if let Some(t) = open.as_ref().filter(|t| t.episode != task_id) {
        for d in &declared {
            for p in &t.paths {
                if touches(d, p) && seen.insert((d.clone(), p.clone())) {
                    overlaps.push(json!({
                        "declared": d, "path": p, "open_task": t.episode, "commit": Value::Null,
                    }));
                }
            }
        }
    }

    let verdict = if declared.is_empty() {
        "unknown"
    } else if overlaps.is_empty() {
        "admit"
    } else {
        "deny"
    };
    Ok(json!({
        "verb": "admit",
        "task": task_id,
        "verdict": verdict,
        "declared": declared,
        "declared_from": source,
        "target": projection_git::short_ref(&target_ref),
        "target_tip": target_tip,
        "in_flight_commits": in_flight.len(),
        "in_flight_refs": tips.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        "overlaps": overlaps,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_toml_paths() {
        assert_eq!(
            parse_task_toml("paths = [\"src/a.rs\", 'docs/']\n"),
            vec!["src/a.rs", "docs"]
        );
        assert_eq!(
            parse_task_toml("[task]\nname = \"x\"\npaths = [\n  \"a\",\n  \"b\",\n]\n"),
            vec!["a", "b"]
        );
        assert_eq!(parse_task_toml("paths = \"one\"\n"), vec!["one"]);
        assert!(parse_task_toml("other = 1\n").is_empty());
    }

    #[test]
    fn touches_both_ways() {
        assert!(touches("src", "src/lib.rs"));
        assert!(touches("src/lib.rs", "src"));
        assert!(!touches("docs", "src/lib.rs"));
    }
}
