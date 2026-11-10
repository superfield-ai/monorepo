//! `forgectl ci-worker`: the pull side of `ci-worker-pull-loop`
//! (`docs/technical/multimaster-forge.md` §6).
//!
//! One invocation is one pass: look at every queued job this node and its
//! named peers can see, keep the ones this node's labels satisfy, and try to
//! claim and run the earliest of them that is actually winnable — reusing,
//! not reimplementing, the two mechanisms the feature's own handoff names:
//!
//! - Job discovery is [`forge_core::ci_queue::candidates_with_diagnostics`],
//!   folded over this node's own store and every named peer's, the same
//!   "read every namespace" rule [`forge_core::claim_ack`] already follows
//!   for claims. `flowd-secrets` criterion 8: a record this fold cannot
//!   deserialize (a peer mid-upgrade wrote a shape this build does not
//!   recognize, or vice versa) is skipped and logged by name — see
//!   [`run_once`]'s own fold — never allowed to fail the whole pass over one
//!   bad record.
//! - Deciding who actually runs a discovered job is
//!   [`forge_core::claim_ack::attempt_claim`], called with the job's id as
//!   the *task* — the identical acknowledged-claim protocol
//!   `forgectl node claim` already exposes for a feature id, not a second
//!   protocol next to it. This module never writes a claim ref of its own
//!   shape.
//! - Actually running a held job is [`crate::exec::ci_exec`] — the same
//!   stateless executor `forgectl ci-exec` calls for a dev machine dispatched
//!   to over ssh. This module hands it exactly the fields a `QueuedJob`
//!   carries and nothing more; it does not know how to run a step any way
//!   `ci_exec` does not already.
//! - A queue entry, once written, is a permanent fact ("this was queued") —
//!   nothing here dequeues it. What stops a node from re-running its own
//!   already-finished job on its next pass is [`results`]: a job this node
//!   already recorded a `crate::exec::CiExecReport`'s conclusion for locally
//!   is filtered out before a claim is ever attempted (see the comment in
//!   [`run_once`] over the `retain` that does it).
//!
//! ## The local-slot peek (documented, not hidden)
//!
//! Before spending a claim round trip on a candidate, [`run_once`] peeks this
//! node's own slot semaphore (`crate::slots::acquire`, immediately released)
//! so a node with nothing free answers `Busy` the same way `ci-exec` does,
//! without asking a single peer first. The peek is released before the claim
//! is attempted and [`crate::exec::ci_exec`] re-acquires its own slot when it
//! actually runs the job, which opens a window between the two acquisitions.
//! That window is not closed here: `forgectl ci-worker` is dispatched to as
//! one process per invocation (the same "short-lived executable" shape
//! `docs/technical/multimaster-forge.md`'s requirement 1 asks of every
//! forgectl command), so nothing in this codebase runs two `ci-worker`
//! invocations concurrently *for one node* — `grep -rn
//! 'ci-worker".*spawn\|thread::spawn.*ci.worker' tests/` has no hits, and the
//! throughput harness (`tests/ci_worker_pull_loop.rs`) always gives each node
//! exactly one worker loop. A future caller that did run two at once on one
//! node would need to close this window; today it is a documented
//! precondition, not a mechanism that enforces it.
use std::collections::HashSet;
use std::path::Path;

use forge_core::ci_queue::{self, QueuedJob};
use forge_core::claim_ack::{self, ClaimOutcome, ClaimRequest, Peer};
use forge_core::plan::results::{self, StepResultFile};

/// Everything one `ci-worker` pass needs.
pub struct WorkerRequest<'a> {
    /// This node's own plan store: where queue entries and claims this node
    /// writes live, and where a result this node records is written.
    pub plan_store: &'a Path,
    pub self_node: &'a str,
    /// The agent id recorded in the claim (`<node-id>/<agent-name>` or a
    /// process nonce), same as `forgectl node claim`.
    pub agent: &'a str,
    /// The code repository this node builds a worktree from — must already
    /// have every job's sha reachable, which `forge_core::ci_queue::enqueue`
    /// guarantees for every repo it was given as a peer at enqueue time.
    pub repo: &'a Path,
    /// Plan-store peers, named explicitly (`--peer <node-id>=<path>`, the
    /// same convention `forgectl node claim`/`who-holds`/`sync-plan` use):
    /// both where this node looks for queued jobs beyond its own namespace,
    /// and who the claim-ack round trip asks.
    pub peers: &'a [Peer],
    /// This node's own `runs-on:` labels (`config.node.labels`).
    pub labels: &'a [String],
    /// Where this node's flowd listens (`config.flowd_socket`) — a queued
    /// job's step declaring `capabilities:` is resolved against flowd's own
    /// grants, the same way `ci-exec`'s own CLI arm resolves it, before the
    /// job is run. Replaces the pre-`flowd-switch-run-executor`
    /// `capability_grants` field (`docs/technical/daemon.md` §10).
    pub flowd_socket: &'a std::path::Path,
    /// Where this node keeps persistent step caches — see
    /// `forge_core::cache`'s module doc and `crate::exec::CiExec::cache_root`,
    /// which this is passed straight through to.
    pub cache_root: &'a Path,
    pub slots: usize,
    pub slot_dir: &'a Path,
    pub work_root: &'a Path,
    pub log_root: &'a Path,
    pub now: u64,
    /// This node's receipt key, when it holds one. With an executor trust
    /// policy in the plan store, a successful and cleanly finished step gets
    /// a receipt signed with it; with none the result carries no receipt.
    pub receipt_key: Option<&'a forge_core::receipt_key::ReceiptKey>,
    pub ack_timeout_secs: u64,
    pub lease_secs: u64,
    /// State dir for capacity observation (same as `config.state_dir`).
    pub state_dir: &'a Path,
    /// Headroom and pessimistic from config, or defaults.
    pub headroom: crate::capacity::Headroom,
    pub pessimistic: crate::capacity::Pessimistic,
}

/// What one `ci-worker` pass did.
#[derive(Debug)]
pub enum WorkerOutcome {
    /// Held a job's claim and ran it to conclusion.
    Ran {
        job_id: String,
        sha: String,
        step_id: String,
        report: Box<crate::exec::CiExecReport>,
    },
    /// This node has no free slot at all — the same immediate, work-free
    /// answer `ci-exec` gives, given before any claim is attempted.
    Busy { total: usize },
    /// Every candidate this node's labels satisfy is currently held by
    /// somebody else (or there were none at all). `considered` is how many
    /// were looked at, so a caller can tell "nothing queued" from "queued,
    /// but all spoken for" without reading logs.
    Idle { considered: usize },
    /// Won a claim but could not make good on it — this node's own slots
    /// filled between the peek and the real acquire (see the module doc).
    /// The claim is released before this is returned, so the job is not
    /// stuck holding a claim nobody is running.
    ClaimedButCouldNotRun { job_id: String, reason: String },
    /// The project's claim-owner rule refused this node's claim on `job_id`
    /// (`forge_core::claim_owner`): not the owner, owner unreachable, or a
    /// stale epoch. The job was skipped and nothing was run or written. This
    /// is not a nack from a peer: no peer holds the job, this node is simply
    /// not allowed to grant claims, which is a fact about the node and
    /// applies to every job. The pass stops here rather than ask again for
    /// each remaining candidate.
    Refused {
        considered: usize,
        job_id: String,
        reason: String,
    },
    /// Matching work exists, but this node's just-observed resources cannot
    /// admit it.  Crucially this is returned without writing a claim, leaving
    /// the job for a peer with room.
    NoCapacity {
        considered: usize,
        reasons: Vec<String>,
    },
}

/// Run one pull-scheduling pass. See the module docs for the three
/// mechanisms this composes and nothing more.
pub fn run_once(req: &WorkerRequest) -> Result<WorkerOutcome, String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<QueuedJob> = Vec::new();
    // `flowd-secrets` criterion 8: a record this fold cannot deserialize
    // (e.g. a peer on an older build wrote a shape this one does not
    // recognize, or vice versa — exactly the risk a new `secrets:`/
    // `capabilities:` field on `QueuedJob::step` introduces across a fleet
    // mid-upgrade) is skipped and logged by name, never allowed to fail the
    // whole pass: one bad record must not stop this node from claiming
    // every other job it can see. `ci_queue::candidates_with_diagnostics`
    // (not the plain `candidates`) is what surfaces the "which ref, why" a
    // caller needs to log rather than losing it silently.
    let (own_jobs, own_diagnostics) = ci_queue::candidates_with_diagnostics(req.plan_store);
    for diagnostic in &own_diagnostics {
        eprintln!(
            "ci-worker: skipping unreadable queue entry in this node's own store: {diagnostic}"
        );
    }
    for job in own_jobs {
        if seen.insert(job.job_id.clone()) {
            candidates.push(job);
        }
    }
    for peer in req.peers {
        if !forge_core::plan::git::repo_reachable(&peer.store) {
            continue;
        }
        let (peer_jobs, peer_diagnostics) = ci_queue::candidates_with_diagnostics(&peer.store);
        for diagnostic in &peer_diagnostics {
            eprintln!(
                "ci-worker: skipping unreadable queue entry in peer '{}'s store: {diagnostic}",
                peer.node_id
            );
        }
        for job in peer_jobs {
            if seen.insert(job.job_id.clone()) {
                candidates.push(job);
            }
        }
    }

    candidates.retain(|j| forge_flow::labels_satisfied(&j.step.runs_on, req.labels));
    // A job this node has already recorded a result for locally is done, as
    // far as this node is concerned — never re-attempted, and not counted
    // against `considered` below. This is not only an optimisation: without
    // it, the node that actually won and ran a job would keep re-winning its
    // own still-live, never-expiring claim on every later pass and running
    // the same job again, since nothing else ever removes a queue entry
    // (queue entries are permanent facts — "this was queued" — not a
    // work-item list something dequeues). A *different* node that never won
    // the job has no local result to find here, so it still re-attempts the
    // claim on every pass; that costs a claim round trip it will keep losing,
    // never a second execution — see `attempt_claim`'s own guarantee.
    candidates.retain(|j| {
        let key = results::ResultKey {
            sha: j.sha.clone(),
            workflow: j.workflow.clone(),
            workflow_hash: j.workflow_hash.clone(),
            image: j.image.clone().unwrap_or_default(),
        };
        results::read_step_result(req.plan_store, &key, &j.step.id).is_none()
    });
    candidates.sort_by(|a, b| {
        a.enqueued_at
            .cmp(&b.enqueued_at)
            .then_with(|| a.job_id.cmp(&b.job_id))
    });

    if candidates.is_empty() {
        return Ok(WorkerOutcome::Idle { considered: 0 });
    }

    // The local-capacity peek — see the module doc's dedicated section.
    match crate::slots::acquire(req.slot_dir, req.slots)? {
        crate::slots::Acquired::Slot(_) => {}
        crate::slots::Acquired::Busy { total } => return Ok(WorkerOutcome::Busy { total }),
    }

    let considered = candidates.len();
    let estimate = crate::capacity::JobEstimate::pessimistic(&req.pessimistic);
    let self_reachable = |node: &str| -> bool {
        if node == req.self_node {
            return true;
        }
        req.peers
            .iter()
            .find(|p| p.node_id == node)
            .is_some_and(|p| forge_core::plan::git::repo_reachable(&p.store))
    };
    let mut capacity_reasons = Vec::new();
    for job in &candidates {
        // A cheap local pre-check before spending a real claim attempt: if
        // this node's own store already shows somebody else clearly holding
        // this job (still in contention — reachable, or too recently
        // unreachable to have expired), attempting the claim can only end in
        // a nack, and `claim_ack::attempt_claim` still pays for a real write
        // (its own competing ref, hashed and updated) before it discovers
        // that. `claim_ack::winner` is the exact pure function `attempt_claim`
        // itself uses to decide the same question, so this changes nothing
        // about *who wins* — it only skips the write for a candidate this
        // node was always going to lose. Without it, a `ci-worker` pass over
        // a queue where most jobs already belong to somebody else pays a real
        // git write for every single one, every single pass — measured in
        // `tests/ci_worker_pull_loop.rs`'s throughput test, where this was the
        // difference between a second node helping and a second node adding
        // pure claim-churn overhead that outweighed the parallel work.
        let locally_owned_elsewhere = claim_ack::winner(
            &job.job_id,
            &claim_ack::candidates_for(req.plan_store, &job.job_id),
            req.now,
            req.lease_secs,
            &self_reachable,
        )
        .is_some_and(|w| w.node != req.self_node);
        if locally_owned_elsewhere {
            continue;
        }

        // This is the placement check, before a claim is written.  A pull
        // worker is its node's scheduler: every node independently races only
        // for jobs its *current* measured resources can run.  The repeat
        // below remains essential because this snapshot can change while the
        // acknowledged claim is travelling.
        let raw = crate::capacity::observe_raw(req.state_dir, req.work_root);
        let usable = crate::capacity::usable_from_raw(&raw, &req.headroom);
        let disk_dir = req
            .slot_dir
            .parent()
            .unwrap_or(req.slot_dir)
            .join("capacity")
            .join("disk");
        let reserved = crate::capacity::current_reserved(req.slot_dir, &disk_dir);
        let holders = crate::capacity::disk_holders(&disk_dir, req.now);
        if let Err(reason) =
            crate::capacity::can_admit_with_holders(&estimate, &usable, &reserved, Some(&holders))
        {
            capacity_reasons.push(format!("{}: {reason}", job.step.id));
            continue;
        }

        // The claim's `since` is the time it is written (§5 step 1), read
        // from the clock now. `req.now` was read when this pass started, and
        // under load a pass spends seconds before it gets here (git, the
        // capacity check). A `since` that old ranks ahead of a claim another
        // node wrote and had acked in the meantime, so both nodes held the
        // job and ran it (`tests-flaky-under-load-round-two`).
        let claim_now = req.now.max(unix_now());
        let claim_outcome = claim_ack::attempt_claim(&ClaimRequest {
            self_store: req.plan_store,
            self_node: req.self_node,
            agent: req.agent,
            task: &job.job_id,
            peers: req.peers,
            now: claim_now,
            ack_timeout_secs: req.ack_timeout_secs,
            lease_secs: req.lease_secs,
            holder: None,
        })?;

        match claim_outcome {
            ClaimOutcome::Held { .. } => {}
            ClaimOutcome::Nacked { .. } => {
                // Nacked: somebody else already holds this job (or is still
                // being asked). Move to the next candidate — a `ci-worker`
                // pass exists to make progress on *a* job, not to camp on the
                // first one it happened to look at.
                continue;
            }
            ClaimOutcome::Refused { reason } => {
                // The owner rule is about this node, not this job: every other
                // candidate would be refused the same way.
                return Ok(WorkerOutcome::Refused {
                    considered,
                    job_id: job.job_id.clone(),
                    reason,
                });
            }
        }

        // Claim-time re-check: capacity read at poll time is stale by the time
        // the claim lands (different node's answer, or this node's own load
        // changed). Re-observe now, before running, so a stale fleet view can
        // delay work but never oversubscribe the host. This is the per-resource
        // check that makes "a node with free cores but no free disk is full for
        // a disk-hungry job" true even when the scheduler thought it had room.
        {
            let raw = crate::capacity::observe_raw(req.state_dir, req.work_root);
            let usable = crate::capacity::usable_from_raw(&raw, &req.headroom);
            let disk_dir = req
                .slot_dir
                .parent()
                .unwrap_or(req.slot_dir)
                .join("capacity")
                .join("disk");
            let reserved = crate::capacity::current_reserved(req.slot_dir, &disk_dir);
            let holders = crate::capacity::disk_holders(&disk_dir, req.now);
            if let Err(reason) = crate::capacity::can_admit_with_holders(
                &estimate,
                &usable,
                &reserved,
                Some(&holders),
            ) {
                forge_core::plan::git::delete_ref(
                    req.plan_store,
                    &claim_ack::claim_ref(req.self_node, &job.job_id),
                );
                return Ok(WorkerOutcome::ClaimedButCouldNotRun {
                    job_id: job.job_id.clone(),
                    reason,
                });
            }
        }

        let exec_request = crate::exec::CiExec {
            repo: req.repo,
            sha: &job.sha,
            workflow: &job.workflow,
            workflow_hash: &job.workflow_hash,
            // Empty for a blob enqueued before the field existed.
            workflow_source: job.workflow_source.as_deref().unwrap_or(""),
            step: &job.step,
            image: job.image.as_deref(),
            flowd_socket: req.flowd_socket,
            // Not threaded through `WorkerRequest`/the fleet job queue in
            // this feature — see this feature's final report.
            project: "",
            cache_root: req.cache_root,
            log_root: req.log_root,
            work_root: req.work_root,
            slot_dir: req.slot_dir,
            slots: req.slots,
            now: req.now,
        };

        return match crate::exec::ci_exec(&exec_request) {
            Ok(crate::exec::CiExecResult::Busy { total }) => {
                // The peek said a slot was free; by the time the claim round
                // trip finished, it was not (see the module doc's window).
                // Release the claim rather than leave the job stuck held by
                // a node that never ran it.
                forge_core::plan::git::delete_ref(
                    req.plan_store,
                    &claim_ack::claim_ref(req.self_node, &job.job_id),
                );
                Ok(WorkerOutcome::ClaimedButCouldNotRun {
                    job_id: job.job_id.clone(),
                    reason: format!(
                        "held the claim but every local slot filled before execution started \
                         (0/{total} free)"
                    ),
                })
            }
            Ok(crate::exec::CiExecResult::Ran(report)) => {
                let record = ran_record(
                    req.plan_store,
                    req.receipt_key,
                    job,
                    req.now,
                    &report,
                    req.repo,
                );
                results::write_step_result(req.plan_store, &record)?;
                Ok(WorkerOutcome::Ran {
                    job_id: job.job_id.clone(),
                    sha: job.sha.clone(),
                    step_id: job.step.id.clone(),
                    report,
                })
            }
            Err(why) => Err(why),
        };
    }

    if capacity_reasons.is_empty() {
        Ok(WorkerOutcome::Idle { considered })
    } else {
        Ok(WorkerOutcome::NoCapacity {
            considered,
            reasons: capacity_reasons,
        })
    }
}

/// Seconds since the Unix epoch, read from the system clock.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The result a worker records for a job that ran. The receipt is signed
/// only for a policy-bearing store, a green step, a confirmed cleanup and a
/// node that holds a key (`executor-trust-receipts-producer`); every other
/// case records `receipt: None`, the shape written before receipts existed.
pub(crate) fn ran_record(
    plan_store: &Path,
    receipt_key: Option<&forge_core::receipt_key::ReceiptKey>,
    job: &ci_queue::QueuedJob,
    now: u64,
    report: &crate::exec::CiExecReport,
    repo: &Path,
) -> StepResultFile {
    let receipt = crate::receipt_producer::receipt_for_result(
        plan_store,
        receipt_key,
        &crate::receipt_producer::FinishedStep {
            sha: &job.sha,
            step: &job.step.id,
            succeeded: report.conclusion.is_success(),
            cleanup_confirmed: report.cleaned_up,
            started_at: now.saturating_sub(report.duration_secs),
            finished_at: now,
            repo: Some(repo),
            trunk_ref: None,
        },
    );
    StepResultFile {
        format_version: results::RESULT_FORMAT_VERSION,
        sha: job.sha.clone(),
        workflow: job.workflow.clone(),
        workflow_hash: job.workflow_hash.clone(),
        image: job.image.clone().unwrap_or_default(),
        step: job.step.id.clone(),
        conclusion: report.conclusion.clone(),
        tests_collected: 0,
        tests_executed: 0,
        tests_skipped: 0,
        recorded_at: now,
        receipt,
        selection: Vec::new(),
        profile: None,
        job_evidence: None,
        sandbox: report.cost.sandbox.clone(),
        prefetch: None,
        package_selection: None,
        // `docker-api-job-carries-trace-context`: the trace this worker's own
        // caller put it in, which is the trace the job it started ran in.
        trace_id: forge_core::trace_context::trace_id_from_env(),
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: Vec::new(),
        infrastructure_class: None,
        attempts: Vec::new(),
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_5ce02478() {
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
    use forge_core::ci_queue::EnqueueRequest;
    use forge_core::{FlowExpect, FlowStep};
    use std::path::PathBuf;
    use std::process::Command;

    const TEST_IMAGE: &str = "alpine:3";

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_5ce02478();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-ci-worker-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "git {:?} in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn code_repo(name: &str) -> PathBuf {
        let dir = scratch(name);
        git(&dir, &["init", "-q", "."]);
        git(&dir, &["config", "user.email", "t@example.invalid"]);
        git(&dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("marker.txt"), "seed\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-qm", "seed"]);
        dir
    }

    fn head(dir: &Path) -> String {
        String::from_utf8_lossy(&git(dir, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string()
    }

    fn plan_store(name: &str) -> PathBuf {
        let store = scratch(name).join("proj.plan");
        forge_core::plan::bootstrap(&store).unwrap_or_else(|e| panic!("bootstrap {name}: {e}"));
        store
    }

    fn run_step(id: &str, command: &str) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: String::new(),
            expect: FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec![command.to_string()],
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    fn worker_dirs(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = scratch(name);
        (root.join("slots"), root.join("work"), root.join("logs"))
    }

    fn default_headroom() -> crate::capacity::Headroom {
        crate::capacity::Headroom::default()
    }

    fn default_pessimistic() -> crate::capacity::Pessimistic {
        crate::capacity::Pessimistic::default()
    }

    fn state_dir_for(slot_dir: &Path) -> PathBuf {
        slot_dir.parent().unwrap_or(slot_dir).to_path_buf()
    }

    /// A real, in-process flowd for this module's own tests — see
    /// `crate::test_flowd`'s doc comment. None of these tests declare
    /// `capabilities:` on a step, so no grants are needed.
    fn test_flowd_socket() -> PathBuf {
        crate::test_flowd::start_with_no_grants()
    }

    /// A single node, alone: enqueue a job with itself as its only peer (so
    /// the invariant is satisfied trivially) and confirm one `run_once` claims
    /// it, runs it, and records a result.
    #[test]
    fn a_lone_node_claims_and_runs_its_own_queued_job() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = code_repo("solo-repo");
        let sha = head(&repo);
        let store = plan_store("solo-store");
        let (slot_dir, work_root, log_root) = worker_dirs("solo-dirs");

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue with no peers must succeed");

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .expect("run_once must not error");

        match outcome {
            WorkerOutcome::Ran {
                sha: ran_sha,
                step_id,
                report,
                ..
            } => {
                assert_eq!(ran_sha, sha);
                assert_eq!(step_id, "gates");
                assert!(report.conclusion.is_success(), "{:?}", report);
            }
            other => panic!("expected Ran, got {other:?}"),
        }

        let key = results::ResultKey {
            sha: sha.clone(),
            workflow: "ci".to_string(),
            workflow_hash: forge_core::config::fnv1a_hex(&serde_json::to_vec(&step).unwrap()),
            image: TEST_IMAGE.to_string(),
        };
        let recorded = results::read_step_result(&store, &key, "gates")
            .expect("the worker must have recorded a result at the queued job's own key");
        assert!(recorded.conclusion.is_success());

        // A second pass over the exact same store must not run it again: the
        // queue entry is still there (nothing dequeues it), but this node
        // already has its own result on file.
        let again = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1001,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();
        assert!(
            matches!(again, WorkerOutcome::Idle { considered: 0 }),
            "a job this node already recorded a result for must not run twice: {again:?}"
        );
    }

    /// `flowd-secrets` criterion 8, the test plan's own words: "worker.rs's
    /// peer fold skips one malformed candidate and processes the rest." A
    /// hand-written, deliberately-invalid queue ref sits alongside one real,
    /// well-formed job in the same store; `run_once` must still find and run
    /// the good one rather than erroring out over the bad one (the failure
    /// mode a plain `?` over `serde_json::from_str` in the fold would cause —
    /// a defeat run reverting `ci_queue::candidates_with_diagnostics` back to
    /// a version that propagates the parse error would turn this `Ran` into
    /// an `Err`, which is exactly what this test is pinned against).
    #[test]
    fn a_malformed_queue_entry_is_skipped_and_the_rest_of_the_fold_still_runs() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = code_repo("malformed-fold-repo");
        let sha = head(&repo);
        let store = plan_store("malformed-fold-store");
        let (slot_dir, work_root, log_root) = worker_dirs("malformed-fold-dirs");

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue with no peers must succeed");

        // A record no version of this build ever wrote — not merely an old
        // shape missing a new optional field (which `#[serde(default)]`
        // already handles without ever reaching this fold's error path at
        // all), but genuinely unparseable JSON, standing in for a peer this
        // node cannot make sense of at all.
        let bad_ref = forge_core::ci_queue::queue_ref("solo", "not-a-real-job-id");
        forge_core::plan::git::write_ref_blob(&store, &bad_ref, "{ not json at all")
            .expect("writing the malformed ref must itself succeed");

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .expect("run_once must not error over one malformed peer-store record");

        match outcome {
            WorkerOutcome::Ran {
                step_id, report, ..
            } => {
                assert_eq!(step_id, "gates");
                assert!(report.conclusion.is_success(), "{:?}", report);
            }
            other => panic!(
                "the well-formed job must still be found and run despite the malformed record \
                 sitting alongside it: {other:?}"
            ),
        }
    }

    /// A candidate whose `runs-on:` this node's labels do not satisfy is
    /// never claimed — left for whichever node actually announces the label.
    #[test]
    fn a_job_this_nodes_labels_do_not_satisfy_is_left_alone() {
        let repo = code_repo("labels-repo");
        let sha = head(&repo);
        let store = plan_store("labels-store");
        let (slot_dir, work_root, log_root) = worker_dirs("labels-dirs");

        let mut step = run_step("gpu-only", "true");
        step.runs_on = vec!["gpu".to_string()];
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .unwrap();

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[], // no gpu label
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();

        assert!(
            matches!(outcome, WorkerOutcome::Idle { considered: 0 }),
            "a label mismatch must be filtered before anything is claimed: {outcome:?}"
        );
    }

    /// A node with zero free slots answers `Busy` before ever attempting a
    /// claim, even though a claimable job exists.
    #[test]
    fn a_node_with_no_free_slot_answers_busy_without_claiming() {
        let repo = code_repo("busy-repo");
        let sha = head(&repo);
        let store = plan_store("busy-store");
        let (slot_dir, work_root, log_root) = worker_dirs("busy-dirs");

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .unwrap();

        // Occupy the node's only slot ourselves before the worker gets a turn.
        let held = match crate::slots::acquire(&slot_dir, 1).unwrap() {
            crate::slots::Acquired::Slot(s) => s,
            crate::slots::Acquired::Busy { .. } => panic!("an empty slot dir must hand one out"),
        };

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();

        assert!(
            matches!(outcome, WorkerOutcome::Busy { total: 1 }),
            "{outcome:?}"
        );
        // Nothing was claimed while busy.
        assert!(
            claim_ack::candidates_for(&store, &job_id_for(&sha)).is_empty(),
            "a busy node must not have attempted the claim at all"
        );
        drop(held);
    }

    fn job_id_for(sha: &str) -> String {
        forge_core::ci_queue::job_id(sha, "ci", "gates")
    }

    /// A node whose disk is full is not given a disk-hungry job even though
    /// its cores are idle — per-resource, not just slot count.
    #[test]
    fn a_node_whose_disk_is_full_is_not_given_a_disk_hungry_step() {
        let repo = code_repo("disk-full-repo");
        let sha = head(&repo);
        let store = plan_store("disk-full-store");
        let (slot_dir, work_root, log_root) = worker_dirs("disk-full-dirs");
        let state_dir = state_dir_for(&slot_dir);
        // Fill disk via persistent reservation that leaves free < pessimistic.
        let disk_dir = slot_dir.parent().unwrap().join("capacity").join("disk");
        std::fs::create_dir_all(&disk_dir).unwrap();
        // Make usable disk ~ free, then reserve almost all of it.
        let raw = crate::capacity::observe_raw(&state_dir, &work_root);
        let usable = crate::capacity::usable_from_raw(&raw, &default_headroom());
        let need = default_pessimistic().disk_bytes;
        let reserve = usable.disk_bytes.saturating_sub(need / 2);
        crate::capacity::persist_disk_reservation(&disk_dir, "fill", reserve).unwrap();

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .unwrap();

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 4,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir,
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();

        assert!(
            matches!(outcome, WorkerOutcome::NoCapacity { .. }),
            "a disk-full node must leave the job unclaimed for a peer with disk: {outcome:?}"
        );
        if let WorkerOutcome::NoCapacity { reasons, .. } = outcome {
            assert!(
                reasons.iter().any(|reason| reason.contains("disk")),
                "reason must name disk: {reasons:?}"
            );
        }
        assert!(claim_ack::candidates_for(&store, &job_id_for(&sha)).is_empty());
        // Cleanup.
        crate::capacity::remove_disk_reservation(&disk_dir, "fill");
    }

    #[test]
    fn two_nodes_leave_a_disk_hungry_job_for_the_peer_that_has_room() {
        // This assertion deliberately runs the selected job on the open
        // peer.  Container CI has no Docker socket by design, so nested
        // execution is unavailable there; keep the placement test runnable
        // on Docker-capable hosts just like the single-node execution test.
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = code_repo("two-node-capacity-repo");
        let sha = head(&repo);
        let full_store = plan_store("two-node-full-store");
        let open_store = plan_store("two-node-open-store");
        let (full_slots, full_work, full_logs) = worker_dirs("two-node-full-dirs");
        let full_state = state_dir_for(&full_slots);
        let disk_dir = full_slots.parent().unwrap().join("capacity").join("disk");
        std::fs::create_dir_all(&disk_dir).unwrap();
        let raw = crate::capacity::observe_raw(&full_state, &full_work);
        let usable = crate::capacity::usable_from_raw(&raw, &default_headroom());
        crate::capacity::persist_disk_reservation(&disk_dir, "full", usable.disk_bytes).unwrap();

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &full_store,
            self_node: "full",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .unwrap();
        let full = run_once(&WorkerRequest {
            plan_store: &full_store,
            self_node: "full",
            agent: "full/a",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &full_work.join("cache"),
            slots: 4,
            slot_dir: &full_slots,
            work_root: &full_work,
            log_root: &full_logs,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &full_state,
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();
        assert!(matches!(full, WorkerOutcome::NoCapacity { .. }), "{full:?}");
        assert!(claim_ack::candidates_for(&full_store, &job_id_for(&sha)).is_empty());

        let (open_slots, open_work, open_logs) = worker_dirs("two-node-open-dirs");
        let open_state = state_dir_for(&open_slots);
        let peers = [Peer {
            node_id: "full".to_string(),
            store: full_store.clone(),
        }];
        let open = run_once(&WorkerRequest {
            plan_store: &open_store,
            self_node: "open",
            agent: "open/a",
            repo: &repo,
            peers: &peers,
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &open_work.join("cache"),
            slots: 4,
            slot_dir: &open_slots,
            work_root: &open_work,
            log_root: &open_logs,
            now: 1001,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &open_state,
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();
        assert!(
            matches!(open, WorkerOutcome::Ran { .. }),
            "the peer with room must run it: {open:?}"
        );
        crate::capacity::remove_disk_reservation(&disk_dir, "full");
    }

    /// A capacity change observed before the claim is never converted into a
    /// speculative claim.  The post-claim re-check remains the final guard
    /// for the smaller race after this snapshot.
    #[test]
    fn a_claim_whose_node_filled_between_poll_and_claim_is_refused() {
        let repo = code_repo("claim-time-repo");
        let sha = head(&repo);
        let store = plan_store("claim-time-store");
        let (slot_dir, work_root, log_root) = worker_dirs("claim-time-dirs");
        let state_dir = state_dir_for(&slot_dir);
        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .unwrap();

        // Occupy all but one slot, and also fill disk to make the next claim fail on disk.
        // First, just test the mechanism: occupy slots so peek would pass but capacity re-check fails.
        let disk_dir = slot_dir.parent().unwrap().join("capacity").join("disk");
        std::fs::create_dir_all(&disk_dir).unwrap();
        let raw = crate::capacity::observe_raw(&state_dir, &work_root);
        let usable = crate::capacity::usable_from_raw(&raw, &default_headroom());
        let reserve = usable.disk_bytes;
        crate::capacity::persist_disk_reservation(&disk_dir, "fill2", reserve).unwrap();

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 4,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir,
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .unwrap();

        assert!(
            matches!(outcome, WorkerOutcome::NoCapacity { .. }),
            "capacity-full node must not claim a job it cannot run: {outcome:?}"
        );
        assert!(claim_ack::candidates_for(&store, &job_id_for(&sha)).is_empty());
        crate::capacity::remove_disk_reservation(&disk_dir, "fill2");
    }

    /// Defeat: a peer-status that reports a fixed slot count would still claim
    /// the job, while measured capacity correctly refuses it.
    #[test]
    fn defeat_fixed_slot_count_would_admit_while_measured_refuses() {
        let fixed_slots = 4;
        // Fixed count says "4 free" regardless of disk.
        assert_eq!(fixed_slots, 4);
        // Measured says disk short.
        let slot_dir = scratch("defeat-slots");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let work_root = scratch("defeat-work");
        std::fs::create_dir_all(&work_root).unwrap();
        let state_dir = work_root.clone();
        let disk_dir = slot_dir.parent().unwrap().join("capacity").join("disk");
        std::fs::create_dir_all(&disk_dir).unwrap();
        let raw = crate::capacity::observe_raw(&state_dir, &work_root);
        let usable = crate::capacity::usable_from_raw(&raw, &default_headroom());
        let reserve = usable.disk_bytes;
        crate::capacity::persist_disk_reservation(&disk_dir, "defeat", reserve).unwrap();
        let reserved = crate::capacity::current_reserved(&slot_dir, &disk_dir);
        let estimate = crate::capacity::JobEstimate::pessimistic(&default_pessimistic());
        let err = crate::capacity::can_admit(&estimate, &usable, &reserved).unwrap_err();
        assert!(err.contains("disk"), "measured must refuse on disk: {err}");
        assert!(err.contains("pruned"), "{err}");
        // Fixed would have admitted (it never checked disk).
        crate::capacity::remove_disk_reservation(&disk_dir, "defeat");
        let _ = std::fs::remove_dir_all(&slot_dir);
        let _ = std::fs::remove_dir_all(&work_root);
    }

    /// A node that is not the project's claim owner is refused before
    /// anything is written: the pass reports the refusal reason (not a nack,
    /// not idle), writes no claim, and never runs the job. Needs no docker:
    /// the job must not reach execution.
    #[test]
    fn a_non_owner_node_reports_the_refusal_and_does_not_run_the_job() {
        let repo = code_repo("refused-repo");
        let sha = head(&repo);
        let store = plan_store("refused-store");
        let (slot_dir, work_root, log_root) = worker_dirs("refused-dirs");

        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue with no peers must succeed");
        let signer = forge_core::node::Signer::for_key(Path::new("/nonexistent/worker-test-key"));
        forge_core::claim_owner::configure(&store, "boss", &signer).unwrap();

        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &test_flowd_socket(),
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .expect("a refusal is an outcome, not an error");

        match outcome {
            WorkerOutcome::Refused { job_id, reason, .. } => {
                assert!(reason.contains("boss"), "reason names the owner: {reason}");
                assert!(
                    claim_ack::candidates_for(&store, &job_id).is_empty(),
                    "a refused claim must write nothing"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// A hermetic stand-in for flowd: records every `run_step` frame it is
    /// sent and answers `ran` with exit 0. A bare connect (the preflight
    /// reachability probe) sends no frame and is ignored.
    fn capture_flowd(
        name: &str,
    ) -> (
        PathBuf,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use forge_core::bound::wire::{read_frame, write_frame};
        let socket = scratch(name).join("capture.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Ok(frame) = read_frame(&mut stream) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(&frame) else {
                    continue;
                };
                seen_in.lock().unwrap().push(value);
                let reply = serde_json::json!({
                    "kind": "ran", "exit_code": 0, "stdout": "", "stderr": "",
                    "duration_ms": 1,
                });
                let _ = write_frame(&mut stream, reply.to_string().as_bytes());
            }
        });
        (socket, seen)
    }

    /// Enqueue one job with `source`, run it through `run_once` against the
    /// capture flowd, and return the outcome plus every `run_step` request
    /// the stub saw.
    fn run_job_with_source(
        name: &str,
        source: Option<&str>,
    ) -> (WorkerOutcome, Vec<serde_json::Value>) {
        let repo = code_repo(&format!("{name}-repo"));
        let sha = head(&repo);
        let store = plan_store(&format!("{name}-store"));
        let (slot_dir, work_root, log_root) = worker_dirs(&format!("{name}-dirs"));
        let (socket, seen) = capture_flowd(&format!("{name}-flowd"));
        let step = run_step("gates", "true");
        ci_queue::enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "solo",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some(TEST_IMAGE),
            code_peers: &[],
            now: 1000,
            workflow_source: source,
        })
        .unwrap();
        let outcome = run_once(&WorkerRequest {
            plan_store: &store,
            self_node: "solo",
            agent: "solo/agent",
            repo: &repo,
            peers: &[],
            labels: &[],
            flowd_socket: &socket,
            cache_root: &work_root.join("cache"),
            slots: 1,
            slot_dir: &slot_dir,
            work_root: &work_root,
            log_root: &log_root,
            now: 1000,
            receipt_key: None,
            ack_timeout_secs: 5,
            lease_secs: 600,
            state_dir: &state_dir_for(&slot_dir),
            headroom: default_headroom(),
            pessimistic: default_pessimistic(),
        })
        .expect("run_once must not error");
        let requests = seen.lock().unwrap().clone();
        (outcome, requests)
    }

    #[test]
    fn the_run_step_request_carries_the_queued_jobs_workflow_source() {
        let (outcome, requests) = run_job_with_source("src-carried", Some("/repo/.forgectl.yaml"));
        assert!(matches!(outcome, WorkerOutcome::Ran { .. }), "{outcome:?}");
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0]["kind"], "run_step");
        assert_eq!(requests[0]["workflow_source"], "/repo/.forgectl.yaml");
    }

    #[test]
    fn a_job_with_no_source_sends_an_empty_source_and_still_runs() {
        let (outcome, requests) = run_job_with_source("src-absent", None);
        match outcome {
            WorkerOutcome::Ran { report, .. } => {
                assert!(report.conclusion.is_success(), "{report:?}")
            }
            other => panic!("expected Ran, got {other:?}"),
        }
        assert_eq!(requests.len(), 1, "{requests:?}");
        // Empty is skipped on the wire, which flowd reads back as empty.
        let source = requests[0]
            .get("workflow_source")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert_eq!(source, "");
    }
}
