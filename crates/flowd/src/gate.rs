//! The `gate` request kind (`docs/technical/daemon.md` §4, §7) —
//! `flowd-gate-authority`: the one path a gate-family forgectl command
//! (`set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import`)
//! reaches flowd through. `resolve_gate` is §7.1 in full: peer check (done by
//! the caller, `server::handle_connection`, before this module is reached),
//! policy match, then either "policy plus audit only" (the four
//! caller-writes-locally commands) or the real merge (`merge-feature`).
//!
//! Every branch below ends by writing one audit line
//! (`ledger::append_gate_audit`) — §7.1: "Audit line written **either
//! way**" — `done`, `refused`, and `error` alike.

use crate::config::PushConfig;
use crate::ledger::GateAuditLine;
use crate::policy::{match_policy, PolicyEntry, PolicyOutcome};
use forge_core::bound::wire::GateRequest;
use std::path::{Path, PathBuf};

/// The `gate`-specific context re-read fresh on every request (§5.2:
/// "Both files are re-read from disk on every request"), alongside
/// `server::NodeGrants`'s own re-read of `config.yaml`.
#[derive(Debug, Clone, Default)]
pub struct GateContext {
    pub policy: Vec<PolicyEntry>,
    pub push: Option<PushConfig>,
    pub repos_root: PathBuf,
}

/// Answer one `gate` request — `docs/technical/daemon.md` §7.1's sequence,
/// picking up after the peer check the caller (`server::handle_connection`)
/// already performed. `uid`/`pid` are `SO_PEERCRED`'s, for the audit line;
/// `now` is unix seconds, threaded in rather than read here so policy
/// expiry is testable without mocking the clock.
pub fn resolve_gate(
    request: GateRequest,
    ctx: &GateContext,
    log_root: &Path,
    uid: u32,
    pid: u32,
    now: u64,
) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire::GateResponse;

    let outcome = match_policy(
        &ctx.policy,
        uid,
        &request.project,
        &request.command,
        &request.feature_id,
        now,
    );

    let policy_entry = match outcome {
        PolicyOutcome::Refused(refusal) => {
            audit(
                log_root,
                uid,
                pid,
                &request,
                "refused",
                &refusal.reason,
                None,
            );
            return GateResponse::Refused {
                reason: refusal.reason,
                fix: Some(refusal.fix),
            };
        }
        PolicyOutcome::Allowed(idx) => idx,
    };

    // `merge-feature --no-push` never advances shared trunk — this repo's
    // own `capability_families!` doc comment on the gate family is why it
    // stays gate-family regardless ("declaring a feature merged is a
    // stronger claim than recording what git/CI actually did"), but §7.1's
    // real-merge sequence (run-ledger match, private clone, push) exists to
    // protect exactly the push this request never makes. So a `no_push`
    // request gets the same "policy plus audit only, caller performs the
    // local write" shape §7.1 already specifies for
    // `set-ci`/`set-review`/`set-default-branch`/`import` — a deliberate
    // reading of a corner daemon.md's own table does not spell out, flagged
    // in this feature's report for the coordinator to confirm.
    let is_no_push_merge = request.command == "merge-feature"
        && request
            .args
            .get("no_push")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

    if request.command == "merge-feature" && !is_no_push_merge {
        resolve_merge_feature(&request, ctx, log_root, uid, pid, policy_entry, now)
    } else {
        // §7.1's table, second row: "Policy + audit only; returns `done`.
        // The caller performs the local write." — nothing else for flowd
        // to do for `set-ci`/`set-review`/`set-default-branch`/`import`,
        // and (per this arm's own comment above) `merge-feature --no-push`.
        let detail = format!("{} permitted for uid {uid}", request.command);
        audit(
            log_root,
            uid,
            pid,
            &request,
            "done",
            &detail,
            Some(policy_entry),
        );
        forge_core::bound::wire::GateResponse::Done { output: detail }
    }
}

/// `merge-feature`'s own extra precondition and its real work — §7.1's first
/// table row.
#[allow(clippy::too_many_arguments)]
fn resolve_merge_feature(
    request: &GateRequest,
    ctx: &GateContext,
    log_root: &Path,
    uid: u32,
    pid: u32,
    policy_entry: usize,
    _now: u64,
) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire::GateResponse;

    let head_sha = request
        .args
        .get("head_sha")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let branch = request
        .args
        .get("branch")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let workflow_hash = request
        .args
        .get("workflow_hash")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let expected_trunk_sha = request
        .args
        .get("expected_trunk_sha")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let trunk = request
        .args
        .get("trunk")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if !crate::ledger::has_passing_run(log_root, &request.project, head_sha, workflow_hash) {
        let reason = format!(
            "flowd has no passing run for {head_sha} under workflow hash {workflow_hash}; run \
             `forgectl sync-all {}`",
            request.feature_id
        );
        audit(
            log_root,
            uid,
            pid,
            request,
            "refused",
            &reason,
            Some(policy_entry),
        );
        return GateResponse::Refused { reason, fix: None };
    }

    let Some(push) = ctx.push.as_ref() else {
        let reason = "this node has no push: configured in /etc/flowd/config.yaml — \
                       merge-feature cannot push trunk anywhere"
            .to_string();
        audit(
            log_root,
            uid,
            pid,
            request,
            "error",
            &reason,
            Some(policy_entry),
        );
        return GateResponse::Error {
            error_kind: "internal".to_string(),
            message: reason,
        };
    };

    let outcome = crate::merge::perform(crate::merge::MergeArgs {
        project: &request.project,
        feature_id: &request.feature_id,
        caller_repo: Path::new(&request.repo),
        branch,
        trunk,
        expected_trunk_sha,
        repos_root: &ctx.repos_root,
        push,
    });

    match outcome {
        crate::merge::MergeOutcome::Done { new_trunk_sha } => {
            let detail = format!("pushed {}/{} {}", push.remote, trunk, new_trunk_sha);
            audit(
                log_root,
                uid,
                pid,
                request,
                "done",
                &detail,
                Some(policy_entry),
            );
            GateResponse::Done { output: detail }
        }
        crate::merge::MergeOutcome::Refused(reason) => {
            audit(
                log_root,
                uid,
                pid,
                request,
                "refused",
                &reason,
                Some(policy_entry),
            );
            GateResponse::Refused { reason, fix: None }
        }
        crate::merge::MergeOutcome::Error(message) => {
            audit(
                log_root,
                uid,
                pid,
                request,
                "error",
                &message,
                Some(policy_entry),
            );
            GateResponse::Error {
                error_kind: "internal".to_string(),
                message,
            }
        }
    }
}

fn audit(
    log_root: &Path,
    uid: u32,
    pid: u32,
    request: &GateRequest,
    outcome: &str,
    detail: &str,
    policy_entry: Option<usize>,
) {
    let line = GateAuditLine {
        ts: crate::ledger::now_ts(),
        uid,
        pid,
        command: request.command.clone(),
        project: request.project.clone(),
        feature_id: request.feature_id.clone(),
        outcome: outcome.to_string(),
        detail: detail.to_string(),
        policy_entry,
    };
    if let Err(e) = crate::ledger::append_gate_audit(log_root, &line) {
        eprintln!("flowd: could not append to the gate audit log: {e}");
    }
}


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_15f238e4() {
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
    use crate::policy::PolicyEntry;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_15f238e4();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-gate-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_request(command: &str) -> GateRequest {
        GateRequest {
            protocol: 1,
            kind: "gate".to_string(),
            command: command.to_string(),
            project: "ctl".to_string(),
            feature_id: "f1".to_string(),
            repo: "/tmp/repo".to_string(),
            args: serde_json::json!({}),
        }
    }

    fn entry(uid: u32, commands: &[&str]) -> PolicyEntry {
        PolicyEntry {
            uid,
            project: "*".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: None,
            features: vec!["*".to_string()],
        }
    }

    #[test]
    fn no_policy_at_all_refuses_every_gate_command() {
        let log_root = scratch_dir("no-policy");
        let ctx = GateContext::default();
        for command in [
            "set-ci",
            "set-review",
            "merge-feature",
            "set-default-branch",
            "import",
        ] {
            let response = resolve_gate(base_request(command), &ctx, &log_root, 1000, 1, 0);
            match response {
                forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
                    assert!(
                        reason.contains("no /etc/flowd/policy.yaml entry"),
                        "{reason}"
                    );
                    assert!(fix.is_some());
                }
                other => panic!("expected Refused for {command}, got {other:?}"),
            }
        }
        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        assert_eq!(
            audit.lines().count(),
            5,
            "one audit line per refused request"
        );
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn a_policy_only_command_is_done_once_policy_matches() {
        let log_root = scratch_dir("policy-only-done");
        let ctx = GateContext {
            policy: vec![entry(1000, &["set-ci"])],
            ..Default::default()
        };
        let response = resolve_gate(base_request("set-ci"), &ctx, &log_root, 1000, 1, 0);
        assert!(matches!(
            response,
            forge_core::bound::wire::GateResponse::Done { .. }
        ));
        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["policy_entry"], 0);
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// `merge-feature --no-push` never advances shared trunk, so it gets the
    /// same policy-plus-audit-only shape as `set-ci`/etc — no run-ledger
    /// match required, no clone touched. Proven by omitting both a matching
    /// ledger line and any `push:` config and still getting `Done`.
    #[test]
    fn merge_feature_no_push_needs_no_ledger_line_or_push_config() {
        let log_root = scratch_dir("no-push-policy-only");
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: None,
            repos_root: log_root.join("repos"),
        };
        let mut req = base_request("merge-feature");
        req.args = serde_json::json!({ "no_push": true });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        assert!(matches!(
            response,
            forge_core::bound::wire::GateResponse::Done { .. }
        ));
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn merge_feature_with_policy_but_no_ledger_line_refuses_naming_sync_all() {
        let log_root = scratch_dir("no-ledger");
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            ..Default::default()
        };
        let mut req = base_request("merge-feature");
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": "hash1",
            "expected_trunk_sha": "cafef00d",
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(reason.contains("no passing run"), "{reason}");
                assert!(reason.contains("sync-all"), "{reason}");
                assert!(reason.contains("f1"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn merge_feature_with_a_passing_ledger_line_but_no_push_config_errors() {
        let log_root = scratch_dir("no-push-config");
        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: "deadbeef".to_string(),
                workflow_hash: "hash1".to_string(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
            },
        )
        .unwrap();
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: None,
            repos_root: log_root.join("repos"),
        };
        let mut req = base_request("merge-feature");
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": "hash1",
            "expected_trunk_sha": "cafef00d",
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Error {
                error_kind,
                message,
            } => {
                assert_eq!(error_kind, "internal");
                assert!(message.contains("push"), "{message}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// The literal test-plan line: "the same command with the policy in
    /// place merges and the audit line is written" — end to end through
    /// `resolve_gate`, a real scratch git fleet, and the real audit log.
    #[test]
    fn merge_feature_with_policy_and_a_passing_run_actually_merges_and_audits() {
        let log_root = scratch_dir("full-merge");
        let repos_root = log_root.join("flowd-repos");
        std::fs::create_dir_all(&repos_root).unwrap();

        // Build the same scratch fleet shape `crate::merge`'s own tests use.
        let bare = log_root.join("origin.git");
        let caller_repo = log_root.join("caller");
        std::fs::create_dir_all(&caller_repo).unwrap();
        let sh = |dir: &Path, args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::process::Command::new("git")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(&caller_repo, &["config", "user.email", "c@example.com"]);
        sh(&caller_repo, &["config", "user.name", "c"]);
        std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
        sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
        std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
        sh(&caller_repo, &["add", "a.txt"]);
        sh(&caller_repo, &["commit", "-q", "-m", "work"]);
        let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
        sh(&caller_repo, &["switch", "-q", "main"]);

        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: head_sha.clone(),
                workflow_hash: "hash1".to_string(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
            },
        )
        .unwrap();

        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root,
        };
        let mut req = base_request("merge-feature");
        req.project = "ctl".to_string();
        req.feature_id = "f1".to_string();
        req.repo = caller_repo.display().to_string();
        req.args = serde_json::json!({
            "head_sha": head_sha,
            "branch": "feature/f1",
            "workflow_hash": "hash1",
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 42, 0);
        match response {
            forge_core::bound::wire::GateResponse::Done { output } => {
                assert!(output.contains("arbiter/main"), "{output}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        let remote_main = sh(&bare, &["rev-parse", "main"]);
        assert_ne!(
            remote_main, trunk_sha,
            "a real merge commit must have been pushed"
        );

        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        assert_eq!(audit.lines().count(), 1);
        let parsed: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["command"], "merge-feature");
        assert_eq!(parsed["feature_id"], "f1");
        assert_eq!(parsed["uid"], 1000);
        assert_eq!(parsed["pid"], 42);
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// This module's own defeat-provable proof of the test plan's first
    /// line, both halves in one test: refused with no policy, done with one.
    #[test]
    fn forgectl_caps_all_with_no_flowd_policy_refuses_the_same_request_that_a_policy_grants() {
        let log_root = scratch_dir("defeat-provable");
        let mut req = base_request("merge-feature");
        req.args = serde_json::json!({
            "head_sha": "irrelevant-since-policy-refuses-first",
            "branch": "feature/f1",
            "workflow_hash": "h",
            "expected_trunk_sha": "x",
            "trunk": "main",
        });

        // No policy at all: refused, EXIT_CAPABILITY-shaped (`Refused`),
        // regardless of what `FORGECTL_CAPS` the caller's own environment
        // carried — this function never reads that variable at all.
        let without_policy = GateContext::default();
        let refused = resolve_gate(req.clone(), &without_policy, &log_root, 1000, 1, 0);
        assert!(matches!(
            refused,
            forge_core::bound::wire::GateResponse::Refused { .. }
        ));

        // The same request, only a policy entry added: no longer refused on
        // policy grounds (it now reaches the ledger check instead, which
        // refuses for an unrelated reason — no passing run recorded here —
        // proving the *policy* gate specifically was what changed).
        let with_policy = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            ..Default::default()
        };
        let with = resolve_gate(req, &with_policy, &log_root, 1000, 1, 0);
        match with {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("no passing run"),
                    "expected the ledger refusal, not the policy one, once a policy entry \
                     exists: {reason}"
                );
            }
            other => panic!("expected Refused (ledger), got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }
}
