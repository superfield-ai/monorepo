use std::collections::{HashMap, HashSet};

use crate::barrier::{self, Gates};
use crate::model::FeatureStatus;
use crate::rank::OrderingKey;
use crate::types::{CompletionRule, Feature, Group, GroupChild, SelectRecord};

pub use forge_flow_model::transitions::has_cycle_via;

pub fn has_cycle(features: &HashMap<String, Feature>, feature_id: &str, dep: &str) -> bool {
    has_cycle_via(&feature_id.to_string(), &dep.to_string(), |id| {
        features
            .get(id)
            .map(|f| f.dependencies.clone())
            .unwrap_or_default()
    })
}

pub use forge_flow_model::transitions::ready_among;

use crate::stacking::feature_deps_stackable;

/// Every dependency of `feature_id` is closed: each same-plan dependency is
/// done, and each external dependency has recorded evidence
/// (`forgectl-external-plan-dependency`). An unknown id is not closed.
pub fn feature_deps_closed(features: &HashMap<String, Feature>, feature_id: &str) -> bool {
    features.get(feature_id).is_some_and(|f| {
        f.dependencies
            .iter()
            .all(|dep_id| features.get(dep_id).is_some_and(|d| d.status.is_done()))
            && unresolved_external_dependencies(f).is_empty()
    })
}

/// The external dependency refs of `f` that have no recorded evidence, in the
/// feature's own order. forgectl cannot read another plan, so nothing but
/// `resolve-external-dependency` closes one.
pub fn unresolved_external_dependencies(f: &Feature) -> Vec<&str> {
    f.external_dependencies
        .iter()
        .filter(|e| !e.is_resolved())
        .map(|e| e.reference.as_str())
        .collect()
}

/// The group whose `children` directly lists this feature (not via a nested
/// group) — the generalization of "the phase a feature belongs to".
///
/// A feature can be listed by more than one group — nothing enforces single
/// membership — and then which one this returns is unspecified, because the
/// iteration order of a `HashMap` is. That nondeterminism is deliberately
/// left alone here: what multi-membership *ought* to mean is
/// `docs/technical/grouping-vs-scheduling.md`'s open question, and answering
/// it replaces membership rather than picking a winner among today's.
pub(crate) fn direct_parent<'a>(
    groups: &'a HashMap<String, Group>,
    feature_id: &str,
) -> Option<&'a Group> {
    let target = GroupChild::Feature(feature_id.to_string());
    groups.values().find(|g| g.children.contains(&target))
}

/// Groups eligible to directly hold a `Feature` — i.e. groups with no
/// `Group` children — sorted by id.
///
/// The generalization of "all phases" for ordering/scoring/bump-target
/// purposes: a group containing sub-groups (the `Release`-equivalent shape)
/// never participated in this scoring before either. A group with zero
/// children at all still counts (an as-yet-empty phase is a valid bump
/// target, same as today), which is why this filters on "has no Group
/// children" rather than "already has a Feature child".
///
/// An archived group is not one of them, and that is why `features` is a
/// parameter. This list is the plan's spine — it is the denominator in
/// `plan-position`'s "#k/N" and the group ranking the migration preview's
/// legacy score reads (`crate::migrate`) — and a group that finished is not part
/// of the shape of the work that is left. Its stub has no children, so it is
/// always a leaf and would otherwise sit in the list forever, growing the
/// count a human is shown with every month of history. The test is the same
/// one `Database::group_archived` uses, both halves of it: a group that has
/// been reopened still carries the date it was filed under, because clearing
/// that is not what moves its file.
pub(crate) fn sorted_leaf_group_ids<'a>(
    features: &HashMap<String, Feature>,
    groups: &'a HashMap<String, Group>,
) -> Vec<&'a str> {
    let mut ids: Vec<&str> = groups
        .iter()
        .filter(|(_, g)| !g.children.iter().any(|c| matches!(c, GroupChild::Group(_))))
        .filter(|(id, g)| g.archived_at.is_none() || !group_complete(features, groups, id.as_str()))
        .map(|(id, _)| id.as_str())
        .collect();
    ids.sort();
    ids
}

/// Whether `group_id` is done, per its own `CompletionRule` evaluated over
/// its direct children (recursing into nested `Group` children).
pub fn group_complete(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    group_id: &str,
) -> bool {
    let group = match groups.get(group_id) {
        Some(g) => g,
        None => return false,
    };
    // Distinct children: a feature listed twice under one group is one unit
    // of work and counts once toward `done` and once toward the total, so a
    // duplicate membership can neither double a rollup nor inflate an n-of-m
    // denominator. The empty cases are explicit: `All` over nothing is
    // vacuously complete, `Any` over nothing is incomplete, and an `NOfM`
    // threshold of zero is not a rule anyone meant — the CLI refuses it, and
    // a hand-edited file carrying one reads as incomplete rather than done.
    let mut distinct: Vec<&GroupChild> = Vec::new();
    for child in &group.children {
        if !distinct.contains(&child) {
            distinct.push(child);
        }
    }
    let done_count = distinct
        .iter()
        .filter(|c| match c {
            GroupChild::Feature(fid) => features.get(fid).is_some_and(|f| f.status.is_done()),
            GroupChild::Group(gid) => group_complete(features, groups, gid),
        })
        .count();
    let total = distinct.len();
    match group.completion {
        CompletionRule::AllChildrenDone => done_count == total,
        CompletionRule::AnyChildDone => done_count >= 1,
        CompletionRule::NOfM(0) => false,
        CompletionRule::NOfM(n) => done_count >= n as usize,
    }
}

pub fn group_blocked(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    group_id: &str,
) -> Vec<String> {
    let mut blockers = Vec::new();
    if let Some(group) = groups.get(group_id) {
        for dep_id in &group.depends_on {
            if !group_complete(features, groups, dep_id) {
                blockers.push(dep_id.clone());
            }
        }
    }
    blockers
}

/// Cycle detection over `Group.depends_on` edges — the group-level
/// counterpart of `has_cycle` for feature dependencies. No prior art existed
/// for phases; this is new coverage this refactor adds.
pub fn has_group_depends_cycle(groups: &HashMap<String, Group>, group_id: &str, dep: &str) -> bool {
    let mut stack = vec![dep.to_string()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == group_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        if let Some(g) = groups.get(&current) {
            for d in &g.depends_on {
                stack.push(d.clone());
            }
        }
    }
    false
}

/// Cycle detection over `Group` containment (`GroupChild::Group` edges) —
/// whether `group_id` transitively contains itself via `child`.
pub fn has_group_containment_cycle(
    groups: &HashMap<String, Group>,
    group_id: &str,
    child: &str,
) -> bool {
    let mut stack = vec![child.to_string()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == group_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        if let Some(g) = groups.get(&current) {
            for c in &g.children {
                if let GroupChild::Group(gid) = c {
                    stack.push(gid.clone());
                }
            }
        }
    }
    false
}

/// Whether the group holding `feature_id` is itself clear to run — every
/// group its parent `depends_on` is complete. A feature no group holds is
/// clear by definition.
///
/// Extracted because this rule was the one `bumped_ready` forgot: it checked
/// feature dependencies and spin and stopped there, so `bump-now` could
/// schedule a feature in a phase whose predecessor phase had not shipped.
/// Written once, it cannot be half-remembered again.
fn group_deps_clear(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    feature_id: &str,
) -> bool {
    match direct_parent(groups, feature_id) {
        Some(g) => group_blocked(features, groups, &g.id).is_empty(),
        None => true,
    }
}

/// [`group_deps_clear`] and every barrier the feature lists, together: the
/// whole of what sits between a dependency-closed feature and eligibility.
/// A bare group map carries no barriers and this is `group_deps_clear`
/// exactly; `Database` passes a [`crate::barrier::Gated`] and both apply.
pub(crate) fn gates_clear(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    feature_id: &str,
) -> bool {
    group_deps_clear(features, gates.groups(), feature_id)
        && barrier::barriers_clear(features, gates, feature_id)
}

pub fn ready_features(features: &HashMap<String, Feature>, gates: &impl Gates) -> Vec<String> {
    let mut ready = Vec::new();
    for (id, feature) in features {
        if !feature.status.awaits_work() {
            continue;
        }
        if !feature_deps_closed(features, id) {
            continue;
        }
        if !gates_clear(features, gates, id) {
            continue;
        }
        ready.push(id.clone());
    }
    ready
}

/// `ready_features`, filtered to exclude anything currently claimed by someone
/// else. `ready_features` itself stays claim-blind — it's used elsewhere for
/// plain existence checks that have no caller identity to filter by.
///
/// Not the pick order and not the selectors' eligibility rule: this takes no
/// `history`, so it cannot and does not apply spin detection, and a spinning
/// feature stays listed here after `ready_ordered` has dropped it. `show-ready`
/// reads this and `show-plan`'s READY NOW reads `ready_ordered`; see there for
/// why the two are allowed to differ.
pub fn ready_features_for(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    ready_features(features, gates)
        .into_iter()
        .filter(|id| {
            features
                .get(id)
                .is_some_and(|f| !is_claim_blocking(f, caller, now))
        })
        .collect()
}

/// Why a feature is not ready to merge; empty means ready.
///
/// `require_test_evidence` is `ci.require_test_evidence` from `.forgectl.yaml`
/// (`Config::ci_require_test_evidence`, default `false`). It gates only
/// *unknown* evidence — `ci_tests_collected == 0`, which is what every
/// feature reports until its `ci_command` writes a `FORGECTL_CI_REPORT` file
/// (`forge_ci::run_ci_script_in`) — never the `tests-did-not-execute` case
/// below, which is a real failure regardless of this flag.
/// `required_checks` and `steps_at` are `ci-results-keyed-by-config`'s
/// addition: project config's named list of steps that must be green, and
/// the results already looked up *at the feature's branch sha and the
/// project's current (workflow hash, image) key* — see
/// `crate::plan::results` for why that lookup, not this function, is what
/// makes a config-changed result read as absent. An empty `required_checks`
/// is the pre-existing project shape (every project before this feature, and
/// every project that has not opted in since) and takes the untouched
/// original path below: the single implicit `ci` check this gate has always
/// had, read straight off `ci_checks_green`/`ci_head_sha`.
pub fn check_merge_ready(
    features: &HashMap<String, Feature>,
    feature_id: &str,
    require_test_evidence: bool,
    required_checks: &[String],
    steps_at: &[(String, Option<String>, crate::types::StepConclusion)],
) -> Vec<&'static str> {
    let f = match features.get(feature_id) {
        Some(f) => f,
        None => return vec!["feature-not-found"],
    };
    if f.status.is_done() {
        return vec!["already-done"];
    }
    // Its merge is already recorded; only its checklist is left to tick.
    if f.status == FeatureStatus::MergedPendingCriteria {
        return vec!["merged-pending-criteria"];
    }
    let mut reasons = Vec::new();
    if f.draft {
        reasons.push("branch-has-no-commits");
    }
    if f.acceptance_criteria.is_empty() {
        reasons.push("acceptance-criteria-empty");
    }
    if f.branch_behind {
        reasons.push("branch-behind");
    }
    if required_checks.is_empty() {
        if f.ci_interrupted && !f.ci_checks_green {
            // `killed-ci-run-recorded-as-failure`: the run was lost, not
            // failed. Named as such so nobody reads a killed container as a
            // red suite; `sync-all` runs CI again as it always does.
            reasons.push("ci-interrupted");
        } else if !f.ci_checks_green {
            reasons.push("checks-not-green");
        }
        // Only meaningful once CI has actually run against some commit: a
        // feature that has never had CI run yet already gets
        // "checks-not-green", and flagging staleness on top of that would
        // just be noise.
        if f.ci_head_sha.is_some() && f.ci_head_sha.as_deref() != f.branch_sha.as_deref() {
            // `ci-green-survives-docs-only-trunk-merge`: sync found that the
            // head moved past the green only by clean trunk merges that
            // changed no code, and recorded the green's sha as
            // `ci_code_sha`. The code stays covered. What is missing is the
            // docs run on the merged head, which `run-ci` runs alone.
            if f.ci_code_sha.is_some() && f.ci_checks_green {
                reasons.push("docs-ci-needed");
            } else {
                reasons.push("ci-stale");
            }
        }
    } else {
        // Named steps: each one gates on a result found *at the current
        // key* — `steps_at` was already filtered to that key by the caller,
        // so a step whose only recorded result belongs to a since-changed
        // workflow definition or image reaches `required_steps_not_successful`
        // as missing, exactly like a step nothing has ever run.
        if !required_steps_not_successful(steps_at, required_checks, f.branch_sha.as_deref())
            .is_empty()
        {
            reasons.push("required-check-missing");
        }
    }
    // Only a real failure: tests collected but none run. Zero collected means
    // the CI command reports no count, which is unknown rather than bad.
    if f.ci_tests_collected > 0 && f.ci_tests_executed == 0 {
        reasons.push("tests-did-not-execute");
    }
    // `forgectl-external-plan-dependency`: a feature that waits on another
    // plan's feature does not land before that one is shown done. Same-plan
    // dependencies are deliberately not checked here (out of scope).
    if !unresolved_external_dependencies(f).is_empty() {
        reasons.push("external-dependency-unresolved");
    }
    // Opt-in only (see the doc comment above): absence of a CI report stays
    // non-blocking unless the project has explicitly asked to close that
    // hole. `ci_command='true'` is exactly the case this closes when asked —
    // green, and zero collected because nothing wrote a report.
    // Not on a red or lost run: the missing report is a symptom there, and
    // naming it hid the failure that explains it
    // (`merge-ready-reasons-agree`). A branch with no commits has no tests
    // to report: `branch-has-no-commits` already says there is nothing to
    // merge (`ctl-no-change-ci-skip`).
    if require_test_evidence && f.ci_tests_collected == 0 && f.ci_checks_green && !f.draft {
        reasons.push("ci-report-missing");
    }
    if f.branch_sha.is_none() {
        reasons.push("no-branch");
    }
    if !f.mergeable && f.branch_sha.is_some() {
        reasons.push("branch-not-mergeable");
    }
    reasons
}

/// Derive `f.status` from what's actually true of it right now, and apply the
/// change if it moved. Returns whether it changed.
///
/// Deliberately does not go through `status_transition_valid`'s forward-only
/// check: that check exists to stop an agent hand-stepping status ahead of
/// reality, but this function *is* reality being read back — it may
/// legitimately move a feature backward (e.g. a rebase making CI stale drops
/// a `Qa` feature back to `Coded`) as readily as forward.
pub fn recompute_status(f: &mut Feature, now: u64) -> bool {
    // Wontfix is a human decision: no fact about git may overturn it, so it is
    // checked before the merge derivation below.
    if f.status == FeatureStatus::Wontfix {
        return false;
    }
    // A merge recorded while checklist items were open outranks every other
    // fact about the feature, a cached `merge_commit` included: nothing but
    // the checklist completes it. With no item left open it is merged.
    if let Some(sha) = f.pending_merge.clone() {
        if f.open_checklist_items().is_empty() {
            f.pending_merge = None;
            f.merge_commit = Some(sha);
            f.status = FeatureStatus::Merged;
            // Completed now, not when its commit was merged: the date is the
            // last tick's. Set here, it outranks the merge commit's date.
            let ticked = f
                .checklist
                .iter()
                .flat_map(|group| &group.items)
                .filter_map(|item| item.completed_at)
                .max();
            f.archived_at = Some(ticked.unwrap_or(now));
            return true;
        }
        f.merge_commit = None;
        let changed = f.status != FeatureStatus::MergedPendingCriteria;
        f.status = FeatureStatus::MergedPendingCriteria;
        return changed;
    }
    // Merged-ness outranks everything below it, and is read from a fact git
    // established rather than inferred from spec shape. Without this branch a
    // feature whose branch was merged and deleted fell all the way through to
    // Proposed — which is exactly how merged features came to read as
    // unstarted.
    if f.merge_commit.is_some() {
        if f.status == FeatureStatus::Merged {
            return false;
        }
        f.status = FeatureStatus::Merged;
        return true;
    }
    // Merged with no marker recorded stays merged. The derivation may promote
    // a feature *to* merged on evidence, but absence of evidence must never
    // demote one: a row predating the marker, or a merge git can no longer
    // show, would otherwise fall through the ladder below and come back out as
    // Proposed — destroying exactly the fact this function exists to protect.
    if f.status.is_done() {
        return false;
    }
    let held = claim_active(f, now);
    // A live claim is the *only* thing that says work is underway, and that is
    // the correction this ladder needed. It used to read `held || (branch_sha
    // .is_some() && f.draft)`, and `draft` means `ahead == 0` — the branch has
    // no commits of its own. So the one fact that most strongly says nobody has
    // done anything was being read as somebody is working, and because
    // `release-claim` deliberately leaves status as found, `set-status` accepts
    // only `wontfix`, and every `sync-*` re-derives the same value, the state
    // had no exit: `ci-runs-unconfined` sat `in-progress` with no worker, no
    // commits and a branch pointing at a commit that was already on trunk,
    // being offered by `select-batch` the whole time.
    //
    // A claimed feature with nothing committed yet is still in progress —
    // that is what a claim is for, and it is the case the old disjunct was
    // reaching for. What it could not do was tell that apart from a branch cut
    // and abandoned, because neither has commits and only one has a claim.
    //
    // The cost, stated because it is real: work someone started without
    // claiming now reads as `specced`. That is the honest reading — the ledger
    // no longer invents a worker it has no evidence for — and it is the
    // argument for `unclaimed-work-is-invisible`'s detector rather than against
    // this, since the alternative is a status that is right by accident for
    // active work and permanently wrong for abandoned work.
    let derived = if f.acceptance_criteria.is_empty() && f.branch_sha.is_none() {
        FeatureStatus::Proposed
    } else if held {
        FeatureStatus::InProgress
    } else if f.branch_sha.is_none() || f.draft {
        FeatureStatus::Specced
    } else if !(f.ci_checks_green && f.ci_head_sha.as_deref() == f.branch_sha.as_deref()) {
        FeatureStatus::Coded
    } else {
        FeatureStatus::Qa
    };
    if derived == f.status {
        return false;
    }
    f.status = derived;
    true
}

/// Consecutive selections of one feature at an unchanged branch SHA before it
/// counts as spinning. Shared so the two selectors cannot disagree about it.
const SPIN_THRESHOLD: usize = 3;

/// How long a claim blocks other callers from selecting the same feature.
/// Long enough for a real single-session agent run to finish; short enough
/// that a crashed or abandoned session does not block a feature indefinitely.
const CLAIM_LEASE_SECS: u64 = 4 * 3600;

/// What a feature's claim actually means right now.
///
/// Every surface that reports a claim reads this rather than testing
/// `claimed_by` for `Some`. That distinction is the whole point: a claim is a
/// lease, not a lock, so `claimed_by` on its own says who *last* took the
/// feature and nothing about whether anyone still holds it. Reading the field
/// directly is how a dead claim came to render identically to a live one on
/// every surface but the selector — which had been quietly reclaiming expired
/// work all along without anything telling a reader so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimState {
    /// Nobody has ever claimed it, or the claim was released.
    Unclaimed,
    /// Held right now: the lease has not run out.
    Held { by: String, secs_held: u64 },
    /// Claimed once, lease since run out. Free for the next caller to take.
    Expired { by: String, secs_ago: u64 },
    /// The work is finished, so no claim on it can mean anything. Reported
    /// separately from `Unclaimed` because the row may still carry a
    /// `claimed_by`: releasing on merge fixes that going forward, and this
    /// arm makes every row already written before that read correctly
    /// without a migration.
    Released { by: String },
}

/// Read `f`'s claim as one of the four states above.
pub fn claim_state(f: &Feature, now: u64) -> ClaimState {
    let Some(by) = f.claimed_by.clone() else {
        return ClaimState::Unclaimed;
    };
    if f.status.is_done() {
        return ClaimState::Released { by };
    }
    let age = now.saturating_sub(f.claimed_at.unwrap_or(0));
    if age < CLAIM_LEASE_SECS {
        ClaimState::Held { by, secs_held: age }
    } else {
        ClaimState::Expired {
            by,
            secs_ago: age - CLAIM_LEASE_SECS,
        }
    }
}

impl ClaimState {
    /// Who last took the feature, whatever the claim now means.
    pub fn holder(&self) -> Option<&str> {
        match self {
            ClaimState::Unclaimed => None,
            ClaimState::Held { by, .. }
            | ClaimState::Expired { by, .. }
            | ClaimState::Released { by } => Some(by.as_str()),
        }
    }

    /// Whether the next caller may take this feature without waiting.
    pub fn is_reclaimable(&self) -> bool {
        !matches!(self, ClaimState::Held { .. })
    }

    /// How long a live claim has left before anyone may take it, or `None`
    /// when nothing is holding it.
    ///
    /// The answer a refused caller actually needs: told only that `agent-1`
    /// holds the feature, they have no way to tell a lease that lapses in ten
    /// minutes from one with four hours to run, and the choice between waiting
    /// and going elsewhere turns on exactly that. Kept here rather than
    /// computed by the caller because `CLAIM_LEASE_SECS` is private — a second
    /// copy of the lease length outside this module is how the lease and the
    /// prose about it drift apart.
    pub fn secs_remaining(&self) -> Option<u64> {
        match self {
            ClaimState::Held { secs_held, .. } => Some(CLAIM_LEASE_SECS.saturating_sub(*secs_held)),
            _ => None,
        }
    }

    /// How long the current holder has held a live claim.
    pub fn secs_held(&self) -> Option<u64> {
        match self {
            ClaimState::Held { secs_held, .. } => Some(*secs_held),
            _ => None,
        }
    }

    /// How long an expired claim has been reclaimable, or `None` for every
    /// other state. Kept beside [`secs_remaining`](Self::secs_remaining) so a
    /// client never needs its own copy of the lease arithmetic.
    pub fn secs_since_expiry(&self) -> Option<u64> {
        match self {
            ClaimState::Expired { secs_ago, .. } => Some(*secs_ago),
            _ => None,
        }
    }

    /// The lease length in seconds, the same fact `CLAIM_LEASE_SECS` guards.
    ///
    /// Handed to callers rather than exposing the constant, because
    /// `dag.rs:448` is explicit that a second copy of the lease length outside
    /// this module is how the lease and the prose about it drift apart.
    pub fn lease_secs() -> u64 {
        CLAIM_LEASE_SECS
    }
}

/// Whether `f` is currently held by anyone, lease still unexpired — claim
/// facts without regard to who's asking. `is_claim_blocking` and
/// `recompute_status` each add their own "who" question on top of this.
pub(crate) fn claim_active(f: &Feature, now: u64) -> bool {
    f.claimed_by.is_some() && now.saturating_sub(f.claimed_at.unwrap_or(0)) < CLAIM_LEASE_SECS
}

/// Drop any claim on `f`. Returns whether there was one to drop.
///
/// Called when the work reaches trunk: a merged feature that still names a
/// holder is the state that made 22 of this plan's claims read live forever.
pub fn release_claim(f: &mut Feature) -> bool {
    let had = f.claimed_by.is_some() || f.claimed_at.is_some();
    f.claimed_by = None;
    f.claimed_at = None;
    f.claim_holder = None;
    had
}

/// Whether `f`'s claim should keep `caller` from selecting it: someone else
/// holds it, and their lease has not yet expired. The same caller reclaiming
/// or resuming its own feature is never blocked.
pub(crate) fn is_claim_blocking(f: &Feature, caller: Option<&str>, now: u64) -> bool {
    claim_active(f, now) && f.claimed_by.as_deref() != caller
}

/// Whether `feature_id` was handed out `SPIN_THRESHOLD` times running with
/// no branch movement. Public so `workctl queue` applies the same spin guard
/// every forgectl selector does, off the same select history.
pub fn is_spinning(history: &[SelectRecord], feature_id: &str) -> bool {
    let recent: Vec<&SelectRecord> = history
        .iter()
        .rev()
        .filter(|r| r.feature_id == feature_id)
        .take(SPIN_THRESHOLD)
        .collect();
    if recent.len() < SPIN_THRESHOLD {
        return false;
    }
    let sha = &recent[0].branch_sha;
    recent.iter().all(|r| r.branch_sha == *sha)
}

/// Everything that must be true of a feature before *any* selector may hand
/// it out — normal, batch or bumped. The one predicate all three consult.
///
/// It exists because the rule kept being written out per selector and the
/// copies kept drifting. `bumped_ready` is where that showed last: it was
/// lifted (d0fabd1) out of the inline "Immediately" filter `select_batch`
/// carried, which tested done-ness, feature dependencies and spin and never
/// asked whether the feature's *group* was blocked — so `bump-now` on a
/// feature whose phase had not started scheduled it anyway. Extracting the
/// filter to fix a different divergence copied the omission faithfully and
/// handed it to `select_next` as well. Anything a selector must not pick
/// belongs here, not in the selector.
///
/// Claims are part of eligibility rather than a filter applied afterwards for
/// the same reason: a caller that may not take the feature must not see it
/// offered at any position, primary or speculative.
fn selectable(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    feature_id: &str,
) -> bool {
    eligible_given_deps(
        features,
        gates,
        history,
        caller,
        now,
        feature_id,
        feature_deps_closed(features, feature_id),
    )
}

/// [`selectable`] with the dependency question answered by the caller, so the
/// stacked-candidate list asks everything else the same way.
fn eligible_given_deps(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    feature_id: &str,
    deps_ok: bool,
) -> bool {
    let Some(f) = features.get(feature_id) else {
        return false;
    };
    f.status.awaits_work()
        && deps_ok
        && gates_clear(features, gates, feature_id)
        && !is_spinning(history, feature_id)
        && !is_claim_blocking(f, caller, now)
}

/// Features flagged `bumped_now` that are actually eligible to run, sorted for
/// a stable pick.
///
/// This is the single definition both selectors consult. The rule used to be
/// written twice — honoured in `select_batch`, absent from `select_next` — so
/// `bump-now` reported "marked for immediate execution" and then changed
/// nothing about what `select-next` returned.
///
/// A bump reorders eligible work; it has never been able to make ineligible
/// work eligible, which is why the only thing this adds to `selectable` is
/// the flag itself. Read off [`ordering_keys`], so it cannot disagree with
/// the order the selectors use; the selectors themselves no longer call it.
#[cfg(test)]
fn bumped_ready(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    ordering_keys(features, gates, history, caller, now)
        .into_iter()
        .filter(|k| k.bumped)
        .map(|k| k.id)
        .collect()
}

/// Every eligible candidate with the inputs the comparator reads, already in
/// listing order. See [`crate::rank`] for the precedence: bump, then
/// `priority_rank`, then id.
///
/// Eligibility is `selectable`'s list and is applied *before* any ordering
/// input is read, which is what makes "a rank never bypasses a dependency"
/// structural rather than a rule each selector remembers.
pub fn ordering_keys(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Vec<OrderingKey> {
    ordering_keys_where(features, gates, |id| {
        selectable(features, gates, history, caller, now, id)
    })
}

/// The ordering inputs of one feature: its own plan marks and nothing
/// forgectl derives.
fn ordering_key(id: &str, f: &Feature) -> OrderingKey {
    OrderingKey {
        id: id.to_string(),
        bumped: f.bumped_now,
        priority_rank: f.priority_rank,
    }
}

/// [`ordering_keys`] over whatever `eligible` lets through, in the same
/// comparator order.
pub(crate) fn ordering_keys_where(
    features: &HashMap<String, Feature>,
    _gates: &impl Gates,
    eligible: impl Fn(&str) -> bool,
) -> Vec<OrderingKey> {
    let mut keys: Vec<OrderingKey> = features
        .iter()
        .filter(|(id, _)| eligible(id))
        .map(|(id, f)| ordering_key(id, f))
        .collect();
    // The iteration above is over a `HashMap`; the comparator is total and
    // ends on id, so the result is the same on every call.
    crate::rank::sort_keys(&mut keys);
    keys
}

/// Every *open* feature's ordering inputs, in comparator order, with no
/// eligibility filter at all. The group-to-rank migration preview
/// (`crate::migrate`) reads the ids and plan marks from here and orders them
/// by its own private legacy score.
pub fn open_ordering_keys(
    features: &HashMap<String, Feature>,
    _groups: &HashMap<String, Group>,
) -> Vec<OrderingKey> {
    let mut keys: Vec<OrderingKey> = features
        .iter()
        .filter(|(_, f)| !f.status.is_done())
        .map(|(id, f)| ordering_key(id, f))
        .collect();
    crate::rank::sort_keys(&mut keys);
    keys
}

/// One open feature's facts and scores, as `forgectl scores --json` prints
/// them. Plan data only: no select history, no touchpoints, no caller.
///
/// forgectl reports, it does not rank (owner decision, 12 November 2026,
/// `ctl/docs/decisions.md`). `workctl queue` builds the dev queue from these
/// numbers; nothing in forgectl orders by them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FeatureScore {
    pub id: String,
    pub status: String,
    /// Open same-plan feature dependencies, sorted.
    pub depends_on_open: Vec<String>,
    /// External dependency refs with no recorded evidence, in the feature's
    /// own order.
    pub external_open: Vec<String>,
    /// Barriers the feature lists that are not complete, sorted.
    pub barriers_open: Vec<String>,
    /// Groups the feature's direct parent depends on that are not complete.
    pub group_gates_open: Vec<String>,
    /// All four lists above are empty: the same `feature_deps_closed` and
    /// `gates_clear` code eligibility uses.
    pub deps_closed: bool,
    /// Who last took the feature, live or not.
    pub claimed_by: Option<String>,
    /// The claim's lease has not run out.
    pub claim_active: bool,
    pub bumped: bool,
    pub priority_rank: i64,
    /// `L - i`: `L` distinct open ranks sorted ascending, `i` this feature's
    /// rank's 0-based index. The highest priority (lowest rank) gets `L`.
    pub priority_weight: u64,
    pub risk: u8,
    /// Open features naming this one directly, by `depends_on` or through a
    /// barrier whose prerequisites include it. Sorted.
    pub dependents_direct_open: Vec<String>,
    /// Every open feature that reaches this one through one or more such
    /// edges, each once. Sorted.
    pub dependents_transitive_open: Vec<String>,
    /// `w(t) + sum of w(d)` over `dependents_transitive_open`, with
    /// `w = priority_weight + risk`.
    pub downstream_value: u64,
}

/// The dense priority weight of every distinct open rank: `L - i`.
fn priority_weights(features: &HashMap<String, Feature>) -> HashMap<i64, u64> {
    let mut ranks: Vec<i64> = features
        .values()
        .filter(|f| !f.status.is_done())
        .map(|f| f.priority_rank)
        .collect();
    ranks.sort_unstable();
    ranks.dedup();
    let levels = ranks.len() as u64;
    ranks
        .into_iter()
        .enumerate()
        .map(|(i, rank)| (rank, levels - i as u64))
        .collect()
}

/// Every open feature's scores, sorted by id. Done features are absent.
///
/// Reverse edges are built once: `d` depends on `t` when `t` is in
/// `d.dependencies`, or in the prerequisites of a barrier `d` lists. Only
/// edges between two open features exist, so a done feature carries no value
/// through it and an external dependency is never an edge. Group
/// dependencies are left out of value (one feature does not block a group
/// under `any` or `n-of-m`); they still gate `deps_closed`.
///
/// `downstream_value(t) = w(t) + sum of w(d)` over every open `d` reaching
/// `t`, each counted once however many paths reach it.
pub fn scores(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    now: u64,
) -> Vec<FeatureScore> {
    let open = |id: &str| features.get(id).is_some_and(|f| !f.status.is_done());
    let weights = priority_weights(features);
    let w = |f: &Feature| weights.get(&f.priority_rank).copied().unwrap_or(0) + f.risk as u64;

    // reverse[t] = the open features that name t directly.
    let mut reverse: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (d_id, d) in features.iter().filter(|(_, f)| !f.status.is_done()) {
        let mut named: Vec<&str> = d.dependencies.iter().map(String::as_str).collect();
        if let Some(barriers) = gates.barriers() {
            for b in d.barriers.iter().filter_map(|b| barriers.get(b)) {
                named.extend(b.prerequisites.iter().map(String::as_str));
            }
        }
        for t in named {
            if t != d_id.as_str() && open(t) {
                reverse.entry(t).or_default().insert(d_id.as_str());
            }
        }
    }

    let mut out: Vec<FeatureScore> = features
        .iter()
        .filter(|(_, f)| !f.status.is_done())
        .map(|(id, f)| {
            let mut direct: Vec<String> = reverse
                .get(id.as_str())
                .map(|s| s.iter().map(|d| d.to_string()).collect())
                .unwrap_or_default();
            direct.sort();
            let mut seen: HashSet<&str> = HashSet::new();
            let mut stack: Vec<&str> = vec![id.as_str()];
            while let Some(cur) = stack.pop() {
                for d in reverse.get(cur).into_iter().flatten() {
                    if *d != id.as_str() && seen.insert(d) {
                        stack.push(d);
                    }
                }
            }
            let mut transitive: Vec<String> = seen.iter().map(|d| d.to_string()).collect();
            transitive.sort();
            let downstream_value = w(f) + seen.iter().map(|d| w(&features[*d])).sum::<u64>();

            let mut depends_on_open: Vec<String> = f
                .dependencies
                .iter()
                .filter(|d| !features.get(*d).is_some_and(|x| x.status.is_done()))
                .cloned()
                .collect();
            depends_on_open.sort();
            depends_on_open.dedup();
            let external_open: Vec<String> = unresolved_external_dependencies(f)
                .into_iter()
                .map(str::to_string)
                .collect();
            let barriers_open = barrier::open_barriers(features, gates, id);
            let group_gates_open = direct_parent(gates.groups(), id)
                .map(|g| group_blocked(features, gates.groups(), &g.id))
                .unwrap_or_default();
            // The eligibility code itself, not a re-derivation from the lists.
            let deps_closed = feature_deps_closed(features, id) && gates_clear(features, gates, id);
            FeatureScore {
                id: id.clone(),
                status: f.status.to_string(),
                depends_on_open,
                external_open,
                barriers_open,
                group_gates_open,
                deps_closed,
                claimed_by: f.claimed_by.clone(),
                claim_active: claim_active(f, now),
                bumped: f.bumped_now,
                priority_rank: f.priority_rank,
                priority_weight: weights.get(&f.priority_rank).copied().unwrap_or(0),
                risk: f.risk,
                dependents_direct_open: direct,
                dependents_transitive_open: transitive,
                downstream_value,
            }
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The ready set in forgectl's listing order: bumped and eligible first, then
/// `priority_rank`, tie-broken by id. A listing of plan data, not a
/// recommendation: the dev queue is `workctl queue` (see [`crate::rank`]).
///
/// This exists so "what comes next" has exactly one definition. It had two —
/// `select_next` consulted bumps, while `show-plan`'s READY NOW walked the
/// group tree — and the moment anything was bumped they disagreed, with
/// `select-next` handing out a feature the list showed tenth. That is the
/// second time this rule drifted by being written twice; see `bumped_ready`
/// for the first.
///
/// A bump overrides plan order, never correctness: bumped entries still require
/// closed dependencies, closed *group* dependencies, and still respect spin
/// detection and claims. That is `selectable`'s list, and every entry here —
/// bumped or not — passes it.
///
/// That list is strictly longer than `ready_features`'s, and the difference is
/// spin: this filters through `selectable`, `ready_features_for` does not, so
/// a feature that has been handed out `SPIN_THRESHOLD` times without its
/// branch moving is absent here and still listed by `ready_features_for`. The
/// divergence is deliberate and visible: `show-plan`'s READY NOW reads this
/// (`Commands::ShowPlan`, `src/lib.rs`) and is the pick order, so it must not
/// show work no selector would hand out; `show-ready` reads
/// `ready_features_for` and is the dependency view, where a stuck feature is
/// exactly what a human needs to see.
pub fn ready_ordered(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    // The ids of `ordering_keys`, and nothing more: one comparator, one order.
    ordering_keys(features, gates, history, caller, now)
        .into_iter()
        .map(|k| k.id)
        .collect()
}

/// Features that are not ready but could start stacked on their one open
/// dependency ([`crate::feature_deps_stackable`]), in pick order. They pass
/// every other test a ready feature does: group dependencies, barriers, spin,
/// and claims.
///
/// Kept apart from [`ready_ordered`] on purpose. A selector that hands out a
/// stacked feature as if it were ready would let a caller that cannot stack it
/// start from trunk without the dependency's work.
pub fn stackable_ordered(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_depth: usize,
    gate_sha: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    ordering_keys_where(features, gates, |id| {
        feature_deps_stackable(features, id, max_depth, gate_sha)
            && eligible_given_deps(features, gates, history, caller, now, id, true)
    })
    .into_iter()
    .map(|k| k.id)
    .collect()
}

pub fn select_next(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Option<String> {
    // The head of the ordering, by definition — not a second computation of it.
    ready_ordered(features, gates, history, caller, now)
        .into_iter()
        .next()
}

/// Whether the declared touchpoint `touchpoint` covers `path`.
///
/// Two functions call it, and they are the reason it is one function.
/// [`features_claiming`] is what `check-clean` and `tree-status` attribute a
/// dirty path with — `forgectl::features_claiming` is a one-line forward to
/// it rather than a second implementation — and [`shared_touchpoints`] is
/// what [`select_batch_with_skips`] reports a wave's overlaps with. Grep
/// `touchpoint_covers` to check that list; outside the tests below there are
/// no other call sites.
///
/// A touchpoint is a path prefix, not a string: `crates/core` covers
/// `crates/core/src/dag.rs`. A trailing slash on the declaration is trimmed
/// so `crates/core/` and `crates/core` mean the same thing, and the `/`
/// appended before the prefix test is what stops `crates/core` from covering
/// `crates/core-extra/lib.rs`.
pub fn touchpoint_covers(touchpoint: &str, path: &str) -> bool {
    let t = touchpoint.trim_end_matches('/');
    path == t || path.starts_with(&format!("{}/", t))
}

/// Features whose declared touchpoints cover `path`.
///
/// "trunk is dirty" is a nag; "these edits are in capture-work's territory"
/// is something the reader can act on. Sorted by id so two runs over the same
/// `HashMap` print the same line.
pub fn features_claiming(features: &HashMap<String, Feature>, path: &str) -> Vec<String> {
    let mut ids: Vec<String> = features
        .iter()
        .filter(|(_, f)| {
            f.expected_touchpoints
                .iter()
                .any(|t| touchpoint_covers(t, path))
        })
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// The declared paths two features would both be editing, by the same
/// [`touchpoint_covers`] rule `check-clean` attributes a dirty path with.
///
/// Containment is checked in both directions, because either side may be the
/// broader declaration: a feature naming the directory
/// `plugins/forgectl/skills` collides with one naming the file
/// `plugins/forgectl/skills/next/SKILL.md` whichever of the two is `a`. The
/// path reported is the narrower of the pair — the thing actually shared —
/// and the result is sorted and deduplicated so the message is stable.
///
/// An empty result is not a promise of disjointness when either list is
/// empty; that case is reported on its own, as `touchpoints_declared: false`
/// in [`PickReport`].
pub fn shared_touchpoints(a: &Feature, b: &Feature) -> Vec<String> {
    let mut shared: Vec<String> = Vec::new();
    for ta in &a.expected_touchpoints {
        for tb in &b.expected_touchpoints {
            if touchpoint_covers(ta, tb) {
                shared.push(tb.trim_end_matches('/').to_string());
            } else if touchpoint_covers(tb, ta) {
                shared.push(ta.trim_end_matches('/').to_string());
            }
        }
    }
    shared.sort();
    shared.dedup();
    shared
}

/// Every feature in flight whose declared touchpoints meet `id`'s.
///
/// "In flight" is a live claim by anyone other than `caller` on a feature that
/// is not done: exactly [`is_claim_blocking`]. Each such claimant whose
/// declaration meets `id`'s is named, by id, with the shared paths. A feature
/// or claimant with no declared touchpoints is never named: an empty list is
/// the absence of evidence, reported on its own as `touchpoints_declared:
/// false`. This is a report, never a refusal: forgectl stores and reports,
/// and integrators enforce (owner decisions of 12 November 2026,
/// `ctl/docs/decisions.md`). [`wave_report`] and `show` both read it, so the
/// two cannot name different overlaps.
pub fn claimed_overlaps(
    features: &HashMap<String, Feature>,
    caller: Option<&str>,
    now: u64,
    id: &str,
) -> Vec<Overlap> {
    let Some(candidate) = features.get(id) else {
        return Vec::new();
    };
    if candidate.expected_touchpoints.is_empty() {
        return Vec::new();
    }
    let mut claimants: Vec<&String> = features
        .iter()
        .filter(|(oid, o)| {
            oid.as_str() != id
                && !o.status.is_done()
                && !o.expected_touchpoints.is_empty()
                && is_claim_blocking(o, caller, now)
        })
        .map(|(oid, _)| oid)
        .collect();
    claimants.sort();
    claimants
        .into_iter()
        .filter_map(|oid| {
            let paths = shared_touchpoints(candidate, &features[oid]);
            (!paths.is_empty()).then(|| Overlap {
                with: oid.clone(),
                paths,
                claimed: true,
            })
        })
        .collect()
}

/// The first of [`claimed_overlaps`], by claimant id: what `show`'s conflict
/// column names. A report, not a filter.
pub fn claimed_conflict(
    features: &HashMap<String, Feature>,
    caller: Option<&str>,
    now: u64,
    id: &str,
) -> Option<Overlap> {
    claimed_overlaps(features, caller, now, id)
        .into_iter()
        .next()
}

/// One place a pick's declared touchpoints meet another feature's: another
/// pick in the same wave, or (`claimed`) a feature another caller holds a
/// live claim on. Reported, never refused by forgectl.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Overlap {
    pub with: String,
    pub paths: Vec<String>,
    pub claimed: bool,
}

impl Overlap {
    /// The finding on its own, without the pick's id in front of it.
    pub fn explain(&self) -> String {
        if self.claimed {
            format!(
                "touchpoints overlap {} (claimed, in flight) at {}",
                self.with,
                self.paths.join(", ")
            )
        } else {
            format!(
                "touchpoints overlap {} at {}",
                self.with,
                self.paths.join(", ")
            )
        }
    }
}

/// What forgectl reports about one pick's files. An integrator reads it and
/// applies its own policy; forgectl picked the feature either way.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PickReport {
    pub feature_id: String,
    /// False when the pick declares no touchpoints, so nothing shows it
    /// disjoint from anything.
    pub touchpoints_declared: bool,
    /// Every other pick, and every feature claimed by another caller, whose
    /// declaration meets this one's, by [`shared_touchpoints`].
    pub overlaps: Vec<Overlap>,
}

impl PickReport {
    /// One text line per finding: `UNDECLARED <id>` for an empty declaration
    /// and `OVERLAP <id> <with>: <paths>` for each overlap. Empty when there
    /// is nothing to report.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.touchpoints_declared {
            lines.push(format!("UNDECLARED {}", self.feature_id));
        }
        for o in &self.overlaps {
            let mut line = format!(
                "OVERLAP {} {}: {}",
                self.feature_id,
                o.with,
                o.paths.join(", ")
            );
            if o.claimed {
                line.push_str(" (claimed, in flight)");
            }
            lines.push(line);
        }
        lines
    }
}

/// The touchpoint report for a wave: one [`PickReport`] per pick, in pick
/// order. Each pick is compared with every other pick in both directions and
/// with every feature another caller has claimed ([`claimed_overlaps`]).
pub fn wave_report(
    features: &HashMap<String, Feature>,
    caller: Option<&str>,
    now: u64,
    picks: &[String],
) -> Vec<PickReport> {
    picks
        .iter()
        .map(|id| {
            let declared = features
                .get(id)
                .is_some_and(|f| !f.expected_touchpoints.is_empty());
            let mut overlaps: Vec<Overlap> = Vec::new();
            if let Some(f) = features.get(id) {
                for other_id in picks {
                    if other_id == id {
                        continue;
                    }
                    let Some(other) = features.get(other_id) else {
                        continue;
                    };
                    let paths = shared_touchpoints(f, other);
                    if !paths.is_empty() {
                        overlaps.push(Overlap {
                            with: other_id.clone(),
                            paths,
                            claimed: false,
                        });
                    }
                }
            }
            overlaps.extend(claimed_overlaps(features, caller, now, id));
            PickReport {
                feature_id: id.clone(),
                touchpoints_declared: declared,
                overlaps,
            }
        })
        .collect()
}

/// What [`select_batch_with_skips`] answers: the wave, and what forgectl
/// reports about each pick's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedBatch {
    /// The bumped prefix or the head of the plan first, then every other
    /// eligible feature in plan order, up to `max_speculative + 1`.
    pub picks: Vec<String>,
    /// One per pick, in the same order: [`wave_report`] over `picks`. A
    /// report, not a refusal — forgectl stores and reports, integrators
    /// enforce.
    pub reports: Vec<PickReport>,
}

/// The primary pick plus every other eligible feature, up to the wave size.
///
/// The primary pick is `ready_ordered`'s head — the same value `select_next`
/// returns, because it is the same call. Plan order is priority, and it is
/// the only thing that decides which eligible features make the wave:
/// `depends_on` (with group dependencies and barriers, its other forms) is
/// the only ordering, and `selectable` has already applied it, so a pair
/// joined by a dependency never reaches the wave together.
///
/// The picks alone. [`select_batch_with_skips`] is the same call and also
/// hands back the touchpoint report.
pub fn select_batch(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> Vec<String> {
    select_batch_with_skips(features, gates, history, caller, now, max_speculative).picks
}

/// [`select_batch`], plus the touchpoint report for every pick.
///
/// **forgectl stores and reports; integrators enforce.** Owner decisions of
/// 12 November 2026 (`ctl/docs/decisions.md`): every feature is presumed
/// parallel safe, and anything that must not run beside another needs a
/// dependency. So a wave is bounded only by `max_speculative`, the ready set
/// and the bump prefix:
///
/// 1. Every eligible `bumped_now` feature, whatever `max_speculative` says,
///    or else the head of plan order.
/// 2. Then the next eligible features in plan order until the wave holds
///    `max_speculative + 1`.
///
/// Nothing else is tested. A feature in the primary's group, a feature with
/// no declared touchpoints, a feature whose touchpoints meet another pick's
/// or a live claim's: each is picked when plan order reaches it, and the
/// report names the overlap or the empty declaration. The comparison is the
/// same [`touchpoint_covers`] rule `check-clean` attributes a dirty path
/// with, through [`shared_touchpoints`]. Enforcing a file policy on that
/// report is the integrator's call (workctl keeps its own; see
/// `workctl/src/continuous.rs` `fits_beside_running`).
pub fn select_batch_with_skips(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> SelectedBatch {
    let ordered: Vec<String> = ready_ordered(features, gates, history, caller, now);

    // Immediately: every feature marked for immediate execution and eligible.
    // Otherwise the head of the plan. `ready_ordered` puts exactly the bumped
    // ones first and never lets a bumped feature into the scored remainder, so
    // that set is this prefix — read off rather than recomputed, which is what
    // keeps the two from being able to disagree (and saves a second full
    // features x groups scan per call).
    let bumped_count = ordered
        .iter()
        .take_while(|id| features.get(*id).is_some_and(|f| f.bumped_now))
        .count();
    let mut result: Vec<String> = if bumped_count == 0 {
        ordered.iter().take(1).cloned().collect()
    } else {
        ordered[..bumped_count].to_vec()
    };

    // The rest of the wave, in the same plan order. Eligibility is not
    // re-tested — `ordered` is already filtered by `selectable`, which is the
    // point: a speculative slot cannot offer a feature the primary slot would
    // have refused.
    for id in ordered {
        if result.len() > max_speculative {
            break;
        }
        if !result.contains(&id) {
            result.push(id);
        }
    }

    let reports = wave_report(features, caller, now, &result);
    SelectedBatch {
        picks: result,
        reports,
    }
}

/// Every way an otherwise-not-done candidate can end up outside the wave
/// [`select_batch_with_skips`] returns. Touchpoints are not one of them: they
/// are reported on the picks ([`PickReport`]), never a reason to leave a
/// feature out. `select-batch --explain` and `next` print this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainReason {
    /// Another caller holds an active claim, so `selectable` dropped it
    /// before it ever reached plan order.
    Claimed { by: String },
    /// Picked `SPIN_THRESHOLD` times running with no branch movement; see
    /// `is_spinning`. Also dropped before plan order runs.
    Spinning,
    /// Eligible, but `max_speculative` picks were already filled by the time
    /// plan order reached this candidate.
    WaveFull,
    /// A milestone barrier the feature lists is not complete, so it is not
    /// dependency-ready at all. Named by barrier id; `show-barrier` says
    /// which prerequisites are still open.
    BarrierOpen { barrier: String },
}

impl ExplainReason {
    /// The reason on its own, without the candidate's id in front of it.
    pub fn explain(&self) -> String {
        match self {
            ExplainReason::Claimed { by } => format!("claimed by {}", by),
            ExplainReason::Spinning => {
                "selected repeatedly with no branch movement (spin guard)".to_string()
            }
            ExplainReason::WaveFull => {
                "max_speculative was already filled before plan order reached it".to_string()
            }
            ExplainReason::BarrierOpen { barrier } => {
                format!("waiting on barrier {} (not complete)", barrier)
            }
        }
    }
}

/// One candidate [`select_batch_explain`] found outside the wave, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainedSkip {
    pub feature_id: String,
    pub reason: ExplainReason,
}

impl std::fmt::Display for ExplainedSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.feature_id, self.reason.explain())
    }
}

/// [`select_batch_with_skips`]'s wave and report, plus every ready candidate
/// left out of it and the full reason — the answer to "why is my wave
/// narrow".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchExplanation {
    /// Same value, same call, as [`SelectedBatch::picks`].
    pub picks: Vec<String>,
    /// Same value, same call, as [`SelectedBatch::reports`].
    pub reports: Vec<PickReport>,
    /// Every candidate `ready_features` counts as dependency-ready that did
    /// not end up in `picks`, each with the full reason. Sorted by id, so two
    /// runs over the same store print the same order.
    pub skipped: Vec<ExplainedSkip>,
    /// Every *eligible* candidate's ordering inputs — bump, rank, id — in the
    /// order the selector listed them. Same call as
    /// [`ordering_keys`], so what is printed is what was weighed.
    pub ordering: Vec<OrderingKey>,
}

/// [`select_batch_with_skips`], plus the full reason for every ready
/// candidate the wave left out.
///
/// The candidate pool is [`ready_features`], not [`ready_ordered`]: the
/// latter has already dropped anything claimed by someone else or spinning,
/// which is exactly the information an operator asking "why is my wave
/// narrow" needs named rather than silently absent. Every reason below is
/// read off the same predicates the selectors already use —
/// `is_claim_blocking`, `is_spinning`, the barrier gate — and none of it is
/// reimplemented. Whatever is left was eligible and lost on wave size.
pub fn select_batch_explain(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> BatchExplanation {
    let selection = select_batch_with_skips(features, gates, history, caller, now, max_speculative);

    let mut candidates: Vec<String> = ready_features(features, gates)
        .into_iter()
        .filter(|id| !selection.picks.contains(id))
        .collect();
    candidates.sort();

    let mut skipped = Vec::new();
    // Candidates a barrier alone holds back are not in `ready_features` —
    // that is the point of a barrier — and are exactly what an operator
    // asking "why is phase B not starting" needs named. Everything else about
    // them is in order (not done, dependencies closed, group clear), so the
    // open barrier is *the* reason and is reported as such.
    let mut held: Vec<(String, String)> = features
        .iter()
        .filter(|(id, f)| {
            f.status.awaits_work()
                && feature_deps_closed(features, id)
                && group_deps_clear(features, gates.groups(), id)
        })
        .filter_map(|(id, _)| {
            barrier::open_barriers(features, gates, id)
                .into_iter()
                .next()
                .map(|barrier| (id.clone(), barrier))
        })
        .collect();
    held.sort();
    for (feature_id, barrier) in held {
        skipped.push(ExplainedSkip {
            feature_id,
            reason: ExplainReason::BarrierOpen { barrier },
        });
    }
    for id in candidates {
        let Some(f) = features.get(&id) else {
            continue;
        };
        let reason = if is_claim_blocking(f, caller, now) {
            ExplainReason::Claimed {
                by: f.claimed_by.clone().unwrap_or_default(),
            }
        } else if is_spinning(history, &id) {
            ExplainReason::Spinning
        } else {
            ExplainReason::WaveFull
        };
        skipped.push(ExplainedSkip {
            feature_id: id,
            reason,
        });
    }

    BatchExplanation {
        picks: selection.picks,
        reports: selection.reports,
        skipped,
        ordering: ordering_keys(features, gates, history, caller, now),
    }
}

/// The single most common cause among `skipped`, collapsed to a short label
/// so the plain (non `--explain`) `select-batch` output can name one thing
/// without printing the full breakdown `--explain` does. `None` on an empty
/// list.
///
/// Ties are broken by the label sorting first alphabetically, not by
/// `HashMap` iteration order, so two runs over the same store never disagree
/// about which cause is "the" dominant one.
pub fn dominant_skip_cause(skipped: &[ExplainedSkip]) -> Option<(String, usize)> {
    let mut counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    for s in skipped {
        let label = match &s.reason {
            ExplainReason::Claimed { .. } => "claimed by another caller",
            ExplainReason::Spinning => "spinning with no branch movement",
            ExplainReason::WaveFull => "max_speculative already filled",
            ExplainReason::BarrierOpen { .. } => "waiting on a barrier",
        };
        *counts.entry(label).or_insert(0) += 1;
    }
    let mut best: Option<(&str, usize)> = None;
    for (label, count) in counts {
        best = match best {
            Some((bl, bc)) if bc >= count => Some((bl, bc)),
            _ => Some((label, count)),
        };
    }
    best.map(|(label, count)| (label.to_string(), count))
}

/// A human-readable "where does this sit in the plan" line, for
/// `plan-position`.
///
/// `pos k/N` is membership order, not pick order: it is the feature's index in
/// its group's `children` vector, i.e. the order the `group-add-feature`
/// commands were run. The selectors list within a rank by id, so for a group
/// whose `children` order and id order disagree this reports `pos 1/2` for a
/// feature `select-next` and `select_batch` will hand out second. Deliberately left as-is: which of the two a human should be shown
/// is `docs/technical/grouping-vs-scheduling.md`'s question.
///
/// The `#k/N` beside it is the leaf group's place in the plan's spine **only
/// when the feature's direct parent is a leaf group**, and it is worth saying which case is not
/// covered rather than leaving the number looking authoritative everywhere.
/// `group_order` is a lookup into [`sorted_leaf_group_ids`], so a parent that
/// also holds sub-groups is not in that list at all and the `unwrap_or(0)`
/// below reports it as `#1` — a fallback standing in for "not ranked here",
/// not a claim that it sorts first. Ranking nested parents is the same open
/// question as the one above, and inventing an order for them here would
/// answer it by accident.
pub fn group_position(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    feature_id: &str,
) -> Option<String> {
    let _f = features.get(feature_id)?;
    let group = direct_parent(groups, feature_id)?;

    let sorted_leaf_ids = sorted_leaf_group_ids(features, groups);

    let group_order = sorted_leaf_ids
        .iter()
        .position(|gid| *gid == group.id)
        .unwrap_or(0)
        + 1;
    let feature_children: Vec<&String> = group
        .children
        .iter()
        .filter_map(|c| match c {
            GroupChild::Feature(fid) => Some(fid),
            GroupChild::Group(_) => None,
        })
        .collect();
    let pos_in_group = feature_children
        .iter()
        .position(|fid| *fid == feature_id)
        .unwrap_or(0)
        + 1;
    let blocked = group_blocked(features, groups, &group.id);
    let deps_closed = feature_deps_closed(features, feature_id);

    Some(format!(
        "group {} '{}' (#{}/{}), pos {}/{}, deps_closed={}, blocked=[{}]",
        group.id,
        group.name,
        group_order,
        sorted_leaf_ids.len(),
        pos_in_group,
        feature_children.len(),
        deps_closed,
        blocked.join(", ")
    ))
}

pub fn bump_to_soonest(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    feature_id: &str,
) -> Option<String> {
    let f = features.get(feature_id)?;
    if f.status.is_done() {
        return None;
    }
    if !feature_deps_closed(features, feature_id) {
        return None;
    }

    let sorted_leaf_ids = sorted_leaf_group_ids(features, groups);

    let current_group = direct_parent(groups, feature_id).map(|g| g.id.clone());

    for gid in &sorted_leaf_ids {
        let group = match groups.get(*gid) {
            Some(g) => g,
            None => continue,
        };
        if !group_blocked(features, groups, gid).is_empty() {
            continue;
        }
        if current_group.as_deref() == Some(*gid) {
            continue;
        }
        if group
            .children
            .contains(&GroupChild::Feature(feature_id.to_string()))
        {
            continue;
        }
        return Some(gid.to_string());
    }
    None
}

/// The touchpoint findings for one feature — the shared body behind
/// `audit_features`' sweep and `Database::validate_feature`'s single-record
/// check, so the two cannot disagree about what an unusable touchpoint list
/// is. The caller prefixes the id if its output convention wants one.
///
/// Two statuses are exempt, for two different reasons.
///
/// `Proposed` is what `recompute_status` derives for a feature with no
/// acceptance criteria and no branch sha, and `plan::load` re-derives every
/// status over the whole map at the end of every load, so a record that
/// reaches either caller as `Proposed` has empty `acceptance_criteria` — and
/// both callers already say `missing acceptance_criteria` about it. Empty
/// touchpoints there are the state `add-feature` leaves behind when nobody
/// passed `--touchpoints` (the arg has no default), not something a speccer
/// omitted. The invariant is the load's, not this function's: a
/// hand-built `Proposed` record with criteria filled would escape both lines,
/// so the tests here build the status the way the derivation does.
///
/// Done — `Merged | Wontfix`, per `FeatureStatus::is_done` — is also the whole
/// of the archived exemption. `Database::feature_archived` defines archived as
/// `archived_at.is_some() && status.is_done()`, and says why both halves are
/// needed, so testing `is_done()` alone already covers every record the store
/// files under `archive/`, including the stubs a load leaves in their place
/// (`Feature::archived_stub` sets `status: Merged`). Reading `archived_at` on
/// its own would be the bug that doc warns about — it would suppress the
/// finding on a live record whose date was never cleared.
///
/// The cost of exempting done here, stated because it is real and one call
/// away: `validate_feature` skips nothing else for a done record, so `forgectl
/// validate-feature` on an archived wontfix feature prints `missing
/// acceptance_criteria` and no touchpoint line. That is the price of the two
/// callers answering the same question about the same record, which is the
/// reason this function exists — `audit_features` `continue`s on `is_done()`
/// before it ever gets here, and a body that did not agree would make
/// `audit-features` and `validate-feature` differ on merged records.
pub fn touchpoint_findings(f: &Feature) -> Vec<String> {
    let mut findings = Vec::new();
    if f.status == FeatureStatus::Proposed || f.status.is_done() {
        return findings;
    }
    if !f.expected_touchpoints.is_empty() {
        return findings;
    }
    findings.push("missing expected_touchpoints".to_string());
    findings
}

pub fn audit_features(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, f) in features {
        if f.status.is_done() {
            continue;
        }
        if f.acceptance_criteria.is_empty() {
            issues.push(format!("{}: missing acceptance_criteria", id));
        }
        if f.test_plan.is_empty() {
            issues.push(format!("{}: missing test_plan", id));
        }
        if f.problem.is_empty() {
            issues.push(format!("{}: missing problem", id));
        }
        for finding in touchpoint_findings(f) {
            issues.push(format!("{}: {}", id, finding));
        }
        if f.risk == 0 || f.risk > 10 {
            issues.push(format!("{}: risk {} out of range 1-10", id, f.risk));
        }
        let as_child = GroupChild::Feature(id.clone());
        if !groups.values().any(|g| g.children.contains(&as_child)) {
            issues.push(format!("{}: not assigned to any group", id));
        }
    }
    issues
}

pub fn audit_groups(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, g) in groups {
        // A finished group is not something anyone can act on, and once it is
        // archived the record here is a stub built from a directory name — so
        // "missing goal" and "no children" would be reports about the deferred
        // read rather than about the plan, and they would accumulate one pair
        // per month for the life of the project. `audit_features` has always
        // skipped done features for the first of those reasons; this is the
        // same rule a level up. Completeness is checked as well as the date,
        // because clearing the date is not what brings a group back out of the
        // archive — one of its features ceasing to be done is.
        if g.archived_at.is_some() && group_complete(features, groups, id) {
            continue;
        }
        if g.goal.is_empty() {
            issues.push(format!("{}: missing goal", id));
        }
        if g.children.is_empty() {
            issues.push(format!("{}: no children", id));
        }
        for glob in &g.paths {
            for (other_id, other) in groups {
                if other_id > id
                    && !(other.archived_at.is_some() && group_complete(features, groups, other_id))
                    && other
                        .paths
                        .iter()
                        .any(|o| crate::ownership::globs_overlap(glob, o))
                {
                    let theirs: Vec<&str> = other
                        .paths
                        .iter()
                        .filter(|o| crate::ownership::globs_overlap(glob, o))
                        .map(|s| s.as_str())
                        .collect();
                    issues.push(format!(
                        "{}: path '{}' overlaps group '{}' ({})",
                        id,
                        glob,
                        other_id,
                        theirs.join(", ")
                    ));
                }
            }
        }
        for child in &g.children {
            let GroupChild::Feature(fid) = child else {
                continue;
            };
            let Some(f) = features.get(fid) else { continue };
            if g.paths.is_empty() || f.status.is_done() {
                continue;
            }
            for tp in &f.expected_touchpoints {
                if !g.paths.iter().any(|p| crate::ownership::glob_covers(p, tp)) {
                    issues.push(format!(
                        "{}: feature '{}' touchpoint '{}' is outside the group's paths ({})",
                        id,
                        fid,
                        tp,
                        g.paths.join(", ")
                    ));
                }
            }
        }
        for dep in &g.depends_on {
            if !groups.contains_key(dep) {
                issues.push(format!("{}: depends on nonexistent group '{}'", id, dep));
            }
        }
        for child in &g.children {
            match child {
                GroupChild::Feature(fid) => {
                    if !features.contains_key(fid) {
                        issues.push(format!("{}: references missing feature '{}'", id, fid));
                    }
                }
                GroupChild::Group(gid) => {
                    if !groups.contains_key(gid) {
                        issues.push(format!("{}: references missing group '{}'", id, gid));
                    }
                }
            }
        }
    }
    issues
}

pub use forge_flow_model::transitions::{evaluate_branches_on_outcome, evaluate_condition_on};

/// The required steps at `sha` that did not conclude `success`, by id.
///
/// This is `check_merge_ready`'s CI gate written for the general case, and it
/// is deliberately introduced beside that gate rather than inside it. Today a
/// feature carries one implicit check — `ci_checks_green` at `ci_head_sha` —
/// and `check_merge_ready` reads those two fields directly. Once steps are
/// real (`run-steps-and-ci-exec`) and their results are shared and keyed by
/// configuration (`ci-results-keyed-by-config`, E6), the same question is asked
/// of many steps at once, and this is the function that asks it.
///
/// A required step counts as not successful when it is **missing**, when its
/// result is against **another sha**, or when it concluded anything but
/// success. Missing and stale both landing here is the point: the failure this
/// gate exists to prevent is a green verdict that belongs to a different
/// commit, and "no result at all" must never read as "nothing objected".
///
/// `steps_at` is every step result known for the feature; `required` names the
/// ones that must pass, which is project configuration rather than something
/// inferred from what happened to run.
pub fn required_steps_not_successful(
    steps_at: &[(String, Option<String>, crate::types::StepConclusion)],
    required: &[String],
    sha: Option<&str>,
) -> Vec<String> {
    let mut failing = Vec::new();
    for want in required {
        let found = steps_at
            .iter()
            .find(|(id, at, _)| id == want && at.as_deref() == sha && sha.is_some());
        match found {
            Some((_, _, conclusion)) if conclusion.is_success() => {}
            _ => failing.push(want.clone()),
        }
    }
    failing
}

#[cfg(test)]
mod required_step_tests {
    use super::*;
    use crate::types::StepConclusion;

    fn step(id: &str, sha: &str, c: StepConclusion) -> (String, Option<String>, StepConclusion) {
        (id.to_string(), Some(sha.to_string()), c)
    }

    #[test]
    fn a_required_step_that_concluded_success_at_this_sha_passes() {
        let steps = vec![step("test", "abc", StepConclusion::Success)];
        assert!(
            required_steps_not_successful(&steps, &["test".to_string()], Some("abc")).is_empty()
        );
    }

    #[test]
    fn a_missing_required_step_is_not_silence_but_a_failure() {
        assert_eq!(
            required_steps_not_successful(&[], &["test".to_string()], Some("abc")),
            vec!["test".to_string()],
            "no result at all must never read as nothing objecting"
        );
    }

    #[test]
    fn a_green_result_against_another_sha_does_not_count() {
        let steps = vec![step("test", "old", StepConclusion::Success)];
        assert_eq!(
            required_steps_not_successful(&steps, &["test".to_string()], Some("new")),
            vec!["test".to_string()],
            "this is `ci-stale`, generalised: a verdict belongs to the commit it ran against"
        );
    }

    #[test]
    fn a_skipped_required_step_does_not_satisfy_it() {
        let steps = vec![step("test", "abc", StepConclusion::Skipped)];
        assert_eq!(
            required_steps_not_successful(&steps, &["test".to_string()], Some("abc")),
            vec!["test".to_string()],
            "a step that never ran cannot be evidence that it passed"
        );
    }

    #[test]
    fn only_the_required_steps_are_asked_about() {
        let steps = vec![
            step("test", "abc", StepConclusion::Success),
            step("lint", "abc", StepConclusion::Failure),
        ];
        assert!(
            required_steps_not_successful(&steps, &["test".to_string()], Some("abc")).is_empty(),
            "which steps must pass is configuration, not whatever happened to run"
        );
    }

    #[test]
    fn a_feature_with_no_branch_sha_can_satisfy_nothing() {
        let steps = vec![step("test", "abc", StepConclusion::Success)];
        assert_eq!(
            required_steps_not_successful(&steps, &["test".to_string()], None),
            vec!["test".to_string()]
        );
    }

    /// The claim that this generalises today's gate rather than replacing it:
    /// fed the single implicit check a feature carries now, it returns the same
    /// verdict `check_merge_ready` does from `ci_checks_green`/`ci_head_sha`.
    #[test]
    fn it_reproduces_todays_one_check_gate() {
        let required = vec!["ci".to_string()];
        for (green, ci_sha, branch_sha, blocked_today) in [
            (true, Some("abc"), Some("abc"), false),
            (false, Some("abc"), Some("abc"), true),
            (true, Some("old"), Some("new"), true),
            (false, None, Some("abc"), true),
        ] {
            let steps = vec![(
                "ci".to_string(),
                ci_sha.map(|s| s.to_string()),
                if green {
                    StepConclusion::Success
                } else {
                    StepConclusion::Failure
                },
            )];
            let blocked = !required_steps_not_successful(&steps, &required, branch_sha).is_empty();
            assert_eq!(
                blocked, blocked_today,
                "green={} ci_sha={:?} branch_sha={:?}",
                green, ci_sha, branch_sha
            );
        }
    }
}

#[cfg(test)]
mod tests {
    include!("dag_tests/selection.rs");
    include!("dag_tests/touchpoints.rs");
    include!("dag_tests/docs_trunk_merge.rs");
    include!("dag_tests/view.rs");
    include!("dag_tests/scores.rs");
}
