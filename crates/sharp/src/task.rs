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
//! events/0001.json   start, touch, finish, redaction
//! links.json         sibling, retry-of, replay-of, superseded-by
//! ```
//!
//! Every append is one commit built with the tree editor, parented on the
//! previous tip and moved by compare-and-swap. Redaction replaces one event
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
use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::ops::{self, RefMove};

/// Prefix of every episode ref (§4).
pub const EPISODES_PREFIX: &str = "refs/sharp/episodes/";

/// The notes ref that holds drift reports (§4).
pub const DRIFT_NOTES: &str = "refs/notes/sharp/drift";

/// How many times an append retries a lost compare-and-swap.
const CAS_RETRIES: usize = 8;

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

// ── Episode refs ────────────────────────────────────────────────────────────

/// The ref of an episode. Refuses ids that would not make a valid ref name.
pub fn episode_ref(id: &str) -> Result<String, SharpError> {
    let ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
        && !id.ends_with(".lock");
    if !ok {
        return Err(SharpError::Usage(format!(
            "episode id {id:?} must be alphanumeric with '-', '_' or '.'"
        )));
    }
    Ok(format!("{EPISODES_PREFIX}{id}"))
}

/// RFC 3339 timestamp in UTC.
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Who runs the verb, from the same variables `gitlib::write_commit` uses.
fn actor() -> String {
    std::env::var("SHARP_AUTHOR_NAME").unwrap_or_else(|_| "sharp".to_string())
}

fn event_path(seq: u32) -> String {
    format!("events/{seq:04}.json")
}

/// Parse `0003`, `3` or `events/0003.json` into a sequence number.
fn parse_event_seq(text: &str) -> Result<u32, SharpError> {
    let digits = text
        .trim()
        .trim_start_matches("events/")
        .trim_end_matches(".json");
    digits
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| SharpError::Usage(format!("event {text:?} is not an event number")))
}

/// The highest event number in an episode tree, 0 when there are none.
fn last_event_seq(repo: &Repo, tree: ObjectId) -> Result<u32, SharpError> {
    let Some(events) = gitlib::tree_lookup(repo, tree, "events")? else {
        return Ok(0);
    };
    if events.mode != "040000" {
        return Ok(0);
    }
    let mut max = 0;
    for e in gitlib::read_tree_shallow(repo, events.id)? {
        let name = e.path.rsplit('/').next().unwrap_or(&e.path);
        if let Ok(n) = parse_event_seq(name) {
            max = max.max(n);
        }
    }
    Ok(max)
}

/// What one append to an episode produced.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Appended {
    pub episode: String,
    pub reference: String,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub parent: Option<ObjectId>,
    /// The event file written, when the append wrote one.
    pub event: Option<String>,
}

/// Append one commit to an episode ref: `files` are upserted onto the current
/// tip's tree (or onto nothing when `create` and the ref is absent). The event
/// file, when `event` is given, takes the next free number. The ref moves by
/// compare-and-swap with retries, and the move is logged (§8.1).
fn append_episode(
    repo: &Repo,
    id: &str,
    verb: &str,
    files: &[(String, Vec<u8>)],
    event: Option<&mut Map<String, Value>>,
    message: &str,
    create: bool,
) -> Result<Appended, SharpError> {
    let refname = episode_ref(id)?;
    let mut last_err = None;
    let mut event = event;
    for _ in 0..CAS_RETRIES {
        let tip = gitlib::ref_target(repo, &refname)?;
        let base_tree = match tip {
            Some(t) => Some(gitlib::read_commit(repo, t)?.tree),
            None if create => None,
            None => {
                return Err(SharpError::RefNotFound(format!("episode {id} ({refname})")));
            }
        };
        if tip.is_some() && create {
            return Err(SharpError::Refused(format!(
                "episode {id} already exists at {refname}"
            )));
        }

        let mut upserts: Vec<(String, String, ObjectId)> = Vec::new();
        for (path, bytes) in files {
            let blob = gitlib::write_blob(repo, bytes)?;
            upserts.push((path.clone(), "100644".to_string(), blob));
        }
        let mut event_name = None;
        if let Some(ev) = event.as_deref_mut() {
            let seq = match base_tree {
                Some(t) => last_event_seq(repo, t)? + 1,
                None => 1,
            };
            ev.insert("seq".into(), json!(seq));
            let path = event_path(seq);
            let blob = gitlib::write_blob(
                repo,
                &serde_json::to_vec_pretty(&Value::Object(ev.clone()))?,
            )?;
            upserts.push((path.clone(), "100644".to_string(), blob));
            event_name = Some(path);
        }

        let tree = gitlib::edit_tree(repo, base_tree, &upserts, &[])?;
        let parents: Vec<ObjectId> = tip.into_iter().collect();
        let commit = gitlib::write_commit(repo, tree, &parents, message)?;
        match gitlib::update_ref_cas(repo, &refname, commit, tip, &format!("task {verb} {id}")) {
            Ok(()) => {
                ops::record(
                    repo,
                    &format!("task {verb}"),
                    &[RefMove {
                        name: refname.clone(),
                        before: tip,
                        after: Some(commit),
                    }],
                    Some(id),
                )?;
                return Ok(Appended {
                    episode: id.to_string(),
                    reference: refname,
                    commit,
                    tree,
                    parent: tip,
                    event: event_name,
                });
            }
            Err(e @ SharpError::RefCasFailed { .. }) => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| SharpError::Git("episode append failed".into())))
}

/// Read and parse one JSON file of an episode tip, or `None` when absent.
fn episode_file(repo: &Repo, id: &str, path: &str) -> Result<Option<Value>, SharpError> {
    let refname = episode_ref(id)?;
    let Some(tip) = gitlib::ref_target(repo, &refname)? else {
        return Ok(None);
    };
    let tree = gitlib::read_commit(repo, tip)?.tree;
    match gitlib::tree_lookup(repo, tree, path)? {
        Some(e) if e.mode != "040000" => {
            let bytes = gitlib::read_blob(repo, e.id)?;
            Ok(Some(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8_lossy(&bytes).into_owned())
            })))
        }
        _ => Ok(None),
    }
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
    let id = uuid::Uuid::new_v4().simple().to_string();
    let paths = clean_paths(m, "paths");
    let parent = match opt(m, "parent") {
        Some(rev) => Some(gitlib::resolve_commit(repo, &rev)?),
        None => gitlib::resolve_commit(repo, "HEAD").ok(),
    };
    let task = CurrentTask {
        episode: id.clone(),
        change: opt(m, "change"),
        agent: opt(m, "agent"),
        model: opt(m, "model"),
        harness: opt(m, "harness"),
        paths: paths.clone(),
        reads: Vec::new(),
        extra: Map::new(),
    };
    let started_at = now_rfc3339();
    let meta = json!({
        "episode": id,
        "agent": task.agent,
        "model": task.model,
        "harness": task.harness,
        "change": task.change,
        "parent": parent,
        "declared_paths": paths,
        "started_at": started_at,
        "sharp_version": env!("CARGO_PKG_VERSION"),
    });
    let links = json!({
        "sibling": [],
        "retry_of": null,
        "replay_of": null,
        "superseded_by": null,
    });
    let mut event = Map::new();
    event.insert("kind".into(), json!("start"));
    event.insert("time".into(), json!(started_at));
    event.insert("by".into(), json!(actor()));
    event.insert("paths".into(), json!(paths));
    event.insert("parent".into(), json!(parent));
    let files = vec![
        ("meta.json".to_string(), serde_json::to_vec_pretty(&meta)?),
        ("links.json".to_string(), serde_json::to_vec_pretty(&links)?),
    ];
    let appended = append_episode(
        repo,
        &id,
        "start",
        &files,
        Some(&mut event),
        &format!("episode {id}: start\n\nEpisode: {id}\n"),
        true,
    )?;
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
    let appended = append_episode(
        repo,
        &id,
        "touch",
        &[],
        Some(&mut event),
        &format!("episode {id}: touch {}\n\nEpisode: {id}\n", paths.join(" ")),
        false,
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
    let status = opt(m, "status").unwrap_or_else(|| "completed".into());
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
            "status": status,
            "promoted": promoted,
            "promoted_carries_episode": null,
            "reads": task.reads,
            "paths": task.paths,
        }));
    }
    let mut promoted_episode: Option<String> = None;
    if let Some(c) = promoted {
        let commit = gitlib::read_commit(repo, c)?;
        promoted_episode = commit
            .trailers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Episode"))
            .map(|(_, v)| v.clone());
    }
    let mut event = Map::new();
    event.insert("kind".into(), json!("finish"));
    event.insert("time".into(), json!(now_rfc3339()));
    event.insert("by".into(), json!(actor()));
    event.insert("status".into(), json!(status));
    event.insert("promoted".into(), json!(promoted));
    event.insert("promoted_episode".into(), json!(promoted_episode));
    event.insert("reads".into(), json!(task.reads));
    event.insert("paths".into(), json!(task.paths));
    let appended = append_episode(
        repo,
        &id,
        "finish",
        &[],
        Some(&mut event),
        &format!("episode {id}: finish {status}\n\nEpisode: {id}\n"),
        false,
    )?;
    clear_current(repo)?;
    Ok(json!({
        "episode": id,
        "ref": appended.reference,
        "commit": appended.commit,
        "event": appended.event,
        "status": status,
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
    let meta = episode_file(repo, id, "meta.json")?;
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
    let path = event_path(seq);
    let refname = episode_ref(id)?;
    let tip = gitlib::ref_target(repo, &refname)?
        .ok_or_else(|| SharpError::RefNotFound(format!("episode {id} ({refname})")))?;
    let tree = gitlib::read_commit(repo, tip)?.tree;
    let entry = gitlib::tree_lookup(repo, tree, &path)?
        .filter(|e| e.mode != "040000")
        .ok_or_else(|| SharpError::ObjectNotFound(format!("episode {id} has no {path}")))?;
    let old: Value =
        serde_json::from_slice(&gitlib::read_blob(repo, entry.id)?).unwrap_or(Value::Null);
    if old.get("kind").and_then(Value::as_str) == Some("redaction") {
        return Err(SharpError::Refused(format!(
            "{path} is already a redaction"
        )));
    }
    let record = json!({
        "seq": seq,
        "kind": "redaction",
        "time": now_rfc3339(),
        "by": actor(),
        "reason": opt(m, "reason"),
        "redacted_kind": old.get("kind").cloned().unwrap_or(Value::Null),
        "redacted_time": old.get("time").cloned().unwrap_or(Value::Null),
    });
    let files = vec![(path.clone(), serde_json::to_vec_pretty(&record)?)];
    let appended = append_episode(
        repo,
        id,
        "redact",
        &files,
        None,
        &format!("episode {id}: redact {path}\n\nEpisode: {id}\n"),
        false,
    )?;
    Ok(json!({
        "episode": id,
        "ref": appended.reference,
        "commit": appended.commit,
        "tree": appended.tree,
        "event": path,
        "previous_blob": entry.id,
        "redaction": record,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_seq_parses_every_spelling() {
        assert_eq!(parse_event_seq("0003").unwrap(), 3);
        assert_eq!(parse_event_seq("3").unwrap(), 3);
        assert_eq!(parse_event_seq("events/0003.json").unwrap(), 3);
        assert!(parse_event_seq("0").is_err());
        assert!(parse_event_seq("meta.json").is_err());
        assert_eq!(event_path(12), "events/0012.json");
    }

    #[test]
    fn episode_ref_validates_ids() {
        assert_eq!(
            episode_ref("abc-1_2.3").unwrap(),
            "refs/sharp/episodes/abc-1_2.3"
        );
        assert!(episode_ref("").is_err());
        assert!(episode_ref("a/b").is_err());
        assert!(episode_ref(".hidden").is_err());
        assert!(episode_ref("x.lock").is_err());
    }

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
