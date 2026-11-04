use std::collections::{HashMap, HashSet};

use crate::barrier::{self, Gates};
use crate::model::FeatureStatus;
use crate::rank::OrderingKey;
use crate::types::{CompletionRule, Feature, Group, GroupChild, SelectRecord};

/// The general shape of [`has_cycle`]: would adding an edge `feature_id ->
/// dep` close a cycle, walking whatever `deps_of` says a node's existing
/// out-edges are?
///
/// Parameterized on `deps_of` rather than a `HashMap` so a caller whose graph
/// is not `HashMap<String, Feature>` — [`forge_flow`]'s `needs:` graph among
/// them — reuses this walk instead of writing a second one. That second walk
/// is a named prior mistake in this codebase already, for the condition
/// evaluator (`docs/technical/statemachine-dsl-unification.md`'s
/// "Consolidation" section): two copies of one graph algorithm drifted and
/// both carried the same bug. [`has_cycle`] itself is kept as a thin
/// `HashMap`-shaped wrapper below so its many existing callers and tests are
/// untouched; this is the version everyone new should call.
pub fn has_cycle_via<K, D>(node_id: &K, dep: &K, deps_of: D) -> bool
where
    K: Eq + std::hash::Hash + Clone,
    D: Fn(&K) -> Vec<K>,
{
    let mut stack = vec![dep.clone()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == *node_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        for d in deps_of(&current) {
            stack.push(d);
        }
    }
    false
}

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
/// `plan-position`'s "#k/N" and the group ranking `plan_score` reads, which is
/// the order both selectors now go in — and a group that finished is not part
/// of the shape of the work that is left. Its stub has no children, so it is
/// always a leaf and would otherwise sit in the list forever, growing the
/// count a human is shown with every month of history. The test is the same
/// one `Database::group_archived` uses, both halves of it: a group that has
/// been reopened still carries the date it was filed under, because clearing
/// that is not what moves its file.
fn sorted_leaf_group_ids<'a>(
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
        if feature.status.is_done() {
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

/// Plan order for a feature that belongs to no group. Deliberately far past any
/// real group index: ungrouped work sorts last, because grouped work is planned
/// work. It is still selectable when nothing grouped is ready.
const UNGROUPED_ORDER: u32 = 99;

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

pub(crate) fn is_spinning(history: &[SelectRecord], feature_id: &str) -> bool {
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
    !f.status.is_done()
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

/// Legacy plan-order score: earlier group wins, risk breaks ties within a
/// group. Since `priority_rank` exists this is the tie-break *beneath* an
/// equal rank (see [`crate::rank`]), which is what keeps an unranked plan
/// ordered exactly as before.
///
/// `u32` rather than `u8`: at 26 leaf groups `order * 10` passes 255, so a
/// `u8` saturated and every group from the 26th onward tied at the same score
/// with risk no longer able to separate them.
fn plan_score(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    sorted_leaf_ids: &[&str],
    feature_id: &str,
) -> Option<u32> {
    let f = features.get(feature_id)?;
    let group_order = sorted_leaf_ids
        .iter()
        .position(|gid| {
            groups
                .get(*gid)
                .map(|g| {
                    g.children
                        .contains(&GroupChild::Feature(feature_id.to_string()))
                })
                .unwrap_or(false)
        })
        .map(|p| p as u32)
        .unwrap_or(UNGROUPED_ORDER);
    Some(group_order * 10 + f.risk as u32)
}

/// Every eligible candidate with the inputs the comparator reads, already in
/// pick order. See [`crate::rank`] for the precedence: bump, then
/// `priority_rank`, then the legacy plan score, then id.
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

/// [`ordering_keys`] over whatever `eligible` lets through, in the same
/// comparator order.
pub(crate) fn ordering_keys_where(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    eligible: impl Fn(&str) -> bool,
) -> Vec<OrderingKey> {
    let sorted_leaf_ids = sorted_leaf_group_ids(features, gates.groups());
    let mut keys: Vec<OrderingKey> = features
        .iter()
        .filter(|(id, _)| eligible(id))
        .filter_map(|(id, f)| {
            plan_score(features, gates.groups(), &sorted_leaf_ids, id).map(|plan_order| {
                OrderingKey {
                    id: id.clone(),
                    bumped: f.bumped_now,
                    priority_rank: f.priority_rank,
                    plan_order,
                }
            })
        })
        .collect();
    // The iteration above is over a `HashMap`; the comparator is total and
    // ends on id, so the result is the same on every call.
    crate::rank::sort_keys(&mut keys);
    keys
}

/// Every *open* feature's ordering inputs, in comparator order, with no
/// eligibility filter at all — the total tie-break order the legacy selector
/// would pick in if everything were eligible at once.
///
/// This is what the group-to-rank migration preview (`crate::migrate`) reads
/// to assign explicit ranks: [`ordering_keys`] only ranks what is selectable
/// right now, and a rank has to be assigned to blocked work too, in the
/// place the legacy scorer would have put it. Same `plan_score`, same
/// comparator, so the order here is the selector's and not a second guess
/// at it.
pub fn open_ordering_keys(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
) -> Vec<OrderingKey> {
    let sorted_leaf_ids = sorted_leaf_group_ids(features, groups);
    let mut keys: Vec<OrderingKey> = features
        .iter()
        .filter(|(_, f)| !f.status.is_done())
        .filter_map(|(id, f)| {
            plan_score(features, groups, &sorted_leaf_ids, id).map(|plan_order| OrderingKey {
                id: id.clone(),
                bumped: f.bumped_now,
                priority_rank: f.priority_rank,
                plan_order,
            })
        })
        .collect();
    crate::rank::sort_keys(&mut keys);
    keys
}

/// The ready set in the order the forge would actually pick from it: bumped
/// and eligible first, then `priority_rank`, then plan score, tie-broken by id.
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
/// what [`select_batch_with_skips`] refuses a speculative slot with. Grep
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
/// empty; that case is the caller's to refuse, and `select_batch` does.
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

/// Whether `id` would edit files a feature in flight already holds.
///
/// "In flight" is a live claim by anyone other than `caller` on a feature that
/// is not done: exactly [`is_claim_blocking`]. The first such claimant, by id,
/// whose declared touchpoints meet `id`'s is named, with the shared paths. A
/// feature or claimant with no declared touchpoints is never reported: an
/// empty list is the absence of evidence, and blind work is already refused
/// beside other work by the speculative tests. `select_batch_with_skips`
/// drops these candidates and `show` marks them from this one function, so
/// the two cannot name different conflicts.
pub fn claimed_conflict(
    features: &HashMap<String, Feature>,
    caller: Option<&str>,
    now: u64,
    id: &str,
) -> Option<SkipReason> {
    let candidate = features.get(id)?;
    if candidate.expected_touchpoints.is_empty() {
        return None;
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
    claimants.into_iter().find_map(|oid| {
        let paths = shared_touchpoints(candidate, &features[oid]);
        (!paths.is_empty()).then(|| SkipReason::ClaimedOverlap {
            with: oid.clone(),
            paths,
        })
    })
}

/// Why a candidate that was otherwise eligible did not get a speculative slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The candidate declares no touchpoints, so nothing shows it disjoint
    /// from the wave. Blind is unschedulable beside other work, not safe.
    Blind,
    /// A pick already in the wave declares no touchpoints, so no overlap with
    /// it can be ruled out either.
    BlindNeighbour { with: String },
    /// Both sides declared, and the declarations meet at these paths.
    Overlap { with: String, paths: Vec<String> },
    /// A feature another caller holds a live claim on declares these paths
    /// too. That work is in flight, so the files are occupied: the candidate
    /// is not offered at any position, primary included.
    ClaimedOverlap { with: String, paths: Vec<String> },
}

/// One rejected speculative candidate and the reason, so a wave that comes
/// back narrow can say what it left out instead of just being short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeSkip {
    pub feature_id: String,
    pub reason: SkipReason,
}

impl SkipReason {
    /// The reason on its own, without the candidate's id in front of it.
    pub fn explain(&self) -> String {
        match self {
            SkipReason::Blind => {
                "no expected_touchpoints, so nothing shows it disjoint from the wave".to_string()
            }
            SkipReason::BlindNeighbour { with } => format!(
                "{} has no expected_touchpoints, so no overlap with it can be ruled out",
                with
            ),
            SkipReason::Overlap { with, paths } => {
                format!("touchpoints overlap {} at {}", with, paths.join(", "))
            }
            SkipReason::ClaimedOverlap { with, paths } => format!(
                "touchpoints overlap {} (claimed, in flight) at {}",
                with,
                paths.join(", ")
            ),
        }
    }
}

impl std::fmt::Display for SpeculativeSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.feature_id, self.reason.explain())
    }
}

/// What [`select_batch_with_skips`] answers: the wave, and the eligible
/// candidates touchpoints kept out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedBatch {
    /// Primary first, then the speculative picks that survived.
    pub picks: Vec<String>,
    /// Candidates that passed every other test and lost the slot on
    /// touchpoints. Not a record of every rejection: a candidate that is not
    /// `parallel_safe`, or sits in the primary's group, never reaches the
    /// touchpoint test and is not listed here.
    pub skipped: Vec<SpeculativeSkip>,
}

/// The primary pick plus whatever speculative work can run alongside it.
///
/// The primary pick is `ready_ordered`'s head — the same value `select_next`
/// returns, because it is the same call. It used to be a second traversal:
/// walk `sorted_leaf_group_ids`, take the first eligible entry of each
/// group's `children` vector. That agreed with `select_next` only by
/// coincidence, since `plan_score` ranks *within* a group by risk while
/// `children` is in the order someone typed the `group-add-feature` commands.
/// Give a group a risk-9 feature listed before a risk-1 one and `select-next`
/// said one thing while `tick` (which goes through here) started the other —
/// two live entry points disagreeing about the same plan.
///
/// Which of the two orderings is *right* is not settled here: risk-within-group
/// is what `plan_score` has always meant by plan order, so it wins by being the
/// definition already in use. Where plan priority should come from at all is
/// `docs/technical/grouping-vs-scheduling.md`'s open question.
///
/// Taking the head of `ready_ordered` widens what may be primary, and that is
/// intended rather than incidental. The old walk could only ever reach a
/// `GroupChild::Feature` of a leaf group, so an ungrouped feature — or one in
/// a group that also holds a sub-group, which `sorted_leaf_group_ids` skips —
/// was work `tick` refused to start however ready it was, while `select-next`
/// handed it out. `plan_score` already scores both (ungrouped work sorts last,
/// at `UNGROUPED_ORDER`), so ranking them is not a new decision; only acting
/// on the rank in this entry point is.
///
/// The picks alone. [`select_batch_with_skips`] is the same call and also
/// hands back the candidates touchpoints kept out.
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

/// [`select_batch`], plus why each eligible candidate lost its slot.
///
/// **Touchpoints gate the speculative slots and nothing else.** The head of the
/// wave is whatever plan order says it is, declared or blind, because plan
/// order owns that pick; touchpoints only decide what may run *beside* it.
/// `bumped_now` work is the one case where that head is more than one feature,
/// and it is not filtered here either — `result` is built from
/// `ordered[..bumped_count]` before the loop below runs, so two `bump-now`
/// features declaring the same path are both returned and neither appears in
/// `skipped`. Nor is this a promise the wave cannot conflict: the check
/// compares two *declarations*, so a file neither feature listed in
/// `expected_touchpoints` is a collision neither this nor any other selector
/// can see.
///
/// A candidate has to clear three things, in this order, and only the last two
/// are recorded as skips:
///
/// 1. `parallel_safe`, and a different group from the primary — unchanged, and
///    silent, because a same-group candidate lost on plan order rather than on
///    files.
/// 2. It declares touchpoints at all. An empty list is not disjointness; it is
///    the absence of the evidence disjointness would be read off. `add-feature`
///    leaves that list empty when nobody passes `--touchpoints`, so treating it
///    as conflict-free would hand out the widest parallelism for the least
///    information. `audit-features` is only a partial backstop here: it reports
///    `missing expected_touchpoints` through [`touchpoint_findings`], but that
///    function returns early on `FeatureStatus::Proposed`, while [`selectable`]
///    asks only `!status.is_done()` — so the bare `add-feature` record this
///    step refuses is precisely the one the audit is silent about. Checked on
///    the built binary against all three commands that could have named it:
///    `audit-features` and `validate-feature` print `missing
///    acceptance_criteria` and no touchpoint line, and `show-feature` omits
///    its `Touchpoints:` line entirely when the list is empty. The
///    [`SkipReason::Blind`] line is what names it instead.
/// 3. Its declaration does not meet any already-accepted pick's, by
///    [`shared_touchpoints`] — the same [`touchpoint_covers`] rule `check-clean`
///    attributes a dirty path with, so directory-vs-file containment counts.
///
/// Every accepted pick is compared against, not just the primary, so a wave of
/// three is pairwise disjoint rather than merely disjoint from its head.
pub fn select_batch_with_skips(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> SelectedBatch {
    // Files held by work in flight are occupied for every position, primary
    // included. Dropped here, before the head is read, and recorded as skips.
    let mut skipped: Vec<SpeculativeSkip> = Vec::new();
    let ordered: Vec<String> = ready_ordered(features, gates, history, caller, now)
        .into_iter()
        .filter(|id| match claimed_conflict(features, caller, now, id) {
            Some(reason) => {
                skipped.push(SpeculativeSkip {
                    feature_id: id.clone(),
                    reason,
                });
                false
            }
            None => true,
        })
        .collect();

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

    let primary_group = result
        .first()
        .and_then(|fid| direct_parent(gates.groups(), fid))
        .map(|g| g.id.clone());

    // Speculative: parallel-safe work from a different group, in the same plan
    // order. Eligibility is not re-tested — `ordered` is already filtered by
    // `selectable`, which is the point: a speculative slot cannot offer a
    // feature the primary slot would have refused.
    for id in ordered {
        if result.len() > max_speculative {
            break;
        }
        if result.contains(&id) {
            continue;
        }
        let Some(candidate) = features.get(&id) else {
            continue;
        };
        if !candidate.parallel_safe {
            continue;
        }
        // Same group as the primary means it lost the primary slot on plan
        // order; running it in parallel with the winner is exactly what the
        // group's ordering said not to do. Ungrouped work has no such claim
        // on it and is always a candidate.
        if primary_group.is_some()
            && direct_parent(gates.groups(), &id).map(|g| &g.id) == primary_group.as_ref()
        {
            continue;
        }
        // Files. See this function's doc comment for why an empty declaration
        // is a refusal rather than a pass.
        if candidate.expected_touchpoints.is_empty() {
            skipped.push(SpeculativeSkip {
                feature_id: id,
                reason: SkipReason::Blind,
            });
            continue;
        }
        let mut refused: Option<SkipReason> = None;
        for taken in &result {
            let Some(other) = features.get(taken) else {
                continue;
            };
            if other.expected_touchpoints.is_empty() {
                refused = Some(SkipReason::BlindNeighbour {
                    with: taken.clone(),
                });
                break;
            }
            let paths = shared_touchpoints(candidate, other);
            if !paths.is_empty() {
                refused = Some(SkipReason::Overlap {
                    with: taken.clone(),
                    paths,
                });
                break;
            }
        }
        match refused {
            Some(reason) => skipped.push(SpeculativeSkip {
                feature_id: id,
                reason,
            }),
            None => result.push(id),
        }
    }

    SelectedBatch {
        picks: result,
        skipped,
    }
}

/// Every way an otherwise-not-done candidate can end up outside the wave
/// [`select_batch_with_skips`] returns — not just the touchpoint tests
/// [`SpeculativeSkip`] records, which is silent on the far more common
/// causes: `parallel_safe = false` (the default `add-feature` leaves every
/// feature with) and sitting in the primary's own group. `select-batch
/// --explain` is what prints this; the plain command keeps printing only
/// [`SpeculativeSkip`], unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainReason {
    /// Another caller holds an active claim, so `selectable` dropped it
    /// before it ever reached plan order.
    Claimed { by: String },
    /// Picked `SPIN_THRESHOLD` times running with no branch movement; see
    /// `is_spinning`. Also dropped before plan order runs.
    Spinning,
    /// `parallel_safe` is false, so it may only ever be a primary pick.
    NotParallelSafe,
    /// Same group as the primary: plan order already ruled between them, and
    /// running both is what that ruling said not to do.
    SameGroup { primary: String },
    /// Cleared `parallel_safe` and group; a touchpoint test refused it. Wraps
    /// the exact [`SkipReason`] [`select_batch_with_skips`] recorded for it —
    /// not a second computation of the same test.
    Touchpoint(SkipReason),
    /// Every other test passed, but `max_speculative` picks were already
    /// filled by the time plan order reached this candidate.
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
            ExplainReason::NotParallelSafe => "not parallel-safe".to_string(),
            ExplainReason::SameGroup { primary } => {
                format!("same group as the primary ({})", primary)
            }
            ExplainReason::Touchpoint(reason) => reason.explain(),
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

/// [`select_batch_with_skips`]'s wave, plus every ready candidate left out of
/// it and the full reason — the answer to "why is my wave narrow".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchExplanation {
    /// Same value, same call, as [`SelectedBatch::picks`].
    pub picks: Vec<String>,
    /// Every candidate `ready_features` counts as dependency-ready that did
    /// not end up in `picks`, each with the full reason. Sorted by id, so two
    /// runs over the same store print the same order.
    pub skipped: Vec<ExplainedSkip>,
    /// Every *eligible* candidate's ordering inputs — bump, rank, legacy plan
    /// order, id — in the order the selector ranked them. Same call as
    /// [`ordering_keys`], so what is printed is what was weighed.
    pub ordering: Vec<OrderingKey>,
}

/// [`select_batch_with_skips`], plus the full reason for every ready
/// candidate the wave left out — not only the touchpoint-tested ones
/// [`SpeculativeSkip`] names.
///
/// The candidate pool is [`ready_features`], not [`ready_ordered`]: the
/// latter has already dropped anything claimed by someone else or spinning,
/// which is exactly the information an operator asking "why is my wave
/// narrow" needs named rather than silently absent. Every reason below is
/// read off the same predicates the selectors already use — `is_claim_blocking`,
/// `is_spinning`, `candidate.parallel_safe`, `direct_parent` — or, for
/// touchpoints, off [`select_batch_with_skips`]'s own `skipped` list. None of
/// it is reimplemented.
pub fn select_batch_explain(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> BatchExplanation {
    let selection = select_batch_with_skips(features, gates, history, caller, now, max_speculative);
    let touchpoint: HashMap<&str, &SkipReason> = selection
        .skipped
        .iter()
        .map(|s| (s.feature_id.as_str(), &s.reason))
        .collect();
    let primary_group = selection
        .picks
        .first()
        .and_then(|fid| direct_parent(gates.groups(), fid))
        .map(|g| g.id.clone());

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
            !f.status.is_done()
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
        } else if let Some(r) = touchpoint.get(id.as_str()) {
            ExplainReason::Touchpoint((*r).clone())
        } else if !f.parallel_safe {
            ExplainReason::NotParallelSafe
        } else if primary_group.is_some()
            && direct_parent(gates.groups(), &id).map(|g| &g.id) == primary_group.as_ref()
        {
            ExplainReason::SameGroup {
                primary: primary_group.clone().unwrap_or_default(),
            }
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
            ExplainReason::NotParallelSafe => "not parallel-safe",
            ExplainReason::SameGroup { .. } => "same group as the primary",
            ExplainReason::Touchpoint(_) => "touchpoint conflicts",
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
/// commands were run. The selectors rank within a group by risk (`plan_score`),
/// so for a group whose `children` order and risk order disagree this reports
/// `pos 1/2` for a feature `select-next` and `select_batch` will hand out
/// second. Deliberately left as-is: which of the two a human should be shown
/// is `docs/technical/grouping-vs-scheduling.md`'s question.
///
/// The `#k/N` beside it is the scorer's ranking **only when the feature's
/// direct parent is a leaf group**, and it is worth saying which case is not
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
///
/// `parallel_safe` earns a second line instead of a longer first one. An
/// empty list is missing data; an empty list flagged safe to run beside
/// anything is an assertion of disjointness with nothing behind it, and the
/// reader has to be told which of the two they are looking at.
pub fn touchpoint_findings(f: &Feature) -> Vec<String> {
    let mut findings = Vec::new();
    if f.status == FeatureStatus::Proposed || f.status.is_done() {
        return findings;
    }
    if !f.expected_touchpoints.is_empty() {
        return findings;
    }
    findings.push("missing expected_touchpoints".to_string());
    if f.parallel_safe {
        findings.push("parallel_safe=true with empty expected_touchpoints".to_string());
    }
    findings
}

/// The advisory `validate-feature` prints beside its findings when a specced
/// feature declares touchpoints yet still carries `parallel_safe=false`.
///
/// `add-feature` stores false unless `--parallel-safe true` is passed, so most
/// records hold the default nobody chose, and `forgectl next` then hands out
/// one feature per call. Declared touchpoints are the evidence the scheduler
/// needs to run the feature beside others, so that is the case worth naming.
/// It is advice, not a finding: false is a legitimate answer for Migrate and
/// Contract work, so it never joins [`touchpoint_findings`] or the audit, and
/// it never changes the exit status. Same status window as
/// [`touchpoint_findings`]: nothing for `Proposed` or done records.
pub fn parallel_safe_advisory(f: &Feature) -> Option<String> {
    if f.status == FeatureStatus::Proposed || f.status.is_done() {
        return None;
    }
    if f.parallel_safe || f.expected_touchpoints.is_empty() {
        return None;
    }
    Some(format!(
        "advisory: parallel_safe=false with declared touchpoints; if this is additive Expand work, run `forgectl set-parallel-safe {} --safe true` (Expand-Migrate-Contract, ctl/docs/architecture.md)",
        f.id
    ))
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
}
