//! The one definition of "ready", and the two read operations built on it.
//!
//! Owner decision, 31 October 2026 (`forgectl-unified-show-and-next`): ten
//! read subcommands disagreed about what was ready. `status-summary` counted
//! with the claim-blind [`dag::ready_features`] while `show-plan` and
//! `show-ready` used claim-aware orderings, so one plan read "3 ready" and "0
//! ready" in the same minute. `forgectl show` and `forgectl next` are the
//! replacements, and both call the functions in this module and nothing else:
//!
//! - [`show_view`] classifies every live feature into one [`ReadyState`] and
//!   applies a [`ShowFilter`]. The header counts are computed from the rows it
//!   returns, so a count cannot differ from the list printed under it.
//! - [`next_n`] picks the next N eligible features in plan order with the
//!   same selector `select-batch` uses ([`dag::select_batch_with_skips`]),
//!   reports each pick's touchpoint overlaps and empty declarations, and says
//!   why anything else was left out. Plan order is priority, `depends_on` is
//!   the only ordering, and touchpoints are reported, never enforced by
//!   forgectl: forgectl stores and reports, integrators enforce (owner
//!   decisions of 12 November 2026, `ctl/docs/decisions.md`).
//! - [`ready_ids`] is the one ready set: unblocked, barrier-complete,
//!   unclaimed by anyone else, not spinning, in pick order. Its
//!   `include_claimed` variant adds the features that are unblocked and held
//!   by someone else, and is a superset of the strict set by construction.
//!
//! No other module computes readiness for a read command. The coherence tests
//! at the end of `dag_tests/view.rs` hold that line.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::barrier::{self, Gates};
use crate::dag::{self, ExplainReason, PickReport};
use crate::model::FeatureStatus;
use crate::types::{Feature, SelectRecord};

/// Where a live feature stands. Exactly one per feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadyState {
    /// Merged or wontfix.
    Done,
    /// Unblocked, barrier-complete, unclaimed by anyone else, not spinning.
    /// The members of [`ready_ids`] with `include_claimed = false`.
    Ready,
    /// Unblocked and barrier-complete, but another caller holds a live claim.
    /// The state the dashboard used to hide: work exists, someone has it.
    Claimed,
    /// Unblocked and unclaimed, but handed out repeatedly with no branch
    /// movement (the spin guard), so no selector offers it.
    Spinning,
    /// An open dependency, a blocked group or an incomplete barrier.
    Blocked,
    /// Merged with checklist items still open. Not done, and not offered by
    /// any selector: ticking its open items is what completes it.
    PendingCriteria,
}

impl ReadyState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadyState::Done => "done",
            ReadyState::Ready => "ready",
            ReadyState::Claimed => "claimed",
            ReadyState::Spinning => "spinning",
            ReadyState::Blocked => "blocked",
            ReadyState::PendingCriteria => "pending-criteria",
        }
    }
}

/// One feature as `show` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeatureRow {
    pub id: String,
    pub group: Option<String>,
    pub status: String,
    pub risk: u8,
    pub state: ReadyState,
    /// Whether any caller holds a live (unexpired) claim, the caller included.
    pub claim_active: bool,
    pub claimed_by: Option<String>,
    /// Open feature dependencies, then `barrier:<id>`, then `group:<id>` for
    /// each incomplete group dependency of the containing group.
    pub waits_on: Vec<String>,
    pub problem: String,
    pub bumped: bool,
    pub priority_rank: i64,
    /// Set on a [`ReadyState::Ready`] row whose declared files a claimed
    /// feature already holds: the same overlap `next` reports on the pick
    /// with `claimed: true`. A report; `next` still offers the feature.
    pub conflict: Option<String>,
    /// On a [`ReadyState::PendingCriteria`] row, the open checklist items as
    /// `<group>/<item>`. Empty otherwise.
    pub open_items: Vec<String>,
    /// The kind of a standing force-close (`force-merged`, `force-wontfix`):
    /// the row is closed but unattested. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unattested: Option<String>,
}

/// `show`'s filters. Every set filter must hold for a row to be kept (they
/// compose by intersection). With none set the view is the incomplete work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShowFilter {
    /// Keep only [`ReadyState::Ready`] (or Ready and Claimed with
    /// `include_claimed`).
    pub ready: bool,
    /// With `ready`: also keep unblocked features another caller holds.
    pub include_claimed: bool,
    /// Keep only done features (merged or wontfix).
    pub completed: bool,
    /// Keep only features with a live claim, whoever holds it.
    pub claimed: bool,
    /// Keep only features with no live claim.
    pub unclaimed: bool,
    /// Keep only [`ReadyState::Blocked`].
    pub blocked: bool,
    /// Keep only features at any depth under this group.
    pub group: Option<String>,
    /// Keep only this status.
    pub status: Option<FeatureStatus>,
    /// Do not hide done features by default.
    pub all: bool,
}

impl ShowFilter {
    /// Whether done features are hidden when no filter asks for them.
    fn hides_done(&self) -> bool {
        !(self.all || self.completed || self.status.is_some_and(|s| s.is_done()))
    }
}

/// Counts over the rows of one view, by construction and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewCounts {
    pub total: usize,
    pub done: usize,
    pub ready: usize,
    pub claimed: usize,
    pub spinning: usize,
    pub blocked: usize,
    pub pending_criteria: usize,
}

impl ViewCounts {
    pub fn of(rows: &[FeatureRow]) -> Self {
        let n = |s: ReadyState| rows.iter().filter(|r| r.state == s).count();
        ViewCounts {
            total: rows.len(),
            done: n(ReadyState::Done),
            ready: n(ReadyState::Ready),
            claimed: n(ReadyState::Claimed),
            spinning: n(ReadyState::Spinning),
            blocked: n(ReadyState::Blocked),
            pending_criteria: n(ReadyState::PendingCriteria),
        }
    }
}

/// What [`show_view`] answers: the rows kept, in pick order for ready work and
/// id order after, and the counts of exactly those rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowView {
    pub rows: Vec<FeatureRow>,
    pub counts: ViewCounts,
}

/// The one ready set. Strict: pick order, claim-aware (a feature another
/// caller holds is absent), spin-aware. With `include_claimed`, the same
/// unblocked work plus whatever others hold, in the same comparator order.
pub fn ready_ids(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    include_claimed: bool,
) -> Vec<String> {
    if !include_claimed {
        return dag::ready_ordered(features, gates, history, caller, now);
    }
    dag::ordering_keys_where(features, gates, |id| {
        unblocked(features, gates, id) && !dag::is_spinning(history, id)
    })
    .into_iter()
    .map(|k| k.id)
    .collect()
}

/// Not done, dependencies closed, group dependencies clear, barriers clear.
pub fn unblocked(features: &HashMap<String, Feature>, gates: &impl Gates, id: &str) -> bool {
    features.get(id).is_some_and(|f| f.status.awaits_work())
        && dag::feature_deps_closed(features, id)
        && dag::gates_clear(features, gates, id)
}

/// Everything a feature is waiting on, for display and for `next`'s skips.
pub fn waits_on(features: &HashMap<String, Feature>, gates: &impl Gates, id: &str) -> Vec<String> {
    let Some(f) = features.get(id) else {
        return Vec::new();
    };
    let mut out: Vec<String> = f
        .dependencies
        .iter()
        .filter(|d| !features.get(*d).is_some_and(|x| x.status.is_done()))
        .cloned()
        .collect();
    out.extend(
        dag::unresolved_external_dependencies(f)
            .into_iter()
            .map(|r| format!("external:{r}")),
    );
    out.extend(
        barrier::open_barriers(features, gates, id)
            .into_iter()
            .map(|b| format!("barrier:{b}")),
    );
    if let Some(g) = dag::direct_parent(gates.groups(), id) {
        out.extend(
            dag::group_blocked(features, gates.groups(), &g.id)
                .into_iter()
                .map(|b| format!("group:{b}")),
        );
    }
    out
}

/// Every live feature as a row, unfiltered, ready work first in pick order.
/// `skip` names ids that are not live (archived stubs).
pub fn all_rows(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    skip: &dyn Fn(&str) -> bool,
) -> Vec<FeatureRow> {
    let ready = ready_ids(features, gates, history, caller, now, false);
    let incl = ready_ids(features, gates, history, caller, now, true);
    let ready_set: HashSet<&str> = ready.iter().map(String::as_str).collect();
    let incl_set: HashSet<&str> = incl.iter().map(String::as_str).collect();

    let state_of = |id: &str, f: &Feature| -> ReadyState {
        if f.status.is_done() {
            ReadyState::Done
        } else if f.status == FeatureStatus::MergedPendingCriteria {
            ReadyState::PendingCriteria
        } else if ready_set.contains(id) {
            ReadyState::Ready
        } else if incl_set.contains(id) {
            ReadyState::Claimed
        } else if unblocked(features, gates, id) {
            // Unblocked but outside both sets: the spin guard dropped it.
            ReadyState::Spinning
        } else {
            ReadyState::Blocked
        }
    };

    let row = |id: &str, f: &Feature| FeatureRow {
        id: id.to_string(),
        group: dag::direct_parent(gates.groups(), id).map(|g| g.id.clone()),
        status: f.status.to_string(),
        risk: f.risk,
        state: state_of(id, f),
        claim_active: dag::claim_active(f, now),
        claimed_by: if dag::claim_active(f, now) {
            f.claimed_by.clone()
        } else {
            None
        },
        waits_on: waits_on(features, gates, id),
        problem: f.problem.clone(),
        bumped: f.bumped_now,
        priority_rank: f.priority_rank,
        conflict: if state_of(id, f) == ReadyState::Ready {
            dag::claimed_conflict(features, caller, now, id).map(|r| r.explain())
        } else {
            None
        },
        open_items: if f.status == FeatureStatus::MergedPendingCriteria {
            f.open_checklist_items()
                .into_iter()
                .map(|(group, item)| format!("{group}/{}", item.id))
                .collect()
        } else {
            Vec::new()
        },
        unattested: f.active_force_close().map(|c| c.kind.to_string()),
    };

    let mut rows: Vec<FeatureRow> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for id in ready.iter().chain(incl.iter()) {
        if let Some(f) = features.get(id) {
            if seen.insert(id.as_str()) && !skip(id) {
                rows.push(row(id, f));
            }
        }
    }
    let mut rest: Vec<&String> = features
        .keys()
        .filter(|id| !seen.contains(id.as_str()))
        .collect();
    rest.sort();
    for id in rest {
        if skip(id) {
            continue;
        }
        rows.push(row(id, &features[id]));
    }
    rows
}

/// `show`: classify, filter, count. The only place a read command turns the
/// plan into "what is ready".
pub fn show_view(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    filter: &ShowFilter,
    skip: &dyn Fn(&str) -> bool,
) -> Result<ShowView, String> {
    let scope: Option<std::collections::BTreeSet<String>> = match &filter.group {
        Some(g) => {
            if !gates.groups().contains_key(g) {
                return Err(format!("Group {g} not found"));
            }
            Some(barrier::descendant_feature_ids(gates.groups(), g))
        }
        None => None,
    };
    let hide_done = filter.hides_done();
    let rows: Vec<FeatureRow> = all_rows(features, gates, history, caller, now, skip)
        .into_iter()
        .filter(|r| {
            (!hide_done || r.state != ReadyState::Done)
                && (!filter.ready
                    || r.state == ReadyState::Ready
                    || (filter.include_claimed && r.state == ReadyState::Claimed))
                && (!filter.completed || r.state == ReadyState::Done)
                && (!filter.claimed || r.claim_active)
                && (!filter.unclaimed || !r.claim_active)
                && (!filter.blocked || r.state == ReadyState::Blocked)
                && scope.as_ref().is_none_or(|s| s.contains(&r.id))
                && filter.status.is_none_or(|s| r.status == s.to_string())
        })
        .collect();
    let counts = ViewCounts::of(&rows);
    Ok(ShowView { rows, counts })
}

/// Why a feature that `next` could have named was left out. Touchpoints are
/// never a reason: they are reported on the picks ([`PickReport`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextSkipReason {
    /// Another caller holds a live claim.
    Claimed { by: String },
    /// Ready, but spinning or beyond `n`.
    Other(String),
}

impl NextSkipReason {
    pub fn kind(&self) -> &'static str {
        match self {
            NextSkipReason::Claimed { .. } => "claimed",
            NextSkipReason::Other(_) => "skipped",
        }
    }
    pub fn explain(&self) -> String {
        match self {
            NextSkipReason::Claimed { by } => format!("claimed by {by}"),
            NextSkipReason::Other(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextSkip {
    pub id: String,
    pub reason: NextSkipReason,
}

/// What [`next_n`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextSelection {
    /// At most `n`, primary first. Always a subset of `ready_ids(.., false)`.
    pub picks: Vec<String>,
    /// One per pick, in the same order: the touchpoint overlaps and empty
    /// declarations forgectl reports and does not enforce.
    pub reports: Vec<PickReport>,
    /// Unblocked features left out, with the reason.
    pub skipped: Vec<NextSkip>,
    /// Open features that are blocked, with what each waits on.
    pub blocked: Vec<(String, Vec<String>)>,
    /// Ready features not named in `skipped` because the wave already holds
    /// `n`: `n` was the reason, so a line each would only be noise.
    pub beyond: usize,
}

/// `next -n N`: the next N eligible features in plan order. The wave is
/// [`dag::select_batch_with_skips`] with `max_speculative = n - 1`, the same
/// call `select-batch` and `lease-batch` make, so the three cannot name
/// different work. Overlaps are reported on the picks, not refused.
pub fn next_n(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    n: usize,
    skip: &dyn Fn(&str) -> bool,
) -> NextSelection {
    let n = n.max(1);
    let explained = dag::select_batch_explain(features, gates, history, caller, now, n - 1);
    let mut picks = explained.picks.clone();
    let mut skipped: Vec<NextSkip> = Vec::new();
    // A run of `bump-now` features can exceed `n`; the rest wait their turn.
    for extra in picks.split_off(n.min(picks.len())) {
        skipped.push(NextSkip {
            id: extra,
            reason: NextSkipReason::Other(format!("beyond -n {n}")),
        });
    }
    for s in explained.skipped {
        // Barrier-held features are blocked, and listed under `blocked`.
        if skip(&s.feature_id) || !unblocked(features, gates, &s.feature_id) {
            continue;
        }
        let reason = match &s.reason {
            ExplainReason::Claimed { by } => NextSkipReason::Claimed { by: by.clone() },
            ExplainReason::WaveFull => NextSkipReason::Other(format!("beyond -n {n}")),
            other => NextSkipReason::Other(other.explain()),
        };
        skipped.push(NextSkip {
            id: s.feature_id,
            reason,
        });
    }
    // A full wave needs no per-feature account of why the rest are not in
    // it; claimed features are still named.
    let mut beyond = 0;
    if picks.len() >= n {
        skipped.retain(|s| {
            let noise = matches!(s.reason, NextSkipReason::Other(_));
            beyond += usize::from(noise);
            !noise
        });
    }
    let mut blocked: Vec<(String, Vec<String>)> = features
        .iter()
        .filter(|(id, f)| f.status.awaits_work() && !unblocked(features, gates, id) && !skip(id))
        .map(|(id, _)| (id.clone(), waits_on(features, gates, id)))
        .collect();
    blocked.sort();
    // Reported over the wave as `next` hands it out, after the bump prefix
    // was cut to `n`, so an overlap never names a feature that is not a pick.
    let reports = dag::wave_report(features, caller, now, &picks);
    NextSelection {
        picks,
        reports,
        skipped,
        blocked,
        beyond,
    }
}
