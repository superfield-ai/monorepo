//! Durable worker-attempt records: the `workctl`-owned durability layer
//! `workctl-resumable-workers` adds on top of forgectl's existing claim.
//!
//! ## Where criterion 8 actually lives
//!
//! `Feature::claimed_by`/`claimed_at` (`crates/core/src/types.rs`, read
//! through `forge_core::claim_state`) stays the one durable record of *who
//! owns a feature*, and this file is not a second claim mechanism competing
//! with it — but it turns out that record is **not**, on its own, safe
//! against two processes racing the same read-then-write window. Claim
//! fields are written through `Database::save`'s sidecar layer
//! (`crates/core/src/plan/mod.rs`'s guard 4: `derived.json`/`local.json`,
//! merged entry by entry), and that layer is last-write-wins on a genuinely
//! concurrent write to the *same* entry — it has no compare-and-swap, unlike
//! the per-file guards 1-3 that protect ordinary plan content. Confirmed
//! directly, not assumed: two `Database` handles loaded before either
//! writes, then saved one after the other with nothing else touching the
//! store in between, both report `Ok(())`, and the second's claim silently
//! wins over the first's — exactly the double-claim criterion 8 must
//! prevent, reachable with nothing more exotic than two `workctl run`
//! processes started close together.
//!
//! So [`ExecutionStore::try_claim`] is the real gate: one `flock`-guarded
//! read-modify-write (this file's own lock, proven to serialize concurrent
//! writers — see `execution_store::tests::concurrent_checkpoints_on_the_same_feature_serialize_cleanly`)
//! that `dispatch_one_unit` calls *before* ever attempting
//! `claim_feature`/`db.save`. The loser returns `false` and touches nothing
//! else — no forge-side claim, no worktree, no vendor call — so the
//! forge-side claim's own weaker guarantee never actually gets exercised by
//! two workctl processes at once.
//!
//! What was missing is everything *about* an attempt that the claim alone
//! does not carry: which execution id is driving it, which worktree it is
//! running in, when it last actually checkpointed (as opposed to merely
//! being claimed), and whether it has been cooled down after being
//! abandoned. That is what [`ExecutionRecord`] adds, and it is deliberately
//! **not** a new field on `forge_core::Feature`. Two reasons:
//!
//! 1. **Tool-neutral boundary.** The plan's handoff guidance is explicit:
//!    `forgectl` stays the source of truth for claims and project facts;
//!    `workctl` owns worker/execution identity and recovery *on top of*
//!    that. A field only `workctl` ever writes, sitting on a struct
//!    `forgectl` and five other crates construct by full literal, is the
//!    wrong side of that line — and would have forced every one of those
//!    construction sites (a dozen-plus files across `crates/core`,
//!    `crates/ci`, `crates/workflow`, `src/cmd/*`, and this repo's tests) to
//!    learn about a concept that is `workctl`'s alone.
//! 2. **Blast radius.** `Feature` has no `Default` impl and is built by full
//!    struct literal everywhere (`crates/core/src/dag_tests/*`,
//!    `crates/ci/src/log_tests/*`, `src/cmd/feature.rs`,
//!    `workctl/src/tests/flow.rs`'s own `work_feature()`, …) — a new
//!    non-defaultable field there is a change to every one of them, for a
//!    concept none of them need to know about.
//!
//! So this is its own small store, a sibling of the plan store on disk —
//! `<db-path>.execution-store.json`, matching how `<db-path>.supervisor.pid`
//! and `<db-path>.write-lock` already sit beside it — locked with the same
//! primitive `crates/core/src/plan/lock.rs` uses (`File::try_lock`, stable
//! since Rust 1.89) so that two supervisor processes updating it concurrently
//! do not lose one write to another's. It is *not* itself the source of
//! exactly-once assignment — the claim already is that — it only needs to be
//! safe for concurrent read-modify-write of its own bytes, which a bounded
//! `flock` wait plus an atomic rename gives it.
//!
//! ## Schema
//!
//! One [`ExecutionRecord`] per feature id, keyed by that id: the execution
//! id driving it (`forge_core`'s `FlowExecution`, itself already durable and
//! reachable through `db.flow_executions`), the worktree path, the owner
//! identity (mirrors `claimed_by`), when the attempt started, when it last
//! checkpointed, and — once abandoned — either gone entirely (a clean
//! release) or left behind with a `cooldown_until` (criterion 5).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a caller waits for another process's hold on the execution
/// store's lock before giving up. Generous relative to the sub-millisecond
/// cost of a read-modify-write of a small JSON file, short relative to a
/// human noticing a hang — the same shape `crates/core/src/plan/lock.rs`'s
/// `WAIT_LIMIT` picks, for the same reason.
const WAIT_LIMIT: Duration = Duration::from_secs(30);
const FIRST_POLL: Duration = Duration::from_millis(1);
const LONGEST_POLL: Duration = Duration::from_millis(25);

/// One worker attempt's durable state, keyed by feature id in
/// [`ExecutionStore`]'s file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    /// The feature this attempt is driving. Carried on the record itself
    /// (rather than only being the map key) so a record read back on its own
    /// — e.g. via [`ExecutionStore::all`] — is self-describing.
    pub feature_id: String,
    /// `forge_core::Database::flow_start`'s return, the id of the
    /// `FlowExecution` actually carrying this attempt's step history. A
    /// restarted supervisor resumes by continuing *this* execution rather
    /// than starting a fresh one — see `resumable_exec_id` in
    /// `governance.rs`.
    pub exec_id: String,
    /// The identity this attempt was dispatched under — the same string
    /// `claimed_by` holds for this feature while the attempt is live.
    /// Recorded separately rather than only inferred from `claimed_by`
    /// because a claim and its execution record are two files: a reader
    /// must never have to assume they still agree.
    pub owner: String,
    /// Where the agent's worktree lives, once `ensure_worktree` has
    /// resolved one. `None` for a `--no-worktree` run.
    pub worktree: Option<String>,
    pub started_at: u64,
    /// The last time this attempt reported real progress — renewed only at
    /// an explicit checkpoint (`ExecutionStore::checkpoint`, called once per
    /// `run_batch` round after that round's own `db.save` lands), never on a
    /// blind timer. Criterion 5.
    pub last_checkpoint_at: u64,
    /// Set once this attempt has been abandoned with real progress on file:
    /// not eligible for automatic redispatch by `workctl`'s own selection
    /// (`pick_candidate`) until this time. `None` means no cooldown is in
    /// effect. Criterion 5's "durably cooled down".
    #[serde(default)]
    pub cooldown_until: Option<u64>,
    /// Set once a checkpoint timeout has actually been observed — persisted
    /// so a restarted supervisor can tell "this attempt is known to have
    /// stalled" apart from "this attempt just hasn't checked in yet, ask
    /// again next cycle". Criterion 6.
    #[serde(default)]
    pub stalled: bool,
    /// `workctl-claim-execution-map`: the runtime identity of the process
    /// driving this attempt — pid *plus* its start time and host, plus a
    /// per-spawn nonce — written before any worker is spawned, so a
    /// restarted supervisor can tell "still running" from "that pid now
    /// belongs to something else". A PID alone is never identity: see
    /// [`RuntimeIdentity::liveness`].
    #[serde(default)]
    pub runtime: Option<RuntimeIdentity>,
    /// Set by startup reconciliation once `runtime` was checked and found
    /// dead: the attempt is marked for recovery, and `try_claim` no longer
    /// treats its (possibly fresh) checkpoint as a sign of life.
    #[serde(default)]
    pub worker_dead_at: Option<u64>,
    /// Set once the attempt was told to stop mutating because its claim was
    /// lost (`run_batch`'s per-round renewal found it held by someone else,
    /// or lapsed). Durable so a reader never has to infer it from the claim
    /// and the record disagreeing.
    #[serde(default)]
    pub stop: Option<StopReason>,
}

/// Why a live attempt was told to stop mutating. Recorded on the mapping,
/// not acted on by killing anything: the agent call under way is bounded on
/// its own, and `run_batch` simply issues no further round for the feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    /// The forge-side claim is now held by a different caller.
    ClaimTakenBy { holder: String, at: u64 },
    /// The forge-side claim lapsed, was released, or is no longer ours and
    /// nobody else holds it either — still not ours to keep writing under.
    ClaimLost { at: u64 },
}

/// The identity of the process that spawned (or is) a worker. `pid` alone
/// is reused by the OS; `started` (as `ps -o lstart=` prints it, an opaque
/// token) pins it to one incarnation, `host` scopes both to the machine
/// they mean anything on, and `nonce` distinguishes two spawns by the same
/// process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeIdentity {
    pub pid: u32,
    pub started: Option<String>,
    pub host: String,
    pub nonce: String,
    pub spawned_at: u64,
}

/// What a liveness check against a [`RuntimeIdentity`] can conclude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The pid is alive *and* still the incarnation recorded.
    Live,
    /// The pid is gone, or now belongs to a different incarnation.
    Dead,
    /// Recorded on another host (or with no host at all): a pid check here
    /// says nothing about it, so callers fall back to checkpoint age.
    Unverifiable,
}

static SPAWN_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl RuntimeIdentity {
    /// This process, as the worker's runtime, with a fresh nonce.
    pub fn this_process(now: u64) -> Self {
        let pid = std::process::id();
        let seq = SPAWN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let random = {
            use std::hash::{BuildHasher, Hasher};
            std::collections::hash_map::RandomState::new().build_hasher().finish()
        };
        RuntimeIdentity {
            pid,
            started: crate::process_start_time(pid),
            host: local_host(),
            nonce: format!("{pid:x}-{now:x}-{seq:x}-{random:016x}"),
            spawned_at: now,
        }
    }

    /// Whether `self` names the calling process (any spawn of it).
    pub fn is_this_process(&self) -> bool {
        self.pid == std::process::id()
            && self.host == local_host()
            && (self.started.is_none() || self.started == crate::process_start_time(self.pid))
    }

    /// Check the recorded process against the live OS: alive and the same
    /// start time means `Live`; anything verifiable that fails means `Dead`.
    pub fn liveness(&self) -> Liveness {
        if self.host.is_empty() || self.host != local_host() {
            return Liveness::Unverifiable;
        }
        if crate::process_matches(self.pid, self.started.as_deref()) {
            Liveness::Live
        } else {
            Liveness::Dead
        }
    }

    /// A worker that is verifiably running somewhere other than the calling
    /// process — the one thing a new writer must never be started beside.
    pub fn is_live_elsewhere(&self) -> bool {
        !self.is_this_process() && self.liveness() == Liveness::Live
    }
}

/// This machine's name, as `/etc/hostname` or `hostname` report it; empty
/// when neither answers, which `liveness` reads as "cannot verify".
pub fn local_host() -> String {
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The three ways a restarted supervisor may read a persisted
/// [`ExecutionRecord`], computed purely from durable state (this record plus
/// `forge_core::claim_state` on a freshly-loaded `Feature`) — never from
/// anything an agent said or a prior process remembered. Criterion 7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryState {
    /// The claim is still active and its last checkpoint is recent enough
    /// that another process could genuinely still be driving it. Left
    /// alone.
    Live,
    /// The claim is still active but its checkpoint is older than the
    /// configured stall timeout — whatever process was driving it did not
    /// survive to renew it. Safe to continue from `exec_id`'s last
    /// checkpoint once selection reaches it again.
    Resumable,
    /// The claim itself is no longer held (`forge_core::ClaimState::Expired`,
    /// `Released`, or `Unclaimed`) — `forge_core`'s own `is_reclaimable`
    /// already makes the feature selectable again with no action needed
    /// here. Distinct from the record itself: an `Expired` claim's
    /// `ExecutionRecord` is deliberately *not* discarded by reconciliation
    /// while its `exec_id` still names an unfinished execution, so a future
    /// claimant resumes real progress instead of redoing it — see
    /// `resumable_exec_id` in `governance.rs`.
    Expired,
    /// `workctl-claim-execution-map`: the record's runtime identity checks
    /// out against a live process on this host that is not us. Adopted: left
    /// alone and kept out of selection — never a second writer beside it.
    Adopted,
    /// The record's runtime identity names a process that is gone (or a
    /// different incarnation of the same pid). Marked for recovery:
    /// `worker_dead_at` set, the claim it held released, its execution kept
    /// so the next dispatch resumes rather than redoes it.
    Dead,
}

/// [`classify`] with the runtime's liveness already checked. A verified
/// runtime answer wins over checkpoint age in both directions: a live process
/// with a stale checkpoint is still live, and a dead process with a fresh
/// checkpoint is still dead. `None`/`Unverifiable` falls back to the durable
/// checkpoint rule.
pub fn classify_with_liveness(
    record: &ExecutionRecord,
    claim: &forge_core::ClaimState,
    now: u64,
    stall_timeout_secs: u64,
    liveness: Option<Liveness>,
) -> RecoveryState {
    match liveness {
        Some(Liveness::Live) => RecoveryState::Adopted,
        Some(Liveness::Dead) => RecoveryState::Dead,
        Some(Liveness::Unverifiable) | None => classify(record, claim, now, stall_timeout_secs),
    }
}

/// Classify one record purely from durable facts: `claim`
/// (`forge_core::claim_state` on the feature this record names, read from a
/// fresh load) and `now`. No caller identity is consulted — recovery state
/// is a fact about the record, not about who is asking, which is what keeps
/// this reusable from both the startup reconciliation pass and any future
/// caller that wants the same answer.
///
/// Deliberately does not consult `record.cooldown_until`: a cooldown is
/// `workctl`'s own, separate, tighter exclusion on top of the claim
/// (`pick_candidate` checks it directly), not a second definition of
/// liveness — folding it in here would make reconciliation's cleanup
/// (`reconcile_executions_on_startup`) race the very cooldown it is meant to
/// respect, clearing the record that remembers it the moment the claim
/// happens to also be free.
pub fn classify(
    record: &ExecutionRecord,
    claim: &forge_core::ClaimState,
    now: u64,
    stall_timeout_secs: u64,
) -> RecoveryState {
    if !matches!(claim, forge_core::ClaimState::Held { .. }) {
        return RecoveryState::Expired;
    }
    let stale = now.saturating_sub(record.last_checkpoint_at) >= stall_timeout_secs;
    if stale {
        RecoveryState::Resumable
    } else {
        RecoveryState::Live
    }
}

/// The on-disk shape of the store: every feature's current record, keyed by
/// feature id. A flat map rather than an append-only log — one attempt in
/// flight per feature at a time is the whole point of the claim this layers
/// on top of, so there is never more than one record worth keeping per id.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoreFile<T> {
    #[serde(default = "HashMap::new")]
    pub(crate) records: HashMap<String, T>,
}

/// Handle to the sidecar store for one plan store path. Cheap to construct —
/// it holds two `PathBuf`s and nothing else — so callers make one per
/// operation rather than threading a long-lived handle through.
pub struct ExecutionStore {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl ExecutionStore {
    /// The store sitting beside `db_path`, the same sibling-path convention
    /// `pid_file_path` (`governance.rs`) and `crates/core/src/plan/lock.rs`'s
    /// `<store>.write-lock` both already use.
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".execution-store.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".execution-store.lock");
        ExecutionStore {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    /// Atomically decide whether `owner` may begin (or continue) an attempt
    /// on `feature_id` right now — the real exactly-once gate behind
    /// criterion 8, not `forge_core`'s own claim persistence.
    ///
    /// `Feature::claimed_by`/`claimed_at` (mutated by `claim_feature` in
    /// `governance.rs`, persisted through `Database::save`) turns out *not*
    /// to be safe against two processes racing the same read-then-write
    /// window on their own: claim fields live in `Database::save`'s
    /// sidecar layer (`crates/core/src/plan/mod.rs`'s guard 4), which
    /// merges per entry and is last-write-wins on a genuinely concurrent
    /// write to the *same* entry — it has no compare-and-swap, unlike the
    /// per-file guards 1-3 that protect ordinary plan content. Two
    /// `Database::load` calls that both see a feature unclaimed, mutate
    /// their own copies, and save around the same time can both land — a
    /// double-claim `forge_core`'s own guards do not catch. (Confirmed
    /// directly: two `Database` handles loaded before either writes, saved
    /// in sequence with no third party in between, both report `Ok(())`.)
    ///
    /// This function is what actually closes that race for `workctl run`:
    /// it is one `with_locked` call, so the check and the write happen
    /// under the same `flock` acquisition with no gap between them for a
    /// second caller to land in — the check-then-act window that sank the
    /// approach above. `dispatch_one_unit` calls this *before* attempting
    /// `claim_feature`/`db.save`, so the loser never touches the forge-side
    /// claim (or a worktree, or a vendor) at all.
    ///
    /// Grants the slot when nothing is on file yet, when `owner` already
    /// holds it (a renewal or a resume is always allowed — never blocked by
    /// itself), or when whatever is on file is stale (no checkpoint within
    /// `stall_timeout_secs`) or past its own cooldown. Refuses otherwise.
    ///
    /// The record this writes on a grant is a placeholder for everything
    /// *except* `exec_id`/`worktree`: `started_at`/`last_checkpoint_at`
    /// reset to `now`, `cooldown_until`/`stalled` cleared, because the real
    /// values for those do not exist yet at the point a caller needs to
    /// know whether it may proceed to create them — `record_started`
    /// overwrites all of it with the real values a few lines later in the
    /// same dispatch, still before any agent call (criterion 2/3).
    ///
    /// `exec_id`/`worktree` are carried forward from whatever record
    /// already existed (or left empty/`None` if this is a first attempt),
    /// never blanked here: `run_batch`'s `resumable_exec_id` reads exactly
    /// this store, in this state, immediately after a caller wins this
    /// grant, to decide whether to continue a prior unfinished execution
    /// instead of starting a fresh one. A version of this method that
    /// unconditionally wrote a blank `exec_id` placeholder here destroyed
    /// that information before `resumable_exec_id` ever got to read it —
    /// every real dispatch would silently start a brand new execution on
    /// top of the old one's still-unfinished progress, on *every* restart
    /// or resume, never just the genuinely-first attempt. Caught only by a
    /// real end-to-end restart against the actual binary
    /// (`workctl/tests/resumable_workers_run.rs`'s SIGKILL tests), not by
    /// any in-process test — those call `run_batch` directly and never
    /// touch this gate at all.
    pub fn try_claim(
        &self,
        feature_id: &str,
        owner: &str,
        now: u64,
        stall_timeout_secs: u64,
    ) -> Result<bool, String> {
        self.try_claim_as(feature_id, owner, now, stall_timeout_secs, RuntimeIdentity::this_process(now))
    }

    /// [`try_claim`](Self::try_claim) with an explicit runtime identity for
    /// the would-be worker. `workctl-claim-execution-map`: a record whose
    /// recorded runtime is verifiably live on this host and is not the
    /// caller refuses the grant *whatever* the owner string says — two
    /// `workctl run` processes under the same `$FORGECTL_AGENT` are still two
    /// writers. A record already found dead (`worker_dead_at`) no longer
    /// counts its checkpoint as fresh. On a grant the new runtime identity is
    /// written here, before the caller spawns anything.
    pub fn try_claim_as(
        &self,
        feature_id: &str,
        owner: &str,
        now: u64,
        stall_timeout_secs: u64,
        runtime: RuntimeIdentity,
    ) -> Result<bool, String> {
        self.with_locked(|records| {
            let existing = records.get(feature_id).cloned();
            if let Some(existing) = &existing {
                if existing.runtime.as_ref().is_some_and(|rt| rt.is_live_elsewhere()) {
                    return false;
                }
                if existing.owner != owner {
                    let in_cooldown = existing.cooldown_until.is_some_and(|until| now < until);
                    let runtime_dead = existing.runtime.as_ref().is_some_and(|rt| rt.liveness() == Liveness::Dead);
                    let checkpoint_fresh = !runtime_dead && existing.worker_dead_at.is_none()
                        && now.saturating_sub(existing.last_checkpoint_at) < stall_timeout_secs;
                    if in_cooldown || checkpoint_fresh {
                        return false;
                    }
                }
            }
            let (exec_id, worktree) = existing
                .map(|e| (e.exec_id, e.worktree))
                .unwrap_or_default();
            records.insert(
                feature_id.to_string(),
                ExecutionRecord {
                    feature_id: feature_id.to_string(),
                    exec_id,
                    owner: owner.to_string(),
                    worktree,
                    started_at: now,
                    last_checkpoint_at: now,
                    cooldown_until: None,
                    stalled: false,
                    runtime: Some(runtime),
                    worker_dead_at: None,
                    stop: None,
                },
            );
            true
        })
    }

    /// Startup reconciliation found this record's runtime dead: mark it for
    /// recovery. The record (and its `exec_id`) survives so the next dispatch
    /// resumes it; `stalled` is set so a reader sees it is known-stopped, not
    /// merely quiet. No-op if nothing is on file.
    pub fn mark_worker_dead(&self, feature_id: &str, now: u64) -> Result<bool, String> {
        self.with_locked(|records| {
            let Some(record) = records.get_mut(feature_id) else {
                return false;
            };
            record.worker_dead_at = Some(now);
            record.stalled = true;
            true
        })
    }

    /// The attempt lost its claim: record why, durably, so the mapping says
    /// the worker was told to stop. Idempotent — a second call keeps the
    /// first reason. No-op if nothing is on file.
    pub fn record_stop(&self, feature_id: &str, reason: StopReason) -> Result<bool, String> {
        self.with_locked(|records| {
            let Some(record) = records.get_mut(feature_id) else {
                return false;
            };
            if record.stop.is_none() {
                record.stop = Some(reason);
            }
            true
        })
    }

    /// Record a freshly-dispatched attempt, replacing whatever this feature
    /// held before. Called before the first agent invocation of a round —
    /// see `run_batch`'s call site — so the exec id and worktree this
    /// attempt is using are durable before the worker starts (criterion
    /// 2/3). Expected to be called by the same `owner` that just won
    /// [`try_claim`](Self::try_claim) — it does not itself re-check
    /// ownership, since the whole point is filling in the placeholder that
    /// call already reserved.
    pub fn record_started(&self, record: ExecutionRecord) -> Result<(), String> {
        self.with_locked(|records| {
            records.insert(record.feature_id.clone(), record);
        })
    }

    /// Renew the checkpoint on a live record: called once per `run_batch`
    /// round, after that round's own `db.save` has landed, never on a blind
    /// timer (criterion 5). Clears any stall marker and cooldown a prior
    /// abandonment had set, since a live checkpoint is proof the attempt
    /// this record names is progressing again. No-op (returns `Ok(false)`)
    /// if nothing is on file for this feature.
    pub fn checkpoint(&self, feature_id: &str, now: u64) -> Result<bool, String> {
        self.with_locked(|records| {
            let Some(record) = records.get_mut(feature_id) else {
                return false;
            };
            record.last_checkpoint_at = now;
            record.stalled = false;
            record.cooldown_until = None;
            true
        })
    }

    /// Mark a record stalled without abandoning it — the durable form of a
    /// single per-unit timeout (criterion 6). Distinct from
    /// [`cooldown`](Self::cooldown): the loop may still retry this feature a
    /// few more times (`max_stalls`) before giving up on it outright.
    pub fn mark_stalled(&self, feature_id: &str) -> Result<bool, String> {
        self.with_locked(|records| {
            let Some(record) = records.get_mut(feature_id) else {
                return false;
            };
            record.stalled = true;
            true
        })
    }

    /// Abandon a record with real progress on file: keep it (so a future
    /// reader can still see what exec id/worktree it was using), but refuse
    /// automatic redispatch until `now + cooldown_secs` (criterion 5's
    /// "durably cooled down"). The forge-side claim itself is released by
    /// the caller (`abandon_execution` in `continuous.rs`) — this only
    /// governs `workctl`'s own selection, `pick_candidate`.
    pub fn cooldown(&self, feature_id: &str, now: u64, cooldown_secs: u64) -> Result<bool, String> {
        self.with_locked(|records| {
            let Some(record) = records.get_mut(feature_id) else {
                return false;
            };
            record.cooldown_until = Some(now.saturating_add(cooldown_secs));
            record.stalled = true;
            true
        })
    }

    /// Abandon a record with no progress ever made: nothing worth keeping
    /// around for a future resume, so it is simply removed (criterion 5's
    /// other branch, "released").
    pub fn release(&self, feature_id: &str) -> Result<bool, String> {
        self.with_locked(|records| records.remove(feature_id).is_some())
    }

    /// One feature's current record, if any.
    pub fn get(&self, feature_id: &str) -> Result<Option<ExecutionRecord>, String> {
        self.with_locked(|records| records.get(feature_id).cloned())
    }

    /// Every record on file — what startup reconciliation walks.
    pub fn all(&self) -> Result<Vec<ExecutionRecord>, String> {
        self.with_locked(|records| records.values().cloned().collect())
    }

    /// Take the store's lock, read its current contents, hand `f` a mutable
    /// view, and write back whatever `f` left behind — always, even if `f`
    /// changed nothing, since the common case (a `get`) is cheap and a
    /// conditional write would only add a second code path to trust.
    fn with_locked<T>(&self, f: impl FnOnce(&mut HashMap<String, ExecutionRecord>) -> T) -> Result<T, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records = read_records(&self.data_path)?;
        let result = f(&mut records);
        write_records(&self.data_path, &records)?;
        Ok(result)
    }
}

/// A held lock on the store's sidecar lock file, released on drop.
pub(crate) struct LockGuard(#[allow(dead_code)] File);

/// Shared with `parking_store.rs`: the same bounded `flock` wait, the same
/// no-locking-filesystem degrade, so workctl's two sidecar stores cannot
/// drift apart in how they serialize concurrent writers.
pub(crate) fn acquire_lock(lock_path: &Path) -> Result<LockGuard, String> {
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| format!("could not open the store lock {}: {e}", lock_path.display()))?;

    let deadline = Instant::now() + WAIT_LIMIT;
    let mut gap = FIRST_POLL;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(LockGuard(file)),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) if filesystem_cannot_lock(&e) => {
                // Same narrow degrade `crates/core/src/plan/lock.rs` makes,
                // for the same reason: a filesystem with no locking at all
                // (some NFS/FUSE mounts) must not stop this store from being
                // read and written, only stop pretending it is exclusive
                // while doing so.
                return Ok(LockGuard(file));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("could not lock {}: {e}", lock_path.display()));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {}s waiting for the store lock at {} — another \
                 workctl process is holding it",
                WAIT_LIMIT.as_secs(),
                lock_path.display()
            ));
        }
        std::thread::sleep(gap);
        gap = (gap * 2).min(LONGEST_POLL);
    }
}

const EOPNOTSUPP: i32 = 95;
const ENOLCK: i32 = 37;

fn filesystem_cannot_lock(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::Unsupported || matches!(e.raw_os_error(), Some(EOPNOTSUPP) | Some(ENOLCK))
}

pub(crate) fn read_records<T: DeserializeOwned>(data_path: &Path) -> Result<HashMap<String, T>, String> {
    match std::fs::read_to_string(data_path) {
        Ok(text) if text.trim().is_empty() => Ok(HashMap::new()),
        Ok(text) => {
            let file: StoreFile<T> = serde_json::from_str(&text)
                .map_err(|e| format!("could not parse {}: {e}", data_path.display()))?;
            Ok(file.records)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(format!("could not read {}: {e}", data_path.display())),
    }
}

/// Write via a temp file plus rename, so a reader (or a crash) never
/// observes a half-written store — the same shape every other durable write
/// in this codebase uses.
pub(crate) fn write_records<T: Serialize + Clone>(data_path: &Path, records: &HashMap<String, T>) -> Result<(), String> {
    let file = StoreFile {
        records: records.clone(),
    };
    let body = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    let mut tmp_name = data_path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp_name);
    std::fs::write(&tmp_path, body)
        .map_err(|e| format!("could not write {}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, data_path)
        .map_err(|e| format!("could not publish {}: {e}", data_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    include!("tests/execution_store.rs");
}
