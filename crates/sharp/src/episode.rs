//! The episode library: the full provenance model under
//! `refs/sharp/episodes/<id>` (`docs/git-backed-design.md` §9,
//! `docs/agent-harness-integration.md`).
//!
//! An episode is an append-only tree on its own ref:
//!
//! ```text
//! meta.json              agent, model, harness, tool versions, decoding params,
//!                        change, parent commit, declared paths
//! events/0001.json       start, touch, the seven artifact kinds, finish, redaction
//! links.json             sibling, retry_of, replay_of, superseded_by
//! artifacts/<blob-id>    the bytes of every blob-backed artifact
//! ```
//!
//! Every write is one commit built with the tree editor, parented on the
//! previous tip and moved by compare-and-swap. The edit is recomputed from the
//! new tip after a lost swap, so the event number, the finish guard and the
//! link check always see the tip they commit on.
//!
//! `sharp task` drives [`open`] and [`finish`]. A harness calls the rest
//! directly: [`add_artifact_inline`], [`add_artifact`], [`link`], [`read`],
//! [`artifact_payload`] and [`replay_inputs`].

use serde_json::{json, Map, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::ops::{self, RefMove};

/// Prefix of every episode ref (§4).
pub const EPISODES_PREFIX: &str = "refs/sharp/episodes/";

/// Directory of the episode tree that holds blob-backed artifacts.
pub const ARTIFACTS_DIR: &str = "artifacts";

/// How many times a write retries a lost compare-and-swap.
const CAS_RETRIES: usize = 8;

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
pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Who runs the verb, from the same variables `gitlib::write_commit` uses.
pub(crate) fn actor() -> String {
    std::env::var("SHARP_AUTHOR_NAME").unwrap_or_else(|_| "sharp".to_string())
}

pub(crate) fn event_path(seq: u32) -> String {
    format!("events/{seq:04}.json")
}

/// Parse `0003`, `3` or `events/0003.json` into a sequence number.
pub(crate) fn parse_event_seq(text: &str) -> Result<u32, SharpError> {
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

// ── The model ───────────────────────────────────────────────────────────────

/// The seven artifact kinds. `Prompt` and `Context` are the replay inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactKind {
    Prompt,
    Context,
    ToolCall,
    ToolResult,
    IntermediatePatch,
    Validation,
    Judge,
}

impl ArtifactKind {
    pub const ALL: [ArtifactKind; 7] = [
        ArtifactKind::Prompt,
        ArtifactKind::Context,
        ArtifactKind::ToolCall,
        ArtifactKind::ToolResult,
        ArtifactKind::IntermediatePatch,
        ArtifactKind::Validation,
        ArtifactKind::Judge,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactKind::Prompt => "prompt",
            ArtifactKind::Context => "context",
            ArtifactKind::ToolCall => "tool_call",
            ArtifactKind::ToolResult => "tool_result",
            ArtifactKind::IntermediatePatch => "intermediate_patch",
            ArtifactKind::Validation => "validation",
            ArtifactKind::Judge => "judge",
        }
    }

    pub fn parse(s: &str) -> Result<Self, SharpError> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| SharpError::InvalidArtifact(format!("unknown artifact kind {s:?}")))
    }
}

/// A terminal status. There is no "started" variant, so an episode cannot be
/// finished into a non-terminal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeStatus {
    Completed,
    Failed,
    Abandoned,
}

impl EpisodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EpisodeStatus::Completed => "completed",
            EpisodeStatus::Failed => "failed",
            EpisodeStatus::Abandoned => "abandoned",
        }
    }

    pub fn parse(s: &str) -> Result<Self, SharpError> {
        match s {
            "completed" => Ok(EpisodeStatus::Completed),
            "failed" => Ok(EpisodeStatus::Failed),
            "abandoned" => Ok(EpisodeStatus::Abandoned),
            other => Err(SharpError::Usage(format!(
                "status {other:?} is not completed, failed or abandoned"
            ))),
        }
    }
}

/// A lineage edge, stored in the `from` episode's `links.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkRelation {
    /// A set: an episode has any number of siblings.
    Sibling,
    /// One value: the attempt this one retries.
    RetryOf,
    /// One value: the episode this one replays.
    ReplayOf,
    /// One value: the episode that won over this one.
    SupersededBy,
}

impl LinkRelation {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkRelation::Sibling => "sibling",
            LinkRelation::RetryOf => "retry_of",
            LinkRelation::ReplayOf => "replay_of",
            LinkRelation::SupersededBy => "superseded_by",
        }
    }
}

/// Who ran the episode and from where: the fields of `meta.json` a replay
/// reuses or overrides.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Provenance {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub change: Option<String>,
    /// The commit the episode starts from.
    #[serde(default)]
    pub parent: Option<ObjectId>,
    /// Declared paths (§12).
    #[serde(default, rename = "declared_paths")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub tool_versions: Value,
    #[serde(default)]
    pub decoding_params: Value,
}

/// An artifact's content: inline JSON, or bytes in a git blob.
#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Inline(Value),
    Blob(Vec<u8>),
}

/// One episode as its ref's tip holds it.
#[derive(Debug, Clone)]
pub struct Episode {
    pub id: String,
    pub tip: ObjectId,
    pub provenance: Provenance,
    pub meta: Value,
    /// Every event, in `seq` order.
    pub events: Vec<Value>,
    pub links: Value,
}

impl Episode {
    /// The finish event, also when it was redacted.
    fn finish_event(&self) -> Option<&Value> {
        self.events.last().filter(|e| is_finish(e))
    }

    /// Whether the episode has a finish event.
    pub fn finished(&self) -> bool {
        self.finish_event().is_some()
    }

    /// The terminal status, or `None` while the episode is open or when its
    /// finish event was redacted.
    pub fn status(&self) -> Option<&str> {
        self.finish_event()?.get("status")?.as_str()
    }
}

/// What one write to an episode produced.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Appended {
    pub episode: String,
    pub reference: String,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub parent: Option<ObjectId>,
    /// The event file written, when the write appended one.
    pub event: Option<String>,
}

// ── Writing ─────────────────────────────────────────────────────────────────

/// One commit's worth of change to an episode tree.
#[derive(Default)]
pub(crate) struct Edit {
    /// Files to upsert, bytes not yet written.
    pub files: Vec<(String, Vec<u8>)>,
    /// Blobs already in the object store to upsert.
    pub blobs: Vec<(String, ObjectId)>,
    pub removals: Vec<String>,
    /// The event file this edit appends, for the caller's output.
    pub event: Option<String>,
}

/// Write one commit on an episode ref. `edit` sees the base tree (`None`
/// when `create` and the ref is absent) and returns the change, or `None`
/// for no change, in which case nothing is written. A lost compare-and-swap
/// re-runs `edit` on the new tip. The ref move is logged (§8.1).
pub(crate) fn update_episode<F>(
    repo: &Repo,
    id: &str,
    verb: &str,
    message: &str,
    create: bool,
    mut edit: F,
) -> Result<Option<Appended>, SharpError>
where
    F: FnMut(Option<ObjectId>) -> Result<Option<Edit>, SharpError>,
{
    let refname = episode_ref(id)?;
    let mut last_err = None;
    for _ in 0..CAS_RETRIES {
        let tip = gitlib::ref_target(repo, &refname)?;
        let base_tree = match (tip, create) {
            (Some(_), true) => {
                return Err(SharpError::Refused(format!(
                    "episode {id} already exists at {refname}"
                )));
            }
            (Some(t), false) => Some(gitlib::read_commit(repo, t)?.tree),
            (None, true) => None,
            (None, false) => {
                return Err(SharpError::RefNotFound(format!("episode {id} ({refname})")));
            }
        };
        let Some(change) = edit(base_tree)? else {
            return Ok(None);
        };
        let mut upserts: Vec<(String, String, ObjectId)> = Vec::new();
        for (path, bytes) in &change.files {
            let blob = gitlib::write_blob(repo, bytes)?;
            upserts.push((path.clone(), "100644".to_string(), blob));
        }
        for (path, blob) in &change.blobs {
            upserts.push((path.clone(), "100644".to_string(), *blob));
        }
        let tree = gitlib::edit_tree(repo, base_tree, &upserts, &change.removals)?;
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
                return Ok(Some(Appended {
                    episode: id.to_string(),
                    reference: refname,
                    commit,
                    tree,
                    parent: tip,
                    event: change.event,
                }));
            }
            Err(e @ SharpError::RefCasFailed { .. }) => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| SharpError::Git("episode append failed".into())))
}

/// Append one event, numbered one past the highest event on the tip. Refuses
/// when the tip already holds a finish event: an episode is immutable after
/// finish, apart from redaction and links. `extra` files and blobs land in
/// the same commit.
pub(crate) fn append_event(
    repo: &Repo,
    id: &str,
    verb: &str,
    message: &str,
    create: bool,
    event: Map<String, Value>,
    extra: Edit,
) -> Result<Appended, SharpError> {
    let appended = update_episode(repo, id, verb, message, create, |base| {
        let seq = match base {
            Some(t) => match last_event(repo, t)? {
                Some((_, last)) if is_finish(&last) => {
                    return Err(SharpError::Refused(format!(
                        "episode {id} is finished; it takes no more events"
                    )));
                }
                Some((n, _)) => n + 1,
                None => 1,
            },
            None => 1,
        };
        let mut ev = event.clone();
        ev.insert("seq".into(), json!(seq));
        let path = event_path(seq);
        let mut files = extra.files.clone();
        files.push((path.clone(), serde_json::to_vec_pretty(&Value::Object(ev))?));
        Ok(Some(Edit {
            files,
            blobs: extra.blobs.clone(),
            removals: extra.removals.clone(),
            event: Some(path),
        }))
    })?;
    Ok(appended.expect("append_event always edits"))
}

/// Open an episode with a new id: `meta.json`, empty `links.json`, and the
/// start event as `events/0001.json`.
pub fn open(repo: &Repo, provenance: &Provenance) -> Result<(String, Appended), SharpError> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let started_at = now_rfc3339();
    let mut meta = serde_json::to_value(provenance)?;
    let m = meta.as_object_mut().expect("Provenance is an object");
    m.insert("episode".into(), json!(id));
    m.insert("started_at".into(), json!(started_at));
    m.insert("sharp_version".into(), json!(env!("CARGO_PKG_VERSION")));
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
    event.insert("paths".into(), json!(provenance.paths));
    event.insert("parent".into(), json!(provenance.parent));
    let extra = Edit {
        files: vec![
            ("meta.json".to_string(), serde_json::to_vec_pretty(&meta)?),
            ("links.json".to_string(), serde_json::to_vec_pretty(&links)?),
        ],
        ..Edit::default()
    };
    let appended = append_event(
        repo,
        &id,
        "start",
        &format!("episode {id}: start\n\nEpisode: {id}\n"),
        true,
        event,
        extra,
    )?;
    Ok((id, appended))
}

fn artifact_event(kind: ArtifactKind) -> Map<String, Value> {
    let mut event = Map::new();
    event.insert("kind".into(), json!(kind.as_str()));
    event.insert("time".into(), json!(now_rfc3339()));
    event.insert("by".into(), json!(actor()));
    event
}

/// Append an artifact whose content is inline JSON in the event.
pub fn add_artifact_inline(
    repo: &Repo,
    id: &str,
    kind: ArtifactKind,
    inline: Value,
) -> Result<Appended, SharpError> {
    let mut event = artifact_event(kind);
    event.insert("inline".into(), inline);
    append_event(
        repo,
        id,
        kind.as_str(),
        &format!("episode {id}: {}\n\nEpisode: {id}\n", kind.as_str()),
        false,
        event,
        Edit::default(),
    )
}

/// Append an artifact whose content is a git blob. The blob is kept under
/// `artifacts/<blob-id>`, so identical bytes are stored once and stay
/// reachable from the ref. The event names it in `content_ref`.
pub fn add_artifact(
    repo: &Repo,
    id: &str,
    kind: ArtifactKind,
    data: &[u8],
) -> Result<Appended, SharpError> {
    let blob = gitlib::write_blob(repo, data)?;
    let mut event = artifact_event(kind);
    event.insert("content_ref".into(), json!(blob));
    event.insert("size".into(), json!(data.len()));
    let extra = Edit {
        blobs: vec![(format!("{ARTIFACTS_DIR}/{blob}"), blob)],
        ..Edit::default()
    };
    append_event(
        repo,
        id,
        kind.as_str(),
        &format!("episode {id}: {}\n\nEpisode: {id}\n", kind.as_str()),
        false,
        event,
        extra,
    )
}

/// The `Episode:` trailer of a commit, the link from a promoted commit back
/// to its episode.
pub fn promoted_episode(repo: &Repo, commit: ObjectId) -> Result<Option<String>, SharpError> {
    Ok(gitlib::read_commit(repo, commit)?
        .trailers
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Episode"))
        .map(|(_, v)| v))
}

/// Append the finish event. Refuses a second finish. `extra` fields are
/// merged into the event; `sharp task` passes the read set there.
/// `promoted_episode` is the `Episode:` trailer of the promoted commit.
pub fn finish(
    repo: &Repo,
    id: &str,
    status: EpisodeStatus,
    promoted: Option<ObjectId>,
    extra: Map<String, Value>,
) -> Result<Appended, SharpError> {
    let promoted_episode = match promoted {
        Some(c) => promoted_episode(repo, c)?,
        None => None,
    };
    let mut event = extra;
    event.insert("kind".into(), json!("finish"));
    event.insert("time".into(), json!(now_rfc3339()));
    event.insert("by".into(), json!(actor()));
    event.insert("status".into(), json!(status.as_str()));
    event.insert("promoted".into(), json!(promoted));
    event.insert("promoted_episode".into(), json!(promoted_episode));
    append_event(
        repo,
        id,
        "finish",
        &format!(
            "episode {id}: finish {}\n\nEpisode: {id}\n",
            status.as_str()
        ),
        false,
        event,
        Edit::default(),
    )
}

/// Record `from --relation--> to` in `from`'s `links.json`. Both episodes
/// must exist. Idempotent: an edge already present writes nothing and
/// returns `None`. A one-value relation that already names another episode
/// is refused. Links may be written after finish, because a winner is chosen
/// after its siblings finish.
pub fn link(
    repo: &Repo,
    from: &str,
    to: &str,
    relation: LinkRelation,
) -> Result<Option<Appended>, SharpError> {
    if from == to {
        return Err(SharpError::Refused(format!(
            "episode {from} cannot link to itself"
        )));
    }
    let to_ref = episode_ref(to)?;
    if gitlib::ref_target(repo, &to_ref)?.is_none() {
        return Err(SharpError::RefNotFound(format!("episode {to} ({to_ref})")));
    }
    let key = relation.as_str();
    update_episode(
        repo,
        from,
        "link",
        &format!("episode {from}: {key} {to}\n\nEpisode: {from}\n"),
        false,
        |base| {
            let tree = base.expect("link edits an existing episode");
            let mut links = match tree_json(repo, tree, "links.json")? {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            match relation {
                LinkRelation::Sibling => {
                    let set = links.entry(key).or_insert_with(|| json!([]));
                    let arr = set.as_array_mut().ok_or_else(|| {
                        SharpError::Git(format!("episode {from}: links.json sibling is not a list"))
                    })?;
                    if arr.iter().any(|v| v.as_str() == Some(to)) {
                        return Ok(None);
                    }
                    arr.push(json!(to));
                }
                _ => match links.get(key).and_then(Value::as_str) {
                    Some(existing) if existing == to => return Ok(None),
                    Some(existing) => {
                        return Err(SharpError::Refused(format!(
                            "episode {from} already has {key} {existing}"
                        )));
                    }
                    None => {
                        links.insert(key.into(), json!(to));
                    }
                },
            }
            Ok(Some(Edit {
                files: vec![(
                    "links.json".to_string(),
                    serde_json::to_vec_pretty(&Value::Object(links))?,
                )],
                ..Edit::default()
            }))
        },
    )
}

/// What [`redact`] wrote.
#[derive(Debug, Clone)]
pub struct Redacted {
    pub appended: Appended,
    /// The event blob the redaction replaced. Earlier commits still reach it.
    pub previous_blob: ObjectId,
    /// The `artifacts/<blob-id>` path removed from the tip, when the redacted
    /// event was the last one to name that blob.
    pub removed_artifact: Option<String>,
    pub record: Value,
}

/// Replace event `seq` with a redaction record in a new commit. A
/// blob-backed artifact's content leaves the tip too, unless another event
/// still names the same blob. The ref's history is the audit trail. Allowed
/// after finish. Refuses an event that is already a redaction.
pub fn redact(
    repo: &Repo,
    id: &str,
    seq: u32,
    reason: Option<String>,
) -> Result<Redacted, SharpError> {
    let path = event_path(seq);
    let time = now_rfc3339();
    let mut out: Option<(ObjectId, Option<String>, Value)> = None;
    let appended = update_episode(
        repo,
        id,
        "redact",
        &format!("episode {id}: redact {path}\n\nEpisode: {id}\n"),
        false,
        |base| {
            let tree = base.expect("redact edits an existing episode");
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
                "time": time,
                "by": actor(),
                "reason": reason,
                "redacted_kind": old.get("kind").cloned().unwrap_or(Value::Null),
                "redacted_time": old.get("time").cloned().unwrap_or(Value::Null),
            });
            let mut removals = Vec::new();
            if let Some(blob) = old.get("content_ref").and_then(Value::as_str) {
                let others = read_events(repo, tree)?
                    .into_iter()
                    .filter(|e| e.get("seq").and_then(Value::as_u64) != Some(u64::from(seq)))
                    .any(|e| e.get("content_ref").and_then(Value::as_str) == Some(blob));
                if !others {
                    removals.push(format!("{ARTIFACTS_DIR}/{blob}"));
                }
            }
            out = Some((entry.id, removals.first().cloned(), record.clone()));
            Ok(Some(Edit {
                files: vec![(path.clone(), serde_json::to_vec_pretty(&record)?)],
                removals,
                event: Some(path.clone()),
                ..Edit::default()
            }))
        },
    )?
    .expect("redact always edits");
    let (previous_blob, removed_artifact, record) = out.expect("the edit ran");
    Ok(Redacted {
        appended,
        previous_blob,
        removed_artifact,
        record,
    })
}

// ── Reading ─────────────────────────────────────────────────────────────────

fn is_finish(event: &Value) -> bool {
    let kind = event.get("kind").and_then(Value::as_str);
    kind == Some("finish")
        || (kind == Some("redaction")
            && event.get("redacted_kind").and_then(Value::as_str) == Some("finish"))
}

/// The `events/` entries of an episode tree with their numbers, unsorted.
fn event_entries(repo: &Repo, tree: ObjectId) -> Result<Vec<(u32, ObjectId)>, SharpError> {
    let Some(dir) = gitlib::tree_lookup(repo, tree, "events")? else {
        return Ok(Vec::new());
    };
    if dir.mode != "040000" {
        return Ok(Vec::new());
    }
    Ok(gitlib::read_tree_shallow(repo, dir.id)?
        .into_iter()
        .filter_map(|e| parse_event_seq(&e.path).ok().map(|n| (n, e.id)))
        .collect())
}

/// The highest-numbered event and its number. Reads one blob.
fn last_event(repo: &Repo, tree: ObjectId) -> Result<Option<(u32, Value)>, SharpError> {
    match event_entries(repo, tree)?
        .into_iter()
        .max_by_key(|(n, _)| *n)
    {
        Some((n, blob)) => Ok(Some((
            n,
            serde_json::from_slice(&gitlib::read_blob(repo, blob)?)?,
        ))),
        None => Ok(None),
    }
}

/// Parse one JSON file of a tree, or `None` when absent. A file that is not
/// JSON reads as a string.
pub(crate) fn tree_json(
    repo: &Repo,
    tree: ObjectId,
    path: &str,
) -> Result<Option<Value>, SharpError> {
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

/// Every event of an episode tree, ordered by the number in its file name.
pub(crate) fn read_events(repo: &Repo, tree: ObjectId) -> Result<Vec<Value>, SharpError> {
    let mut entries = event_entries(repo, tree)?;
    entries.sort_by_key(|(n, _)| *n);
    entries
        .into_iter()
        .map(|(_, blob)| Ok(serde_json::from_slice(&gitlib::read_blob(repo, blob)?)?))
        .collect()
}

/// Read one JSON file of an episode's tip, or `None` when the episode or the
/// file is absent.
pub fn episode_file(repo: &Repo, id: &str, path: &str) -> Result<Option<Value>, SharpError> {
    let refname = episode_ref(id)?;
    let Some(tip) = gitlib::ref_target(repo, &refname)? else {
        return Ok(None);
    };
    let tree = gitlib::read_commit(repo, tip)?.tree;
    tree_json(repo, tree, path)
}

/// Read an episode: provenance, events in `seq` order, and links.
pub fn read(repo: &Repo, id: &str) -> Result<Episode, SharpError> {
    let refname = episode_ref(id)?;
    let tip = gitlib::ref_target(repo, &refname)?
        .ok_or_else(|| SharpError::RefNotFound(format!("episode {id} ({refname})")))?;
    let tree = gitlib::read_commit(repo, tip)?.tree;
    let meta = tree_json(repo, tree, "meta.json")?.unwrap_or(Value::Null);
    let provenance = serde_json::from_value(meta.clone()).unwrap_or_default();
    Ok(Episode {
        id: id.to_string(),
        tip,
        provenance,
        meta,
        events: read_events(repo, tree)?,
        links: tree_json(repo, tree, "links.json")?.unwrap_or(Value::Null),
    })
}

/// The content of an artifact event. Refuses an event that holds both
/// `inline` and `content_ref`, or neither.
pub fn artifact_payload(repo: &Repo, event: &Value) -> Result<Payload, SharpError> {
    match (event.get("inline"), event.get("content_ref")) {
        (Some(v), None) => Ok(Payload::Inline(v.clone())),
        (None, Some(r)) => {
            let hex = r.as_str().ok_or_else(|| {
                SharpError::InvalidArtifact(format!("content_ref {r} is not a blob id"))
            })?;
            let id = ObjectId::from_hex(hex)
                .map_err(|_| SharpError::InvalidArtifact(format!("content_ref {hex:?}")))?;
            Ok(Payload::Blob(gitlib::read_blob(repo, id)?))
        }
        _ => Err(SharpError::InvalidArtifact(format!(
            "event {} must hold exactly one of inline and content_ref",
            event.get("seq").unwrap_or(&Value::Null)
        ))),
    }
}

/// The replay inputs of an episode: its `prompt` and `context` artifacts, in
/// `seq` order, with their content. Redacted inputs are left out.
pub fn replay_inputs(repo: &Repo, id: &str) -> Result<Vec<(ArtifactKind, Payload)>, SharpError> {
    let episode = read(repo, id)?;
    let mut out = Vec::new();
    for event in &episode.events {
        let kind = match event.get("kind").and_then(Value::as_str) {
            Some("prompt") => ArtifactKind::Prompt,
            Some("context") => ArtifactKind::Context,
            _ => continue,
        };
        out.push((kind, artifact_payload(repo, event)?));
    }
    Ok(out)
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
    fn artifact_kinds_round_trip() {
        for k in ArtifactKind::ALL {
            assert_eq!(ArtifactKind::parse(k.as_str()).unwrap(), k);
        }
        assert!(matches!(
            ArtifactKind::parse("nope"),
            Err(SharpError::InvalidArtifact(_))
        ));
        assert!(EpisodeStatus::parse("started").is_err());
    }
}
