//! The run ledger — `docs/technical/daemon.md` §7.3: "`/var/log/flowd/runs.jsonl`,
//! one line per completed `run_step`."
//!
//! This is what later makes `merge-feature` (`flowd-gate-authority`) a
//! boundary rather than a permission check: flowd is the only thing that
//! writes this file, from its own uid, append-only. This feature writes the
//! line; nothing yet reads it back (`flowd-gate-authority`'s `merge-feature`
//! sequence is what will). Tests here use a scratch path — a configurable
//! `log_root`, never the real `/var/log/flowd` on this development host, per
//! this feature's safety constraint.

use serde::Serialize;
use std::io::Write;
use std::path::Path;

/// One line of `runs.jsonl`, exactly the fields §7.3 names: "ts, run_id, uid,
/// project, sha, workflow_hash, step_id, exit_code, duration_ms, secrets,
/// network."
#[derive(Debug, Clone, Serialize)]
pub struct RunLedgerLine {
    pub ts: String,
    pub run_id: String,
    pub uid: u32,
    pub project: String,
    pub sha: String,
    pub workflow_hash: String,
    pub step_id: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Names of every secret this run had granted — always empty in this
    /// feature (`flowd-secrets` is what populates `SecretGrant`s at all);
    /// the field exists now so the ledger's *shape* is final and
    /// `flowd-secrets` only has to start filling it in, not migrate the
    /// file.
    pub secrets: Vec<String>,
    pub network: bool,
}

/// Append `line` to `<log_root>/runs.jsonl`, creating the file (mode `0600`,
/// per §3) if it does not exist yet. One `write`-then-flush per line rather
/// than a kept-open handle: a run step is rare enough (seconds to minutes
/// apart) that the cost of reopening is nothing next to the guarantee that
/// two connections' lines can never interleave mid-write through a shared
/// buffered handle neither owns exclusively.
pub fn append(log_root: &Path, line: &RunLedgerLine) -> Result<(), String> {
    std::fs::create_dir_all(log_root)
        .map_err(|e| format!("cannot create {}: {}", log_root.display(), e))?;
    let path = log_root.join("runs.jsonl");
    let json =
        serde_json::to_string(line).map_err(|e| format!("cannot encode ledger line: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode_or_default(&path)
        .map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
    writeln!(file, "{}", json).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// A tiny extension so [`append`] can set the file's mode at creation time
/// (§3: `runs.jsonl` is `0600`) without a second `set_permissions` call that
/// would race a concurrent reader between create and chmod.
trait OpenOptionsExt2 {
    fn mode_or_default(&self, path: &Path) -> std::io::Result<std::fs::File>;
}

impl OpenOptionsExt2 for std::fs::OpenOptions {
    #[cfg(unix)]
    fn mode_or_default(&self, path: &Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        self.clone().mode(0o600).open(path)
    }

    #[cfg(not(unix))]
    fn mode_or_default(&self, path: &Path) -> std::io::Result<std::fs::File> {
        self.open(path)
    }
}

/// Unix seconds since the epoch, RFC3339-ish enough for a log line: this
/// crate has no chrono dependency, and the ledger's consumers so far (§7.3's
/// own `merge-feature` match, not built in this feature) key on `sha`/
/// `workflow_hash`/`exit_code`, never on parsing `ts` as a calendar date.
pub fn now_ts() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{}", secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flowd-ledger-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn append_writes_one_json_line_with_every_field() {
        let dir = scratch_dir("one-line");
        let line = RunLedgerLine {
            ts: now_ts(),
            run_id: "20260903-abc".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: "6926e543".to_string(),
            workflow_hash: "9f3c".to_string(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 41200,
            secrets: vec![],
            network: true,
        };
        append(&dir, &line).unwrap();
        let text = std::fs::read_to_string(dir.join("runs.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        let parsed: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["run_id"], "20260903-abc");
        assert_eq!(parsed["uid"], 1000);
        assert_eq!(parsed["sha"], "6926e543");
        assert_eq!(parsed["workflow_hash"], "9f3c");
        assert_eq!(parsed["step_id"], "ci");
        assert_eq!(parsed["exit_code"], 0);
        assert_eq!(parsed["duration_ms"], 41200);
        assert_eq!(parsed["network"], true);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn append_appends_rather_than_overwriting() {
        let dir = scratch_dir("two-lines");
        let line = |run_id: &str| RunLedgerLine {
            ts: now_ts(),
            run_id: run_id.to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: String::new(),
            workflow_hash: String::new(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
        };
        append(&dir, &line("run-1")).unwrap();
        append(&dir, &line("run-2")).unwrap();
        let text = std::fs::read_to_string(dir.join("runs.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_ledger_file_is_created_mode_0600() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch_dir("mode");
        append(
            &dir,
            &RunLedgerLine {
                ts: now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: String::new(),
                sha: String::new(),
                workflow_hash: String::new(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
            },
        )
        .unwrap();
        let mode = std::fs::metadata(dir.join("runs.jsonl")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "{:o}", mode);
        std::fs::remove_dir_all(&dir).ok();
    }
}
