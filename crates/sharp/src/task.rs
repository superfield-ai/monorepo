//! `task start | touch | finish | drift | redact` and the open-task file
//! (`docs/git-backed-design.md` §9, §12).
//!
//! The open task lives in `<git-dir>/sharp/task/current.json`. `read`, `tree`
//! and `task touch` append to its read set; `write-changeset` takes the read
//! set and provenance from it.
//!
//! The episode lives under `refs/sharp/episodes/<id>` as an append-only tree:
//!
//! ```text
//! meta.json          agent, model, harness, change, parent commit, declared paths
//! events/0001.json   start, touch, artifacts, finish, redaction
//! links.json         sibling, retry-of, replay-of, superseded-by
//! artifacts/<blob>   blob-backed artifact content
//! ```
//!
//! The ref is written through [`crate::episode`], which also holds the
//! artifact, link and read calls a harness uses. Redaction replaces one event
//! blob in a new commit, so the ref's own history is the audit trail.
//!
//! `task drift <id>` walks every branch and every commit that carries a
//! footprint note, collects the footprint writes of the commits whose
//! `Episode:` trailer names the episode, compares them with the declared
//! paths, and stores the result under `refs/notes/sharp/drift` on a blob
//! whose content is the episode id (§4, §12).
//!
//! The task file is a read-modify-write shared by every `sharp` process on
//! the repository, so `start`, `touch`, `finish` and every recorded read hold
//! an advisory lock on `<git-dir>/sharp/task/lock` while they touch it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Map, Value};

use crate::changeset::{self, Footprint, FOOTPRINT_NOTES};
use crate::episode::{self, actor, now_rfc3339, parse_event_seq, Edit, EpisodeStatus};
use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};

pub use crate::episode::{episode_ref, EPISODES_PREFIX};

/// The notes ref that holds drift reports (§4).
pub const DRIFT_NOTES: &str = "refs/notes/sharp/drift";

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

/// Serialise every read-modify-write of the open task file across
/// processes. Without it two `sharp` processes on one repository lose each
/// other's reads, or both open a task. The lock is released when the returned
/// file is dropped.
fn lock_task(repo: &Repo) -> Result<std::fs::File, SharpError> {
    let dir = repo.sharp_dir().join("task");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))?;
    // `File::lock` needs Rust 1.89; the workspace MSRV is older, so the
    // advisory lock is taken through libc's flock on the same descriptor.
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: a plain syscall on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(file)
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

/// Remove the open task file. Fine when there is none.
fn clear_current(repo: &Repo) -> Result<(), SharpError> {
    match std::fs::remove_file(current_path(repo)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Append `path` to the open task's read set. Returns `true` when a task was
/// open and the path was recorded (duplicates are not re-added).
pub fn record_read(repo: &Repo, path: &str) -> Result<bool, SharpError> {
    let _guard = lock_task(repo)?;
    let Some(mut task) = load_current(repo)? else {
        return Ok(false);
    };
    if !task.reads.iter().any(|p| p == path) {
        task.reads.push(path.to_string());
        save_current(repo, &task)?;
    }
    Ok(true)
}

// ── Verbs ───────────────────────────────────────────────────────────────────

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
                        .value_name("PATH")
                        .help("Declared paths the task expects to write (§12)"),
                )
                .arg(
                    Arg::new("parent")
                        .long("parent")
                        .value_name("REV")
                        .help("The commit the task starts from; default HEAD when it resolves"),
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
                .arg(
                    Arg::new("status")
                        .long("status")
                        .default_value("completed")
                        .value_parser(["completed", "failed", "abandoned"]),
                )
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
                .arg(
                    Arg::new("event")
                        .required(true)
                        .help("Event number, e.g. 0002"),
                )
                .arg(
                    Arg::new("reason")
                        .long("reason")
                        .help("Why the event is redacted"),
                ),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    match matches.subcommand() {
        Some(("start", m)) => start(m, repo),
        Some(("touch", m)) => touch(m, repo),
        Some(("finish", m)) => finish(m, repo),
        Some(("drift", m)) => drift(m, repo),
        Some(("redact", m)) => redact(m, repo),
        Some((other, _)) => Err(SharpError::Usage(format!(
            "unknown task subcommand {other}"
        ))),
        None => Err(SharpError::Usage("task wants a subcommand".into())),
    }
}

fn opt(m: &ArgMatches, name: &str) -> Option<String> {
    m.get_one::<String>(name).cloned()
}

fn clean_paths(m: &ArgMatches, name: &str) -> Vec<String> {
    let mut v: Vec<String> = m
        .get_many::<String>(name)
        .map(|it| it.map(|s| s.trim_start_matches('/').to_string()).collect())
        .unwrap_or_default();
    v.retain(|p| !p.is_empty());
    v.sort();
    v.dedup();
    v
}

fn start(m: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let _guard = lock_task(repo)?;
    if let Some(open) = load_current(repo)? {
        return Err(SharpError::Refused(format!(
            "task {} is already open; run `sharp task finish` first",
            open.episode
        )));
    }
    let paths = clean_paths(m, "paths");
    let parent = match opt(m, "parent") {
        Some(rev) => Some(gitlib::resolve_commit(repo, &rev)?),
        None => gitlib::resolve_commit(repo, "HEAD").ok(),
    };
    let provenance = episode::Provenance {
        agent: opt(m, "agent"),
        model: opt(m, "model"),
        harness: opt(m, "harness"),
        change: opt(m, "change"),
        parent,
        paths: paths.clone(),
        ..Default::default()
    };
    let (id, appended) = episode::open(repo, &provenance)?;
    let task = CurrentTask {
        episode: id.clone(),
        change: provenance.change,
        agent: provenance.agent,
        model: provenance.model,
        harness: provenance.harness,
        paths,
        reads: Vec::new(),
        extra: Map::new(),
    };
    save_current(repo, &task)?;
    Ok(json!({
        "episode": id,
        "ref": appended.reference,
        "commit": appended.commit,
        "tree": appended.tree,
        "event": appended.event,
        "parent": parent,
        "paths": task.paths,
        "task_file": current_path(repo),
    }))
}

fn require_open(repo: &Repo) -> Result<CurrentTask, SharpError> {
    load_current(repo)?
        .ok_or_else(|| SharpError::Refused("no task is open; run `sharp task start` first".into()))
}

fn touch(m: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let _guard = lock_task(repo)?;
    let mut task = require_open(repo)?;
    let paths = clean_paths(m, "paths");
    let mut added = Vec::new();
    for p in &paths {
        if !task.reads.iter().any(|r| r == p) {
            task.reads.push(p.clone());
            added.push(p.clone());
        }
    }
    let mut event = Map::new();
    event.insert("kind".into(), json!("touch"));
    event.insert("time".into(), json!(now_rfc3339()));
    event.insert("by".into(), json!(actor()));
    event.insert("paths".into(), json!(paths));
    event.insert("added".into(), json!(added));
    let id = task.episode.clone();
    let appended = episode::append_event(
        repo,
        &id,
        "touch",
        &format!("episode {id}: touch {}\n\nEpisode: {id}\n", paths.join(" ")),
        false,
        event,
        Edit::default(),
    )?;
    save_current(repo, &task)?;
    Ok(json!({
        "episode": id,
        "ref": appended.reference,
        "commit": appended.commit,
        "event": appended.event,
        "added": added,
        "reads": task.reads,
    }))
}

fn finish(m: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let _guard = lock_task(repo)?;
    let task = require_open(repo)?;
    let status = EpisodeStatus::parse(&opt(m, "status").unwrap_or_else(|| "completed".into()))?;
    let id = task.episode.clone();
    let promoted = match opt(m, "promoted") {
        Some(rev) => Some(gitlib::resolve_commit(repo, &rev)?),
        None => None,
    };
    let refname = episode_ref(&id)?;
    if gitlib::ref_target(repo, &refname)?.is_none() {
        // The episode ref was removed after the task opened (an `undo` of
        // `task start`, §8.1). There is nothing to append to, so the task
        // file is closed and the output says the ref is gone. Otherwise no
        // task could ever be opened again in this repository.
        clear_current(repo)?;
        return Ok(json!({
            "episode": id,
            "ref": refname,
            "episode_ref_absent": true,
            "commit": null,
            "event": null,
            "status": status.as_str(),
            "promoted": promoted,
            "promoted_carries_episode": null,
            "reads": task.reads,
            "paths": task.paths,
        }));
    }
    let mut extra = Map::new();
    extra.insert("reads".into(), json!(task.reads));
    extra.insert("paths".into(), json!(task.paths));
    let appended = match episode::finish(repo, &id, status, promoted, extra) {
        Ok(a) => a,
        Err(e) => {
            // A finished episode can never take this task's finish, so the
            // task file is closed rather than left to block every new task.
            if matches!(e, SharpError::Refused(_)) {
                clear_current(repo)?;
            }
            return Err(e);
        }
    };
    let promoted_episode = match promoted {
        Some(c) => episode::promoted_episode(repo, c)?,
        None => None,
    };
    clear_current(repo)?;
    Ok(json!({
        "episode": id,
        "ref": appended.reference,
        "commit": appended.commit,
        "event": appended.event,
        "status": status.as_str(),
        "promoted": promoted,
        "promoted_carries_episode": promoted.map(|_| promoted_episode.as_deref() == Some(id.as_str())),
        "reads": task.reads,
        "paths": task.paths,
    }))
}

/// Does a declared path cover an actual write? Equal, a directory prefix, or
/// a glob match (`changeset::glob_match`).
pub fn declared_covers(declared: &str, actual: &str) -> bool {
    let d = declared.trim_start_matches('/');
    let a = actual.trim_start_matches('/');
    if d.is_empty() {
        return false;
    }
    if d == a {
        return true;
    }
    let dir = d.trim_end_matches('/');
    if a.starts_with(dir) && a[dir.len()..].starts_with('/') {
        return true;
    }
    changeset::glob_match(d, a)
}

/// Every object id that has a footprint note. The notes tree is keyed by the
/// annotated object's hex id, flat or fanned out, so joining a path's
/// components gives the id.
fn footprinted_commits(repo: &Repo) -> Result<Vec<ObjectId>, SharpError> {
    let Some(tip) = gitlib::ref_target(repo, FOOTPRINT_NOTES)? else {
        return Ok(Vec::new());
    };
    let tree = gitlib::read_commit(repo, tip)?.tree;
    let mut out = Vec::new();
    for e in gitlib::read_tree(repo, tree)? {
        let hex: String = e.path.chars().filter(|c| *c != '/').collect();
        if let Ok(id) = ObjectId::from_hex(&hex) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Compute drift for an episode: declared paths from the episode's meta (or
/// the open task when it is the same episode) against the union of footprint
/// writes of every commit on any branch carrying `Episode: <id>`.
pub fn compute_drift(repo: &Repo, id: &str) -> Result<Value, SharpError> {
    let meta = episode::episode_file(repo, id, "meta.json")?;
    let open = load_current(repo)?.filter(|t| t.episode == id);
    let declared: Vec<String> = match (&meta, &open) {
        (Some(meta), _) => meta
            .get("declared_paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        (None, Some(t)) => t.paths.clone(),
        (None, None) => {
            return Err(SharpError::RefNotFound(format!(
                "episode {id} ({})",
                episode_ref(id)?
            )))
        }
    };

    // Candidates: every commit on a branch, plus every commit that carries a
    // footprint note. The second set catches changesets `write-changeset`
    // built without `--branch`, which no branch reaches yet (§5 moves no ref
    // unless asked), so the planner still sees what the task wrote.
    let tips: Vec<ObjectId> = gitlib::list_refs(repo, "refs/heads/")?
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    let mut candidates: BTreeSet<ObjectId> = BTreeSet::new();
    if !tips.is_empty() {
        candidates.extend(gitlib::rev_walk(repo, &tips, &[])?);
    }
    candidates.extend(footprinted_commits(repo)?);
    let mut actual: BTreeSet<String> = BTreeSet::new();
    let mut commits: Vec<ObjectId> = Vec::new();
    for c in candidates {
        let Ok(commit) = gitlib::read_commit(repo, c) else {
            continue;
        };
        let mine = commit
            .trailers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("Episode") && v == id);
        if !mine {
            continue;
        }
        commits.push(c);
        if let Some(bytes) = gitlib::notes_get(repo, FOOTPRINT_NOTES, c)? {
            let fp: Footprint = serde_json::from_slice(&bytes).unwrap_or_default();
            actual.extend(fp.writes);
        }
    }
    let actual: Vec<String> = actual.into_iter().collect();
    let added: Vec<String> = actual
        .iter()
        .filter(|a| !declared.iter().any(|d| declared_covers(d, a)))
        .cloned()
        .collect();
    let unused: Vec<String> = declared
        .iter()
        .filter(|d| !actual.iter().any(|a| declared_covers(d, a)))
        .cloned()
        .collect();
    Ok(json!({
        "episode": id,
        "declared": declared,
        "actual": actual,
        "added": added,
        "unused": unused,
        "commits": commits,
        "computed_at": now_rfc3339(),
    }))
}

fn drift(m: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let id = m.get_one::<String>("id").expect("required");
    episode_ref(id)?;
    let mut report = compute_drift(repo, id)?;
    let key = gitlib::write_blob(repo, id.as_bytes())?;
    gitlib::notes_set(repo, DRIFT_NOTES, key, &serde_json::to_vec(&report)?)?;
    report["note"] = json!(DRIFT_NOTES);
    report["note_object"] = json!(key);
    Ok(report)
}

fn redact(m: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let id = m.get_one::<String>("id").expect("required");
    let seq = parse_event_seq(m.get_one::<String>("event").expect("required"))?;
    let redacted = episode::redact(repo, id, seq, opt(m, "reason"))?;
    Ok(json!({
        "episode": id,
        "ref": redacted.appended.reference,
        "commit": redacted.appended.commit,
        "tree": redacted.appended.tree,
        "event": redacted.appended.event,
        "previous_blob": redacted.previous_blob,
        "removed_artifact": redacted.removed_artifact,
        "redaction": redacted.record,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_covers_paths() {
        assert!(declared_covers("src/lib.rs", "src/lib.rs"));
        assert!(declared_covers("src", "src/lib.rs"));
        assert!(declared_covers("src/", "src/lib.rs"));
        assert!(!declared_covers("src", "srcx/lib.rs"));
        assert!(declared_covers("src/**/*.rs", "src/a/b.rs"));
        assert!(!declared_covers("docs", "src/lib.rs"));
    }
}
