//! `workctl status`: a read-only view of every known worker attempt —
//! `workctl-status`, the "Parking and observability" section of
//! `docs/code-reivew/20260917-134455-astra/02-durability-lifecycle-and-evidence.md`.
//!
//! One row per execution record (plus one per parked feature that has no
//! execution record left), joined against three other sources, each of
//! which may be missing, stale or unreachable on its own:
//!
//! - the **plan store** (step, budget, claim) — unreadable plan means every
//!   plan-derived cell says so, never a failed command;
//! - the **parking store** (reason, recovery condition);
//! - the **OS** (worker liveness) — a check that cannot be performed is
//!   [`WorkerLiveness::Unknown`], a distinct state from `Dead`, never a
//!   failure;
//! - **CI in flight** — read from the plan store, not from flowd: a feature
//!   whose `ci_run_started_at` is stamped and whose `ci_run_pid` is still
//!   alive is in CI (`Feature::ci_run_active`). A plan that cannot be read
//!   says "cannot say", never "nothing in CI";
//! - **flowd** — the wire protocol (`forge_core::bound::wire`) has only
//!   `run_step` and `gate` requests, neither of which is a status query, so
//!   this command only reports whether the socket is reachable and labels
//!   the rest "not queried". No new request type is invented here.
//!
//! Nothing here writes, spawns, or stays resident: the command reads, prints
//! and exits.

use crate::execution_store::{ExecutionRecord, ExecutionStore, Liveness, RuntimeIdentity, StopReason};
use crate::parking_store::{ParkedRecord, ParkingStore, RetryPolicy};
use crate::reply_store::ReplyEntry;
use forge_core::exit::CommandOutcome;
use forge_core::{ClaimState, Database};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// How one of the report's inputs fared when read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceHealth {
    pub source: String,
    /// `ok`, `unavailable`, `empty` or `not-queried`.
    pub state: String,
    pub detail: String,
}

/// What a liveness check against a worker's recorded runtime concluded.
/// `Unknown` is its own state: a check that could not run (no identity
/// recorded, another host, `ps` unavailable) never collapses into `Dead`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerLiveness {
    Live,
    Dead,
    Unknown,
}

impl WorkerLiveness {
    fn label(self) -> &'static str {
        match self {
            WorkerLiveness::Live => "Live",
            WorkerLiveness::Dead => "Dead",
            WorkerLiveness::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusRow {
    pub feature_id: String,
    pub exec_id: Option<String>,
    /// `pid@host` from the recorded runtime, else the recorded owner.
    pub worker: String,
    pub owner: Option<String>,
    pub step: String,
    pub elapsed_secs: Option<u64>,
    pub elapsed: String,
    /// `None` when the execution carries no budget (or cannot be read).
    pub remaining_budget: Option<RemainingBudget>,
    pub budget: String,
    pub claim: String,
    pub liveness: WorkerLiveness,
    pub liveness_detail: String,
    pub parked_reason: Option<String>,
    pub recovery_condition: Option<String>,
    /// The newest stored reply of this row's feature, in full, on disk.
    pub last_reply: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemainingBudget {
    pub tokens: Option<u64>,
    pub usd: Option<f64>,
}

/// `ctl-run-restarts-on-new-build`: which build the live runner is on, and
/// which build an operator would get by starting one now.
///
/// The two can differ for as long as the runner lives, and on 22 October
/// 2026 they differed for nine hours with nothing saying so. A runner
/// cannot be asked which build it is from outside, so `runner` is what it
/// recorded in its own PID sidecar when it started, and `installed` is this
/// `workctl` process — the one that was just launched from the installed
/// path to ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildView {
    /// The build of the runner live on this plan. `None` when no runner is
    /// live at all.
    pub runner: Option<String>,
    pub runner_pid: Option<u32>,
    /// The build of the `workctl` printing this report.
    pub installed: String,
    /// True only when both builds are known and they differ. A runner that
    /// recorded no build is `false` with `detail` saying why — an unknown
    /// is not a clean bill of health, and must not be reported as one.
    pub mismatch: bool,
    pub detail: String,
}

/// One CI run in flight, read from the plan store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CiRunView {
    pub feature_id: String,
    pub run_id: Option<String>,
    pub started_at: u64,
    pub age_secs: u64,
    pub age: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub generated_at: u64,
    pub sources: Vec<SourceHealth>,
    /// Every CI run in flight, oldest first. Empty with the `ci-runs`
    /// source `ok` means none; empty with it `unavailable` means unknown.
    pub ci_runs: Vec<CiRunView>,
    pub builds: BuildView,
    pub rows: Vec<StatusRow>,
    /// The newest stored reply of every feature and flow, whether or not an
    /// execution record is still on file (`workctl-round-outcomes-honest`).
    pub replies: Vec<ReplyEntry>,
}

/// Everything [`build_report`] reads, gathered up front so the join itself
/// is pure and testable against hand-built fixtures.
pub struct StatusInputs<'a> {
    pub plan: Result<&'a Database, String>,
    pub executions: Result<Vec<ExecutionRecord>, String>,
    pub parked: Result<Vec<ParkedRecord>, String>,
    pub flowd: SourceHealth,
    /// `ctl-run-restarts-on-new-build`: gathered by [`runner_build_view`],
    /// injected like every other source so the join stays pure.
    pub builds: BuildView,
    /// The reply store's listing, injected like every other source.
    pub replies: Result<Vec<ReplyEntry>, String>,
    pub now: u64,
    /// The liveness oracle; injected so tests can pin a result without a
    /// real process behind it.
    pub live_check: &'a dyn Fn(&RuntimeIdentity) -> Liveness,
}

/// Probe flowd's socket without sending it anything. There is no status
/// request in the protocol, so a reachable socket is still "not queried".
pub fn probe_flowd(socket: &Path) -> SourceHealth {
    
    if !socket.exists() {
        return SourceHealth {
            source: "flowd".into(),
            state: "unavailable".into(),
            detail: format!("socket missing: {}", socket.display()),
        };
    }
    match forge_uds::connect(socket) {
        Ok(_) => SourceHealth {
            source: "flowd".into(),
            state: "not-queried".into(),
            detail: format!(
                "socket reachable at {}; protocol has no status request, records not queried (CI runs in flight are read from the plan store: see ci-runs)",
                socket.display()
            ),
        },
        Err(e) => SourceHealth {
            source: "flowd".into(),
            state: "unavailable".into(),
            detail: format!("socket unreachable at {}: {}", socket.display(), e),
        },
    }
}

/// Which build the runner on this plan is on, and which build this process
/// is. Reads the supervisor PID sidecar only: a recorded build whose process
/// is gone (or whose PID now belongs to something else) is no runner at all,
/// the same judgement `workctl supervisor status` makes about that record.
pub fn runner_build_view(db_path: &Path) -> BuildView {
    let installed = crate::running_build();
    let pid_path = crate::pid_file_path(db_path);
    let live = crate::read_pid_file(&pid_path).filter(|pids| {
        crate::process_matches(pids.supervisor, pids.supervisor_started.as_deref())
    });
    let Some(pids) = live else {
        return BuildView {
            runner: None,
            runner_pid: None,
            installed,
            mismatch: false,
            detail: format!("no workctl run is live on this plan ({})", pid_path.display()),
        };
    };
    match &pids.supervisor_build {
        Some(runner) if *runner != installed => BuildView {
            runner: Some(runner.clone()),
            runner_pid: Some(pids.supervisor),
            mismatch: true,
            detail: format!(
                "MISMATCH: the live runner (pid {}) is still on workctl {}, the installed \
                 build is workctl {} — it will stop itself and exit {} for a supervisor to \
                 restart; `workctl supervisor stop` forces it",
                pids.supervisor,
                runner,
                installed,
                forge_core::exit::EXIT_BUILD_REPLACED
            ),
            installed,
        },
        Some(runner) => BuildView {
            runner: Some(runner.clone()),
            runner_pid: Some(pids.supervisor),
            installed,
            mismatch: false,
            detail: format!("the live runner (pid {}) is on the installed build", pids.supervisor),
        },
        None => BuildView {
            runner: None,
            runner_pid: Some(pids.supervisor),
            installed,
            mismatch: false,
            detail: format!(
                "unknown: the live runner (pid {}) recorded no build, so it predates this \
                 check and could be on any of them",
                pids.supervisor
            ),
        },
    }
}

/// The command: read every source, join, print. Never fails because a
/// source is missing — only an unwritable stdout could make it exit non-zero.
pub fn run(db_path: &Path, flowd_socket: &Path, plan: Result<&Database, String>, json: bool) -> CommandOutcome {
    let inputs = StatusInputs {
        plan,
        executions: ExecutionStore::at(db_path).all(),
        parked: ParkingStore::at(db_path).all(),
        flowd: probe_flowd(flowd_socket),
        builds: runner_build_view(db_path),
        replies: crate::reply_store::latest(db_path),
        now: now_secs(),
        live_check: &|runtime| runtime.liveness(),
    };
    let report = build_report(&inputs);
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("Error: could not serialize status: {e}");
                return CommandOutcome::failed();
            }
        }
    } else {
        print!("{}", render_table(&report));
    }
    CommandOutcome::ok()
}

pub fn build_report(inputs: &StatusInputs<'_>) -> StatusReport {
    let now = inputs.now;
    let mut sources = Vec::new();

    sources.push(match &inputs.plan {
        Ok(_) => SourceHealth {
            source: "plan".into(),
            state: "ok".into(),
            detail: String::new(),
        },
        Err(e) => SourceHealth {
            source: "plan".into(),
            state: "unavailable".into(),
            detail: format!("plan store unreadable: {e}"),
        },
    });
    let executions: Vec<ExecutionRecord> = match &inputs.executions {
        Ok(v) => {
            sources.push(SourceHealth {
                source: "execution-store".into(),
                state: if v.is_empty() { "empty" } else { "ok" }.into(),
                detail: String::new(),
            });
            v.clone()
        }
        Err(e) => {
            sources.push(SourceHealth {
                source: "execution-store".into(),
                state: "unavailable".into(),
                detail: format!("execution store unreadable: {e}"),
            });
            Vec::new()
        }
    };
    let parked: BTreeMap<String, ParkedRecord> = match &inputs.parked {
        Ok(v) => {
            sources.push(SourceHealth {
                source: "parking-store".into(),
                state: if v.is_empty() { "empty" } else { "ok" }.into(),
                detail: String::new(),
            });
            v.iter().map(|p| (p.feature_id.clone(), p.clone())).collect()
        }
        Err(e) => {
            sources.push(SourceHealth {
                source: "parking-store".into(),
                state: "unavailable".into(),
                detail: format!("parking store unreadable: {e}"),
            });
            BTreeMap::new()
        }
    };
    sources.push(inputs.flowd.clone());
    let ci_runs: Vec<CiRunView> = match &inputs.plan {
        Ok(db) => {
            let mut runs: Vec<CiRunView> = db
                .features
                .values()
                .filter(|f| f.ci_run_active())
                .filter_map(|f| {
                    let started_at = f.ci_run_started_at?;
                    let age_secs = now.saturating_sub(started_at);
                    Some(CiRunView {
                        feature_id: f.id.clone(),
                        run_id: f.ci_run_id.clone(),
                        started_at,
                        age_secs,
                        age: fmt_duration(age_secs),
                    })
                })
                .collect();
            runs.sort_by(|a, b| b.age_secs.cmp(&a.age_secs).then(a.feature_id.cmp(&b.feature_id)));
            sources.push(SourceHealth {
                source: "ci-runs".into(),
                state: "ok".into(),
                detail: format!("{} in flight, read from the plan store", runs.len()),
            });
            runs
        }
        Err(_) => {
            sources.push(SourceHealth {
                source: "ci-runs".into(),
                state: "unavailable".into(),
                detail: "cannot say what is in CI: plan store unreadable".into(),
            });
            Vec::new()
        }
    };
    let replies = match &inputs.replies {
        Ok(v) => {
            sources.push(SourceHealth {
                source: "reply-store".into(),
                state: if v.is_empty() { "empty" } else { "ok" }.into(),
                detail: String::new(),
            });
            v.clone()
        }
        Err(e) => {
            sources.push(SourceHealth {
                source: "reply-store".into(),
                state: "unavailable".into(),
                detail: format!("reply store unreadable: {e}"),
            });
            Vec::new()
        }
    };
    let last_reply = |feature_id: &str| {
        let owner = format!("feature {feature_id}");
        replies.iter().find(|r| r.owner == owner).map(|r| r.path.clone())
    };
    let parking_readable = inputs.parked.is_ok();

    let mut rows: Vec<StatusRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut executions = executions;
    executions.sort_by(|a, b| a.feature_id.cmp(&b.feature_id));
    for record in &executions {
        seen.insert(record.feature_id.clone());
        let mut row = row_for_execution(inputs, record, parked.get(&record.feature_id), parking_readable, now);
        row.last_reply = last_reply(&record.feature_id);
        rows.push(row);
    }
    // A parked feature with no execution record is still something an
    // operator wants to see: it is waiting, and the row says on what.
    for (feature_id, parked_record) in &parked {
        if seen.contains(feature_id) {
            continue;
        }
        let (step, claim) = plan_cells(inputs, feature_id, parked_record.exec_id.as_deref(), now);
        rows.push(StatusRow {
            feature_id: feature_id.clone(),
            exec_id: parked_record.exec_id.clone(),
            worker: "n/a".into(),
            owner: None,
            step: step.0,
            elapsed_secs: None,
            elapsed: "n/a".into(),
            remaining_budget: step.1,
            budget: step.2,
            claim,
            liveness: WorkerLiveness::Unknown,
            liveness_detail: "no execution record (parked only)".into(),
            parked_reason: Some(parked_record.reason.as_str().to_string()),
            recovery_condition: Some(recovery_condition(parked_record, now)),
            last_reply: last_reply(feature_id),
            notes: Vec::new(),
        });
    }

    StatusReport {
        generated_at: now,
        sources,
        ci_runs,
        builds: inputs.builds.clone(),
        rows,
        replies,
    }
}

fn row_for_execution(
    inputs: &StatusInputs<'_>,
    record: &ExecutionRecord,
    parked: Option<&ParkedRecord>,
    parking_readable: bool,
    now: u64,
) -> StatusRow {
    let ((step, remaining_budget, budget), claim) =
        plan_cells(inputs, &record.feature_id, Some(&record.exec_id), now);
    let (liveness, liveness_detail) = liveness_cells(record, inputs.live_check);
    let worker = match &record.runtime {
        Some(rt) if !rt.host.is_empty() => format!("{}@{}", rt.pid, rt.host),
        Some(rt) => format!("{}", rt.pid),
        None => record.owner.clone(),
    };
    let elapsed_secs = now.saturating_sub(record.started_at);
    let mut notes = Vec::new();
    if record.stalled {
        notes.push("stalled".to_string());
    }
    if let Some(until) = record.cooldown_until {
        if until > now {
            notes.push(format!("cooldown {} left", fmt_duration(until - now)));
        }
    }
    match &record.stop {
        Some(StopReason::ClaimTakenBy { holder, at }) => {
            notes.push(format!("stopped: claim taken by {holder} {} ago", fmt_duration(now.saturating_sub(*at))))
        }
        Some(StopReason::ClaimLost { at }) => {
            notes.push(format!("stopped: claim lost {} ago", fmt_duration(now.saturating_sub(*at))))
        }
        None => {}
    }
    notes.push(format!("last checkpoint {} ago", fmt_duration(now.saturating_sub(record.last_checkpoint_at))));
    let (parked_reason, recovery_condition) = match parked {
        Some(p) => (Some(p.reason.as_str().to_string()), Some(recovery_condition(p, now))),
        None if parking_readable => (None, None),
        None => (Some("unknown (parking store unreadable)".into()), Some("unknown".into())),
    };
    StatusRow {
        feature_id: record.feature_id.clone(),
        exec_id: Some(record.exec_id.clone()),
        worker,
        owner: Some(record.owner.clone()),
        step,
        elapsed_secs: Some(elapsed_secs),
        elapsed: fmt_duration(elapsed_secs),
        remaining_budget,
        budget,
        claim,
        liveness,
        liveness_detail,
        parked_reason,
        recovery_condition,
        last_reply: None,
        notes,
    }
}

type StepCells = (String, Option<RemainingBudget>, String);

/// The plan-derived cells for one row: (step, remaining budget, budget
/// text) and the claim text. Every arm that cannot read the plan says so
/// in the cell rather than failing the row.
fn plan_cells(inputs: &StatusInputs<'_>, feature_id: &str, exec_id: Option<&str>, now: u64) -> (StepCells, String) {
    let db = match &inputs.plan {
        Ok(db) => *db,
        Err(_) => {
            return (
                ("unknown (plan store unreadable)".into(), None, "unknown (plan store unreadable)".into()),
                "unknown (plan store unreadable)".into(),
            );
        }
    };
    let claim = match db.features.get(feature_id) {
        Some(f) => match forge_core::claim_state(f, now) {
            ClaimState::Unclaimed => "unclaimed".to_string(),
            ClaimState::Held { by, secs_held } => format!("held by {by} ({})", fmt_duration(secs_held)),
            ClaimState::Expired { by, secs_ago } => format!("expired (was {by}, {} ago)", fmt_duration(secs_ago)),
            ClaimState::Released { by } => format!("released (was {by})"),
        },
        None => "unknown (feature not in plan)".to_string(),
    };
    let step = match exec_id.and_then(|id| db.flow_executions.get(id)) {
        Some(exec) => {
            let mut step = if exec.state.done {
                "done".to_string()
            } else {
                exec.state.current_step.clone()
            };
            if let Some(halt) = &exec.halted {
                step.push_str(&format!(" (halted: {})", halt_label(halt)));
            }
            let (remaining, text) = remaining_budget(exec);
            (step, remaining, text)
        }
        None if exec_id.is_some() => (
            "unknown (execution not in plan)".into(),
            None,
            "unknown (execution not in plan)".into(),
        ),
        None => ("n/a (no execution)".into(), None, "n/a".into()),
    };
    (step, claim)
}

fn halt_label(halt: &forge_core::HaltReason) -> String {
    match halt {
        forge_core::HaltReason::BudgetExhausted => "budget exhausted".into(),
        forge_core::HaltReason::JudgedStalled { reason } => format!("judged stalled: {reason}"),
    }
}

fn remaining_budget(exec: &forge_core::FlowExecution) -> (Option<RemainingBudget>, String) {
    let Some(budget) = &exec.budget else {
        return (None, "n/a".into());
    };
    if budget.max_tokens.is_none() && budget.max_usd.is_none() {
        return (None, "n/a".into());
    }
    let tokens = budget.max_tokens.map(|max| max.saturating_sub(exec.spend.tokens));
    let usd = budget.max_usd.map(|max| (max - exec.spend.usd).max(0.0));
    let mut parts = Vec::new();
    if let Some(t) = tokens {
        parts.push(format!("{t} tok"));
    }
    if let Some(u) = usd {
        parts.push(format!("${u:.2}"));
    }
    (Some(RemainingBudget { tokens, usd }), parts.join(", "))
}

fn liveness_cells(
    record: &ExecutionRecord,
    live_check: &dyn Fn(&RuntimeIdentity) -> Liveness,
) -> (WorkerLiveness, String) {
    let Some(runtime) = &record.runtime else {
        return match record.worker_dead_at {
            Some(_) => (WorkerLiveness::Dead, "recorded dead by reconciliation; no runtime identity".into()),
            None => (WorkerLiveness::Unknown, "no runtime identity recorded; cannot check".into()),
        };
    };
    match live_check(runtime) {
        Liveness::Live => (WorkerLiveness::Live, format!("pid {} verified on this host", runtime.pid)),
        Liveness::Dead => (WorkerLiveness::Dead, format!("pid {} gone or a different incarnation", runtime.pid)),
        Liveness::Unverifiable => {
            let detail = if runtime.host.is_empty() {
                "no host recorded; cannot check from here".to_string()
            } else {
                format!("recorded on host {}; cannot check from here", runtime.host)
            };
            match record.worker_dead_at {
                Some(_) => (WorkerLiveness::Dead, format!("recorded dead by reconciliation; {detail}")),
                None => (WorkerLiveness::Unknown, detail),
            }
        }
    }
}

/// The condition under which a parked feature comes back, in words.
pub fn recovery_condition(p: &ParkedRecord, now: u64) -> String {
    let due = p.retry_after();
    let wait = if due > now {
        format!("in {}", fmt_duration(due - now))
    } else {
        "now".to_string()
    };
    match p.retry_policy {
        RetryPolicy::Backoff { .. } => format!("backoff retry {wait} (attempt {})", p.attempts),
        RetryPolicy::AwaitPolicyRevision { .. } => format!("policy revision, or probe {wait}"),
        RetryPolicy::AwaitSpecRevision { .. } => format!("spec revision, or probe {wait}"),
        RetryPolicy::AwaitInputsOrOperator { .. } => format!("changed inputs or operator, or probe {wait}"),
        RetryPolicy::NotBefore { .. } => format!("vendor eligible again {wait}"),
    }
}

pub fn render_table(report: &StatusReport) -> String {
    let mut out = String::new();
    // First, above the sources: a build mismatch explains every other cell
    // on the page, so it is not something to find at the bottom.
    let builds = &report.builds;
    // A live runner whose build was never recorded still has a pid, and the
    // cell says so: "none" is reserved for no runner at all.
    let runner_cell = match (&builds.runner, builds.runner_pid) {
        (Some(build), Some(pid)) => format!("workctl {build} (pid {pid})"),
        (Some(build), None) => format!("workctl {build}"),
        (None, Some(pid)) => format!("unknown (pid {pid})"),
        (None, None) => "none".to_string(),
    };
    out.push_str("Builds:\n");
    out.push_str(&format!("  {:<16} {}\n", "runner", runner_cell));
    out.push_str(&format!("  {:<16} workctl {}\n", "installed", builds.installed));
    out.push_str(&format!("  {:<16} {}\n", "verdict", builds.detail));
    out.push('\n');
    out.push_str("Sources:\n");
    for s in &report.sources {
        if s.detail.is_empty() {
            out.push_str(&format!("  {:<16} {}\n", s.source, s.state));
        } else {
            out.push_str(&format!("  {:<16} {} — {}\n", s.source, s.state, s.detail));
        }
    }
    out.push('\n');
    let ci_readable = report.sources.iter().any(|s| s.source == "ci-runs" && s.state == "ok");
    if !ci_readable {
        out.push_str("In CI: cannot say (plan store unreadable)\n\n");
    } else if report.ci_runs.is_empty() {
        out.push_str("In CI: nothing\n\n");
    } else {
        out.push_str("In CI:\n");
        for c in &report.ci_runs {
            let run = c.run_id.as_deref().unwrap_or("no run id");
            out.push_str(&format!("  {:<40} {} ({})\n", c.feature_id, c.age, run));
        }
        out.push('\n');
    }
    if !report.replies.is_empty() {
        out.push_str("Last replies:\n");
        for r in &report.replies {
            out.push_str(&format!("  {:<16} {}\n", r.owner, r.path));
        }
        out.push('\n');
    }
    if report.rows.is_empty() {
        out.push_str("No known executions.\n");
        return out;
    }
    let header = ["WORKER", "FEATURE", "STEP", "ELAPSED", "BUDGET", "CLAIM", "LIVENESS", "PARKED", "RECOVERY"];
    let cells: Vec<Vec<String>> = report
        .rows
        .iter()
        .map(|r| {
            vec![
                r.worker.clone(),
                r.feature_id.clone(),
                r.step.clone(),
                r.elapsed.clone(),
                r.budget.clone(),
                r.claim.clone(),
                r.liveness.label().to_string(),
                r.parked_reason.clone().unwrap_or_else(|| "-".into()),
                r.recovery_condition.clone().unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in &cells {
        for (i, c) in row.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let line = |row: &[String]| -> String {
        row.iter()
            .enumerate()
            .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    out.push_str(&line(&header.iter().map(|h| h.to_string()).collect::<Vec<_>>()));
    out.push('\n');
    for (row, r) in cells.iter().zip(&report.rows) {
        out.push_str(&line(row));
        out.push('\n');
        let mut details = vec![format!("liveness: {}", r.liveness_detail)];
        details.extend(r.notes.iter().cloned());
        details.extend(r.last_reply.iter().map(|p| format!("last reply: {p}")));
        out.push_str(&format!("    {}\n", details.join("; ")));
    }
    out
}

pub fn fmt_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{:02}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
