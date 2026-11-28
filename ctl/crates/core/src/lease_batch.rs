//! `lease-batch`: one atomic operation that reconciles a caller's existing
//! claims, renews the leases it still owns, selects a wave of new work, and
//! claims everything the wave returns, as picked. The wave is the selector's:
//! eligible features in plan order, with each pick's touchpoint overlaps and
//! empty declaration reported on its assignment and never refused. forgectl
//! stores and reports; an integrator that holds a pick back on that report
//! releases its claim (owner decisions of 12 November 2026,
//! `ctl/docs/decisions.md`).
//!
//! This is the operation `forgectl lease-batch` wraps and that `workctl`
//! links to directly (see `workctl/tests/lease_batch_direct.rs`) — the
//! durable half of wave dispatch the plugin-loop-stopgap needs today and
//! `workctl`'s own loop inherits once it replaces the plugins. It reuses
//! [`crate::select_batch_with_skips`]/[`crate::select_batch_explain`] for wave
//! selection and [`crate::dag::claim_state`]/[`crate::dag::recompute_status`]
//! for claim and status facts rather than re-deriving any of it — see those
//! functions' own doc comments for the rules this composes.
//!
//! # Why the spin guard cannot see a run that claimed nothing
//!
//! [`crate::Database::record_select`] is what feeds [`crate::dag::is_spinning`]
//! (via `select_history`), and every other caller that records a selection
//! also just handed it out unconditionally — `Tick`'s selection phase prints
//! every pick, claimed or not, and calls `record_select` on it regardless
//! (`src/cmd/completion.rs`). [`Database::lease_batch`] deliberately breaks
//! that link: it calls `record_select` only for the ids it is about to claim,
//! in the very same loop that claims them. A `capacity: 0` peek, or a wave
//! that (for whatever reason) ends up claiming nothing, therefore leaves
//! `select_history` untouched and cannot count toward `SPIN_THRESHOLD` for
//! anyone — a read-only lease-batch run is invisible to the spin guard by
//! construction, not by a check bolted on afterward.
//!
//! # Atomicity
//!
//! Everything here runs against one already-loaded, in-memory `Database` with
//! no I/O in between steps, so there is no window in which some of a wave's
//! claims land and others do not: claiming and recording a pick happen back to
//! back inside the same loop iteration, and the caller decides whether to
//! persist the whole result with one `Database::save` afterward, exactly as
//! every other mutating command already works. `capacity: 0` is the one case
//! that guarantees no wave claim happens at all, by skipping wave selection
//! entirely rather than selecting one and declining to claim it.

use std::collections::HashSet;

use crate::dag::{self, ClaimState, ExplainReason, Overlap};
use crate::model::FeatureStatus;
use crate::Database;

/// Where one newly claimed feature sits in the wave this run selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentRole {
    Primary,
    Speculative,
}

/// One feature this run claimed for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAssignment {
    pub feature_id: String,
    pub role: AssignmentRole,
    pub branch_name: String,
    pub problem: String,
    pub risk: u8,
    /// Unix seconds the new lease runs out: `now + ClaimState::lease_secs()`.
    pub lease_expires_at: u64,
    /// False when the feature declares no touchpoints. Reported, not refused.
    pub touchpoints_declared: bool,
    /// Every other pick in this wave, and every feature claimed by another
    /// caller, whose declaration meets this one's. Reported, not refused.
    pub overlaps: Vec<Overlap>,
}

/// A feature the caller already held that reconciled to zero merge blockers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReadyLease {
    pub feature_id: String,
    pub branch_name: String,
}

/// A feature the caller already held, still in flight, whose lease this run
/// renewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenewedLease {
    pub feature_id: String,
    pub lease_expires_at: u64,
}

/// Something standing between the caller and more parallel work right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseBlocker {
    pub feature_id: String,
    pub reason: String,
    /// Set only when the reason is a live claim someone else holds — the one
    /// case where waiting is a plan rather than a hope. Every other reason
    /// (spinning, a barrier, the wave already full) is structural: nothing
    /// about the clock changes it.
    pub retry_after_secs: Option<u64>,
}

/// What this run amounted to overall.
///
/// Ranked rather than a set, because a caller driving a loop needs one
/// answer to act on: a run that dispatched new work is `Dispatch` even when
/// it also reconciled owned work to merge-ready, since dispatching is the
/// more urgent fact — the full detail either way is still in `assignments`,
/// `merge_ready`, `renewed` and `blockers`, none of which this collapses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseOutcome {
    /// At least one feature was newly claimed this run.
    Dispatch,
    /// Nothing new to claim, but the caller already holds work that is now
    /// merge-ready.
    MergeReady,
    /// Nothing to do this instant, but something the caller can name — a
    /// live claim expiring, or its own work still cooking — means checking
    /// again later is worth it.
    Wait,
    /// Nothing to claim, nothing merge-ready, nothing in flight, and no
    /// known event will change that. A human has to look.
    NeedsOperator,
}

/// The full report [`Database::lease_batch`] hands back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseBatchResult {
    pub outcome: LeaseOutcome,
    pub assignments: Vec<LeaseAssignment>,
    pub merge_ready: Vec<MergeReadyLease>,
    pub renewed: Vec<RenewedLease>,
    pub blockers: Vec<LeaseBlocker>,
    /// The soonest a retry is worth trying, taken from whichever blocker has
    /// the least time left on its claim. `None` when nothing here says
    /// waiting will help.
    pub retry_after_secs: Option<u64>,
}

impl Database {
    /// Reconcile, renew, select and claim, as one call. See the module doc
    /// comment for what each step means and why a run that claims nothing
    /// leaves the spin guard untouched.
    ///
    /// `capacity` is the most features this run may newly claim, primary
    /// included. `0` runs the reconcile/renew half only and selects and
    /// claims nothing new — the read-only/peek shape a caller uses just to
    /// check on work it already holds without asking for more.
    pub fn lease_batch(&mut self, caller: &str, now: u64, capacity: usize) -> LeaseBatchResult {
        // --- 1. Reconcile: bring `status` in line with whatever CI/review
        // facts already sit on every feature this caller holds, using the
        // same derivation `forge-workflow`'s syncs apply once they have
        // actually talked to git/CI. Pure and I/O-free: it reads only what
        // is already on the record, same as the rest of this operation.
        let mut owned: Vec<String> = self
            .features
            .iter()
            .filter(|(_, f)| {
                // A merged feature waiting on its checklist has nothing to
                // build, so a claim on it by name is not renewed here.
                f.status.awaits_work() && dag::claim_state(f, now).holder() == Some(caller)
            })
            .map(|(id, _)| id.clone())
            .collect();
        owned.sort();
        for id in &owned {
            if let Some(f) = self.features.get_mut(id) {
                dag::recompute_status(f, now);
            }
        }

        // --- 2. Renew every lease the caller already owns, whether or not
        // the wave below reoffers it. Without this a low-priority owned
        // feature can lose every speculative slot to someone else's ready
        // work — plan order does not favour "already claimed by the caller"
        // — and its lease would run out from under the caller still working
        // it.
        let mut merge_ready = Vec::new();
        let mut renewed = Vec::new();
        for id in &owned {
            let Some(f) = self.features.get_mut(id) else {
                continue;
            };
            f.claimed_by = Some(caller.to_string());
            f.claimed_at = Some(now);
            let branch_name = f.branch_name.clone();
            if self.check_merge_ready(id).is_empty() {
                merge_ready.push(MergeReadyLease {
                    feature_id: id.clone(),
                    branch_name,
                });
            } else {
                renewed.push(RenewedLease {
                    feature_id: id.clone(),
                    lease_expires_at: now + ClaimState::lease_secs(),
                });
            }
        }

        // --- 3 & 4. Select a wave of new work and claim
        // every id it returns, in the same loop that records the pick — see
        // the module doc comment on why that ordering is what keeps the spin
        // guard from ever seeing a pick this run did not actually claim.
        // `capacity: 0` skips this whole step: `select_batch_with_skips`
        // always includes a primary when one is ready regardless of
        // `max_speculative`, so treating capacity as `max_speculative`
        // directly would still claim one feature at `--capacity 0` — the one
        // case this operation has to be able to do nothing at all.
        let max_speculative = capacity.saturating_sub(1);
        let mut assignments = Vec::new();
        if capacity > 0 {
            let selection = self.select_batch_with_skips(Some(caller), now, max_speculative);
            for (i, (id, report)) in selection
                .picks
                .iter()
                .zip(selection.reports.iter())
                .enumerate()
            {
                let Some(f) = self.features.get_mut(id) else {
                    continue;
                };
                f.claimed_by = Some(caller.to_string());
                f.claimed_at = Some(now);
                f.claim_holder = None;
                if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
                    f.status = FeatureStatus::InProgress;
                }
                assignments.push(LeaseAssignment {
                    feature_id: id.clone(),
                    role: if i == 0 {
                        AssignmentRole::Primary
                    } else {
                        AssignmentRole::Speculative
                    },
                    branch_name: f.branch_name.clone(),
                    problem: f.problem.clone(),
                    risk: f.risk,
                    lease_expires_at: now + ClaimState::lease_secs(),
                    touchpoints_declared: report.touchpoints_declared,
                    overlaps: report.overlaps.clone(),
                });
                // The spin guard's whole input. This sits inside the claim
                // loop, not after it, on purpose: nothing is ever recorded
                // here that this run did not just claim in the line above.
                self.record_select(id);
            }
        }

        // --- 5. Everything else ready and why it is not in the wave — the
        // full breakdown `select_batch_explain` already knows how to build,
        // so a run that claimed nothing can still say why.
        let explanation = self.select_batch_explain(Some(caller), now, max_speculative);
        let claimed_ids: HashSet<&str> =
            assignments.iter().map(|a| a.feature_id.as_str()).collect();
        let mut blockers = Vec::new();
        // Tracked separately from `blockers`' rendered strings so the outcome
        // below can ask "is this id spinning" without matching on prose.
        let mut spinning_ids: HashSet<String> = HashSet::new();
        for skip in &explanation.skipped {
            if claimed_ids.contains(skip.feature_id.as_str()) {
                continue;
            }
            if matches!(skip.reason, ExplainReason::Spinning) {
                spinning_ids.insert(skip.feature_id.clone());
            }
            let retry_after_secs = match &skip.reason {
                // `is_claim_blocking` (what earns a candidate this reason)
                // is false whenever the holder is the caller itself, so this
                // arm only ever fires for a live claim someone else holds —
                // exactly the case `ClaimState::Held` reports a remaining
                // lease for.
                ExplainReason::Claimed { .. } => self
                    .features
                    .get(&skip.feature_id)
                    .and_then(|f| dag::claim_state(f, now).secs_remaining()),
                _ => None,
            };
            blockers.push(LeaseBlocker {
                feature_id: skip.feature_id.clone(),
                reason: skip.reason.explain(),
                retry_after_secs,
            });
        }

        let retry_after_secs = blockers.iter().filter_map(|b| b.retry_after_secs).min();

        // A renewed lease counts as "worth waiting on" only when it is not
        // also the id spinning named above: three lease-batch runs in a row
        // that claimed the same feature at an unchanged branch_sha is the
        // spin guard's own definition of no progress, and reporting `Wait`
        // on exactly that feature would tell a caller to keep polling a loop
        // that has already proven it will not move on its own.
        let renewed_worth_waiting_on = renewed
            .iter()
            .any(|r| !spinning_ids.contains(&r.feature_id));

        let outcome = if !assignments.is_empty() {
            LeaseOutcome::Dispatch
        } else if !merge_ready.is_empty() {
            LeaseOutcome::MergeReady
        } else if retry_after_secs.is_some() || renewed_worth_waiting_on {
            LeaseOutcome::Wait
        } else {
            LeaseOutcome::NeedsOperator
        };

        LeaseBatchResult {
            outcome,
            assignments,
            merge_ready,
            renewed,
            blockers,
            retry_after_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    include!("lease_batch_tests/basic.rs");
}
