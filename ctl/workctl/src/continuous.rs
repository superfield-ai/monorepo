// --- The continuous supervisor loop: `workctl run` ---
//
// `workctl run` used to supervise `forgectl auto-loop` as a child process
// (`run_supervised`, `forge_supervisor::Supervisor` — see the crate's own
// history). That conflated two things that turned out to want different
// lifetimes: `workctl` already has its own agent-driving loop (`run_work`/
// `run_batch` above), and supervising a *second*, forge-owned loop on top of
// it was a leftover from before that loop existed. This module is workctl's
// own continuous loop instead — it drives features through `run_batch`
// directly, in-process, and never shells out to `forgectl auto-loop`.
//
// The state machine, in one paragraph: each cycle, reload the plan from disk
// (so work another process just added becomes visible without a restart),
// pick eligible features, and dispatch each with an outer timeout. `--workers
// N` (default 1) lets up to N units run at once: the picks come from the
// plan's ready wave (`select_batch`), so no two running features declare
// overlapping touchpoints, and a unit finishing, failing, timing out or
// parking never touches another unit's feature. Merges stay serial. No ready
// work is WAIT, not termination — log "no ready work", sleep the configured
// idle timeout (interruptibly), and recheck. A feature whose dispatch fails
// for an infra reason (the forge binary is not runnable right now) is
// retried with capped exponential backoff; exhausting the retry budget, or a
// refusal that retrying identically cannot fix (a missing capability grant,
// a real merge refusal), marks that one feature needs-operator and the loop
// moves on to the next eligible feature — a bad feature never stops the
// loop. `--limit`/`--max-idle` are the only ways this exits on its own
// otherwise; absent both, it runs until SIGTERM.

/// How often the supervisor polls for a stop signal or a dispatch result —
/// the same interval `forge-supervisor` polls a child at, for the same
/// reason: fine enough to be indistinguishable from instant, coarse enough
/// not to spin.
const CONTINUOUS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// One feature's outstanding backoff state, kept in memory only — a process
/// restart forgets it, which is fine: the feature is simply re-tried from
/// attempt zero, and a forge that is still down fails fast again.
#[derive(Debug, Clone, Copy, Default)]
struct RetryState {
    /// Consecutive transient failures for this feature, this process.
    attempts: u32,
    /// Not eligible for selection again until `now_secs()` reaches this.
    retry_after: u64,
}

/// Capped exponential backoff: `initial_secs`, doubling, capped at
/// `cap_secs`, for at most `max_attempts` retries before a transient failure
/// is treated as permanent. The defaults are criterion 4 of
/// `workctl-continuous-loop`, spelled out rather than derived, so a reader
/// (and `default_backoff_schedule_matches_the_plan` in
/// `tests/continuous.rs`) can check them against the plan directly: 5s,
/// 10s, 20s, 40s, 80s, then give up.
#[derive(Debug, Clone, Copy)]
struct BackoffPolicy {
    initial_secs: u64,
    cap_secs: u64,
    max_attempts: u32,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy {
            initial_secs: 5,
            cap_secs: 80,
            max_attempts: 5,
        }
    }
}

impl BackoffPolicy {
    /// The delay before retry number `attempt` (1-based): `initial_secs *
    /// 2^(attempt-1)`, capped. `attempt` is expected to be `>= 1`; `0` is
    /// treated the same as `1` rather than underflowing.
    fn delay_for(&self, attempt: u32) -> std::time::Duration {
        let shift = attempt.saturating_sub(1).min(63);
        let secs = self.initial_secs.saturating_mul(1u64 << shift);
        std::time::Duration::from_secs(secs.min(self.cap_secs))
    }
}

/// Settings for one `workctl run` invocation — the continuous-loop analogue
/// of `LoopArgs`, plus the knobs that only make sense for a loop meant to
/// outlive any one iteration.
struct ContinuousConfig {
    vendor: String,
    flow: String,
    forge: String,
    merge: bool,
    /// Features the operator accepted with open explicit checklist items
    /// (`--override-checklist`). See `merge_gate::merge_hold`.
    override_checklist: Vec<String>,
    worktree: bool,
    allow_unsandboxed: bool,
    max_steps: u32,
    /// Per-agent-call timeout, same meaning as `LoopArgs::timeout`.
    timeout: u64,
    verbose: bool,
    /// Consecutive no-progress attempts before a feature is marked
    /// needs-operator. Also how many consecutive per-unit timeouts (criterion
    /// 7) it takes, since a hang and a stall are both "this attempt did not
    /// move the feature forward" from the loop's point of view.
    max_stalls: u32,
    /// How long to wait, once idle, before rechecking for ready work
    /// (criterion 2). Default 30s.
    idle_timeout: std::time::Duration,
    /// Wall-clock budget for one unit of work (criterion 7). Default 5m.
    work_timeout: std::time::Duration,
    /// Bounded mode: stop after this many units of work (criterion 3).
    limit: Option<u32>,
    /// Bounded mode: stop after this many consecutive idle cycles (criterion 3).
    max_idle: Option<u32>,
    backoff: BackoffPolicy,
    /// `workctl-resumable-workers` criterion 6/7: how long a durable
    /// execution record may go without a checkpoint before it is treated as
    /// stalled — both live, in a running loop (a per-unit timeout marks the
    /// record stalled immediately) and at startup reconciliation
    /// (`RecoveryState::Resumable` versus `Live`). Independent of
    /// `work_timeout`: a feature can make it through several rounds, each
    /// under `work_timeout`, while this tracks the gap since its *last*
    /// checkpoint specifically.
    stall_timeout: std::time::Duration,
    /// Criterion 5: once an attempt with real progress on file is abandoned
    /// (needs-operator, from any path), how long its execution record's
    /// cooldown keeps it out of this loop's own selection
    /// (`candidate_admitted`) after the forge-side claim is released. Bounded
    /// and short relative to the claim lease on purpose — the claim's own
    /// 4h lease is `forge_core`'s protection against every caller; this is
    /// `workctl`'s own, tighter "don't immediately re-run the same busted
    /// attempt" guard.
    cooldown: std::time::Duration,
    /// `workctl-parking`: how often a parked feature whose refusal inputs
    /// have *not* changed is re-probed anyway — the bounded cover for a
    /// policy/spec revision this harness cannot observe directly. Also the
    /// cap on `Busy`'s jittered backoff. Never a tight loop: one attempt per
    /// probe interval at most.
    park_probe: std::time::Duration,
    /// Units of work that may run at the same time (`--workers`). One is the
    /// serial loop this command always was. Each unit has its own worktree,
    /// claim, sandbox container and (so, by being inside that worktree) its
    /// own cargo target directory.
    workers: usize,
}

/// Why `--workers` above one cannot start, if it cannot.
///
/// Units run side by side only because each has a checkout and a cargo target
/// directory of its own. `--no-worktree` has them all work in the directory
/// the run was started in, and a `CARGO_TARGET_DIR` in the environment is
/// inherited by every one of them, so either has them trample each other.
fn workers_refusal(workers: usize, worktree: bool, target_dir: Option<&std::ffi::OsStr>) -> Option<String> {
    if workers <= 1 {
        return None;
    }
    if !worktree {
        return Some(format!(
            "--workers {workers} runs units side by side, each in a worktree of its own, but \
             --no-worktree has every unit work in this directory. Drop --no-worktree for this run."
        ));
    }
    let dir = target_dir.filter(|dir| !dir.is_empty())?;
    Some(format!(
        "--workers {workers} runs units side by side, each building in its own worktree, but \
         CARGO_TARGET_DIR is set to {} and every unit would inherit it, so they would share one \
         target directory. Unset it for this run.",
        dir.to_string_lossy()
    ))
}

/// `ContinuousConfig::park_probe`'s default: fifteen minutes. Long enough
/// that an unchanged permanent refusal costs one cheap probe a quarter-hour,
/// short enough that an operator who fixed a policy out of band and told
/// nobody still sees the feature move within one coffee break.
const DEFAULT_PARK_PROBE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// What one attempted unit of work amounted to, for the loop's bookkeeping.
/// Distinct from `BatchReport`'s per-round accounting: this is the verdict
/// on *one feature*, after everything `dispatch_one_unit` tried on it —
/// worktree, agent round, sync, and (if ready and asked for) merge.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DispatchOutcome {
    /// Something the forge can observe changed, or the feature merged.
    Progressed,
    /// Ran, but nothing moved — a candidate for the no-progress counter, not
    /// for backoff: retrying identically might still work once whatever the
    /// agent is stuck on changes.
    NoProgress(String),
    /// An infra-shaped failure — the forge binary was not runnable, a save
    /// failed, the plan could not be reloaded. Worth retrying with backoff:
    /// the same failure next time promotes it to `Permanent` on its own
    /// (see `BackoffPolicy`).
    Transient(String),
    /// Retrying this identically will not help without an operator: a
    /// missing capability grant, or the forge refusing a merge outright.
    Permanent(String),
    /// `forgectl merge-feature` exited non-zero with its own refusal: a gate
    /// the forge holds shut. Handled like `Permanent`, but parked as
    /// `ParkReason::MergeRefused` whatever the refusal text happens to
    /// contain, since that text quotes commit lists and other noise a text
    /// classifier can misread.
    MergeRefused(String),
    /// Selected optimistically, but a live claim from someone else showed up
    /// on reload — not this feature's fault, and not this run's to report;
    /// just skip it this cycle.
    TakenByAnother,
    /// `workctl-vendor-failover`: the round ended with every vendor in the
    /// policy's breaker open. Not a stall and not this feature's fault, so
    /// `ctl-vendor-breaker-operator-controls` stopped parking it: the loop
    /// pauses dispatch until the earliest breaker closes instead, with no
    /// backoff counter, no needs-operator and no parked record.
    VendorExhausted { next_eligible_at: u64, detail: String },
    /// Another unit of this run holds the merge turn and did not give it up
    /// within `MERGE_QUEUE_PATIENCE`. Merges are serial, and nothing is wrong
    /// with this feature or its merge, so nothing is counted, parked or
    /// marked: it is simply offered again after the idle cadence.
    MergeQueued,
    /// A sidecar store this loop's own bookkeeping stands on could not be
    /// read. Nothing about any feature is wrong, so nothing is parked and
    /// nothing is marked needs-operator: the runner stops and names the
    /// file, because every unit it dispatched from here on would fail for
    /// the same reason and be blamed on the feature.
    Engineering(String),
}

/// Read both sidecar stores the loop's bookkeeping stands on, without
/// writing either. An error names the file.
///
/// Called at the top of every cycle and again before each dispatch. On 22
/// October 2026 a breaker file this could not parse made every unit fail
/// inside `invoke_step`, which the loop read as "the agent round did not
/// complete cleanly" and charged to the feature: twelve features marked
/// needs-operator as spins for a fault in one file. A store that cannot be
/// read is this harness's fault, and the only honest thing a loop can do
/// with it is stop and say which file.
fn read_sidecar_stores(db_path: &Path) -> Result<Vec<ParkedRecord>, String> {
    let breakers = vendor_policy::BreakerStore::at(db_path);
    breakers
        .load()
        .map_err(|e| unreadable_sidecar("vendor breaker", breakers.data_path(), &e))?;
    let parking = ParkingStore::at(db_path);
    parking
        .all()
        .map_err(|e| unreadable_sidecar("parking", parking.data_path(), &e))
}

/// The engineering error an unreadable sidecar store stops the runner with.
fn unreadable_sidecar(what: &str, path: &Path, error: &str) -> String {
    format!(
        "the {what} store cannot be read: {error}. \
         Nothing was parked and no feature is at fault. \
         Fix or remove {} and start the runner again.",
        path.display()
    )
}

/// Everything `dispatch_one_unit` needs, owned rather than borrowed — it
/// runs on a spawned thread (see `spawn_cancellable`) against its own fresh
/// `Database::load`, not the caller's, so nothing here may borrow from the
/// outer loop's state.
#[derive(Clone)]
struct DispatchConfig {
    vendor: String,
    flow: String,
    forge: String,
    merge: bool,
    override_checklist: Vec<String>,
    worktree: bool,
    allow_unsandboxed: bool,
    max_steps: u32,
    timeout: u64,
    verbose: bool,
    /// Threaded through to `ExecutionStore::try_claim` — the real
    /// exactly-once gate (criterion 8), see `execution_store.rs`'s module
    /// doc.
    stall_timeout_secs: u64,
}

impl DispatchConfig {
    fn from_continuous(cfg: &ContinuousConfig) -> Self {
        DispatchConfig {
            vendor: cfg.vendor.clone(),
            flow: cfg.flow.clone(),
            forge: cfg.forge.clone(),
            merge: cfg.merge,
            override_checklist: cfg.override_checklist.clone(),
            worktree: cfg.worktree,
            allow_unsandboxed: cfg.allow_unsandboxed,
            max_steps: cfg.max_steps,
            timeout: cfg.timeout,
            verbose: cfg.verbose,
            stall_timeout_secs: cfg.stall_timeout.as_secs(),
        }
    }
}

/// The agent id holding `feature_id`'s live forgectl claim, when that id is
/// not `caller`. `workctl-run-adopts-foreign-claims`: the claim's agent id is
/// what decides whose a feature is. A live-worker record in the execution
/// store does not. Read from a fresh load of `db_path` so a claim another
/// process wrote mid-round is seen. An unreadable plan answers `None`: every
/// caller of this then goes on to a step that reloads and fails on its own.
fn foreign_claimant(db_path: &Path, feature_id: &str, caller: &str, now: u64) -> Option<String> {
    let db = Database::load(db_path).ok()?;
    db.features.get(feature_id).and_then(|f| foreign_claimant_of(f, caller, now))
}

/// [`foreign_claimant`] on a feature already in hand.
fn foreign_claimant_of(feature: &Feature, caller: &str, now: u64) -> Option<String> {
    match forge_core::claim_state(feature, now) {
        forge_core::ClaimState::Held { by, .. } if by != caller => Some(by),
        _ => None,
    }
}

/// Drive `feature_id` as far as one unit of work goes: straight to a merge
/// attempt if the forge already calls it ready, otherwise a full agent round
/// (worktree, flow to completion, sync) followed by a merge attempt if that
/// round left it ready and `--merge` was asked for.
///
/// Owns its own `Database` — reloaded fresh from `db_path` rather than
/// sharing the caller's, since this runs on a spawned thread under
/// `spawn_cancellable` and a timed-out call leaves that thread running in the
/// background with no safe way to hand a borrowed `&mut Database` back.
/// Reloading here also means a feature another process has since claimed is
/// caught before this call touches it (`TakenByAnother`), rather than only
/// at whatever staleness the outer loop's own last reload happened to have.
fn dispatch_one_unit(db_path: std::path::PathBuf, feature_id: String, cfg: DispatchConfig, caller: String) -> DispatchOutcome {
    let mut db = match Database::load(&db_path) {
        Ok(d) => d,
        Err(e) => return DispatchOutcome::Transient(format!("could not load the plan: {}", e)),
    };
    // Before the claim, the worktree or the vendor: a store the loop cannot
    // read is not this feature's problem, and this unit must not be the
    // thing that discovers it by failing.
    if let Err(e) = read_sidecar_stores(&db_path) {
        return DispatchOutcome::Engineering(e);
    }
    let now = now_secs();

    let Some(feature) = db.features.get(&feature_id) else {
        return DispatchOutcome::Permanent(format!("{} is no longer in the plan", feature_id));
    };
    let state = forge_core::claim_state(feature, now);
    if let Some(holder) = state.holder() {
        if holder != caller && !state.is_reclaimable() {
            return DispatchOutcome::TakenByAnother;
        }
    }

    if db.check_merge_ready(&feature_id).is_empty() {
        // An unfinished report is the one hold another agent round can clear,
        // so only that hold falls through to a round. Every other case,
        // including a run without `--merge`, returns here.
        let report_holds = matches!(
            merge_gate::merge_hold(&db, &db_path, &feature_id, &cfg.override_checklist),
            Some(MergeHold::Report(_))
        );
        if !(cfg.merge && report_holds) {
            return attempt_merge_only(&cfg, &db_path, &feature_id);
        }
    }

    if let Err(e) = probe_forge_binary(&cfg.forge) {
        return DispatchOutcome::Transient(format!("forge binary {} is not runnable: {}", cfg.forge, e));
    }

    // The real exactly-once gate (criterion 8) — see `execution_store.rs`'s
    // module doc for why `claim_feature`/`db.save` below, on its own, is not
    // enough to close this race between two `workctl run` processes. Must
    // run *before* that claim save (and before any worktree/vendor work):
    // the loser here touches nothing else at all.
    let execs = ExecutionStore::at(&db_path);
    match execs.try_claim(&feature_id, &caller, now, cfg.stall_timeout_secs) {
        Ok(true) => {}
        Ok(false) => return DispatchOutcome::TakenByAnother,
        Err(e) => {
            return DispatchOutcome::Transient(format!(
                "could not acquire the execution-store gate for {}: {}",
                feature_id, e
            ))
        }
    }

    claim_feature(&mut db, &feature_id, &caller, now);
    if let Err(e) = db.save(&db_path) {
        return DispatchOutcome::Transient(format!("could not save the claim on {}: {}", feature_id, e));
    }

    let before = progress_of(&db, &feature_id);
    let loop_args = LoopArgs {
        vendor: cfg.vendor.clone(),
        flow: cfg.flow.clone(),
        forge: cfg.forge.clone(),
        // Merging is handled explicitly below, once, with the capability
        // preflight `attempt_merge_only`/`attempt_merge` apply — `run_batch`
        // itself never merges anything.
        merge: false,
        max_iterations: 0,
        worktree: cfg.worktree,
        max_steps: cfg.max_steps,
        timeout: cfg.timeout,
        verbose: cfg.verbose,
        max_stalls: 0,
        parallel: 1,
        allow_unsandboxed: cfg.allow_unsandboxed,
    };
    let round = run_batch(
        &mut db,
        &db_path,
        &loop_args,
        std::slice::from_ref(&feature_id),
        &caller,
        &execs,
    );
    // Cause before symptom: a round that ended because every vendor is open
    // would otherwise read as "no progress" and count toward needs-operator,
    // when what it needs is a wait until a vendor reopens.
    //
    // The *effective* spec, not `cfg.vendor` alone: the flow may name its own
    // policy (`vendor_policy::effective_spec`), which is the one `run_batch`
    // just walked, and it is also the one `run_continuous` pauses on. Both
    // asking the same question of the same policy is what keeps a feature
    // from being dispatched again and again into vendors that are all out.
    let spec = vendor_policy::effective_spec(&db, &cfg.flow, &cfg.vendor);
    if let Some(next_eligible_at) = vendor_policy::policy_exhausted_until(&db_path, &spec, now_secs()) {
        return DispatchOutcome::VendorExhausted {
            next_eligible_at,
            detail: format!(
                "vendor exhausted: every vendor in policy {:?} has an open breaker; next eligible at {}",
                spec, next_eligible_at
            ),
        };
    }
    // A BLOCKED reply, or no commit beyond the round's starting head, earned
    // no sync and no CI, and counts toward the no-progress limit.
    if let Some((_, why)) = round.no_progress.iter().find(|(id, _)| *id == feature_id) {
        return DispatchOutcome::NoProgress(why.clone());
    }
    if !round.syncable.contains(&feature_id) {
        return DispatchOutcome::NoProgress("the agent round did not complete cleanly".to_string());
    }
    // `workctl-claim-execution-map`: the round's own renewal found the claim
    // no longer ours and told the attempt to stop — someone else's claim, not
    // this feature's fault, so it is reported as such rather than as a stall.
    if let Ok(Some(record)) = execs.get(&feature_id) {
        if record.stop.is_some() {
            return DispatchOutcome::TakenByAnother;
        }
    }

    // The round may have ended after another agent took the claim. Its
    // feature is then that agent's to sync and merge, not this one's.
    if foreign_claimant(&db_path, &feature_id, &caller, now_secs()).is_some() {
        return DispatchOutcome::TakenByAnother;
    }
    let synced = match forge_sync_or_conflict(&mut db, &db_path, &cfg.forge, &feature_id) {
        Ok(synced) => synced,
        Err(paths) => return trunk_conflict_outcome(&paths),
    };
    if !synced.succeeded() {
        return DispatchOutcome::Transient(format!(
            "{} could not be re-observed after the round",
            feature_id
        ));
    }

    // An unfinished report falls through to the progress check: an agent that
    // moved the work forward without finishing it should get the next round.
    // Every other hold, and a clean merge, returns here.
    let mut report_hold = None;
    if cfg.merge && db.check_merge_ready(&feature_id).is_empty() {
        match merge_gate::merge_hold(&db, &db_path, &feature_id, &cfg.override_checklist) {
            Some(MergeHold::Report(reason)) => {
                println!("[run] {} held from merge: {}", feature_id, reason);
                report_hold = Some(reason);
            }
            Some(hold @ MergeHold::OpenChecklist(_)) => {
                return DispatchOutcome::NoProgress(format!("held from merge: {}", hold.reason()))
            }
            None if foreign_claimant(&db_path, &feature_id, &caller, now_secs()).is_some() => {
                return DispatchOutcome::TakenByAnother
            }
            None => {
                return match attempt_merge(&cfg, &db_path, &feature_id) {
                    Ok(()) => DispatchOutcome::Progressed,
                    Err(outcome) => outcome,
                }
            }
        }
    }

    let after = progress_of(&db, &feature_id);
    if before != after {
        DispatchOutcome::Progressed
    } else {
        DispatchOutcome::NoProgress(match report_hold {
            Some(reason) => format!("held from merge: {}", reason),
            None => "no observable progress (status/branch/CI/review unchanged)".to_string(),
        })
    }
}

/// A feature the forge already calls ready when it is selected: nothing an
/// agent round would add, so this either merges it (if asked to) or reports
/// why it did not, without touching a worktree or spending an agent call.
fn attempt_merge_only(cfg: &DispatchConfig, db_path: &Path, feature_id: &str) -> DispatchOutcome {
    if !cfg.merge {
        return DispatchOutcome::NoProgress(
            "already ready to merge, but this run was not started with --merge".to_string(),
        );
    }
    match attempt_merge(cfg, db_path, feature_id) {
        Ok(()) => DispatchOutcome::Progressed,
        Err(outcome) => outcome,
    }
}

/// Try the merge itself, classifying a failure the way the rest of this
/// module's retry/needs-operator split expects: a spawn failure ("could not
/// run <forge>: ...") is infra-shaped and worth retrying; everything else —
/// including flowd refusing the gate action, which `forgectl merge-feature`
/// itself now asks flowd about on every call (`flowd-gate-authority`) — is
/// not. There is no local capability grant to pre-check any more: merge
/// authority lives entirely in flowd's own `/etc/flowd/policy.yaml`, an
/// operator sets it once out of band, and this function simply attempts the
/// call and trusts `merge_feature`'s own two-check contract (exit code plus
/// stdout announcement) to say whether it happened.
fn attempt_merge(cfg: &DispatchConfig, db_path: &Path, feature_id: &str) -> Result<(), DispatchOutcome> {
    // Checked here as well as in `dispatch_one_unit`, so that no path to
    // `merge-feature` skips the gate. The plan is read fresh: this may run
    // after a round has just written an agent report.
    let db = Database::load(db_path).map_err(|e| {
        DispatchOutcome::Transient(format!("could not load the plan to check the merge gate: {}", e))
    })?;
    if let Some(hold) = merge_gate::merge_hold(&db, db_path, feature_id, &cfg.override_checklist) {
        return Err(DispatchOutcome::NoProgress(format!("held from merge: {}", hold.reason())));
    }
    // One merge at a time per plan, however many workers run. The forge then
    // sees every later merge on a trunk that already moved, and refuses it as
    // behind trunk until it has been through CI on the new trunk.
    let Some(turn) = take_merge_turn(db_path) else {
        return Err(DispatchOutcome::MergeQueued);
    };
    let merged = merge_feature(&cfg.forge, db_path, feature_id);
    drop(turn);
    match merged {
        Ok(_) => Ok(()),
        Err(e) if e.starts_with("could not run ") => Err(DispatchOutcome::Transient(e)),
        Err(e) if e.starts_with(&format!("exit {}:", forge_core::exit::EXIT_CAPABILITY)) => {
            Err(DispatchOutcome::Permanent(e))
        }
        Err(e) if is_behind_trunk_refusal(&e) => Err(resync_behind_trunk(cfg, db_path, feature_id, &e)),
        Err(e) if e.starts_with("exit ") => Err(DispatchOutcome::MergeRefused(e)),
        Err(e) => Err(DispatchOutcome::Permanent(e)),
    }
}

/// How long a unit waits for another unit's merge before it gives the turn up
/// and is offered again later. A merge is seconds; a wedged one must not make
/// every other unit of the run time out behind it.
const MERGE_QUEUE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(15);

/// The merge turn of each plan this process runs, keyed by plan path so that
/// two plans in one process (the unit tests) never queue behind each other.
/// A flag rather than a `Mutex`, because the turn is taken by polling.
static MERGE_TURNS: std::sync::Mutex<Vec<(std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicBool>)>> =
    std::sync::Mutex::new(Vec::new());

/// Holds one plan's merge turn until dropped.
struct MergeTurn(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for MergeTurn {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Wait up to `MERGE_QUEUE_PATIENCE` for the plan's merge turn. `None` when
/// the turn stayed taken, or when this unit was asked to stop meanwhile.
fn take_merge_turn(db_path: &Path) -> Option<MergeTurn> {
    let taken = {
        let mut turns = MERGE_TURNS.lock().unwrap_or_else(|e| e.into_inner());
        match turns.iter().find(|(path, _)| path == db_path) {
            Some((_, flag)) => std::sync::Arc::clone(flag),
            None => {
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                turns.push((db_path.to_path_buf(), std::sync::Arc::clone(&flag)));
                flag
            }
        }
    };
    let deadline = std::time::Instant::now() + MERGE_QUEUE_PATIENCE;
    loop {
        if forge_agent::current_runtime_cancel().is_some_and(|c| c.is_requested()) {
            return None;
        }
        if taken
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            return Some(MergeTurn(taken));
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether a `merge-feature` refusal says the branch, or its green verdict,
/// does not contain trunk. That is the one refusal this harness can clear
/// itself: merge trunk into the branch and re-sync.
fn is_behind_trunk_refusal(refusal: &str) -> bool {
    ["verdict-behind-trunk", "branch-behind", "does not contain trunk"]
        .iter()
        .any(|needle| refusal.contains(needle))
}

/// The trunk-merge-and-resync path for a behind-trunk merge refusal:
/// `forge_sync` merges trunk into the branch (`workctl-merges-trunk-before-sync`)
/// and has the forge observe it again, which reruns CI on the new head. The
/// next cycle retries the merge. Not a park: nothing is wrong that waiting
/// would fix, and nothing an operator has to do.
fn resync_behind_trunk(cfg: &DispatchConfig, db_path: &Path, feature_id: &str, refusal: &str) -> DispatchOutcome {
    println!("[run] {} is behind trunk; merging trunk and re-syncing before the next merge", feature_id);
    let mut db = match Database::load(db_path) {
        Ok(db) => db,
        Err(e) => return DispatchOutcome::Transient(format!("could not load the plan to re-sync: {}", e)),
    };
    let before = progress_of(&db, feature_id);
    match forge_sync_or_conflict(&mut db, db_path, &cfg.forge, feature_id) {
        Err(paths) => return trunk_conflict_outcome(&paths),
        Ok(synced) if synced.succeeded() => {}
        Ok(_) => {
            return DispatchOutcome::Transient(format!(
                "{} could not be re-synced after a behind-trunk merge refusal",
                feature_id
            ))
        }
    }
    if progress_of(&db, feature_id) != before {
        DispatchOutcome::Progressed
    } else {
        DispatchOutcome::NoProgress(format!(
            "merge refused behind trunk, and merging trunk and re-syncing changed nothing: {}",
            refusal
        ))
    }
}

/// A trunk merge that conflicted stopped the sync before CI. The agent can
/// resolve it, so it is no progress for the next round to fix, not a backoff.
fn trunk_conflict_outcome(paths: &[String]) -> DispatchOutcome {
    DispatchOutcome::NoProgress(format!(
        "merging trunk into the branch conflicts in {}; sync and CI stopped, and the next round is told",
        paths.join(", ")
    ))
}

/// A worker thread this process started for one unit of work, and the stop
/// token its vendor runs read. The thread cannot be killed, so once the loop
/// gives up on it the feature stays out of selection until `finished` says
/// the worker really ended, and the run returns only after `await_stop`
/// confirms that.
struct AbandonedCall {
    /// Clears when the worker thread has ended.
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shared with the worker: `forge_agent::invoke` kills its vendor and
    /// confirms the container stopped once this is requested.
    cancel: std::sync::Arc<forge_agent::RuntimeCancel>,
}

impl AbandonedCall {
    fn finished(&self) -> bool {
        !self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `Ok` only when no vendor run under this worker is still live and every
    /// vendor stop it made was confirmed. Anything else means a writer may
    /// still be running.
    fn stop_confirmed(&self) -> Result<(), String> {
        if let Some(detail) = self.cancel.unconfirmed() {
            return Err(detail);
        }
        if self.cancel.has_live_run() {
            return Err("a vendor run is still live".to_string());
        }
        Ok(())
    }

    /// Why `stop_confirmed` refused, for the operator and the parking record.
    fn unconfirmed_reason(&self) -> String {
        self.stop_confirmed()
            .err()
            .unwrap_or_else(|| "its runtime was not confirmed stopped".to_string())
    }

    /// Wait up to `grace` for the worker thread itself to return.
    fn wait_finished(&self, grace: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + grace;
        while !self.finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(CONTINUOUS_POLL_INTERVAL);
        }
        self.finished()
    }

    /// Request a stop and wait up to `grace` for any live vendor run to
    /// return. A worker with no vendor run is not waited on: it may be stuck
    /// in non-vendor work, which must not hold the process open.
    fn await_stop(&self, grace: std::time::Duration) -> Result<(), String> {
        self.cancel.request();
        let deadline = std::time::Instant::now() + grace;
        while self.cancel.has_live_run() && std::time::Instant::now() < deadline {
            std::thread::sleep(CONTINUOUS_POLL_INTERVAL);
        }
        self.stop_confirmed()
    }
}

/// How long a stop request may take to be confirmed before the run returns
/// with the feature parked. A vendor container stops in seconds, so this is
/// generous without letting a wedged worker hold the process open forever.
const STOP_CONFIRM_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the drain waits, after a confirmed vendor stop, for the worker
/// thread to return before it leaves the claim to its lease.
const WORKER_UNWIND_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Start `f` on its own thread under a fresh stop token and hand its answer to
/// `deliver`. The returned call is the loop's only handle on the thread: it
/// says when the thread has ended and carries the token a stop is requested
/// through. Nothing is requested here.
fn spawn_cancellable<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
    deliver: impl FnOnce(T) + Send + 'static,
) -> AbandonedCall {
    let call = AbandonedCall {
        running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        cancel: std::sync::Arc::new(forge_agent::RuntimeCancel::default()),
    };
    let worker_running = std::sync::Arc::clone(&call.running);
    let worker_cancel = std::sync::Arc::clone(&call.cancel);
    std::thread::spawn(move || {
        struct Finished(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        // Dropped after `deliver` returns, so a unit that reads as finished
        // has already handed over its answer, if it had one.
        let _finished = Finished(worker_running);
        deliver(forge_agent::with_runtime_cancel(worker_cancel, f));
    });
    call
}

/// One unit of work this run started, kept until the run is done with it.
/// This is the run's live set: `deadline` is `Some` while the unit is within
/// its `--work-timeout` and its answer is still awaited, and `None` once the
/// unit was given up on (timed out, or stopped by a shutdown), when only its
/// thread ending and its vendor stop remain to be settled.
struct ActiveDispatch {
    call: AbandonedCall,
    /// Which spawn this is, so an answer that arrives late from an earlier
    /// unit on the same feature is never taken for this one's.
    seq: u64,
    deadline: Option<std::time::Instant>,
}

impl ActiveDispatch {
    fn is_live(&self) -> bool {
        self.deadline.is_some()
    }
}

/// An answer a unit sent: feature id, spawn sequence, outcome.
type UnitAnswer = (String, u64, DispatchOutcome);

/// Block until a unit has answered, a unit's deadline has passed, a unit's
/// thread has ended, `shutdown` is set, or `until` (when given) is reached.
/// Answers received on the way are left in `inbox`. Never reloads or decides
/// anything: the caller does, once per return, so the plan is read when
/// something happened rather than on every poll.
fn wait_for_unit_event(
    answers: &std::sync::mpsc::Receiver<UnitAnswer>,
    inbox: &mut Vec<UnitAnswer>,
    active: &HashMap<String, ActiveDispatch>,
    shutdown: &std::sync::atomic::AtomicBool,
    until: Option<std::time::Instant>,
) {
    loop {
        let now = std::time::Instant::now();
        let live = || active.values().filter(|a| a.is_live());
        if shutdown.load(std::sync::atomic::Ordering::SeqCst)
            || !inbox.is_empty()
            || until.is_some_and(|t| now >= t)
            || live().any(|a| a.deadline.is_some_and(|d| now >= d) || a.call.finished())
        {
            return;
        }
        if let Ok(answer) = answers.recv_timeout(CONTINUOUS_POLL_INTERVAL) {
            inbox.push(answer);
        }
    }
}

/// Sleep up to `duration`, polling `shutdown` the same way `wait_for_unit_event`
/// does, so the idle WAIT state (criterion 2) responds to SIGTERM within
/// `CONTINUOUS_POLL_INTERVAL` instead of sleeping the full idle timeout.
/// Returns whether the sleep ran to completion (`false` means interrupted).
fn interruptible_sleep(duration: std::time::Duration, shutdown: &std::sync::atomic::AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + duration;
    loop {
        if shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(CONTINUOUS_POLL_INTERVAL));
    }
}

/// The process-wide SIGTERM flag `install_sigterm_handler` sets, and the one
/// `workctl run`'s real CLI entry point passes into `run_continuous`. Tests
/// build their own `AtomicBool` instead of touching this one — see
/// `install_sigterm_handler`'s doc comment.
static SIGTERM_RECEIVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The raw signal number for SIGTERM on every platform this project ships
/// for (Linux, the Docker images, `scripts/e2e.sh`) — POSIX fixes it at 15,
/// so this is not worth a `libc` dependency to look up.
const SIGTERM: std::os::raw::c_int = 15;

extern "C" fn record_sigterm(_signum: std::os::raw::c_int) {
    // `store` is async-signal-safe; nothing else in this handler is, which is
    // why it is the only thing here. The loop's own polling notices the flag
    // from ordinary (non-signal) context.
    SIGTERM_RECEIVED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Install a process-wide SIGTERM handler and return the flag it sets.
///
/// Raw `extern "C"` FFI against libc's `signal(2)` rather than a
/// signal-handling crate — `forge-supervisor`'s module doc already commits
/// this workspace to "no signal-handling or process crates", and every Rust
/// binary already links libc on the platforms this ships for, so declaring
/// the one function needed adds no dependency. `run_continuous`'s CLI entry
/// point calls this exactly once per process; unit tests never call it —
/// installing a real process-wide signal handler from a test would affect
/// every other test in the same binary, running in parallel, which is
/// exactly the ambient-global trap `caller_identity`'s doc comment already
/// warns about for `$FORGECTL_AGENT`. Tests instead construct their own
/// `AtomicBool` and pass it to `run_continuous` directly, pre-set to `true`
/// to exercise "already shutting down" or left `false` and never signaled.
#[cfg(unix)]
fn install_sigterm_handler() -> &'static std::sync::atomic::AtomicBool {
    unsafe {
        extern "C" {
            fn signal(
                signum: std::os::raw::c_int,
                handler: extern "C" fn(std::os::raw::c_int),
            ) -> usize;
        }
        signal(SIGTERM, record_sigterm);
    }
    &SIGTERM_RECEIVED
}

#[cfg(not(unix))]
fn install_sigterm_handler() -> &'static std::sync::atomic::AtomicBool {
    // No SIGTERM to catch; the flag simply never gets set, so the loop only
    // ever stops via --limit/--max-idle or a process kill.
    &SIGTERM_RECEIVED
}

/// Progress reported as the continuous loop runs, so the caller (the real
/// CLI entry point, or a test) owns all output — the same split
/// `forge_supervisor::SupervisorEvent` uses for the same reason.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContinuousEvent {
    NoReadyWork,
    Waiting { secs: u64 },
    Dispatching { id: String },
    Progressed { id: String },
    NoProgress { id: String, count: u32, max: u32, reason: String },
    TransientFailure { id: String, attempt: u32, reason: String },
    RetryScheduled { id: String, delay_secs: u64 },
    Stalled { id: String, timeout_secs: u64 },
    NeedsOperator { id: String, reason: String },
    LimitReached { limit: u32 },
    MaxIdleReached { max_idle: u32 },
    ShuttingDown,
    /// `ctl-run-restarts-on-new-build`: the build this process is running is
    /// no longer the one installed at its own path, so it is stopping.
    BuildReplaced {
        running: String,
        installed: String,
        how: String,
    },
    /// `workctl-resumable-workers` criterion 7: one durable execution
    /// record's recovery state, as classified purely from persisted state
    /// at startup reconciliation — never from anything a prior process or
    /// model conversation said.
    Reconciled { id: String, state: RecoveryState },
    /// `workctl-run-adopts-foreign-claims`: startup found an execution record
    /// for a feature whose live forgectl claim belongs to another agent id,
    /// and left it entirely to that agent.
    ///
    /// `detail` says what is known of the holder: its pid and host when the
    /// claim recorded them, or that it cannot be verified when it did not.
    ForeignClaimSkipped { id: String, claimant: String, detail: String },
    /// `workctl-restart-reclaims-dead-instance-claims`: a foreign claim whose
    /// recorded holder process is verifiably gone from this node. The claim
    /// was released so the feature redispatches, resuming from its worktree.
    DeadClaimReclaimed { id: String, claimant: String, pid: u32, host: String },
    /// `workctl-parking`: a refused or busy feature now has a durable parked
    /// record saying why it waits and when it may next be tried.
    Parked {
        id: String,
        reason: ParkReason,
        fingerprint: String,
        retry_after_secs: u64,
    },
    /// A parked feature was admitted back into selection, and why.
    Resumed { id: String, trigger: ResumeTrigger },
    /// `ctl-vendor-breaker-operator-controls`: every vendor in the policy has
    /// an open breaker. Dispatch pauses until the earliest one closes and
    /// nothing is parked — the vendors are out, the features are fine. Each
    /// pause re-reads the breaker store, so `workctl vendor breaker reset`
    /// is picked up on the next recheck without a restart.
    VendorsExhausted {
        next_eligible_at: u64,
        wait_secs: u64,
        detail: String,
    },
    /// An operator released a parked record out of band (`workctl unpark`),
    /// so this process drops the in-memory bookkeeping that would otherwise
    /// keep the feature out of its own selection until a restart.
    Unparked { id: String },
    /// A store this loop stands on cannot be read. The runner stops; nothing
    /// is parked and nothing is marked needs-operator.
    EngineeringStop { reason: String },
}

/// Map a refusal's text to a typed [`ParkReason`]. Text-shaped on purpose:
/// the refusals this loop sees arrive as strings from `merge_feature`'s
/// two-check contract and from the forge's stderr, and the exit codes they
/// embed (`exit 3` is `EXIT_CAPABILITY`) are the most reliable signal in
/// them. Anything unrecognized is `Unknown`, which parks under the slow
/// probe — never a tight retry.
fn classify_refusal(reason: &str) -> ParkReason {
    let lower = reason.to_ascii_lowercase();
    let capability_exit = format!("exit {}:", forge_core::exit::EXIT_CAPABILITY);
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    // Vendor exhaustion first: its message names the vendor *policy*, which
    // must not read as a flowd policy denial.
    // `429` only as a word of its own: refusals quote commit lists, and a
    // short sha such as `57429d3` must not read as an HTTP status.
    let status_429 = lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "429");
    if status_429 || has(&["quota", "rate limit", "rate-limit", "exhausted the vendor", "vendor exhausted"]) {
        ParkReason::VendorExhausted
    } else if lower.contains(&capability_exit) || has(&["capabilit", "policy", "denied", "not granted", "no grant"]) {
        ParkReason::PolicyDenied
    } else if has(&["no longer in the plan", "invalid spec", "spec is", "is a draft", "draft feature"]) {
        ParkReason::InvalidSpec
    } else if has(&["not runnable", "could not run", "taken by another", "busy", "holding it"]) {
        ParkReason::Busy
    } else {
        ParkReason::Unknown
    }
}

/// A stable digest of everything about a feature's *spec* that an operator
/// would edit to fix an `InvalidSpec` refusal. Changing any of it changes the
/// fingerprint, which resumes the parked feature at once.
fn spec_revision(feature: &Feature) -> String {
    parking_store::fingerprint(&[
        &feature.problem,
        &feature.acceptance_criteria.join("\n"),
        &feature.test_plan.join("\n"),
        &feature.agent_handoff,
        &feature.expected_touchpoints.join("\n"),
        &feature.dependencies.join("\n"),
        &feature.draft.to_string(),
    ])
}

/// The observable inputs a `Spin` is stuck on: the same fields `progress_of`
/// compares, plus the spec. If none of these moved, re-running the agent
/// round is expected to spin identically.
fn inputs_revision(feature: &Feature) -> String {
    parking_store::fingerprint(&[
        &spec_revision(feature),
        &feature.status.to_string(),
        feature.branch_sha.as_deref().unwrap_or(""),
        &feature.ci_checks_green.to_string(),
        &feature.review_verdict.to_string(),
        &feature.mergeable.to_string(),
        &feature.branch_behind.to_string(),
    ])
}

/// The causal fingerprint of one refusal, per reason. `detail` is the
/// refusal text for the reasons whose cause lives outside anything this
/// harness can read (a flowd policy, a vendor's quota): for those a changed
/// *message* is the only locally visible revision, and the slow probe covers
/// the rest. For `InvalidSpec` and `Spin`/`Unknown` the inputs are the
/// feature's own fields, which this loop reloads every cycle.
fn refusal_fingerprint(feature: Option<&Feature>, reason: ParkReason, detail: &str) -> String {
    let id = feature.map(|f| f.id.as_str()).unwrap_or("");
    match reason {
        ParkReason::Busy | ParkReason::VendorExhausted => parking_store::fingerprint(&[id, reason.as_str()]),
        ParkReason::PolicyDenied => parking_store::fingerprint(&[id, reason.as_str(), &strip_digits(detail)]),
        ParkReason::InvalidSpec => {
            let rev = feature.map(spec_revision).unwrap_or_default();
            parking_store::fingerprint(&[id, reason.as_str(), &rev])
        }
        ParkReason::Spin | ParkReason::MergeRefused | ParkReason::Unknown => {
            let rev = feature.map(inputs_revision).unwrap_or_default();
            parking_store::fingerprint(&[id, reason.as_str(), &rev])
        }
    }
}

/// Refusal text with digits removed, so a message that embeds a pid, a
/// timestamp, or an attempt count still fingerprints as the same refusal.
fn strip_digits(text: &str) -> String {
    text.chars().filter(|c| !c.is_ascii_digit()).collect()
}

/// Everything `park_feature` needs beyond the refusal itself.
struct ParkCtx<'a> {
    db: &'a Database,
    execs: &'a ExecutionStore,
    parking: &'a ParkingStore,
    base_secs: u64,
    probe_secs: u64,
    /// Features whose durable park this process has written, as it writes
    /// them. The loop compares it against the store at the top of each cycle
    /// to see what an operator's `workctl unpark` released out of band — so a
    /// park must enter this set the moment it lands on disk, not a cycle
    /// later, or a release that arrives in between is never noticed.
    ///
    /// A park the store *refused* is deliberately absent: its only exclusion
    /// is this process's own `needs_operator` memory, and nothing should
    /// mistake a failed write for an operator's decision.
    written: &'a std::cell::RefCell<HashSet<String>>,
}

/// Durably park `feature_id` for `reason`, emitting `Parked`. Returns the
/// record's `retry_after` so a caller that cannot persist (a store error) can
/// still fall back to an in-memory exclusion of the same length.
fn park_feature(
    ctx: &ParkCtx,
    feature_id: &str,
    reason: ParkReason,
    detail: &str,
    now: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    let policy = reason.default_policy(ctx.base_secs, ctx.probe_secs);
    park_feature_with_policy(ctx, feature_id, reason, detail, now, policy, on_event)
}

/// Park `feature_id` because its runtime may still be writing. The claim is
/// kept on purpose: releasing it would let another dispatch start beside the
/// writer. Every caller that cannot confirm a stop goes through here, so the
/// refusal reads the same whether it came from this process or a restart.
fn park_unconfirmed(
    ctx: &ParkCtx,
    feature_id: &str,
    detail: &str,
    now: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    park_feature(
        ctx,
        feature_id,
        ParkReason::Unknown,
        &format!("runtime termination unconfirmed, claim held: {}", detail),
        now,
        on_event,
    )
}

/// How often a feature parked for an unconfirmed runtime is probed again,
/// used on the startup path where no `ContinuousConfig` is in scope.
const STARTUP_UNCONFIRMED_PROBE: std::time::Duration = std::time::Duration::from_secs(60);

/// `park_feature` with the retry policy chosen by the caller — for a
/// `VendorExhausted` park, whose retry time is the breaker's own
/// next-eligible time rather than a reason-shaped backoff.
fn park_feature_with_policy(
    ctx: &ParkCtx,
    feature_id: &str,
    reason: ParkReason,
    detail: &str,
    now: u64,
    policy: RetryPolicy,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    let feature = ctx.db.features.get(feature_id);
    let fingerprint = refusal_fingerprint(feature, reason, detail);
    let exec_id = ctx
        .execs
        .get(feature_id)
        .ok()
        .flatten()
        .map(|r| r.exec_id)
        .filter(|e| !e.is_empty());
    match ctx.parking.park(
        feature_id,
        exec_id,
        reason,
        fingerprint.clone(),
        now,
        policy,
        Some(detail.to_string()),
    ) {
        Ok(record) => {
            ctx.written.borrow_mut().insert(feature_id.to_string());
            let retry_after = record.retry_after();
            on_event(&ContinuousEvent::Parked {
                id: feature_id.to_string(),
                reason,
                fingerprint,
                retry_after_secs: retry_after.saturating_sub(now),
            });
            retry_after
        }
        Err(e) => {
            eprintln!("[run] could not park {}: {}", feature_id, e);
            now.saturating_add(ctx.probe_secs.max(1))
        }
    }
}

/// Whether `feature_id`'s parked record (if any) admits it at `now`, given
/// the fingerprint its current inputs produce. `Ok(None)` means not parked.
fn parking_trigger(
    db: &Database,
    parking: &ParkingStore,
    feature_id: &str,
    now: u64,
) -> Option<(ParkedRecord, Option<ResumeTrigger>)> {
    let record = parking.get(feature_id).ok().flatten()?;
    let detail = record.evidence.clone().unwrap_or_default();
    let current = refusal_fingerprint(db.features.get(feature_id), record.reason, &detail);
    let trigger = record.resume_trigger(now, &current);
    Some((record, trigger))
}

/// Whether this run's own parking, backoff, cooldown and needs-operator
/// bookkeeping admits `id` for selection. That bookkeeping is local to this
/// process, so the plan's selectors cannot know about it.
fn candidate_admitted(
    db: &Database,
    id: &str,
    now: u64,
    needs_operator: &HashMap<String, String>,
    retry_state: &HashMap<String, RetryState>,
    execs: &ExecutionStore,
    parking: &ParkingStore,
) -> bool {
    // `workctl-parking`: a parked feature is admitted only by its own
    // resumption trigger (changed inputs, elapsed backoff, or the slow
    // probe) — never by this process having merely forgotten about it.
    // A feature that is needs-operator but somehow *not* parked (the
    // parking write failed) stays excluded for this run, as before.
    match parking_trigger(db, parking, id, now) {
        Some((_, None)) => return false,
        Some((_, Some(_))) => {}
        None if needs_operator.contains_key(id) => return false,
        None => {}
    }
    let past_backoff = match retry_state.get(id) {
        Some(state) => now >= state.retry_after,
        None => true,
    };
    // Criterion 5's durable cooldown: an abandoned attempt with real
    // progress on file is released (so `forge_core` itself considers it
    // free) but stays out of *this loop's own* selection until its
    // cooldown elapses — the durable analogue of `retry_state` above,
    // and the reason it is checked the same way, as one more exclusion
    // on top of what `ready_ordered` already offered.
    let record = execs.get(id).ok().flatten();
    let past_cooldown = record
        .as_ref()
        .and_then(|r| r.cooldown_until)
        .is_none_or(|until| now >= until);
    // `workctl-claim-execution-map`: a feature whose recorded runtime is
    // verifiably alive in some other process is that process's — never
    // offered here, whatever the claim's owner string says.
    let live_elsewhere = record
        .as_ref()
        .and_then(|r| r.runtime.as_ref())
        .is_some_and(|rt| rt.is_live_elsewhere());
    past_backoff && past_cooldown && !live_elsewhere
}

/// The first feature in the plan's pick order that `candidate_admitted`
/// lets through: the pick a run with one worker makes.
#[cfg(test)]
fn pick_candidate(
    db: &Database,
    caller: &str,
    now: u64,
    needs_operator: &HashMap<String, String>,
    retry_state: &HashMap<String, RetryState>,
    execs: &ExecutionStore,
    parking: &ParkingStore,
) -> Option<String> {
    // The whole pick order, not `select_batch`: its speculative slots drop
    // blind and same-group candidates, so a second ready feature can be
    // missing from it. `ready_ordered`'s head is `select_next`, so the first
    // admitted entry is the same pick whenever the primary is admitted.
    db.ready_ordered(Some(caller), now)
        .into_iter()
        .find(|id| candidate_admitted(db, id, now, needs_operator, retry_state, execs, parking))
}

/// Who holds a claim no caller can match, so a selector reading the view it
/// is applied to skips the feature.
const HIDDEN_CLAIMANT: &str = "\u{0}workctl-run-hidden";

/// How many ready waves one pick looks through before it stops. Each look
/// hides what it has judged, so a plan whose head conflicts with something
/// running still reaches the features behind it; the bound only keeps a
/// pathological plan from costing a selector run per ready feature. What
/// lies past it is offered again at the next pick.
const MAX_WAVE_LOOKS: usize = 8;

/// Whether `id` may start while `occupied` run: the rule `select_batch`
/// applies to a speculative slot, applied against units already in flight,
/// which a selector cannot see. Not parallel-safe, undeclared touchpoints on
/// either side, overlapping touchpoints, or a shared group all refuse.
/// Nothing running accepts anything, as `select_batch` accepts its head.
fn fits_beside_running(db: &Database, id: &str, occupied: &[String]) -> bool {
    if occupied.is_empty() {
        return true;
    }
    let Some(candidate) = db.features.get(id) else {
        return false;
    };
    if !candidate.parallel_safe || candidate.expected_touchpoints.is_empty() {
        return false;
    }
    let group_of = |feature_id: &str| {
        let target = forge_core::GroupChild::Feature(feature_id.to_string());
        db.groups.values().find(|g| g.children.contains(&target)).map(|g| g.id.clone())
    };
    let group = group_of(id);
    occupied.iter().all(|running| {
        let Some(other) = db.features.get(running) else {
            return true;
        };
        !other.expected_touchpoints.is_empty()
            && !(group.is_some() && group == group_of(running))
            && forge_core::shared_touchpoints(candidate, other).is_empty()
    })
}

/// Everything `pick_wave` reads besides the plan.
struct PickCtx<'a> {
    caller: &'a str,
    now: u64,
    needs_operator: &'a HashMap<String, String>,
    retry_state: &'a HashMap<String, RetryState>,
    execs: &'a ExecutionStore,
    parking: &'a ParkingStore,
    /// Features this run has a thread on or a stop unconfirmed for: never
    /// offered again while that holds.
    held: &'a HashSet<String>,
    /// The features of units running now, within their time. A pick must fit
    /// beside every one of them.
    running: &'a [String],
}

/// Up to `free` features to start now, in the plan's pick order.
///
/// They come from the plan's ready wave, `select_batch`: the head, and
/// parallel-safe work of other groups whose declared touchpoints are
/// disjoint from every other pick. The selector is shown a view of the plan
/// in which everything this run must not offer — what its own bookkeeping
/// excludes, what already runs — is held by someone else, so what it returns
/// is what may be started, and `fits_beside_running` then holds each pick
/// against the units already in flight, whose declarations the selector
/// cannot compare. With nothing running and one slot this is the head of the
/// pick order, the pick the serial loop always made.
fn pick_wave(db: &Database, ctx: &PickCtx, free: usize) -> Vec<String> {
    if free == 0 {
        return Vec::new();
    }
    let mut view = db.features.clone();
    let hide = |view: &mut HashMap<String, Feature>, id: &str| {
        if let Some(f) = view.get_mut(id) {
            f.claimed_by = Some(HIDDEN_CLAIMANT.to_string());
            f.claimed_at = Some(ctx.now);
        }
    };
    for id in db.ready_ordered(Some(ctx.caller), ctx.now) {
        let admitted = !ctx.held.contains(&id)
            && !ctx.running.contains(&id)
            && candidate_admitted(db, &id, ctx.now, ctx.needs_operator, ctx.retry_state, ctx.execs, ctx.parking);
        if !admitted {
            hide(&mut view, &id);
        }
    }

    let mut occupied: Vec<String> = ctx.running.to_vec();
    let mut chosen: Vec<String> = Vec::new();
    for _ in 0..MAX_WAVE_LOOKS {
        if chosen.len() >= free {
            break;
        }
        let wave = forge_core::select_batch(
            &view,
            &db.gated(),
            &db.select_history,
            Some(ctx.caller),
            ctx.now,
            free - 1,
        );
        if wave.is_empty() {
            break;
        }
        // A wave is disjoint from itself; it is held against what was
        // already in flight before it, not against its own members.
        let before = occupied.clone();
        for id in wave {
            hide(&mut view, &id);
            if chosen.len() < free && fits_beside_running(db, &id, &before) {
                occupied.push(id.clone());
                chosen.push(id);
            }
        }
    }
    chosen
}

/// Drive `db_path`'s plan continuously: WAIT on no ready work instead of
/// exiting, isolate one feature's failure from every other, and stop only on
/// an explicit bound (`--limit`/`--max-idle`) or `shutdown` being set. See
/// this module's doc comment for the state machine as a whole.
fn run_continuous(
    db: &mut Database,
    db_path: &Path,
    cfg: ContinuousConfig,
    caller: &str,
    shutdown: &std::sync::atomic::AtomicBool,
    mut on_event: impl FnMut(&ContinuousEvent),
) -> CommandOutcome {
    if let Err(e) = vendor_policy::resolve_policy(db, &cfg.vendor) {
        println!("{}", e);
        return CommandOutcome::refused();
    }
    if db.flow_get(&cfg.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", cfg.flow);
        return CommandOutcome::refused();
    }
    // Fail fast if the forge is not even configured to run at all — a
    // condition no retry loop below can fix, unlike the transient failures
    // that loop exists for (criterion 2/4 of `eng-plan-standalone`, applied
    // the same way `run_loop` already applies it).
    if let Err(outcome) = require_forge(
        &cfg.forge,
        "--forge",
        &[
            ForgeOp::EnsureWorktree,
            ForgeOp::FindWorktree,
            ForgeOp::SyncAll,
            ForgeOp::MergeFeature,
            ForgeOp::CleanupWorktrees,
        ],
    ) {
        return outcome;
    }

    let pid_path = pid_file_path(db_path);
    // `ctl-run-restarts-on-new-build`: a replaced runner exits for a
    // supervisor to restart, and the restart must not land beside a runner
    // that is still draining its last unit. Two runners on one plan race for
    // the same claims, and the sidecar already says whether one is live.
    if let Some(existing) = read_pid_file(&pid_path) {
        if process_matches(existing.supervisor, existing.supervisor_started.as_deref()) {
            println!(
                "workctl run refuses to start: a runner is already live on this plan \
                 (pid {}, build {}, {}).\n\
                 Stop it first:  workctl supervisor stop",
                existing.supervisor,
                existing.supervisor_build.as_deref().unwrap_or("not recorded"),
                pid_path.display()
            );
            return CommandOutcome::refused();
        }
        // A record whose process is gone, or whose PID now belongs to
        // something else, is stale — `supervisor status` already removes it
        // on sight, so starting over the top of it is the same judgement.
    }
    // Captured before the first cycle so there is something to compare the
    // path against, and recorded in the sidecar so `status` can say which
    // build the live runner is on.
    let runner_build = RunnerBuild::of_this_process();
    let own_pid = std::process::id();
    write_pid_file(
        &pid_path,
        &SupervisorPids {
            supervisor: own_pid,
            supervisor_started: process_start_time(own_pid),
            vendor: None,
            vendor_started: None,
            supervisor_build: Some(runner_build.running.clone()),
        },
    );

    let execution_store = ExecutionStore::at(db_path);
    let parking = ParkingStore::at(db_path);
    reconcile_executions_on_startup(
        db,
        db_path,
        caller,
        &execution_store,
        now_secs(),
        cfg.stall_timeout.as_secs(),
        &mut on_event,
    );

    let dispatch_cfg = DispatchConfig::from_continuous(&cfg);
    let workers = cfg.workers.max(1);
    let mut retry_state: HashMap<String, RetryState> = HashMap::new();
    let mut needs_operator: HashMap<String, String> = HashMap::new();
    let mut no_progress: HashMap<String, u32> = HashMap::new();
    // Every unit of work this run has a thread for: the live ones, running
    // within their `--work-timeout`, and the ones given up on after a
    // timeout, whose threads cannot be killed. A feature in here stays out of
    // selection until its thread ends; the durable runtime record excludes it
    // from other processes while this controller is alive. Only the live ones
    // take a worker slot.
    let mut active_dispatches: HashMap<String, ActiveDispatch> = HashMap::new();
    // Workers that ended, but whose vendor stop was not confirmed. Their
    // features stay parked and their claims stay held: nothing may dispatch
    // again while a writer might still be running.
    let mut unconfirmed_dispatches: HashMap<String, AbandonedCall> = HashMap::new();
    let (answer_tx, answers) = std::sync::mpsc::channel::<UnitAnswer>();
    let mut inbox: Vec<UnitAnswer> = Vec::new();
    let mut dispatch_seq: u64 = 0;
    // Each running unit's feature as the plan had it when the unit started.
    // A park fingerprints the feature's inputs, and those are the inputs it
    // is stuck on once the attempt is abandoned and its claim given back, not
    // what the claim and the work since have made of them: a fingerprint
    // taken from a plan read after the unit would never match the plan after
    // the release, and would resume the feature at once.
    let mut dispatched_as: HashMap<String, Feature> = HashMap::new();
    let mut units_done: u32 = 0;
    let mut idle_cycles: u32 = 0;
    let mut trouble = CommandOutcome::ok();
    // `--limit` reached, or the build replaced: no unit is started, and the
    // run ends when the ones running have finished. A SIGTERM is different
    // and does not wait for them: it stops them.
    let mut stopping = false;
    // `ctl-run-restarts-on-new-build`: set once the running build is known
    // not to be the installed one, which ends the loop and owns the exit
    // code whatever else this run also found.
    let mut build_replaced: Option<ReplacedBuild> = None;
    // `ctl-vendor-breaker-operator-controls`: set when a sidecar store could
    // not be read, which ends the loop with an engineering error rather than
    // blaming a feature. Nothing is parked on this path.
    let mut engineering_stop: Option<String> = None;
    // Features this process has a durable parking record for: written by
    // `park_feature_with_policy` as each park lands, and compared against
    // the store at the top of every cycle. What is in here and no longer on
    // disk is what an operator's `workctl unpark` released.
    let durably_parked: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    let live_ids = |active: &HashMap<String, ActiveDispatch>| -> Vec<String> {
        let mut ids: Vec<String> = active.iter().filter(|(_, a)| a.is_live()).map(|(id, _)| id.clone()).collect();
        ids.sort();
        ids
    };
    // A SIGTERM ends every running unit: the stop is requested of all of them
    // here, and the drain below waits for each to confirm it.
    let stop_every_unit = |active: &mut HashMap<String, ActiveDispatch>| {
        for unit in active.values_mut() {
            unit.call.cancel.request();
            unit.deadline = None;
        }
    };

    loop {
        if shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            on_event(&ContinuousEvent::ShuttingDown);
            stop_every_unit(&mut active_dispatches);
            break;
        }

        // Reload so work another process added, or a claim it released,
        // becomes visible without restarting this one (test 1's whole
        // point). The in-memory retry/needs-operator bookkeeping above is
        // this process's own and survives the reload untouched.
        match Database::load(db_path) {
            Ok(fresh) => *db = fresh,
            Err(e) => {
                eprintln!("[run] could not reload the plan: {}", e);
                if !interruptible_sleep(std::time::Duration::from_secs(5), shutdown) {
                    on_event(&ContinuousEvent::ShuttingDown);
                    stop_every_unit(&mut active_dispatches);
                    break;
                }
                continue;
            }
        }

        // Before anything that could park, claim or dispatch: both sidecar
        // stores must be readable. An unreadable one is an engineering fault
        // that would otherwise be charged to whichever feature happened to
        // be dispatched next (the 22 October incident) — see
        // `read_sidecar_stores`.
        let parked_now = match read_sidecar_stores(db_path) {
            Ok(parked) => parked,
            Err(reason) => {
                on_event(&ContinuousEvent::EngineeringStop {
                    reason: reason.clone(),
                });
                engineering_stop = Some(reason);
                stop_every_unit(&mut active_dispatches);
                break;
            }
        };
        // A record this process parked that is no longer on disk was released
        // by an operator (`workctl unpark`). The durable record is the truth;
        // the in-memory needs-operator/no-progress/backoff bookkeeping is
        // only this process's shadow of it, and keeping it would mean an
        // unpark did nothing until the loop was restarted. A park that failed
        // to persist never entered `durably_parked`, so its in-memory
        // exclusion still stands.
        let parked_ids: HashSet<String> = parked_now.iter().map(|r| r.feature_id.clone()).collect();
        let released: Vec<String> = durably_parked.borrow().difference(&parked_ids).cloned().collect();
        for id in released {
            durably_parked.borrow_mut().remove(&id);
            needs_operator.remove(&id);
            no_progress.remove(&id);
            retry_state.remove(&id);
            on_event(&ContinuousEvent::Unparked { id });
        }

        let finished: Vec<String> = active_dispatches
            .iter()
            .filter(|(_, unit)| !unit.is_live() && unit.call.finished())
            .map(|(id, _)| id.clone())
            .collect();
        for id in finished {
            let Some(unit) = active_dispatches.remove(&id) else {
                continue;
            };
            let call = unit.call;
            let park_ctx = ParkCtx {
                db,
                execs: &execution_store,
                parking: &parking,
                base_secs: cfg.idle_timeout.as_secs().max(1),
                probe_secs: cfg.park_probe.as_secs().max(1),
                written: &durably_parked,
            };
            if let Err(detail) = call.stop_confirmed() {
                // The worker ended but its vendor may still be writing. Park
                // the feature for recovery and keep its claim: releasing it
                // would let another dispatch start while the writer runs.
                park_unconfirmed(&park_ctx, &id, &detail, now_secs(), &mut on_event);
                unconfirmed_dispatches.insert(id, call);
                continue;
            }
            record_no_progress(
                &AbandonCtx {
                    db_path,
                    execs: &execution_store,
                    caller,
                    cooldown_secs: cfg.cooldown.as_secs(),
                    park: &park_ctx,
                },
                &id,
                "exceeded the per-unit-of-work timeout".to_string(),
                &mut no_progress,
                &mut needs_operator,
                cfg.max_stalls,
                &mut on_event,
            );
        }

        // Units that answered, units that ran out their time, and units whose
        // thread ended without an answer (it panicked). Which threads have
        // ended is read before the answers are, because a thread sends its
        // answer before it ends: one still unanswered after the read died.
        let ended: Vec<String> = active_dispatches
            .iter()
            .filter(|(_, unit)| unit.is_live() && unit.call.finished())
            .map(|(id, _)| id.clone())
            .collect();
        while let Ok(answer) = answers.try_recv() {
            inbox.push(answer);
        }
        let mut answered: Vec<(String, DispatchOutcome)> = Vec::new();
        for (id, seq, outcome) in inbox.drain(..) {
            // An answer from a unit already given up on is dropped, as it
            // always was; so is one from an earlier unit on the same feature.
            if active_dispatches.get(&id).is_some_and(|unit| unit.seq == seq && unit.is_live()) {
                active_dispatches.remove(&id);
                answered.push((id, outcome));
            }
        }
        let now_instant = std::time::Instant::now();
        let mut given_up: Vec<String> = active_dispatches
            .iter()
            .filter(|(id, unit)| {
                unit.is_live() && (ended.contains(id) || unit.deadline.is_some_and(|d| now_instant >= d))
            })
            .map(|(id, _)| id.clone())
            .collect();
        given_up.sort();
        let handled_any = !answered.is_empty() || !given_up.is_empty();

        let unit_view = |feature_id: &str, dispatched_as: &mut HashMap<String, Feature>| {
            let mut view = Database::new();
            if let Some(feature) = dispatched_as.remove(feature_id) {
                view.add_feature(feature);
            }
            view
        };
        for feature_id in given_up {
            let view = unit_view(&feature_id, &mut dispatched_as);
            let park_ctx = ParkCtx {
                db: &view,
                execs: &execution_store,
                parking: &parking,
                base_secs: cfg.idle_timeout.as_secs().max(1),
                probe_secs: cfg.park_probe.as_secs().max(1),
                written: &durably_parked,
            };
            if let Some(unit) = active_dispatches.get_mut(&feature_id) {
                unit.call.cancel.request();
                unit.deadline = None;
            }
            on_event(&ContinuousEvent::Stalled {
                id: feature_id.clone(),
                timeout_secs: cfg.work_timeout.as_secs(),
            });
            // Criterion 6: durably marked stalled the moment the timeout
            // fires, independent of whether `max_stalls` has also been
            // reached yet — a restarted supervisor reconciling this
            // record should see that it is known to have stalled, not
            // just that it has not checked in *yet*.
            let _ = execution_store.mark_stalled(&feature_id);
            park_feature(
                &park_ctx,
                &feature_id,
                ParkReason::Busy,
                "timed-out dispatch is still running; waiting for its runtime to stop",
                now_secs(),
                &mut on_event,
            );
        }
        // Each answer is this feature's alone: nothing below touches another
        // unit's feature, claim or bookkeeping.
        for (feature_id, outcome) in answered {
            let view = unit_view(&feature_id, &mut dispatched_as);
            let park_ctx = ParkCtx {
                db: &view,
                execs: &execution_store,
                parking: &parking,
                base_secs: cfg.idle_timeout.as_secs().max(1),
                probe_secs: cfg.park_probe.as_secs().max(1),
                written: &durably_parked,
            };
            match outcome {
                DispatchOutcome::TakenByAnother => {
                    // Not a failure of this process — another caller's claim
                    // simply beat this one to it — so it must not count toward
                    // backoff or needs-operator. Left with no cooldown at all,
                    // though, the same feature would be reselected and reloaded
                    // every cycle for as long as the other caller holds it (up
                    // to a full claim lease), spinning tight rather than trying
                    // something else meanwhile — a short, fixed pause using the
                    // idle-recheck cadence is enough to make that a non-issue
                    // without inventing a second timing knob.
                    // `workctl-parking`: that pause is now the durable `Busy`
                    // record's own jittered backoff, so a restart does not
                    // forget it either.
                    park_feature(
                        &park_ctx,
                        &feature_id,
                        ParkReason::Busy,
                        "taken by another caller's live claim",
                        now_secs(),
                        &mut on_event,
                    );
                }
                DispatchOutcome::MergeQueued => {
                    let state = retry_state.entry(feature_id.clone()).or_default();
                    state.retry_after = now_secs() + cfg.idle_timeout.as_secs().max(1);
                }
                DispatchOutcome::VendorExhausted { next_eligible_at, detail } => {
                    // Not a stall, and not this feature's: every vendor is simply
                    // out. `ctl-vendor-breaker-operator-controls` stopped parking
                    // it here — a park is a statement about a feature, and the
                    // only true statement to make is about the vendors. The next
                    // cycle's own check pauses dispatch until one reopens, so
                    // nothing about this feature is recorded, counted or
                    // released: it is simply still ready.
                    retry_state.remove(&feature_id);
                    no_progress.remove(&feature_id);
                    on_event(&ContinuousEvent::VendorsExhausted {
                        next_eligible_at,
                        wait_secs: next_eligible_at.saturating_sub(now_secs()),
                        detail,
                    });
                }
                DispatchOutcome::Engineering(reason) => {
                    // A store the loop stands on cannot be read. Park nothing,
                    // mark nothing needs-operator, stop.
                    on_event(&ContinuousEvent::EngineeringStop {
                        reason: reason.clone(),
                    });
                    engineering_stop.get_or_insert(reason);
                }
                DispatchOutcome::Progressed => {
                    retry_state.remove(&feature_id);
                    no_progress.remove(&feature_id);
                    let _ = parking.release(&feature_id);
                    on_event(&ContinuousEvent::Progressed {
                        id: feature_id.clone(),
                    });
                }
                DispatchOutcome::NoProgress(reason) => {
                    record_no_progress(
                        &AbandonCtx {
                            db_path,
                            execs: &execution_store,
                            caller,
                            cooldown_secs: cfg.cooldown.as_secs(),
                            park: &park_ctx,
                        },
                        &feature_id,
                        reason,
                        &mut no_progress,
                        &mut needs_operator,
                        cfg.max_stalls,
                        &mut on_event,
                    );
                }
                DispatchOutcome::Transient(reason) => {
                    let state = retry_state.entry(feature_id.clone()).or_default();
                    state.attempts += 1;
                    on_event(&ContinuousEvent::TransientFailure {
                        id: feature_id.clone(),
                        attempt: state.attempts,
                        reason: reason.clone(),
                    });
                    if state.attempts > cfg.backoff.max_attempts {
                        retry_state.remove(&feature_id);
                        let msg = format!(
                            "transient failure retried {} time(s) without succeeding: {}",
                            cfg.backoff.max_attempts, reason
                        );
                        on_event(&ContinuousEvent::NeedsOperator {
                            id: feature_id.clone(),
                            reason: msg.clone(),
                        });
                        needs_operator.insert(feature_id.clone(), msg.clone());
                        park_feature(&park_ctx, &feature_id, classify_refusal(&msg), &msg, now_secs(), &mut on_event);
                    } else {
                        let delay = cfg.backoff.delay_for(state.attempts);
                        state.retry_after = now_secs() + delay.as_secs();
                        on_event(&ContinuousEvent::RetryScheduled {
                            id: feature_id.clone(),
                            delay_secs: delay.as_secs(),
                        });
                    }
                }
                refused @ (DispatchOutcome::Permanent(_) | DispatchOutcome::MergeRefused(_)) => {
                    let (kind, reason) = match refused {
                        DispatchOutcome::MergeRefused(reason) => (ParkReason::MergeRefused, reason),
                        DispatchOutcome::Permanent(reason) => (classify_refusal(&reason), reason),
                        _ => unreachable!("matched as a refusal above"),
                    };
                    retry_state.remove(&feature_id);
                    no_progress.remove(&feature_id);
                    on_event(&ContinuousEvent::NeedsOperator {
                        id: feature_id.clone(),
                        reason: reason.clone(),
                    });
                    needs_operator.insert(feature_id.clone(), reason.clone());
                    park_feature(&park_ctx, &feature_id, kind, &reason, now_secs(), &mut on_event);
                    abandon_execution(db_path, &execution_store, &feature_id, caller, now_secs(), cfg.cooldown.as_secs());
                }
            }
        }
        if engineering_stop.is_some() {
            stop_every_unit(&mut active_dispatches);
            break;
        }
        // Handling an answer parks, releases claims and writes the plan, so
        // what was read at the top of this cycle is out of date. Start the
        // cycle again rather than select from it.
        if handled_any {
            continue;
        }

        // `ctl-run-restarts-on-new-build`: a replaced runner exits for a
        // supervisor to restart, and the restart must not land beside a runner
        // that is still draining its units. It starts no more of them and
        // waits for the ones running.
        if build_replaced.is_none() {
            if let Some(replaced) = runner_build.replaced() {
                on_event(&ContinuousEvent::BuildReplaced {
                    running: replaced.running.clone(),
                    installed: replaced.installed_label(),
                    how: replaced.how.clone(),
                });
                build_replaced = Some(replaced);
                stopping = true;
            }
        }
        if cfg.limit.is_some_and(|limit| units_done >= limit) {
            stopping = true;
        }
        let running = live_ids(&active_dispatches);
        if stopping {
            if running.is_empty() {
                if build_replaced.is_none() {
                    if let Some(limit) = cfg.limit {
                        on_event(&ContinuousEvent::LimitReached { limit });
                    }
                }
                break;
            }
            wait_for_unit_event(&answers, &mut inbox, &active_dispatches, shutdown, None);
            continue;
        }

        // `ctl-vendor-breaker-operator-controls`: every vendor in the policy
        // is out. Nothing is selected, claimed or parked — the feature is not
        // at fault, and a park would charge this outage to whichever feature
        // happened to be next in the pick order (twelve of them, on 22
        // October 2026). Dispatch waits instead, re-reading the breaker store
        // each time round so an operator's `workctl vendor breaker reset` is
        // honoured on the next recheck. Counted as an idle cycle so a bounded
        // `--max-idle` run still terminates; an unbounded one waits, which is
        // the whole point.
        let spec = vendor_policy::effective_spec(db, &cfg.flow, &cfg.vendor);
        if let Some(next_eligible_at) = vendor_policy::policy_exhausted_until(db_path, &spec, now_secs()) {
            // Units still running are not idle, and say nothing: the pause is
            // reported, and counted, once they have all finished.
            if !running.is_empty() {
                let recheck = std::time::Instant::now() + cfg.idle_timeout;
                wait_for_unit_event(&answers, &mut inbox, &active_dispatches, shutdown, Some(recheck));
                continue;
            }
            let wait_secs = next_eligible_at.saturating_sub(now_secs());
            on_event(&ContinuousEvent::VendorsExhausted {
                next_eligible_at,
                wait_secs,
                detail: format!("policy {:?}", spec),
            });
            idle_cycles += 1;
            if let Some(max_idle) = cfg.max_idle {
                if idle_cycles >= max_idle {
                    on_event(&ContinuousEvent::MaxIdleReached { max_idle });
                    break;
                }
            }
            // Never longer than the idle cadence: the recheck is also what
            // makes a reset land promptly, and a breaker open for an hour
            // must not mean an hour of deafness to one.
            let nap = cfg.idle_timeout.min(std::time::Duration::from_secs(wait_secs.max(1)));
            if !interruptible_sleep(nap, shutdown) {
                on_event(&ContinuousEvent::ShuttingDown);
                break;
            }
            continue;
        }

        // Fill the free worker slots from the plan's ready wave. A thread
        // this run still holds, live or given up on, is never offered again.
        let now = now_secs();
        let held: HashSet<String> = active_dispatches
            .keys()
            .chain(unconfirmed_dispatches.keys())
            .cloned()
            .collect();
        let mut free = workers.saturating_sub(running.len());
        if let Some(limit) = cfg.limit {
            free = free.min(limit.saturating_sub(units_done) as usize);
        }
        let picks = pick_wave(
            db,
            &PickCtx {
                caller,
                now,
                needs_operator: &needs_operator,
                retry_state: &retry_state,
                execs: &execution_store,
                parking: &parking,
                held: &held,
                running: &running,
            },
            free,
        );
        if picks.is_empty() {
            // Units running means the run is busy, not idle: nothing is
            // reported or counted, and the plan is looked at again when one
            // finishes, or after the idle cadence for work that is new.
            if !running.is_empty() {
                let recheck = (running.len() < workers).then(|| std::time::Instant::now() + cfg.idle_timeout);
                wait_for_unit_event(&answers, &mut inbox, &active_dispatches, shutdown, recheck);
                continue;
            }
            on_event(&ContinuousEvent::NoReadyWork);
            idle_cycles += 1;
            if let Some(max_idle) = cfg.max_idle {
                if idle_cycles >= max_idle {
                    on_event(&ContinuousEvent::MaxIdleReached { max_idle });
                    break;
                }
            }
            on_event(&ContinuousEvent::Waiting {
                secs: cfg.idle_timeout.as_secs(),
            });
            if !interruptible_sleep(cfg.idle_timeout, shutdown) {
                on_event(&ContinuousEvent::ShuttingDown);
                break;
            }
            continue;
        }
        idle_cycles = 0;
        let started = picks.len();
        for feature_id in picks {
            units_done += 1;
            if let Some((_, Some(trigger))) = parking_trigger(db, &parking, &feature_id, now) {
                // Admitted past a parked record: say why, and let it be reported
                // afresh if it refuses again (a re-park renews the record).
                needs_operator.remove(&feature_id);
                on_event(&ContinuousEvent::Resumed {
                    id: feature_id.clone(),
                    trigger,
                });
            }
            on_event(&ContinuousEvent::Dispatching {
                id: feature_id.clone(),
            });
            dispatch_seq += 1;
            let seq = dispatch_seq;
            if let Some(feature) = db.features.get(&feature_id) {
                dispatched_as.insert(feature_id.clone(), feature.clone());
            }
            let db_path_owned = db_path.to_path_buf();
            let unit_cfg = dispatch_cfg.clone();
            let unit_id = feature_id.clone();
            let unit_caller = caller.to_string();
            let answer_tx = answer_tx.clone();
            let answer_id = feature_id.clone();
            let call = spawn_cancellable(
                move || dispatch_one_unit(db_path_owned, unit_id, unit_cfg, unit_caller),
                move |outcome| {
                    let _ = answer_tx.send((answer_id, seq, outcome));
                },
            );
            active_dispatches.insert(
                feature_id,
                ActiveDispatch {
                    call,
                    seq,
                    deadline: Some(std::time::Instant::now() + cfg.work_timeout),
                },
            );
        }
        // Wait for a unit to finish or run out its time; a free slot looks
        // at the plan again after the idle cadence, for work that is new.
        let recheck = (running.len() + started < workers).then(|| std::time::Instant::now() + cfg.idle_timeout);
        wait_for_unit_event(&answers, &mut inbox, &active_dispatches, shutdown, recheck);
    }

    // Do not return while a vendor this process started may still be writing.
    // A confirmed stop releases the claim as any other abandoned attempt; an
    // unconfirmed one keeps the feature parked and its claim held.
    for (id, unit) in std::mem::take(&mut active_dispatches) {
        let call = unit.call;
        match call.await_stop(STOP_CONFIRM_GRACE) {
            // The vendor is stopped, but its worker thread is still winding
            // down. Give it a moment to return, or the claim would be left
            // held by a process that is about to exit.
            Ok(()) if call.wait_finished(WORKER_UNWIND_GRACE) => {
                abandon_execution(db_path, &execution_store, &id, caller, now_secs(), cfg.cooldown.as_secs())
            }
            // A worker still running non-vendor work keeps its claim, as it
            // did before this drain existed: only its ending releases it.
            Ok(()) if call.finished() => {
                abandon_execution(db_path, &execution_store, &id, caller, now_secs(), cfg.cooldown.as_secs())
            }
            Ok(()) => {}
            Err(detail) => {
                let park_ctx = ParkCtx {
                    db,
                    execs: &execution_store,
                    parking: &parking,
                    base_secs: cfg.idle_timeout.as_secs().max(1),
                    probe_secs: cfg.park_probe.as_secs().max(1),
                    written: &durably_parked,
                };
                park_unconfirmed(&park_ctx, &id, &detail, now_secs(), &mut on_event);
                unconfirmed_dispatches.insert(id, call);
            }
        }
    }
    if !unconfirmed_dispatches.is_empty() {
        println!("\nRuntime termination unconfirmed; these claims stay held until recovery:");
        for (id, call) in &unconfirmed_dispatches {
            println!("  {}: {}", id, call.unconfirmed_reason());
        }
        trouble = trouble.then(CommandOutcome::failed());
    }

    let _ = std::fs::remove_file(&pid_path);

    if !needs_operator.is_empty() {
        println!("\nFeatures needing an operator:");
        for (id, reason) in &needs_operator {
            println!("  {}: {}", id, reason);
        }
        trouble = trouble.then(CommandOutcome::failed());
    }
    // The durable side of the same report: what is parked, why, and when it
    // is next probed — the record a restarted `workctl run` will honor.
    if let Ok(parked) = parking.all() {
        if !parked.is_empty() {
            println!("\nParked features ({}):", parking.data_path().display());
            for r in &parked {
                println!(
                    "  {}: {} (fingerprint {}, attempt {}, next probe at {}){}",
                    r.feature_id,
                    r.reason.as_str(),
                    r.fingerprint,
                    r.attempts,
                    r.retry_after(),
                    r.evidence.as_deref().map(|e| format!(" — {}", e)).unwrap_or_default()
                );
            }
        }
    }

    // An unreadable sidecar store is this harness's own fault, reported as a
    // failure (`EXIT_FAILED`) rather than a refusal: nothing about the plan
    // is wrong and re-running without fixing the file will not help.
    if let Some(reason) = engineering_stop {
        println!(
            "\n=== stopped: engineering error ===\n{}\n\
             No feature was parked and none was marked needs-operator.",
            reason
        );
        return trouble.then(CommandOutcome::failed());
    }

    // Last, and overriding whatever else this run also reported: a stale
    // runner's exit code is the one thing its supervisor branches on, and
    // the features it parked on the way out are a consequence of the build,
    // not a second independent verdict.
    if let Some(replaced) = build_replaced {
        println!(
            "\n=== stopped: this is no longer the installed build ===\n\
             running build:   workctl {}\n\
             installed build: {}\n\
             {}\n\
             Dispatching stopped and in-flight work was drained. Exiting {} so a \
             supervisor restarts this run on the installed build.",
            replaced.running,
            replaced.installed_label(),
            replaced.how,
            forge_core::exit::EXIT_BUILD_REPLACED,
        );
        return CommandOutcome::with_code(forge_core::exit::EXIT_BUILD_REPLACED);
    }

    trouble
}

/// Everything `record_no_progress` needs to durably abandon a feature that
/// exhausts its `max_stalls` budget, bundled so the function stays under
/// clippy's argument-count lint rather than growing a ninth/tenth positional
/// parameter for what is really one grouped concern (where the durable
/// execution store lives, and how long its cooldown should run).
struct AbandonCtx<'a> {
    db_path: &'a Path,
    execs: &'a ExecutionStore,
    /// Whose claim this run may release: never another agent's.
    caller: &'a str,
    cooldown_secs: u64,
    park: &'a ParkCtx<'a>,
}

/// Shared by the `NoProgress` and per-unit-timeout paths: both count against
/// the same `max_stalls` budget before a feature becomes needs-operator,
/// since from the loop's point of view a hang and a stall are the same
/// event — this attempt did not move the feature forward.
fn record_no_progress(
    abandon: &AbandonCtx,
    feature_id: &str,
    reason: String,
    no_progress: &mut HashMap<String, u32>,
    needs_operator: &mut HashMap<String, String>,
    max_stalls: u32,
    on_event: &mut impl FnMut(&ContinuousEvent),
) {
    let count = no_progress.entry(feature_id.to_string()).or_insert(0);
    *count += 1;
    on_event(&ContinuousEvent::NoProgress {
        id: feature_id.to_string(),
        count: *count,
        max: max_stalls,
        reason: reason.clone(),
    });
    if max_stalls > 0 && *count >= max_stalls {
        let msg = format!("no progress after {} attempt(s): {}", count, reason);
        no_progress.remove(feature_id);
        on_event(&ContinuousEvent::NeedsOperator {
            id: feature_id.to_string(),
            reason: msg.clone(),
        });
        needs_operator.insert(feature_id.to_string(), msg.clone());
        // A spin is a spin unless the round's own reason names a vendor
        // budget problem, which wants a backoff rather than a wait-for-input.
        let reason_kind = match classify_refusal(&reason) {
            ParkReason::VendorExhausted => ParkReason::VendorExhausted,
            _ => ParkReason::Spin,
        };
        park_feature(abandon.park, feature_id, reason_kind, &msg, now_secs(), on_event);
        abandon_execution(abandon.db_path, abandon.execs, feature_id, abandon.caller, now_secs(), abandon.cooldown_secs);
    }
}

/// Give up on `feature_id`'s current attempt, durably: the forge-side claim
/// is released (so `forge_core::claim_state` reads it as free for anyone,
/// same as `release_claim_and_save` already does for a pre-agent-start
/// failure in `governance.rs`) and its execution record is either dropped
/// entirely or left behind with a cooldown — criterion 5's "either released
/// or durably cooled down".
///
/// Loads its own fresh `Database` rather than trusting the caller's, which
/// may be a cycle stale relative to whatever `dispatch_one_unit` itself
/// wrote on its own, separately-loaded copy (it runs on a spawned thread —
/// see `spawn_cancellable`). Best-effort throughout: a lock or
/// save hiccup here is reported and left for the claim's own lease/this
/// record's own next reconciliation to eventually resolve, never something
/// that can wedge the loop.
fn abandon_execution(
    db_path: &Path,
    execs: &ExecutionStore,
    feature_id: &str,
    caller: &str,
    now: u64,
    cooldown_secs: u64,
) {
    let mut db = match Database::load(db_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "[run] could not reload the plan to release {}'s claim: {}",
                feature_id, e
            );
            return;
        }
    };
    // Whether this attempt ever actually did anything, as judged by the one
    // durable fact that can answer it: did its execution take at least one
    // step (`FlowExecutedStep`, `crates/core/src/types.rs`)? A record with
    // zero executed steps has nothing worth preserving for a future resume,
    // so it is released outright rather than cooled down.
    let had_progress = execs
        .get(feature_id)
        .ok()
        .flatten()
        .and_then(|r| db.flow_executions.get(&r.exec_id).map(|e| !e.state.executed.is_empty()))
        .unwrap_or(false);

    // Never give back a claim another agent now holds: that would hand its
    // live work to the next caller who asks.
    if let Some(claimant) = db.features.get(feature_id).and_then(|f| foreign_claimant_of(f, caller, now)) {
        println!("[run] left {}'s claim alone: it belongs to {}", feature_id, claimant);
        return;
    }
    if let Some(f) = db.get_feature_mut(feature_id) {
        forge_core::release_claim(f);
    }
    if let Err(e) = db.save(db_path) {
        eprintln!(
            "[run] could not release the claim on {}: {}. It will sit until its lease expires ({}s).",
            feature_id,
            e,
            forge_core::ClaimState::lease_secs()
        );
        // The claim itself did not move, so touching the execution record's
        // cooldown/release now would let `pick_candidate` re-offer this
        // feature while `forge_core` still (correctly) reads it as claimed
        // by us — leaving both files in step is more useful than releasing
        // one on its own.
        return;
    }

    let result = if had_progress {
        execs.cooldown(feature_id, now, cooldown_secs)
    } else {
        execs.release(feature_id)
    };
    if let Err(e) = result {
        eprintln!(
            "[run] could not update the execution record for {}: {}",
            feature_id, e
        );
    }
}

/// Startup reconciliation (criterion 7): classify every durable execution
/// record purely from persisted state — this record plus a fresh
/// `forge_core::claim_state` read — and act on it before the loop's first
/// cycle, never from anything an agent said or a prior process remembered.
///
/// A record whose feature carries a live forgectl claim under another agent
/// id is skipped before any of this, and reported once as
/// `ForeignClaimSkipped` (`workctl-run-adopts-foreign-claims`). Everything
/// below applies only to features this `caller` holds or nobody holds.
///
/// `Live` is left untouched (another process may genuinely still be
/// driving it). `Resumable` is also left untouched *here*: nothing needs
/// reclaiming when this loop's own `caller` already owns the claim (the
/// common restart case — `forge_core::is_claim_blocking` never excludes a
/// caller from its own claim), and `resumable_exec_id` in `governance.rs`
/// picks the same execution back up the next time ordinary selection reaches
/// it. `Expired` is cleared: the forge-side claim is released (idempotent —
/// harmless if it had already lapsed on its own) and the stale record is
/// dropped, so it reads as plainly available rather than lingering with
/// misleading `owner`/`exec_id` fields.
///
/// `workctl-claim-execution-map`: a record that carries a runtime identity
/// is checked against the live OS first, and that answer wins over checkpoint
/// age. A verifiably live worker in another process is `Adopted` — left
/// alone, and kept out of selection by `pick_candidate`/`try_claim` for as
/// long as it lives. A dead one is marked (`mark_worker_dead`), the forge-side
/// claim it was holding is released at once, and its record is then deleted
/// (`workctl-clean-stop-and-cleanup`), so the next dispatch does not wait out
/// a lease nobody is using and no later restart reports it again. Before that claim is released, a
/// sandboxed dead worker's named container is stopped; if that cannot be
/// confirmed the feature is parked with its claim held. This runs before the
/// loop's first selection, by construction.
fn reconcile_executions_on_startup(
    db: &mut Database,
    db_path: &Path,
    caller: &str,
    execs: &ExecutionStore,
    now: u64,
    stall_timeout_secs: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) {
    let mut released_any = false;
    let handled_foreign =
        reclaim_dead_holder_claims(db, db_path, caller, execs, now, &mut released_any, on_event);
    let records = match execs.all() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[run] could not read the execution store to reconcile: {}", e);
            if released_any {
                let _ = db.save(db_path);
            }
            return;
        }
    };
    for record in records {
        let Some(feature) = db.features.get(&record.feature_id) else {
            // The feature itself is gone from the plan (removed, archived) —
            // nothing left for a future claimant to ever resume this record
            // against.
            let _ = execs.release(&record.feature_id);
            continue;
        };
        // Another agent's live claim makes the feature that agent's, whatever
        // this record says about a worker: no adoption, no dead-marking, no
        // release, no cleanup. That agent's own restart reconciles it.
        if let Some(claimant) = foreign_claimant_of(feature, caller, now) {
            if !handled_foreign.contains(&record.feature_id) {
                on_event(&ContinuousEvent::ForeignClaimSkipped {
                    id: record.feature_id.clone(),
                    claimant,
                    detail: claim_holder_detail(feature.claim_holder.as_ref()),
                });
            }
            continue;
        }
        let claim = forge_core::claim_state(feature, now);
        // Already marked dead by an earlier restart and no longer claimed:
        // its claim was released then. It waits for a dispatch to resume it,
        // so a restart has nothing new to say about it.
        if record.worker_dead_at.is_some()
            && !matches!(claim, forge_core::ClaimState::Held { .. })
            && !nothing_to_resume(db, &record)
        {
            continue;
        }
        let liveness = record.runtime.as_ref().map(RuntimeIdentity::liveness);
        let state = classify_with_liveness(&record, &claim, now, stall_timeout_secs, liveness);
        on_event(&ContinuousEvent::Reconciled {
            id: record.feature_id.clone(),
            state,
        });
        match state {
            RecoveryState::Adopted => continue,
            RecoveryState::Dead => {
                let _ = execs.mark_worker_dead(&record.feature_id, now);
                // The worker's pid is gone, but a sandboxed container it
                // started can outlive it. Stop that container before the
                // claim is released, so no dispatch starts beside a writer.
                if let Some(worktree) = record.worktree.as_deref().filter(|_| !db.sandbox.image.is_empty()) {
                    if let Err(detail) = reconcile_worktree_container(Path::new(worktree)) {
                        let parking = ParkingStore::at(db_path);
                        let park_ctx = ParkCtx {
                            db: &*db,
                            execs,
                            parking: &parking,
                            base_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            probe_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            // Startup, before the loop's first cycle: these
                            // parks are on disk by the time it reads the
                            // store, so its own read picks them up.
                            written: &std::cell::RefCell::new(HashSet::new()),
                        };
                        park_unconfirmed(&park_ctx, &record.feature_id, &detail, now, on_event);
                        continue;
                    }
                }
                let held_by_dead = matches!(&claim, forge_core::ClaimState::Held { by, .. } if *by == record.owner);
                if held_by_dead {
                    if let Some(f) = db.get_feature_mut(&record.feature_id) {
                        forge_core::release_claim(f);
                        released_any = true;
                    }
                }
                // Dead worker, stopped container, claim released. With no
                // unfinished execution behind it the record is deleted, so
                // the next restart does not report the same corpse again. An
                // unfinished one stays marked dead for the next dispatch to
                // resume, and is not reported again either (see above).
                if nothing_to_resume(db, &record) {
                    let _ = execs.release(&record.feature_id);
                    continue;
                }
            }
            _ => {}
        }
        // `Live` and `Resumable` need no action here: `forge_core`'s own
        // `is_reclaimable`/`is_claim_blocking` already makes an `Expired`
        // claim selectable to anyone with no extra write, and a `Resumable`
        // one is already selectable to this same `caller` (a claim never
        // blocks its own holder) — `resumable_exec_id` in `governance.rs`
        // picks the same execution back up the moment ordinary selection
        // reaches it. The only cleanup worth doing here is dropping a
        // record whose execution has actually finished, so it stops
        // lingering once nothing could ever resume it.
        let finished = db
            .flow_executions
            .get(&record.exec_id)
            .map(|e| e.state.done)
            .unwrap_or(true);
        if finished {
            let _ = execs.release(&record.feature_id);
        }
    }
    if released_any {
        if let Err(e) = db.save(db_path) {
            eprintln!(
                "[run] could not release the claims of dead workers: {} — they sit until their lease expires",
                e
            );
        }
    }
}
