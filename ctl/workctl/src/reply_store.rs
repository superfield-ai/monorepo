//! Every agent reply, in full, one file per step attempt
//! (`workctl-round-outcomes-honest`).
//!
//! The progress log prints a reply's first line, cut at 100 characters, so on
//! 23 October 2026 the reason in a DONE or BLOCKED reply was lost. The file
//! keeps the whole reply, after secret redaction, and the log line and
//! `workctl status` name its path.
//!
//! Layout, beside the plan store like the other sidecars:
//! `<store>.replies/features/<feature>/<exec>-<visit>-<step>.txt` for a
//! feature-bound run, and `<store>.replies/flows/<flow>/...` for a plain
//! `flow auto`.

use forge_core::Database;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Whose reply this is: the feature a `work`/`loop`/`run` round drove, or the
/// flow a plain `flow auto` ran.
#[derive(Debug, Clone, Copy)]
pub enum ReplyOwner<'a> {
    Feature(&'a str),
    Flow(&'a str),
}

/// The newest stored reply of one owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReplyEntry {
    /// `feature <id>` or `flow <id>`.
    pub owner: String,
    pub path: String,
}

pub fn root(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".replies");
    PathBuf::from(name)
}

/// Keep a path segment to characters no filesystem reads specially.
fn segment(text: &str) -> String {
    let safe: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    match safe.trim_start_matches('.') {
        "" => "_".to_string(),
        s => s.to_string(),
    }
}

fn owner_dir(db_path: &Path, owner: ReplyOwner) -> PathBuf {
    match owner {
        ReplyOwner::Feature(id) => root(db_path).join("features").join(segment(id)),
        ReplyOwner::Flow(id) => root(db_path).join("flows").join(segment(id)),
    }
}

/// Write `reply` for one step visit and return its path. A second write of the
/// same visit, such as a recovered reply, replaces the file with the same text.
pub fn write(
    db_path: &Path,
    owner: ReplyOwner,
    exec_id: &str,
    visit: u32,
    step_id: &str,
    reply: &str,
) -> Result<PathBuf, String> {
    let dir = owner_dir(db_path, owner);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {}", dir.display(), e))?;
    let path = dir.join(format!(
        "{}-{:03}-{}.txt",
        segment(exec_id),
        visit,
        segment(step_id)
    ));
    std::fs::write(&path, reply)
        .map_err(|e| format!("could not write {}: {}", path.display(), e))?;
    Ok(path)
}

/// Store the reply to the step `exec_id` is on now, before the flow advances
/// past it, and return the text a log line ends with: the path, or why there
/// is none.
pub fn store_current(
    db: &Database,
    db_path: &Path,
    owner: ReplyOwner,
    exec_id: &str,
    reply: &str,
    round: Option<(f64, u64, std::time::Duration)>,
) -> String {
    // The round's cost and tokens go into the feature's measures beside its reply
    // (`ci-loop-measures-queue-wait-cpu-and-token-cost`).
    if let (ReplyOwner::Feature(id), Some((cost_usd, tokens, duration))) = (owner, round) {
        crate::measures::record_round(db, db_path, id, exec_id, cost_usd, tokens, duration);
    }
    let (step_id, visit) = db
        .flow_executions
        .get(exec_id)
        .map(|e| {
            (
                e.state.current_step.clone(),
                e.state.executed.len() as u32 + 1,
            )
        })
        .unwrap_or_else(|| ("step".to_string(), 0));
    match write(db_path, owner, exec_id, visit, &step_id, reply) {
        Ok(path) => format!(" [full reply: {}]", path.display()),
        Err(e) => format!(" [full reply not stored: {}]", e),
    }
}

fn newest_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "txt"))
        .filter_map(|path| Some((std::fs::metadata(&path).ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path)
}

/// The newest stored reply of every owner, features first, each sorted by id.
/// A store that does not exist yet is empty, not an error.
pub fn latest(db_path: &Path) -> Result<Vec<ReplyEntry>, String> {
    let mut out = Vec::new();
    for (kind, label) in [("features", "feature"), ("flows", "flow")] {
        let dir = root(db_path).join(kind);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("could not read {}: {}", dir.display(), e)),
        };
        let mut owners: Vec<(String, PathBuf)> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                newest_file(&entry.path()).map(|path| (name, path))
            })
            .collect();
        owners.sort();
        out.extend(owners.into_iter().map(|(name, path)| ReplyEntry {
            owner: format!("{label} {name}"),
            path: path.display().to_string(),
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_kept_in_full_per_attempt_and_the_newest_is_listed() {
        let dir = std::env::temp_dir().join(format!("workctl-unit-replies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("repo.plan");
        assert!(
            latest(&db_path).unwrap().is_empty(),
            "no store yet is an empty listing"
        );

        let long = format!("BLOCKED: {}\nsecond line of the reason\n", "x".repeat(400));
        let first = write(
            &db_path,
            ReplyOwner::Feature("feat/a"),
            "exec-1",
            1,
            "build",
            &long,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            long,
            "the whole reply is kept"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        let second = write(
            &db_path,
            ReplyOwner::Feature("feat/a"),
            "exec-2",
            1,
            "build",
            "DONE abc",
        )
        .unwrap();
        assert_ne!(first, second, "each attempt has its own file");
        write(
            &db_path,
            ReplyOwner::Flow("noop"),
            "exec-3",
            1,
            "only",
            "hi",
        )
        .unwrap();

        let listed = latest(&db_path).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].owner, "feature feat_a");
        assert_eq!(listed[0].path, second.display().to_string());
        assert_eq!(listed[1].owner, "flow noop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
