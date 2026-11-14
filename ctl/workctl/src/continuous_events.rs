// How `workctl run` prints its events, split out of continuous.rs to keep it
// under ctl's 2000-line navigation ceiling (ctl/tests/source_layout.rs).

/// Render one `ContinuousEvent` the way `workctl run`'s real CLI prints it —
/// split out from `run_continuous` so a test can drive the state machine
/// with a `Vec`-collecting closure instead, the same event/print split
/// `forge_supervisor::SupervisorEvent` used for the process-supervision
/// design this module replaced.
fn print_continuous_event(event: &ContinuousEvent) {
    match event {
        ContinuousEvent::NoReadyWork => println!("[run] no ready work"),
        ContinuousEvent::HeldBack { id, reason } => println!("[run] SKIP {}: {}", id, reason),
        ContinuousEvent::Waiting { secs } => println!("[run] waiting {}s before rechecking", secs),
        ContinuousEvent::Dispatching { id } => println!("[run] dispatching {}", id),
        ContinuousEvent::Progressed { id } => println!("[run] {} progressed", id),
        ContinuousEvent::NoProgress { id, count, max, reason } => {
            println!("[run] {} made no progress ({}/{}): {}", id, count, max, reason)
        }
        ContinuousEvent::TransientFailure { id, attempt, reason } => {
            println!("[run] {} transient failure (attempt {}): {}", id, attempt, reason)
        }
        ContinuousEvent::RetryScheduled { id, delay_secs } => {
            println!("[run] {} retrying in {}s", id, delay_secs)
        }
        ContinuousEvent::Stalled { id, timeout_secs } => {
            println!("[run] {} exceeded its {}s timeout — stalled, moving on", id, timeout_secs)
        }
        ContinuousEvent::NeedsOperator { id, reason } => {
            println!("[run] {} needs an operator: {}", id, reason)
        }
        ContinuousEvent::LimitReached { limit } => {
            println!("\n=== stopped: reached --limit {} ===", limit)
        }
        ContinuousEvent::MaxIdleReached { max_idle } => {
            println!("\n=== stopped: reached --max-idle {} ===", max_idle)
        }
        ContinuousEvent::ShuttingDown => println!("[run] shutting down"),
        ContinuousEvent::BuildReplaced {
            running,
            installed,
            how,
        } => println!(
            "[run] build replaced: running workctl {}, installed {} ({}) — \
             no longer dispatching",
            running, installed, how
        ),
        ContinuousEvent::Reconciled { id, state } => {
            let label = match state {
                RecoveryState::Live => "live — left alone",
                RecoveryState::Resumable => "resumable — will continue from its last checkpoint",
                RecoveryState::Expired => "expired — claim cleared, available for redispatch",
                RecoveryState::Adopted => "live worker verified by pid and start time — adopted, not redispatched",
                RecoveryState::Dead => "worker process is gone — marked for recovery, claim released",
            };
            println!("[run] reconciled {}: {}", id, label)
        }
        ContinuousEvent::ForeignClaimSkipped { id, claimant, detail } => println!(
            "[run] skipped {}: its live claim belongs to {} ({}) — not adopted, synced, merged or released",
            id, claimant, detail
        ),
        ContinuousEvent::DeadClaimReclaimed { id, claimant, pid, host } => println!(
            "[run] reclaimed {}: the claim of {} named pid {} on host {}, which is gone — \
             claim released, redispatching from the worktree's existing edits",
            id, claimant, pid, host
        ),
        ContinuousEvent::Parked {
            id,
            reason,
            fingerprint,
            retry_after_secs,
        } => println!(
            "[run] parked {} ({}, fingerprint {}): next probe in {}s",
            id,
            reason.as_str(),
            fingerprint,
            retry_after_secs
        ),
        ContinuousEvent::Resumed { id, trigger } => {
            let why = match trigger {
                ResumeTrigger::InputsChanged => "its refusal inputs changed",
                ResumeTrigger::BackoffElapsed => "its backoff elapsed",
                ResumeTrigger::ProbeDue => "its periodic probe is due",
            };
            println!("[run] resumed {}: {}", id, why)
        }
        ContinuousEvent::VendorsExhausted {
            next_eligible_at,
            wait_secs,
            detail,
        } => println!(
            "[run] every vendor in the policy is out — dispatch paused, nothing parked: {} \
             (eligible again in {}s, at {}). Close one now with: workctl vendor breaker reset <vendor>",
            detail, wait_secs, next_eligible_at
        ),
        ContinuousEvent::Unparked { id } => {
            println!("[run] {} was released by an operator — back in selection", id)
        }
        ContinuousEvent::EngineeringStop { reason } => {
            println!("[run] stopping: {}", reason)
        }
        ContinuousEvent::LoginStop { reason } => {
            println!("[run] stopping, nothing parked: {}", reason)
        }
        ContinuousEvent::StackStale { id, reason } => {
            println!("[run] {} is stale: {} — it is rebased before it syncs or merges", id, reason)
        }
        ContinuousEvent::StackWaiting { id, reason } => println!("[run] {} waits: {}", id, reason),
    }
}
