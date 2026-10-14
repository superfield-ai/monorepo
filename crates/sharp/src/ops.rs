//! The operation log and `undo` (`docs/git-backed-design.md` §8.1).
//!
//! Every verb that moves a ref calls [`record`]. The log lives at
//! `refs/sharp/ops`: a linear chain of commits. Each commit's tree holds one
//! file, `ops/<seq>.json`, naming the refs moved, each with its id before and
//! after, the verb and the episode. `seq` is zero-padded and grows by one per
//! commit, so the newest file name is also the length of the log. The ref
//! moves by compare-and-swap like any other; `record` retries when another
//! writer got there first.
//!
//! `undo` reverses the last operation, or every operation of an episode newest
//! first, by moving each ref from its after-id back to its before-id with the
//! after-id as the expected value. Any ref that moved since fails the whole
//! verb with exit 3, naming the ref. The undo is itself an operation on the
//! log, so an undo can be undone.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::task;

/// The ref that holds the operation log.
pub const OPS_REF: &str = "refs/sharp/ops";

/// Width of the zero-padded sequence number in `ops/<seq>.json`.
const SEQ_WIDTH: usize = 8;

/// How many times `record` retries a lost compare-and-swap on the log ref.
const RECORD_RETRIES: usize = 16;

/// Projection invalidation hook. `undo` calls it once per moved ref after the
/// ref is back. The integrator points it at the projection module's
/// invalidation function once that exists; until then it is `None`.
const PROJECTION_INVALIDATE: Option<fn(&Repo, &str) -> Result<(), SharpError>> = None;

/// One ref move inside an operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RefMove {
    pub name: String,
    pub before: Option<ObjectId>,
    pub after: Option<ObjectId>,
}

/// One operation as stored in `ops/<seq>.json`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Operation {
    pub seq: u64,
    pub verb: String,
    #[serde(default)]
    pub episode: Option<String>,
    /// Unix seconds when the operation was logged.
    pub time: i64,
    pub moves: Vec<RefMove>,
    /// For an `undo`: the sequence numbers it reversed, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undoes: Vec<u64>,
}

/// An operation plus the log commit that holds it.
#[derive(Debug, Clone)]
pub struct LoggedOperation {
    pub commit: ObjectId,
    pub op: Operation,
}

fn seq_path(seq: u64) -> String {
    format!("ops/{seq:0width$}.json", width = SEQ_WIDTH)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Read the operation held by one log commit.
pub fn read_operation(repo: &Repo, commit: ObjectId) -> Result<LoggedOperation, SharpError> {
    let c = gitlib::read_commit(repo, commit)?;
    let entry = gitlib::read_tree(repo, c.tree)?
        .into_iter()
        .find(|e| e.path.starts_with("ops/") && e.path.ends_with(".json"))
        .ok_or_else(|| SharpError::Git(format!("ops commit {commit} holds no ops/*.json")))?;
    let bytes = gitlib::read_blob(repo, entry.id)?;
    let op: Operation = serde_json::from_slice(&bytes)?;
    Ok(LoggedOperation { commit, op })
}

/// Walk the log from its tip, newest first. Stops after `limit` entries when
/// one is given.
pub fn history(repo: &Repo, limit: Option<usize>) -> Result<Vec<LoggedOperation>, SharpError> {
    let mut out = Vec::new();
    let mut cur = gitlib::ref_target(repo, OPS_REF)?;
    while let Some(id) = cur {
        if limit.is_some_and(|n| out.len() >= n) {
            break;
        }
        let logged = read_operation(repo, id)?;
        cur = gitlib::read_commit(repo, id)?.parents.first().copied();
        out.push(logged);
    }
    Ok(out)
}

/// Build and commit one operation on top of `tip`, then move the log ref by
/// compare-and-swap. Returns the new log commit.
fn append(
    repo: &Repo,
    tip: Option<ObjectId>,
    verb: &str,
    moves: &[RefMove],
    episode: Option<&str>,
    undoes: &[u64],
) -> Result<(ObjectId, u64), SharpError> {
    let seq = match tip {
        Some(id) => read_operation(repo, id)?.op.seq + 1,
        None => 1,
    };
    let op = Operation {
        seq,
        verb: verb.to_string(),
        episode: episode.map(str::to_string),
        time: now(),
        moves: moves.to_vec(),
        undoes: undoes.to_vec(),
    };
    let blob = gitlib::write_blob(repo, &serde_json::to_vec_pretty(&op)?)?;
    let tree = gitlib::edit_tree(repo, None, &[(seq_path(seq), "100644".into(), blob)], &[])?;
    let parents: Vec<ObjectId> = tip.into_iter().collect();
    let mut message = format!("op {seq}: {verb}");
    for m in moves {
        message.push_str(&format!(
            "\n{} {} -> {}",
            m.name,
            m.before.map(|i| i.to_string()).unwrap_or_else(|| "<absent>".into()),
            m.after.map(|i| i.to_string()).unwrap_or_else(|| "<absent>".into()),
        ));
    }
    message.push('\n');
    let commit = gitlib::write_commit(repo, tree, &parents, &message)?;
    gitlib::update_ref_cas(repo, OPS_REF, commit, tip, &format!("op {seq}: {verb}"))?;
    Ok((commit, seq))
}

fn record_with(
    repo: &Repo,
    verb: &str,
    moves: &[RefMove],
    episode: Option<&str>,
    undoes: &[u64],
) -> Result<(ObjectId, u64), SharpError> {
    if moves.is_empty() {
        return Err(SharpError::Usage(format!(
            "ops::record({verb}) called with no ref moves"
        )));
    }
    for m in moves {
        if m.name.is_empty() {
            return Err(SharpError::Usage("a ref move has an empty ref name".into()));
        }
        if m.before.is_none() && m.after.is_none() {
            return Err(SharpError::Usage(format!(
                "ref move for {} has neither a before nor an after id",
                m.name
            )));
        }
    }
    let mut last_err = None;
    for _ in 0..RECORD_RETRIES {
        let tip = gitlib::ref_target(repo, OPS_REF)?;
        match append(repo, tip, verb, moves, episode, undoes) {
            Ok(done) => return Ok(done),
            Err(e @ SharpError::RefCasFailed { .. }) => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| SharpError::Git("ops: retries exhausted".into())))
}

/// Append one operation to the log (§8.1). Called after the ref moves have
/// been applied by compare-and-swap. Retries a lost compare-and-swap on the
/// log ref itself, since the moves it describes already happened.
pub fn record(
    repo: &Repo,
    verb: &str,
    moves: &[RefMove],
    episode: Option<&str>,
) -> Result<(), SharpError> {
    record_with(repo, verb, moves, episode, &[]).map(|_| ())
}

/// Reverse one logged operation: every move, last first, goes from its
/// after-id back to its before-id with the after-id as the expected value.
/// Returns the reverse moves, in the order applied.
fn reverse(repo: &Repo, op: &Operation) -> Result<Vec<RefMove>, SharpError> {
    let mut reversed = Vec::with_capacity(op.moves.len());
    let log = format!("undo op {} ({})", op.seq, op.verb);
    for m in op.moves.iter().rev() {
        match (m.before, m.after) {
            (Some(before), Some(after)) => {
                gitlib::update_ref_cas(repo, &m.name, before, Some(after), &log)?;
            }
            (None, Some(after)) => {
                gitlib::delete_ref_cas(repo, &m.name, after)?;
            }
            (Some(before), None) => {
                gitlib::update_ref_cas(repo, &m.name, before, None, &log)?;
            }
            (None, None) => {}
        }
        reversed.push(RefMove {
            name: m.name.clone(),
            before: m.after,
            after: m.before,
        });
    }
    Ok(reversed)
}

pub fn command() -> Command {
    Command::new("undo")
        .about("Reverse the last operation, or every operation of an episode (§8.1)")
        .arg(
            Arg::new("episode")
                .long("episode")
                .value_name("ID")
                .help("Reverse every operation this episode performed, newest first"),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let episode = matches.get_one::<String>("episode");
    let log = history(repo, None)?;
    // An operation a newer undo already reversed is not applied any more, so
    // it is skipped. Undoing an undo (a redo) is still possible without
    // `--episode`, since the undo itself is the newest applied operation.
    let already_undone: std::collections::BTreeSet<u64> =
        log.iter().flat_map(|l| l.op.undoes.iter().copied()).collect();
    let applied = log.iter().filter(|l| !already_undone.contains(&l.op.seq));
    let targets: Vec<&LoggedOperation> = match episode {
        Some(id) => applied
            .filter(|l| l.op.verb != "undo" && l.op.episode.as_deref() == Some(id.as_str()))
            .collect(),
        None => applied.take(1).collect(),
    };
    if targets.is_empty() {
        return Err(SharpError::Refused(match episode {
            Some(id) => format!("no operation in {OPS_REF} belongs to episode {id}"),
            None => format!("nothing to undo: {OPS_REF} is empty"),
        }));
    }

    let mut moves = Vec::new();
    let mut undone = Vec::new();
    for t in &targets {
        moves.extend(reverse(repo, &t.op)?);
        undone.push(t.op.seq);
    }

    let open_episode = task::load_current(repo)?.map(|t| t.episode);
    let (commit, seq) = record_with(repo, "undo", &moves, open_episode.as_deref(), &undone)?;

    let mut invalidated = Vec::new();
    if let Some(f) = PROJECTION_INVALIDATE {
        for m in &moves {
            f(repo, &m.name)?;
            invalidated.push(m.name.clone());
        }
    }

    Ok(json!({
        "undone": targets.iter().map(|t| json!({
            "seq": t.op.seq,
            "verb": t.op.verb,
            "episode": t.op.episode,
            "commit": t.commit,
        })).collect::<Vec<_>>(),
        "moves": moves,
        "op": { "seq": seq, "commit": commit, "ref": OPS_REF },
        "invalidated": invalidated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_paths_are_zero_padded() {
        assert_eq!(seq_path(1), "ops/00000001.json");
        assert_eq!(seq_path(123456789), "ops/123456789.json");
    }

    #[test]
    fn operation_round_trips() {
        let op = Operation {
            seq: 7,
            verb: "land".into(),
            episode: Some("ep".into()),
            time: 1,
            moves: vec![RefMove {
                name: "refs/heads/main".into(),
                before: None,
                after: "0000000000000000000000000000000000000001".parse().ok(),
            }],
            undoes: vec![],
        };
        let text = serde_json::to_string(&op).unwrap();
        assert!(!text.contains("undoes"));
        let back: Operation = serde_json::from_str(&text).unwrap();
        assert_eq!(back.seq, 7);
        assert_eq!(back.moves, op.moves);
    }
}
