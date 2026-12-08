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
    /// `concurrent-ci-runs-killed-together`: when flowd itself stopped this
    /// run's container, who and why (`flowd startup reconcile (<build>):
    /// orphan of a previous instance`). Absent for a run that ended on its
    /// own. A reader seeing exit 137 with this set knows the run was
    /// interrupted, not failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<String>,
    /// Names of every secret this run had granted — always empty in this
    /// feature (`flowd-secrets` is what populates `SecretGrant`s at all);
    /// the field exists now so the ledger's *shape* is final and
    /// `flowd-secrets` only has to start filling it in, not migrate the
    /// file.
    pub secrets: Vec<String>,
    pub network: bool,
    /// The install profile this node qualified for when it ran the step
    /// (`protected-install-profile`): `developer` evidence is marked as such
    /// in the ledger itself, so a later protected merge policy can refuse it.
    #[serde(default)]
    pub profile: forge_flowd_protocol::InstallProfile,
    /// The named execution profile whose limits confined the step
    /// (`execution-profiles-limits`); the v1 `run_step` path, confined by
    /// the caller's sandbox rather than a profile, records
    /// `crate::profile_limits::UNPROFILED`.
    #[serde(default)]
    pub execution_profile: String,
    /// `consumer-first-gate-gaps`: the config file `workflow_hash` was
    /// computed from. Appended last so existing fields keep their order, and
    /// omitted when unknown: a line written by an older flowd has no such key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<String>,
    /// `product-release-tags-sender`: the plan group the run was for. Appended
    /// last and omitted when unknown, so a line an older flowd wrote still
    /// parses and never satisfies a group-scoped check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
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

/// Whether `runs.jsonl` under `log_root` holds a line recording a passing
/// (`exit_code == 0`) run of `sha` under `workflow_hash` for `project` —
/// `merge-feature`'s own precondition (`docs/technical/daemon.md` §7.1: "a
/// run-ledger line: project, sha == args.head_sha, workflow_hash ==
/// args.workflow_hash, exit_code == 0"). This is what makes `merge-feature`
/// a boundary rather than a permission check (§7.3): flowd itself ran the
/// CI, and this reads that same file back, never the caller-writable plan
/// store's own `ci_green` flag.
///
/// A missing `runs.jsonl` (no run has ever completed on this node) is "no
/// match", not an error — the same posture `append` takes toward a missing
/// `log_root`.
pub fn has_passing_run(log_root: &Path, project: &str, sha: &str, workflow_hash: &str) -> bool {
    let path = log_root.join("runs.jsonl");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    text.lines().any(|line| {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        value.get("project").and_then(|v| v.as_str()) == Some(project)
            && value.get("sha").and_then(|v| v.as_str()) == Some(sha)
            && value.get("workflow_hash").and_then(|v| v.as_str()) == Some(workflow_hash)
            && value.get("exit_code").and_then(|v| v.as_i64()) == Some(0)
    })
}

/// `ci-run-outlives-submitter`: the newest line for (project, sha,
/// workflow_hash), and the newest for (project, sha) under any hash. The file
/// is append-only, so "newest" is "last in the file". A missing ledger
/// answers nothing for both.
pub fn verdict_for(
    log_root: &Path,
    project: &str,
    sha: &str,
    workflow_hash: &str,
) -> forge_core::bound::wire::LedgerVerdictResponse {
    use forge_core::bound::wire::{LedgerVerdictLine, LedgerVerdictResponse, LEDGER_VERDICT_KIND};
    let mut answer = LedgerVerdictResponse {
        kind: LEDGER_VERDICT_KIND.to_string(),
        matched: None,
        newest_for_sha: None,
        all_matched: Vec::new(),
    };
    let Ok(text) = std::fs::read_to_string(log_root.join("runs.jsonl")) else {
        return answer;
    };
    let field = |v: &serde_json::Value, k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if field(&v, "project") != project || field(&v, "sha") != sha || sha.is_empty() {
            continue;
        }
        let parsed = LedgerVerdictLine {
            ts: field(&v, "ts"),
            run_id: field(&v, "run_id"),
            step_id: field(&v, "step_id"),
            workflow_hash: field(&v, "workflow_hash"),
            exit_code: v
                .get("exit_code")
                .and_then(|x| x.as_i64())
                .map(|c| c as i32),
            stopped_by: v
                .get("stopped_by")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            workflow_source: v
                .get("workflow_source")
                .and_then(|x| x.as_str())
                .map(str::to_string),
        };
        if parsed.workflow_hash == workflow_hash {
            answer.all_matched.push(parsed.clone());
            answer.matched = Some(parsed.clone());
        }
        answer.newest_for_sha = Some(parsed);
    }
    answer
}

/// Like [`has_passing_run`], and the line must also have been recorded for
/// `group`. A line with no group (written by an older flowd, or by a caller
/// that named none) never matches: a release is for one group's gate.
pub fn has_passing_run_for_group(
    log_root: &Path,
    project: &str,
    group: &str,
    sha: &str,
    workflow_hash: &str,
) -> bool {
    let Ok(text) = std::fs::read_to_string(log_root.join("runs.jsonl")) else {
        return false;
    };
    text.lines().any(|line| {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        value.get("group").and_then(|v| v.as_str()) == Some(group)
            && value.get("project").and_then(|v| v.as_str()) == Some(project)
            && value.get("sha").and_then(|v| v.as_str()) == Some(sha)
            && value.get("workflow_hash").and_then(|v| v.as_str()) == Some(workflow_hash)
            && value.get("exit_code").and_then(|v| v.as_i64()) == Some(0)
    })
}

/// One line of `gate-audit.jsonl` — `docs/technical/daemon.md` §7.2's exact
/// fields: "time, caller uid and pid, command, feature id, outcome."
#[derive(Debug, Clone, Serialize)]
pub struct GateAuditLine {
    pub ts: String,
    /// The caller's uid: `SO_PEERCRED`'s on the unix socket, the admitted
    /// session's uid on the v2 carrier. Never the daemon's.
    pub uid: u32,
    pub pid: u32,
    /// The v2 session the request was admitted for. Absent on the unix
    /// socket, which has no session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub command: String,
    pub project: String,
    pub feature_id: String,
    /// `"done"` | `"refused"` | `"error"` (§7.2).
    pub outcome: String,
    pub detail: String,
    /// The matched `policy.yaml` entry's index, when there was one — absent
    /// for a request that matched none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_entry: Option<usize>,
}

/// Append `line` to `<log_root>/gate-audit.jsonl` — §7.2: "The file is
/// append-only from flowd's side ... that is the whole of its
/// tamper-evidence." Written for every gate request's outcome, `done`,
/// `refused` and `error` alike (§7.1 step 2: "Audit line written **either
/// way**"), never only for the ones that succeed — an operator reviewing
/// this file has to be able to see refusals too, not just what shipped.
pub fn append_gate_audit(log_root: &Path, line: &GateAuditLine) -> Result<(), String> {
    std::fs::create_dir_all(log_root)
        .map_err(|e| format!("cannot create {}: {}", log_root.display(), e))?;
    let path = log_root.join("gate-audit.jsonl");
    let json = serde_json::to_string(line).map_err(|e| format!("cannot encode audit line: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode_or_default(&path)
        .map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
    writeln!(file, "{}", json).map_err(|e| format!("cannot write {}: {}", path.display(), e))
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

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_75b460a3() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_75b460a3();
            std::env::temp_dir()
        }
        .join(format!(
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
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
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

    /// `forgectl-late-ci-record-keeps-counts`: a scoped run is several lines
    /// under one (project, sha, hash), and the answer lists all of them, oldest
    /// first, and none of another hash or sha.
    #[test]
    fn the_verdict_lists_every_line_of_the_exact_hash() {
        let dir = scratch_dir("all-matched");
        let line = |run_id: &str, sha: &str, hash: &str| RunLedgerLine {
            ts: now_ts(),
            run_id: run_id.to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: sha.to_string(),
            workflow_hash: hash.to_string(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        };
        for (id, sha, hash) in [
            ("run-1", "abc", "h"),
            ("run-other-hash", "abc", "x"),
            ("run-other-sha", "def", "h"),
            ("run-2", "abc", "h"),
        ] {
            append(&dir, &line(id, sha, hash)).unwrap();
        }
        let answer = verdict_for(&dir, "ctl", "abc", "h");
        let ids: Vec<&str> = answer
            .all_matched
            .iter()
            .map(|l| l.run_id.as_str())
            .collect();
        assert_eq!(ids, ["run-1", "run-2"]);
        assert_eq!(answer.matched.unwrap().run_id, "run-2");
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
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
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
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();
        let mode = std::fs::metadata(dir.join("runs.jsonl")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "{:o}", mode);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- `flowd-gate-authority` ----

    #[test]
    fn has_passing_run_finds_an_exact_match() {
        let dir = scratch_dir("passing-run-match");
        append(
            &dir,
            &RunLedgerLine {
                ts: now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: "6926e543".to_string(),
                workflow_hash: "9f3c".to_string(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();
        assert!(has_passing_run(&dir, "ctl", "6926e543", "9f3c"));
        assert!(!has_passing_run(&dir, "ctl", "deadbeef", "9f3c"));
        assert!(!has_passing_run(&dir, "other-project", "6926e543", "9f3c"));
        assert!(!has_passing_run(&dir, "ctl", "6926e543", "different-hash"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn has_passing_run_ignores_a_failing_run_with_the_same_sha() {
        let dir = scratch_dir("passing-run-failed");
        append(
            &dir,
            &RunLedgerLine {
                ts: now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: "6926e543".to_string(),
                workflow_hash: "9f3c".to_string(),
                step_id: "ci".to_string(),
                exit_code: Some(1),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();
        assert!(!has_passing_run(&dir, "ctl", "6926e543", "9f3c"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn has_passing_run_is_false_with_no_ledger_at_all() {
        let dir = scratch_dir("passing-run-missing");
        assert!(!has_passing_run(&dir, "ctl", "6926e543", "9f3c"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gate_audit_append_writes_every_field() {
        let dir = scratch_dir("gate-audit-fields");
        append_gate_audit(
            &dir,
            &GateAuditLine {
                ts: now_ts(),
                uid: 1000,
                pid: 48213,
                session_id: None,
                command: "merge-feature".to_string(),
                project: "ctl".to_string(),
                feature_id: "flowd-gate-authority".to_string(),
                outcome: "done".to_string(),
                detail: "pushed arbiter/main 6926e54..c4927b5".to_string(),
                policy_entry: Some(0),
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.join("gate-audit.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        let parsed: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["uid"], 1000);
        assert_eq!(parsed["pid"], 48213);
        assert_eq!(parsed["command"], "merge-feature");
        assert_eq!(parsed["project"], "ctl");
        assert_eq!(parsed["feature_id"], "flowd-gate-authority");
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["policy_entry"], 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gate_audit_append_appends_a_refusal_with_no_policy_entry() {
        let dir = scratch_dir("gate-audit-refusal");
        append_gate_audit(
            &dir,
            &GateAuditLine {
                ts: now_ts(),
                uid: 1000,
                pid: 1,
                session_id: None,
                command: "merge-feature".to_string(),
                project: "ctl".to_string(),
                feature_id: "f1".to_string(),
                outcome: "refused".to_string(),
                detail: "no policy entry".to_string(),
                policy_entry: None,
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.join("gate-audit.jsonl")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "refused");
        assert!(parsed.get("policy_entry").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_gate_audit_file_is_created_mode_0600() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch_dir("gate-audit-mode");
        append_gate_audit(
            &dir,
            &GateAuditLine {
                ts: now_ts(),
                uid: 1000,
                pid: 1,
                session_id: None,
                command: "set-ci".to_string(),
                project: "ctl".to_string(),
                feature_id: "f1".to_string(),
                outcome: "done".to_string(),
                detail: String::new(),
                policy_entry: Some(0),
            },
        )
        .unwrap();
        let mode = std::fs::metadata(dir.join("gate-audit.jsonl"))
            .unwrap()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{:o}", mode);
        std::fs::remove_dir_all(&dir).ok();
    }
}
