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
//! `undo` reverses the last applied operation, or every applied operation of
//! an episode newest first, by moving each ref from its after-id back to its
//! before-id with the after-id as the expected value. All the moves go in one
//! ref transaction, so an undo happens whole or not at all. A ref that moved
//! since is a refusal (exit 2) naming every such ref, found before anything
//! is touched; a ref that moves in the instant between that check and the
//! transaction is a lost compare-and-swap (exit 3). The undo is itself an
//! operation on the log, so an undo can be undone. Operations that only
//! append to an episode's record (`task start|touch|finish`) are logged but
//! never undone: the record is append-only and is what makes a reversed run
//! labelled data instead of lost work.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, RefChange, Repo};
use crate::task::{self, EPISODES_PREFIX};

/// The ref that holds the operation log.
pub const OPS_REF: &str = "refs/sharp/ops";

/// Width of the zero-padded sequence number in `ops/<seq>.json`.
const SEQ_WIDTH: usize = 8;

/// How many times `record` retries a lost compare-and-swap on the log ref.
const RECORD_RETRIES: usize = 16;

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
            m.before
                .map(|i| i.to_string())
                .unwrap_or_else(|| "<absent>".into()),
            m.after
                .map(|i| i.to_string())
                .unwrap_or_else(|| "<absent>".into()),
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

/// The reverse moves of `ops`, newest operation first and each operation's
/// moves last first: every move goes from its after-id back to its before-id.
fn reverse_moves(ops: &[&LoggedOperation]) -> Vec<RefMove> {
    ops.iter()
        .flat_map(|l| l.op.moves.iter().rev())
        .map(|m| RefMove {
            name: m.name.clone(),
            before: m.after,
            after: m.before,
        })
        .collect()
}

/// Collapse reverse moves into one change per ref, in the order each ref is
/// first met. Consecutive moves of one ref must chain (the next move's
/// starting id is the previous move's ending id); a gap means something not
/// in these operations moved the ref in between, and the undo is refused
/// rather than silently discarding that move. A ref whose net change is
/// nothing is dropped.
fn collapse(moves: &[RefMove]) -> Result<Vec<RefChange>, SharpError> {
    let mut order: Vec<String> = Vec::new();
    let mut by_ref: std::collections::BTreeMap<String, RefChange> =
        std::collections::BTreeMap::new();
    for m in moves {
        match by_ref.get_mut(&m.name) {
            None => {
                order.push(m.name.clone());
                by_ref.insert(
                    m.name.clone(),
                    RefChange {
                        name: m.name.clone(),
                        expected: m.before,
                        new: m.after,
                    },
                );
            }
            Some(c) => {
                if c.new != m.before {
                    return Err(SharpError::Refused(format!(
                        "{}: an operation not being undone moved it from {} to {} between the undone operations",
                        m.name,
                        m.before.map(|i| i.to_string()).unwrap_or_else(|| "<absent>".into()),
                        c.new.map(|i| i.to_string()).unwrap_or_else(|| "<absent>".into()),
                    )));
                }
                c.new = m.after;
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|n| by_ref.remove(&n))
        .filter(|c| c.expected != c.new)
        .collect())
}

/// Check every ref still holds the id the undone operations left it at.
/// Lists every ref that moved since, so the caller learns all of them at once.
fn refuse_if_moved(repo: &Repo, changes: &[RefChange]) -> Result<(), SharpError> {
    let mut moved = Vec::new();
    for c in changes {
        let observed = gitlib::ref_target(repo, &c.name)?;
        if observed != c.expected {
            moved.push(format!(
                "{} is at {}, not {}",
                c.name,
                observed
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "<absent>".into()),
                c.expected
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "<absent>".into()),
            ));
        }
    }
    if moved.is_empty() {
        Ok(())
    } else {
        Err(SharpError::Refused(format!(
            "a ref moved since the operation being undone: {}",
            moved.join("; ")
        )))
    }
}

/// An operation that only appends to an episode's record (§9). The record
/// is append-only and is the labelled data a bad run leaves behind (§8.1),
/// so `undo` never reverses it, even though the move is logged.
fn is_episode_record(op: &Operation) -> bool {
    op.moves.iter().all(|m| m.name.starts_with(EPISODES_PREFIX))
}

/// The operations still in effect, newest first: one that a newer, itself
/// applied, undo reversed is not applied. An undo of an undo re-applies
/// what the inner undo reversed.
fn applied(log: &[LoggedOperation]) -> Vec<&LoggedOperation> {
    let mut undone = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for l in log {
        if undone.contains(&l.op.seq) {
            continue;
        }
        undone.extend(l.op.undoes.iter().copied());
        out.push(l);
    }
    out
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
    undo(
        repo,
        matches.get_one::<String>("episode").map(String::as_str),
    )
}

/// The library entry behind `undo`: reverse the last applied operation, or every one of `episode`.
pub fn undo(repo: &Repo, episode: Option<&str>) -> Result<Value, SharpError> {
    let log = history(repo, None)?;
    let applied = applied(&log)
        .into_iter()
        .filter(|l| !is_episode_record(&l.op));
    let targets: Vec<&LoggedOperation> = match episode {
        Some(id) => applied
            .filter(|l| l.op.verb != "undo" && l.op.episode.as_deref() == Some(id))
            .collect(),
        None => applied.take(1).collect(),
    };
    if targets.is_empty() {
        return Err(SharpError::Refused(match episode {
            Some(id) => format!("no applied operation in {OPS_REF} belongs to episode {id}"),
            None => format!("nothing to undo: {OPS_REF} holds no applied operation"),
        }));
    }
    reverse(repo, &targets)
}

/// Take one landing back: reverse the applied operation that moved a branch to `landed`, whatever Sharp logged
/// after it. A server needs this form, because [`undo`] reverses the last operation, and on a server that is
/// often another branch's projection. It is refused when any ref of the landing moved since, by a later landing
/// or by a plain git push that no operation names.
pub fn undo_landing(repo: &Repo, landed: ObjectId) -> Result<Value, SharpError> {
    let log = history(repo, None)?;
    let target = applied(&log)
        .into_iter()
        .find(|l| {
            l.op.verb == "land"
                && l.op
                    .moves
                    .iter()
                    .any(|m| m.after == Some(landed) && m.name.starts_with("refs/heads/"))
        })
        .ok_or_else(|| {
            SharpError::Refused(format!("no applied landing in {OPS_REF} made {landed}"))
        })?;
    reverse(repo, &[target])
}

/// Reverse `targets`, newest first, in one ref transaction, and log it.
fn reverse(repo: &Repo, targets: &[&LoggedOperation]) -> Result<Value, SharpError> {
    // Plan every reverse move, then apply them in one ref transaction so an
    // undo either happens whole or not at all. A ref that moved since is a
    // refusal (exit 2) found before anything is touched; a ref that moves
    // between that check and the transaction is a lost compare-and-swap
    // (exit 3). Nothing moves in either case.
    let moves = reverse_moves(targets);
    let undone: Vec<u64> = targets.iter().map(|t| t.op.seq).collect();
    let changes = collapse(&moves)?;
    refuse_if_moved(repo, &changes)?;
    let label = match targets {
        [one] => format!("undo op {} ({})", one.op.seq, one.op.verb),
        many => format!(
            "undo ops {}",
            many.iter()
                .map(|t| t.op.seq.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
    };
    gitlib::update_refs_cas(repo, &changes, &label)?;

    let open_episode = task::load_current(repo)?.map(|t| t.episode);
    let (commit, seq) = record_with(repo, "undo", &moves, open_episode.as_deref(), &undone)?;

    // Every projection that named a moved ref as target or branch is stale
    // now (§6.2): drop it so the next `projection` or `dilemma` recomputes.
    let mut invalidated = Vec::new();
    for m in &moves {
        invalidated.extend(crate::projection_git::invalidate(repo, &m.name)?);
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

    fn id(n: u8) -> ObjectId {
        format!("{n:040x}").parse().unwrap()
    }

    fn mv(name: &str, before: Option<ObjectId>, after: Option<ObjectId>) -> RefMove {
        RefMove {
            name: name.into(),
            before,
            after,
        }
    }

    fn logged(
        seq: u64,
        verb: &str,
        episode: Option<&str>,
        moves: Vec<RefMove>,
        undoes: Vec<u64>,
    ) -> LoggedOperation {
        LoggedOperation {
            commit: id(seq as u8),
            op: Operation {
                seq,
                verb: verb.into(),
                episode: episode.map(str::to_string),
                time: 0,
                moves,
                undoes,
            },
        }
    }

    #[test]
    fn collapse_chains_one_ref_and_refuses_a_gap() {
        // Reverse moves newest first: main 3->2 then main 2->1 collapse to
        // expected 3, new 1; a create then delete nets to nothing.
        let moves = vec![
            mv("refs/heads/main", Some(id(3)), Some(id(2))),
            mv("refs/heads/feat", Some(id(9)), None),
            mv("refs/heads/main", Some(id(2)), Some(id(1))),
            mv("refs/heads/feat", None, Some(id(9))),
        ];
        let changes = collapse(&moves).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "refs/heads/main");
        assert_eq!(
            (changes[0].expected, changes[0].new),
            (Some(id(3)), Some(id(1)))
        );

        let gap = vec![
            mv("refs/heads/main", Some(id(3)), Some(id(2))),
            mv("refs/heads/main", Some(id(7)), Some(id(1))),
        ];
        assert!(matches!(collapse(&gap), Err(SharpError::Refused(_))));
    }

    #[test]
    fn applied_follows_undo_of_undo() {
        // 1 changeset, 2 undoes 1, 3 undoes 2 (redo), 4 undoes 3.
        let log = vec![
            logged(4, "undo", None, vec![], vec![3]),
            logged(3, "undo", None, vec![], vec![2]),
            logged(2, "undo", None, vec![], vec![1]),
            logged(1, "write-changeset", Some("ep"), vec![], vec![]),
        ];
        let seqs: Vec<u64> = applied(&log).iter().map(|l| l.op.seq).collect();
        assert_eq!(seqs, vec![4, 2]);
        let seqs: Vec<u64> = applied(&log[1..]).iter().map(|l| l.op.seq).collect();
        assert_eq!(seqs, vec![3, 1]);
    }

    #[test]
    fn episode_record_ops_are_skipped() {
        let rec = logged(
            1,
            "task start",
            Some("ep"),
            vec![mv("refs/sharp/episodes/ep", None, Some(id(1)))],
            vec![],
        );
        assert!(is_episode_record(&rec.op));
        let work = logged(
            2,
            "write-changeset",
            Some("ep"),
            vec![mv("refs/heads/main", Some(id(1)), Some(id(2)))],
            vec![],
        );
        assert!(!is_episode_record(&work.op));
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
