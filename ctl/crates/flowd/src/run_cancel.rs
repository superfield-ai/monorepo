//! `forgectl-ci-cancel-command`: cancel one live v1 `run_step` run.
//!
//! A v1 run (what `forgectl run-ci`/`sync-all` submit over the unix socket)
//! is not a v2 execution: it has no operation id, no attempt in the durable
//! store, and `CancelOperation`/`cancel_attempt` cannot reach it. Its only
//! identity is the run id the client generated (`<pid>-<n>-<step>`), the
//! `flowd.run=<run id>` label on its container, and its entry in the
//! live-run registry ([`crate::revocation::LiveRuns`]) that revocation
//! already uses to stop runs.
//!
//! This is the narrowest request that reaches it: find the run in that
//! registry, check the caller is its own uid and project, and mark it
//! cancelled. Like `CancelOperation` since
//! `flowd-cancel-rpc-times-out-under-load`, the answer is "stopping" at
//! once. The run's own thread (`crate::spawn::run_step_commands`) sees the
//! mark, removes its labelled container, writes the ledger line with
//! `stopped_by` set, and then releases the slot custody it holds — the same
//! order as a run that ended on its own (`flowd-custody-release-before-reply`).

use crate::revocation::{run_id_matches, LiveRuns};
use forge_core::bound::wire::{CancelRunRequest, CancelRunResponse};
use std::path::Path;

/// Every `stopped_by` an operator cancel writes starts with this, so a
/// ledger reader can tell a cancelled run from a failed one.
pub const CANCELLED_PREFIX: &str = "cancelled";

/// The line flowd adds to a stopped run's stderr, followed by its
/// `stopped_by`, so the client can tell a run flowd stopped on purpose (an
/// operator cancel or a revocation) from one lost to infrastructure, and
/// does not run it again (`forge_ci::run_was_stopped`,
/// `ci-infrastructure-failure-classes-and-per-check-outcomes`).
pub const RUN_STOPPED_PREFIX: &str = "flowd: run stopped: ";

/// Is a ledger line's `stopped_by` an operator cancel?
pub fn is_cancelled(stopped_by: Option<&str>) -> bool {
    stopped_by.is_some_and(|s| s.starts_with(CANCELLED_PREFIX))
}

/// Why `uid`/`project` may not cancel a run owned by `owner`, or `None`.
fn refusal(run_id: &str, owner: Option<&(u32, String)>, uid: u32, project: &str) -> Option<String> {
    let Some((owner_uid, owner_project)) = owner else {
        return Some(format!(
            "refused: run {run_id} has no recorded owner, so no caller may cancel it"
        ));
    };
    if *owner_uid != uid {
        return Some(format!(
            "refused: run {run_id} belongs to uid {owner_uid}; only that uid may cancel it \
             (caller uid {uid})"
        ));
    }
    if owner_project != project {
        return Some(format!(
            "refused: run {run_id} is a run of project '{owner_project}', not of this repo's \
             project '{project}'"
        ));
    }
    None
}

/// Answer one `cancel_run` request from peer `uid`.
pub fn resolve(
    request: &CancelRunRequest,
    uid: u32,
    runs: &LiveRuns,
    log_root: &Path,
) -> CancelRunResponse {
    let live = runs.matching(&request.run_id);
    if !live.is_empty() {
        // Every matched run is checked before any is touched: a handle that
        // names one refused run stops nothing.
        for run in &live {
            if let Some(reason) = refusal(&run.run_id, run.owner.as_ref(), uid, &request.project) {
                return CancelRunResponse::Refused { reason };
            }
        }
        let reason = format!("{CANCELLED_PREFIX} by uid {uid} (forgectl ci cancel)");
        let run_ids: Vec<String> = live
            .into_iter()
            .filter(|run| runs.cancel_by_operator(&run.run_id, &reason))
            .map(|run| run.run_id)
            .collect();
        if !run_ids.is_empty() {
            return CancelRunResponse::Stopping { run_ids };
        }
        // Every match finished between the lookup and the mark: fall
        // through to the ledger, which now holds its line.
    }
    match newest_ledger_line(log_root, &request.run_id) {
        Some(line) => {
            let owner = (line.uid, line.project.clone());
            if let Some(reason) = refusal(&line.run_id, Some(&owner), uid, &request.project) {
                return CancelRunResponse::Refused { reason };
            }
            CancelRunResponse::Finished {
                run_id: line.run_id,
                exit_code: line.exit_code,
                stopped_by: line.stopped_by,
            }
        }
        None => CancelRunResponse::Unknown,
    }
}

struct FinishedLine {
    run_id: String,
    uid: u32,
    project: String,
    exit_code: Option<i32>,
    stopped_by: Option<String>,
}

/// The last ledger line whose run id answers to `handle`.
fn newest_ledger_line(log_root: &Path, handle: &str) -> Option<FinishedLine> {
    let text = std::fs::read_to_string(log_root.join("runs.jsonl")).ok()?;
    let mut found = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
        if !run_id_matches(str_of("run_id"), handle) {
            continue;
        }
        found = Some(FinishedLine {
            run_id: str_of("run_id").to_string(),
            uid: v.get("uid").and_then(|x| x.as_u64()).unwrap_or(u64::MAX) as u32,
            project: str_of("project").to_string(),
            exit_code: v
                .get("exit_code")
                .and_then(|x| x.as_i64())
                .map(|c| c as i32),
            stopped_by: v
                .get("stopped_by")
                .and_then(|x| x.as_str())
                .map(str::to_string),
        });
    }
    found
}

#[cfg(test)]
#[path = "run_cancel_tests.rs"]
mod run_cancel_tests;
