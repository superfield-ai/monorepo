use std::collections::{HashMap, HashSet};

use crate::model::FeatureStatus;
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

/// The general shape of [`ready_features`]'s dependency test: which of the
/// keys in `edges` (a node id -> its dependency ids) have every dependency
/// present in `done`, and are not themselves already in `done`.
///
/// Same reuse reasoning as [`has_cycle_via`]: [`forge_flow`]'s DAG scheduler
/// computes a `needs:` wave with this rather than a second "which nodes are
/// ready" walk. `ready_features` is not rewritten in terms of this, for the
/// same "many existing callers" reason `has_cycle` is kept as a wrapper
/// rather than replaced — it also weighs `status`/group-dependency rules this
/// function knows nothing about.
pub fn ready_among<K: Eq + std::hash::Hash + Clone>(
    edges: &HashMap<K, Vec<K>>,
    done: &HashSet<K>,
) -> Vec<K> {
    edges
        .iter()
        .filter(|(id, _)| !done.contains(*id))
        .filter(|(_, deps)| deps.iter().all(|d| done.contains(d)))
        .map(|(id, _)| id.clone())
        .collect()
}

pub fn feature_deps_closed(features: &HashMap<String, Feature>, feature_id: &str) -> bool {
    features.get(feature_id).is_some_and(|f| {
        f.dependencies
            .iter()
            .all(|dep_id| features.get(dep_id).is_some_and(|d| d.status.is_done()))
    })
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
fn direct_parent<'a>(groups: &'a HashMap<String, Group>, feature_id: &str) -> Option<&'a Group> {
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
    let done_count = group
        .children
        .iter()
        .filter(|c| match c {
            GroupChild::Feature(fid) => features.get(fid).is_some_and(|f| f.status.is_done()),
            GroupChild::Group(gid) => group_complete(features, groups, gid),
        })
        .count();
    let total = group.children.len();
    match group.completion {
        CompletionRule::AllChildrenDone => done_count == total,
        CompletionRule::AnyChildDone => done_count >= 1,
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

pub fn ready_features(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
) -> Vec<String> {
    let mut ready = Vec::new();
    for (id, feature) in features {
        if feature.status.is_done() {
            continue;
        }
        if !feature_deps_closed(features, id) {
            continue;
        }
        if !group_deps_clear(features, groups, id) {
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
    groups: &HashMap<String, Group>,
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    ready_features(features, groups)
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
        if !f.ci_checks_green {
            reasons.push("checks-not-green");
        }
        // Only meaningful once CI has actually run against some commit: a
        // feature that has never had CI run yet already gets
        // "checks-not-green", and flagging staleness on top of that would
        // just be noise.
        if f.ci_head_sha.is_some() && f.ci_head_sha.as_deref() != f.branch_sha.as_deref() {
            reasons.push("ci-stale");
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
    // Opt-in only (see the doc comment above): absence of a CI report stays
    // non-blocking unless the project has explicitly asked to close that
    // hole. `ci_command='true'` is exactly the case this closes when asked —
    // green, and zero collected because nothing wrote a report.
    if require_test_evidence && f.ci_tests_collected == 0 {
        reasons.push("ci-report-missing");
    }
    if !f.review_verdict.is_acceptable() {
        reasons.push("review-fail");
    }
    if f.review_head_sha.as_deref() != f.branch_sha.as_deref() {
        reasons.push("review-stale");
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
    } else if !(f.ci_checks_green
        && f.ci_head_sha.as_deref() == f.branch_sha.as_deref()
        && f.review_verdict.is_acceptable()
        && f.review_head_sha.as_deref() == f.branch_sha.as_deref())
    {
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
}

/// Whether `f` is currently held by anyone, lease still unexpired — claim
/// facts without regard to who's asking. `is_claim_blocking` and
/// `recompute_status` each add their own "who" question on top of this.
fn claim_active(f: &Feature, now: u64) -> bool {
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
    had
}

/// Whether `f`'s claim should keep `caller` from selecting it: someone else
/// holds it, and their lease has not yet expired. The same caller reclaiming
/// or resuming its own feature is never blocked.
fn is_claim_blocking(f: &Feature, caller: Option<&str>, now: u64) -> bool {
    claim_active(f, now) && f.claimed_by.as_deref() != caller
}

fn is_spinning(history: &[SelectRecord], feature_id: &str) -> bool {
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
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    feature_id: &str,
) -> bool {
    let Some(f) = features.get(feature_id) else {
        return false;
    };
    !f.status.is_done()
        && feature_deps_closed(features, feature_id)
        && group_deps_clear(features, groups, feature_id)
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
/// the flag itself.
fn bumped_ready(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    let mut ids: Vec<String> = features
        .iter()
        .filter(|(id, f)| f.bumped_now && selectable(features, groups, history, caller, now, id))
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// Plan-order score: earlier group wins, risk breaks ties within a group.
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

/// The ready set in the order the forge would actually pick from it: bumped
/// and eligible first, then plan score, tie-broken by id.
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
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Vec<String> {
    let bumped = bumped_ready(features, groups, history, caller, now);
    let bumped_set: HashSet<&str> = bumped.iter().map(|s| s.as_str()).collect();
    let sorted_leaf_ids = sorted_leaf_group_ids(features, groups);

    let mut scored: Vec<(String, u32)> = features
        .keys()
        .filter(|id| !bumped_set.contains(id.as_str()))
        .filter(|id| selectable(features, groups, history, caller, now, id))
        .filter_map(|id| {
            plan_score(features, groups, &sorted_leaf_ids, id).map(|s| (id.clone(), s))
        })
        .collect();
    // Id breaks the tie, and it has to: the iteration above is over a
    // `HashMap`, so two features with equal scores would otherwise come back
    // in a different order on the next call within the same process.
    scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = bumped;
    out.extend(scored.into_iter().map(|(id, _)| id));
    out
}

pub fn select_next(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Option<String> {
    // The head of the ordering, by definition — not a second computation of it.
    ready_ordered(features, groups, history, caller, now)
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
/// `claude-plugin/forgectl/commands` collides with one naming the file
/// `claude-plugin/forgectl/commands/next.md` whichever of the two is `a`. The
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
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> Vec<String> {
    select_batch_with_skips(features, groups, history, caller, now, max_speculative).picks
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
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> SelectedBatch {
    let ordered = ready_ordered(features, groups, history, caller, now);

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
        .and_then(|fid| direct_parent(groups, fid))
        .map(|g| g.id.clone());

    // Speculative: parallel-safe work from a different group, in the same plan
    // order. Eligibility is not re-tested — `ordered` is already filtered by
    // `selectable`, which is the point: a speculative slot cannot offer a
    // feature the primary slot would have refused.
    let mut skipped: Vec<SpeculativeSkip> = Vec::new();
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
            && direct_parent(groups, &id).map(|g| &g.id) == primary_group.as_ref()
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
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> BatchExplanation {
    let selection =
        select_batch_with_skips(features, groups, history, caller, now, max_speculative);
    let touchpoint: HashMap<&str, &SkipReason> = selection
        .skipped
        .iter()
        .map(|s| (s.feature_id.as_str(), &s.reason))
        .collect();
    let primary_group = selection
        .picks
        .first()
        .and_then(|fid| direct_parent(groups, fid))
        .map(|g| g.id.clone());

    let mut candidates: Vec<String> = ready_features(features, groups)
        .into_iter()
        .filter(|id| !selection.picks.contains(id))
        .collect();
    candidates.sort();

    let mut skipped = Vec::new();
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
            && direct_parent(groups, &id).map(|g| &g.id) == primary_group.as_ref()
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

pub fn audit_gates(features: &HashMap<String, Feature>) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, f) in features {
        if f.status.is_done() {
            continue;
        }
        if f.branch_sha.is_some() && f.review_head_sha.as_deref() != f.branch_sha.as_deref() {
            issues.push(format!(
                "{}: review SHA stale (review={}, branch={})",
                id,
                f.review_head_sha.as_deref().unwrap_or("none"),
                f.branch_sha.as_deref().unwrap_or("none")
            ));
        }
    }
    issues
}

pub fn evaluate_condition_on(
    response: &serde_json::Value,
    branches: &[crate::types::FlowBranch],
) -> Option<String> {
    evaluate_branches_on_outcome(
        &crate::types::StepOutcome::success(response.clone()),
        branches,
    )
}

/// The branch picker, reading a whole outcome rather than a bare reply.
///
/// [`evaluate_condition_on`] is this with the conclusion assumed successful,
/// for the callers that hold only a parsed reply. Routing goes through this one
/// so that `success()`/`failure()`/`always()` are usable in a `branches:`
/// condition and not only in an `if:`.
pub fn evaluate_branches_on_outcome(
    outcome: &crate::types::StepOutcome,
    branches: &[crate::types::FlowBranch],
) -> Option<String> {
    for branch in branches {
        if crate::conditions::evaluate_condition_on_outcome(&branch.condition, outcome) {
            return Some(branch.goto.clone());
        }
    }
    None
}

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
    use super::*;
    use crate::model::GateVerdict;

    /// Declare a feature's files. `make_feature` leaves
    /// `expected_touchpoints` empty on purpose — that is what `add-feature`
    /// writes — and `select_batch` refuses a blind candidate a speculative
    /// slot, so any fixture that wants its parallel work offered has to say
    /// what it edits.
    fn touching(mut f: Feature, paths: &[&str]) -> Feature {
        f.expected_touchpoints = paths.iter().map(|p| p.to_string()).collect();
        f
    }

    fn make_feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: crate::model::FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: crate::model::FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    #[test]
    fn has_cycle_test() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), make_feature("b"));
        features.insert("c".to_string(), {
            let mut f = make_feature("c");
            f.dependencies = vec!["b".to_string()];
            f
        });
        assert!(!has_cycle(&features, "a", "b"));
        assert!(!has_cycle(&features, "a", "c"));
        assert!(has_cycle(&features, "a", "a"));
        assert!(has_cycle(&features, "b", "c"));
    }

    fn make_group(id: &str) -> Group {
        Group {
            archived_at: None,
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: "g".to_string(),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: CompletionRule::AllChildrenDone,
            parallelizable: true,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    fn sel(fid: &str, sha: &str) -> SelectRecord {
        SelectRecord {
            feature_id: fid.to_string(),
            branch_sha: sha.to_string(),
            timestamp: 0,
        }
    }

    /// The regression this fixes: `bump-now` set the flag, `select_batch`
    /// honoured it, and `select_next` never read it — so prioritising a
    /// feature printed success and changed nothing.
    #[test]
    fn select_next_honours_bump_now() {
        let mut features = HashMap::new();
        // `early` wins on plan order (group "a" sorts first) and on risk.
        features.insert("early".to_string(), {
            let mut f = make_feature("early");
            f.risk = 1;
            f
        });
        features.insert("late".to_string(), {
            let mut f = make_feature("late");
            f.risk = 9;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("a".to_string(), {
            let mut g = make_group("a");
            g.children.push(GroupChild::Feature("early".to_string()));
            g
        });
        groups.insert("z".to_string(), {
            let mut g = make_group("z");
            g.children.push(GroupChild::Feature("late".to_string()));
            g
        });

        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("early".to_string())
        );

        features.get_mut("late").unwrap().bumped_now = true;
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("late".to_string()),
            "bump_now must override plan order"
        );
    }

    /// A bump reorders work; it never makes ineligible work eligible.
    #[test]
    fn bump_now_does_not_override_open_dependencies() {
        let mut features = HashMap::new();
        features.insert("blocker".to_string(), make_feature("blocker"));
        features.insert("bumped".to_string(), {
            let mut f = make_feature("bumped");
            f.dependencies = vec!["blocker".to_string()];
            f.bumped_now = true;
            f
        });
        let groups = HashMap::new();
        assert_ne!(
            select_next(&features, &groups, &[], None, 0),
            Some("bumped".to_string()),
            "a bumped feature with an open dependency must not be selected"
        );
    }

    /// Spin detection applies to bumped features too, so a bump cannot pin the
    /// loop to a feature that is making no progress.
    #[test]
    fn bump_now_still_respects_spin_detection() {
        let mut features = HashMap::new();
        features.insert("stuck".to_string(), {
            let mut f = make_feature("stuck");
            f.bumped_now = true;
            f.branch_sha = Some("deadbeef".to_string());
            f
        });
        features.insert("other".to_string(), make_feature("other"));
        let groups = HashMap::new();
        let history = vec![
            sel("stuck", "deadbeef"),
            sel("stuck", "deadbeef"),
            sel("stuck", "deadbeef"),
        ];
        assert_ne!(
            select_next(&features, &groups, &history, None, 0),
            Some("stuck".to_string()),
            "a spinning bumped feature must not be selected"
        );
    }

    /// Every bumped feature goes out in the batch, not just the first.
    ///
    /// This needs *two* bumped features to say anything, and that is the whole
    /// point of it. `select_batch` reads its bumped set off the front of
    /// `ready_ordered` as a prefix, and with only one such feature the prefix
    /// and the plain "take the head" fallback give the same answer — so a
    /// broken prefix computation still returns that one feature and every
    /// single-bump test passes. That was measured, not guessed: replacing the
    /// `take_while` predicate with `false` left the whole workspace suite
    /// green before this test existed. With two bumped features the fallback
    /// returns one and the prefix returns both, which is what `bump-now` on a
    /// pair is asking for.
    #[test]
    fn every_bumped_feature_reaches_the_batch_not_only_the_first() {
        let mut features = HashMap::new();
        features.insert("plain".to_string(), make_feature("plain"));
        for id in ["first", "second"] {
            features.insert(id.to_string(), {
                let mut f = make_feature(id);
                f.bumped_now = true;
                f
            });
        }
        let mut groups = HashMap::new();
        groups.insert("g".to_string(), {
            let mut g = make_group("g");
            for id in ["plain", "first", "second"] {
                g.children.push(GroupChild::Feature(id.to_string()));
            }
            g
        });

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        for id in ["first", "second"] {
            assert!(
                batch.contains(&id.to_string()),
                "`{id}` was bumped and did not reach the batch: {batch:?}"
            );
        }
        assert!(
            !batch.starts_with(&["plain".to_string()]),
            "unbumped work led a batch that had bumped work in it: {batch:?}"
        );
    }

    /// Both selectors must agree on what "bumped and eligible" means; they
    /// disagreed before because the rule was written out twice.
    #[test]
    fn both_selectors_agree_on_bumped_features() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.bumped_now = true;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("g".to_string(), {
            let mut g = make_group("g");
            g.children.push(GroupChild::Feature("a".to_string()));
            g.children.push(GroupChild::Feature("b".to_string()));
            g
        });

        let next = select_next(&features, &groups, &[], None, 0).unwrap();
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(next, "b");
        assert_eq!(
            batch.first(),
            Some(&"b".to_string()),
            "select_batch and select_next must pick the same bumped feature first"
        );
    }

    /// The regression this feature exists for: `bumped_ready` checked feature
    /// dependencies and spin and never asked whether the feature's *group*
    /// was blocked, so `bump-now` scheduled work whose phase had not started.
    ///
    /// Two-phase deliberately. "Not selected" alone cannot tell a working
    /// group check from a feature that was never eligible for some other
    /// reason, so the second half unblocks the group and shows the same
    /// bumped feature going straight to the head of both selectors.
    #[test]
    fn a_bumped_feature_in_a_blocked_group_is_not_selected() {
        let mut features = HashMap::new();
        features.insert("phase1-work".to_string(), make_feature("phase1-work"));
        features.insert("bumped".to_string(), {
            let mut f = make_feature("bumped");
            f.bumped_now = true;
            f
        });

        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![GroupChild::Feature("phase1-work".to_string())];
            g
        });
        groups.insert("g2".to_string(), {
            let mut g = make_group("g2");
            g.depends_on = vec!["g1".to_string()];
            g.children = vec![GroupChild::Feature("bumped".to_string())];
            g
        });

        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("phase1-work".to_string()),
            "a bump must not jump a feature over its own group's dependencies"
        );
        assert!(
            !select_batch(&features, &groups, &[], None, 0, 2).contains(&"bumped".to_string()),
            "select_batch must not offer a bumped feature whose group is blocked"
        );
        assert!(
            bumped_ready(&features, &groups, &[], None, 0).is_empty(),
            "the bumped set itself is where the group check belongs"
        );

        // g1 ships; g2's dependency closes and the bump takes effect.
        features.get_mut("phase1-work").unwrap().status = FeatureStatus::Merged;
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("bumped".to_string()),
            "with the group unblocked the bump is honoured as before"
        );
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 2).first(),
            Some(&"bumped".to_string())
        );
    }

    /// One fixture carrying every way a feature can be ineligible — open
    /// feature dependency, blocked group, spinning, held by another caller —
    /// asked of all three selection entry points at once.
    ///
    /// The point is not any single exclusion (each has its own test above);
    /// it is that the three answer identically, which they only do because
    /// they now share `selectable`. Phase two flips every condition at once
    /// and requires all three to change their minds together.
    ///
    /// One kind per feature, and no kind doubled up: only `bumped` sits in a
    /// group that waits on `g0`, so `dep-open`, `spun` and `held` are each
    /// excluded by their own conjunct of `selectable` and by nothing else.
    /// Blocking all four groups on `g0` is the tempting simplification and it
    /// guts the test: every feature is then ineligible on the group rule, the
    /// assertions hold with the other three conjuncts deleted, and what is
    /// left is `a_bumped_feature_in_a_blocked_group_is_not_selected` written
    /// four times.
    #[test]
    fn every_selector_applies_the_same_eligibility_rule() {
        let mut features = HashMap::new();
        features.insert("gate".to_string(), make_feature("gate"));
        features.insert("blocker".to_string(), make_feature("blocker"));
        for id in ["bumped", "dep-open", "spun", "held"] {
            let mut f = touching(make_feature(id), &[&format!("src/{}.rs", id)]);
            f.parallel_safe = true;
            features.insert(id.to_string(), f);
        }
        features.get_mut("bumped").unwrap().bumped_now = true;
        features.get_mut("dep-open").unwrap().dependencies = vec!["blocker".to_string()];
        features.get_mut("spun").unwrap().branch_sha = Some("sha1".to_string());
        let held = features.get_mut("held").unwrap();
        held.claimed_by = Some("agent-1".to_string());
        held.claimed_at = Some(1_000);

        let mut groups = HashMap::new();
        groups.insert("g0".to_string(), {
            let mut g = make_group("g0");
            g.children = vec![GroupChild::Feature("gate".to_string())];
            g
        });
        // A group each, so that in phase two the three that are not primary
        // are still speculative candidates rather than being skipped as
        // "same group as the primary". Only g1 waits on g0: g2, g3 and g4 are
        // clear from the start, so their features' sole disqualification is
        // the one the fixture gave them.
        for (gid, fid, blocked) in [
            ("g1", "bumped", true),
            ("g2", "dep-open", false),
            ("g3", "spun", false),
            ("g4", "held", false),
        ] {
            groups.insert(gid.to_string(), {
                let mut g = make_group(gid);
                if blocked {
                    g.depends_on = vec!["g0".to_string()];
                }
                g.children = vec![GroupChild::Feature(fid.to_string())];
                g
            });
        }

        let history = vec![
            sel("spun", "sha1"),
            sel("spun", "sha1"),
            sel("spun", "sha1"),
        ];
        let ineligible = ["bumped", "dep-open", "spun", "held"];

        let ordered = ready_ordered(&features, &groups, &history, Some("agent-2"), 1_000);
        let batch = select_batch(&features, &groups, &history, Some("agent-2"), 1_000, 10);
        let next = select_next(&features, &groups, &history, Some("agent-2"), 1_000);
        for id in ineligible {
            assert!(
                !ordered.contains(&id.to_string()),
                "{} is not eligible, so ready_ordered must not list it",
                id
            );
            assert!(
                !batch.contains(&id.to_string()),
                "{} is not eligible, so select_batch must not offer it",
                id
            );
            assert_ne!(next.as_deref(), Some(id), "select_next must refuse {}", id);
        }
        assert!(bumped_ready(&features, &groups, &history, Some("agent-2"), 1_000).is_empty());

        // Every condition lifted at once: g0 ships (unblocking g1), the open
        // dependency closes, `spun` moves to a new sha, and the claim's lease
        // runs out.
        features.get_mut("gate").unwrap().status = FeatureStatus::Merged;
        features.get_mut("blocker").unwrap().status = FeatureStatus::Merged;
        let later = 1_000 + CLAIM_LEASE_SECS;
        let mut history = history;
        history.push(sel("spun", "sha2"));

        let ordered = ready_ordered(&features, &groups, &history, Some("agent-2"), later);
        let batch = select_batch(&features, &groups, &history, Some("agent-2"), later, 10);
        for id in ineligible {
            assert!(
                ordered.contains(&id.to_string()),
                "{} is eligible now, so ready_ordered must list it",
                id
            );
            assert!(
                batch.contains(&id.to_string()),
                "{} is eligible now, so select_batch must offer it",
                id
            );
        }
        assert_eq!(
            select_next(&features, &groups, &history, Some("agent-2"), later),
            Some("bumped".to_string()),
            "and the bumped one leads, in every selector"
        );
        assert_eq!(batch.first(), Some(&"bumped".to_string()));
    }

    /// `select_next` and `select_batch` used to order a group by two different
    /// rules: `plan_score` ranks by risk within a group, while `select_batch`
    /// walked `children` in the order someone typed the `group-add-feature`
    /// commands. Both are live — `tick` goes through `select_batch` — so the
    /// plan handed out one feature and started another.
    ///
    /// The fixture is built so the two rules cannot agree by accident:
    /// `bold` is listed first and is the riskier, `careful` is listed second
    /// and is the safer, and id order matches `children` order rather than
    /// risk order so a lexicographic tie-break would side with the old code.
    #[test]
    fn select_next_and_select_batch_order_a_group_the_same_way() {
        let mut features = HashMap::new();
        features.insert("bold".to_string(), {
            let mut f = make_feature("bold");
            f.risk = 9;
            f
        });
        features.insert("careful".to_string(), {
            let mut f = make_feature("careful");
            f.risk = 1;
            f
        });
        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![
                GroupChild::Feature("bold".to_string()),
                GroupChild::Feature("careful".to_string()),
            ];
            g
        });

        let next = select_next(&features, &groups, &[], None, 0);
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(next, Some("careful".to_string()));
        assert_eq!(
            batch.first(),
            next.as_ref(),
            "both selectors must rank within a group by the one plan order"
        );
    }

    /// `select_next` used to reach the ready set through `ready_features_for`,
    /// which has no `history` and so cannot see spin; only `select_batch`'s
    /// primary walk and the bumped path checked it. Routing every selector
    /// through `selectable` gave `select_next` the check too, and this pins
    /// that on a feature that is *not* bumped — the bumped path already has
    /// `bump_now_still_respects_spin_detection`, and it exercises
    /// `bumped_ready`, not the scored one.
    ///
    /// The second half pins the other side of the same change: `show-ready`
    /// still reads `ready_features_for` and still lists the stuck feature.
    /// The two commands diverge here on purpose, so the divergence gets a
    /// test rather than a discovery.
    #[test]
    fn select_next_refuses_a_spinning_feature_that_was_not_bumped() {
        let mut features = HashMap::new();
        for id in ["spun", "other"] {
            let mut f = make_feature(id);
            f.branch_sha = Some("sha1".to_string());
            // `spun` is the lower id and the lower risk, so plan order puts it
            // first and only the spin check can move it.
            f.risk = if id == "spun" { 1 } else { 9 };
            features.insert(id.to_string(), f);
        }
        let groups = HashMap::new();
        let history = vec![
            sel("spun", "sha1"),
            sel("spun", "sha1"),
            sel("spun", "sha1"),
        ];

        assert_eq!(
            select_next(&features, &groups, &history, None, 0),
            Some("other".to_string()),
            "select_next must skip a spinning feature even though nothing bumped it"
        );
        assert!(
            !ready_ordered(&features, &groups, &history, None, 0).contains(&"spun".to_string()),
            "show-plan's READY NOW reads ready_ordered and must not offer it either"
        );
        assert!(
            ready_features_for(&features, &groups, None, 0).contains(&"spun".to_string()),
            "show-ready reads ready_features_for, spin-blind by design: a stuck \
             feature is exactly what that view is for"
        );
    }

    /// The primary pick is now `ready_ordered`'s head, so it converges with
    /// `select_next` on work the old walk could not reach at all: that walk
    /// only ever pushed a `GroupChild::Feature` of a leaf group, so an
    /// ungrouped feature was something `select-next` handed out and `tick`
    /// refused to start. The widening is intended; this is where it is
    /// stated.
    #[test]
    fn select_batch_primary_matches_select_next_for_ungrouped_work() {
        let mut features = HashMap::new();
        features.insert("loose".to_string(), make_feature("loose"));
        let groups = HashMap::new();

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.first(),
            Some(&"loose".to_string()),
            "an ungrouped feature is startable work, and tick must be able to start it"
        );
        assert_eq!(
            batch.first(),
            select_next(&features, &groups, &[], None, 0).as_ref(),
            "primary is select_next's answer, not a second traversal's"
        );
    }

    /// A feature in a group that also holds a sub-group is the other shape the
    /// old walk could not reach: `sorted_leaf_group_ids` skips such a group, so
    /// the walk never looked inside it.
    #[test]
    fn select_batch_primary_reaches_a_feature_in_a_non_leaf_group() {
        let mut features = HashMap::new();
        features.insert("held-high".to_string(), make_feature("held-high"));

        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), {
            let mut g = make_group("g1");
            g.children = vec![
                GroupChild::Group("gsub".to_string()),
                GroupChild::Feature("held-high".to_string()),
            ];
            g
        });
        groups.insert("gsub".to_string(), make_group("gsub"));
        assert!(
            !sorted_leaf_group_ids(&features, &groups).contains(&"g1"),
            "fixture is only meaningful while g1 is not a leaf group"
        );

        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.first(),
            Some(&"held-high".to_string()),
            "tick must be able to start a feature its group's shape hid from the old walk"
        );
        assert_eq!(
            batch.first(),
            select_next(&features, &groups, &[], None, 0).as_ref()
        );
    }

    // --- The archive, as the selection algorithms see it ---
    //
    // A load leaves an archived record's body on disk and puts a stub in the
    // map instead: the id, the month, and `is_done()`. These pin the contract
    // that makes that safe, at the level where it is decided — none of the
    // functions below were changed for the archive, and the point of these
    // tests is that they did not need to be.

    /// A stub is done, so a dependency on it is closed.
    ///
    /// The alternative design — leave archived ids out of the map altogether —
    /// fails here and fails silently: `features.get(dep)` is `None`,
    /// `is_some_and` is `false`, the dependency never closes, and a plan whose
    /// first phase has shipped reports that there is nothing ready to work on.
    /// One entry per finished id is the price of not having that happen, and
    /// it buys it without any of this file changing.
    #[test]
    fn a_dependency_on_an_archived_feature_is_a_closed_dependency() {
        let mut features = HashMap::new();
        let mut next = make_feature("next");
        next.dependencies = vec!["shipped".to_string()];
        features.insert("next".to_string(), next);
        features.insert(
            "shipped".to_string(),
            Feature::archived_stub("shipped", 1_772_000_000),
        );

        assert!(feature_deps_closed(&features, "next"));
        assert_eq!(
            ready_features(&features, &HashMap::new()),
            vec!["next".to_string()],
            "and the archived feature is not itself offered as work"
        );
    }

    /// An archived group is complete, so nothing that depends on it is
    /// blocked.
    ///
    /// A stub group has no children, which makes `group_complete` vacuously
    /// true of it. That reads like an accident and is not one: a group is only
    /// ever archived once every feature beneath it is done, so there is no
    /// open work an empty child list could be hiding. The failure it avoids is
    /// the same shape as the one above and just as total — every phase that
    /// follows a finished phase blocked, permanently.
    #[test]
    fn an_archived_group_blocks_nothing_that_depends_on_it() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        features.insert("open".to_string(), make_feature("open"));
        let mut live = make_group("e2");
        live.children = vec![GroupChild::Feature("open".to_string())];
        live.depends_on = vec!["e1".to_string()];
        groups.insert("e2".to_string(), live);
        groups.insert("e1".to_string(), Group::archived_stub("e1", 1_772_000_000));

        assert!(group_complete(&features, &groups, "e1"));
        assert!(
            group_blocked(&features, &groups, "e2").is_empty(),
            "got {:?}",
            group_blocked(&features, &groups, "e2")
        );
        assert_eq!(ready_features(&features, &groups), vec!["open".to_string()]);
    }

    /// Two groups, three ready features, in the style the other selector tests
    /// use. `g1` sorts before `g2`, so plan order is deterministic.
    fn two_group_fixture() -> (HashMap<String, Feature>, HashMap<String, Group>) {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for (gid, fids) in [("g1", ["a", "b"]), ("g2", ["c", "d"])] {
            let mut g = make_group(gid);
            for fid in fids {
                features.insert(fid.to_string(), make_feature(fid));
                g.children.push(GroupChild::Feature(fid.to_string()));
            }
            groups.insert(gid.to_string(), g);
        }
        (features, groups)
    }

    /// The property the whole feature is for: the head of the ordering is what
    /// select_next hands out, bump or no bump. If these ever disagree, an agent
    /// reading the list picks something different from what the forge picks.
    #[test]
    fn ready_ordered_head_always_equals_select_next() {
        let (mut features, groups) = two_group_fixture();
        let history: Vec<SelectRecord> = Vec::new();

        let ordered = ready_ordered(&features, &groups, &history, None, 0);
        let picked = select_next(&features, &groups, &history, None, 0);
        assert_eq!(ordered.first().cloned(), picked, "unbumped");

        // Bump the feature that plan order puts last.
        let last = ordered.last().cloned().expect("no ready features");
        features.get_mut(&last).unwrap().bumped_now = true;

        let ordered = ready_ordered(&features, &groups, &history, None, 0);
        let picked = select_next(&features, &groups, &history, None, 0);
        assert_eq!(ordered.first().cloned(), picked, "bumped");
        assert_eq!(
            ordered.first(),
            Some(&last),
            "a bumped feature must lead the list, not sit where plan order left it"
        );
    }

    /// A bump reorders; it must not admit work that is not actually runnable.
    #[test]
    fn a_bumped_feature_with_unmet_dependencies_does_not_jump_the_queue() {
        let (mut features, groups) = two_group_fixture();
        let mut blocked = make_feature("blocked");
        blocked.dependencies = vec!["nonexistent-and-unmet".to_string()];
        blocked.bumped_now = true;
        features.insert("blocked".to_string(), blocked);

        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        assert_ne!(
            ordered.first().map(|s| s.as_str()),
            Some("blocked"),
            "a bump must not override dependency correctness"
        );
    }

    /// With nothing bumped the ordering is plain plan order, so this change is
    /// not a behavioural one for the ordinary case.
    #[test]
    fn ready_ordered_with_no_bumps_is_plan_order() {
        let (features, groups) = two_group_fixture();
        let ordered = ready_ordered(&features, &groups, &[], None, 0);
        let sorted_leaf_ids = sorted_leaf_group_ids(&features, &groups);
        let mut expected: Vec<(String, u32)> = ready_features_for(&features, &groups, None, 0)
            .into_iter()
            .filter_map(|id| plan_score(&features, &groups, &sorted_leaf_ids, &id).map(|s| (id, s)))
            .collect();
        expected.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let expected: Vec<String> = expected.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ordered, expected);
    }

    /// The plan's spine is the *open* phases, so an archived group is not one
    /// of them.
    ///
    /// Two things fall out of that and both are user-visible. `plan-position`
    /// quotes "#k/N" over this list, so counting the archive makes the
    /// denominator grow with every month of history and gives a finished phase
    /// a rank ahead of every live one. And `bump_to_soonest` walks it looking
    /// for somewhere to move a feature to, which must never be a group that
    /// has already shipped.
    ///
    /// A group that has been *reopened* stays in, which is the second half of
    /// the test: clearing the date it was filed under is not what moves its
    /// file, so the membership test has to be completeness as well.
    #[test]
    fn an_archived_group_is_not_part_of_the_plans_spine() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();

        let mut done = make_feature("finished");
        done.status = FeatureStatus::Merged;
        done.archived_at = Some(1_600_000_000);
        features.insert("finished".to_string(), done);
        features.insert("live".to_string(), make_feature("live"));

        let mut old = make_group("a-old");
        old.archived_at = Some(1_600_000_000);
        old.children
            .push(GroupChild::Feature("finished".to_string()));
        groups.insert("a-old".to_string(), old);
        let mut now = make_group("b-now");
        now.children.push(GroupChild::Feature("live".to_string()));
        groups.insert("b-now".to_string(), now);

        assert_eq!(
            sorted_leaf_group_ids(&features, &groups),
            vec!["b-now"],
            "an archived group is history, not shape"
        );
        let position = group_position(&features, &groups, "live").expect("live is in a group");
        assert!(
            position.contains("(#1/1)"),
            "the count a human is shown must be of open phases: {}",
            position
        );

        // Reopen the feature and the group is a phase again, date or no date.
        features.get_mut("finished").unwrap().status = FeatureStatus::Proposed;
        assert_eq!(
            sorted_leaf_group_ids(&features, &groups),
            vec!["a-old", "b-now"],
            "a group that is no longer complete is back in the plan"
        );
    }

    /// Plan order is `group_index * 10 + risk`. Held in a u8 that arithmetic
    /// saturated at 255, so from the 26th leaf group onward every feature tied
    /// and risk stopped discriminating.
    #[test]
    fn plan_order_does_not_saturate_past_twenty_five_groups() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for i in 0..30 {
            let fid = format!("f{:02}", i);
            features.insert(fid.clone(), {
                let mut f = make_feature(&fid);
                f.risk = 5;
                f
            });
            let gid = format!("g{:02}", i);
            groups.insert(gid.clone(), {
                let mut g = make_group(&gid);
                g.children.push(GroupChild::Feature(fid));
                g
            });
        }
        let ids = sorted_leaf_group_ids(&features, &groups);
        let s26 = plan_score(&features, &groups, &ids, "f26").unwrap();
        let s29 = plan_score(&features, &groups, &ids, "f29").unwrap();
        assert!(
            s26 < s29,
            "scores must keep separating past group 25: {} vs {}",
            s26,
            s29
        );
        assert_eq!(
            select_next(&features, &groups, &[], None, 0),
            Some("f00".to_string())
        );
    }

    #[test]
    fn ready_features_test() {
        let mut features = HashMap::new();
        let groups = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.dependencies = vec!["a".to_string()];
            f
        });
        assert_eq!(ready_features(&features, &groups), vec!["a"]);
    }

    /// `ready_features` itself must stay claim-blind (it backs plain existence
    /// checks elsewhere); `ready_features_for` is what `show-ready` uses to
    /// hide work someone else currently holds.
    #[test]
    fn ready_features_for_hides_a_claim_held_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let groups = HashMap::new();

        assert_eq!(
            ready_features(&features, &groups),
            vec!["a"],
            "the claim-blind query must still see it"
        );
        assert!(ready_features_for(&features, &groups, Some("agent-2"), 1_000).is_empty());
        assert_eq!(
            ready_features_for(&features, &groups, Some("agent-1"), 1_000),
            vec!["a"]
        );
    }

    #[test]
    fn check_merge_ready_test() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a", false, &[], &[]).is_empty());
    }

    #[test]
    fn check_merge_ready_acceptance_criteria_empty() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"acceptance-criteria-empty"));
    }

    #[test]
    fn check_merge_ready_branch_behind() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.branch_behind = true;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"branch-behind"));
    }

    #[test]
    fn check_merge_ready_ci_stale() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        // Rebase landed a new commit; CI's verdict is still against the old one.
        f.branch_sha = Some("def".to_string());
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"ci-stale"));
    }

    #[test]
    fn check_merge_ready_ci_not_stale_when_shas_match() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(!reasons.contains(&"ci-stale"));
    }

    /// `ci-results-keyed-by-config` AC2/AC5: once `required_checks` is
    /// non-empty, the legacy implicit-check reasons (`checks-not-green`,
    /// `ci-stale`) are no longer emitted at all — a project that has opted
    /// into named steps is gated purely on those. Forced false here
    /// specifically so the test can tell "ignored" from "happened to already
    /// be satisfied": if the named-step path still consulted this field, a
    /// false value here would leak a `checks-not-green` into the result.
    #[test]
    fn required_checks_non_empty_stops_gating_on_the_legacy_implicit_check() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        // The legacy field says "not green" — if it still gated, this would
        // block. It must not: once named steps are configured, this field is
        // not consulted at all.
        f.ci_checks_green = false;
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string()];
        let steps_at = vec![(
            "ci".to_string(),
            Some("abc".to_string()),
            crate::types::StepConclusion::Success,
        )];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(
            !reasons.contains(&"checks-not-green"),
            "the legacy field must be ignored once required_checks is set: {reasons:?}"
        );
    }

    /// The other half: a required step with no matching result — because
    /// nothing ever ran it, or because the only result on file belongs to a
    /// different (sha, workflow, image) key than `steps_at` was looked up
    /// under — blocks the merge by name.
    #[test]
    fn required_checks_missing_result_blocks_with_a_named_reason() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string(), "lint".to_string()];
        // Only "ci" has a result; "lint" has none at all.
        let steps_at = vec![(
            "ci".to_string(),
            Some("abc".to_string()),
            crate::types::StepConclusion::Success,
        )];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(reasons.contains(&"required-check-missing"));
    }

    /// And the satisfied case: every required step has a matching-key,
    /// successful result, so this reason is absent — the same fixture that
    /// blocks above, completed.
    #[test]
    fn required_checks_all_satisfied_blocks_nothing() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let required = vec!["ci".to_string(), "lint".to_string()];
        let steps_at = vec![
            (
                "ci".to_string(),
                Some("abc".to_string()),
                crate::types::StepConclusion::Success,
            ),
            (
                "lint".to_string(),
                Some("abc".to_string()),
                crate::types::StepConclusion::Success,
            ),
        ];
        let reasons = check_merge_ready(&features, "a", false, &required, &steps_at);
        assert!(!reasons.contains(&"required-check-missing"));
        assert!(reasons.is_empty());
    }

    #[test]
    fn check_merge_ready_ci_never_run_emits_no_ci_stale() {
        // ci_head_sha still None: CI has simply never run. That must surface
        // as "checks-not-green" only — not an extra, redundant "ci-stale".
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.ci_checks_green = false;
        f.ci_head_sha = None;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"checks-not-green"));
        assert!(!reasons.contains(&"ci-stale"));
    }

    #[test]
    fn check_merge_ready_ci_stale_combines_with_other_reasons() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.branch_sha = Some("def".to_string());
        f.branch_behind = true;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert!(reasons.contains(&"ci-stale"));
        assert!(reasons.contains(&"branch-behind"));
    }

    /// Criterion 3 (the regression guard): unknown evidence — 0 collected,
    /// which is what every one of the plan's 70 features report today —
    /// blocks nothing while `require_test_evidence` is `false`, with no
    /// change to that feature's own configuration.
    #[test]
    fn check_merge_ready_zero_collected_does_not_block_by_default() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        assert_eq!(f.ci_tests_collected, 0, "the case every real feature is in");
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a", false, &[], &[]).is_empty());
    }

    /// Criterion 4, and the hazard the feature is named for:
    /// `ci_command='true'` reports green with no evidence
    /// (`ci_tests_collected == 0`), and `require_test_evidence: true` is what
    /// closes that — a reason naming the missing report, not the feature.
    #[test]
    fn check_merge_ready_blocks_unknown_evidence_when_required() {
        let mut features = HashMap::new();
        let f = make_merge_ready_feature("a");
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(reasons.contains(&"ci-report-missing"), "got: {:?}", reasons);
    }

    /// A real, reported count — the CI command actually wrote
    /// `FORGECTL_CI_REPORT` — satisfies `require_test_evidence`: the reason is
    /// about *unknown* evidence, not about a bare number being small.
    #[test]
    fn check_merge_ready_reported_evidence_satisfies_the_requirement() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.ci_tests_collected = 12;
        f.ci_tests_executed = 12;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", true, &[], &[]);
        assert!(
            !reasons.contains(&"ci-report-missing"),
            "got: {:?}",
            reasons
        );
    }

    #[test]
    fn select_batch_returns_primary_and_speculative() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut a = touching(make_feature("a"), &["src/a.rs"]);
        a.parallel_safe = false;
        let mut b = touching(make_feature("b"), &["src/b.rs"]);
        b.parallel_safe = true;
        let mut c = touching(make_feature("c"), &["src/c.rs"]);
        c.parallel_safe = true;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), b);
        features.insert("c".to_string(), c);
        let mut g1 = make_group("p1");
        g1.children = vec![GroupChild::Feature("a".to_string())];
        let mut g2 = make_group("p2");
        g2.children = vec![
            GroupChild::Feature("b".to_string()),
            GroupChild::Feature("c".to_string()),
        ];
        groups.insert("p1".to_string(), g1);
        groups.insert("p2".to_string(), g2);
        let batch = select_batch(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0], "a");
    }

    /// One feature per group, in the argument's order: `sorted_leaf_group_ids`
    /// sorts by group id and these are `g0`, `g1`, … so plan order is the
    /// order written here. The first entry is the primary and is not
    /// `parallel_safe`; every later one is, so the only rule left that can
    /// keep a candidate out is the touchpoint comparison under test.
    fn wave(specs: &[(&str, &[&str])]) -> (HashMap<String, Feature>, HashMap<String, Group>) {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for (i, (id, paths)) in specs.iter().enumerate() {
            let mut f = touching(make_feature(id), paths);
            f.parallel_safe = i > 0;
            features.insert((*id).to_string(), f);
            let gid = format!("g{}", i);
            let mut g = make_group(&gid);
            g.children = vec![GroupChild::Feature((*id).to_string())];
            groups.insert(gid, g);
        }
        (features, groups)
    }

    /// The reproduction, from the plan on 2026-08-24: two ready features that
    /// both edit `src/lib.rs` were offered as one wave, and only a
    /// hand-written dependency edge kept them apart.
    ///
    /// Two phases. Phase one requires the collision refused *and named*;
    /// phase two moves the same candidate to a file of its own and requires
    /// it back in the wave — so a pass cannot mean the candidate was never
    /// schedulable in the first place.
    #[test]
    fn select_batch_refuses_a_candidate_that_shares_a_file_with_the_primary() {
        let (mut features, groups) = wave(&[
            ("primary", &["src/lib.rs"]),
            ("collider", &["src/lib.rs"]),
            ("clear", &["docs/x.md"]),
        ]);

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "clear".to_string()],
            "the shared file costs collider its slot, and only its slot"
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "collider".to_string(),
                reason: SkipReason::Overlap {
                    with: "primary".to_string(),
                    paths: vec!["src/lib.rs".to_string()],
                },
            }],
            "and the refusal names the path rather than happening silently"
        );
        assert_eq!(
            batch.skipped[0].to_string(),
            "collider: touchpoints overlap primary at src/lib.rs"
        );

        // Phase two: one declaration changed, nothing else.
        features.get_mut("collider").unwrap().expected_touchpoints = vec!["src/other.rs".into()];
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec![
                "primary".to_string(),
                "collider".to_string(),
                "clear".to_string()
            ],
            "with the overlap gone the same candidate fills the same slot"
        );
        assert!(batch.skipped.is_empty(), "and nothing is refused");
    }

    /// A touchpoint is a path prefix, so the directory and a file under it are
    /// the same territory whichever side declared the broader one. The third
    /// feature is the guard against a bare `starts_with`: `commands-extra` is
    /// not inside `commands`.
    #[test]
    fn select_batch_treats_a_directory_touchpoint_as_covering_files_under_it() {
        let (features, groups) = wave(&[
            ("primary", &["claude-plugin/forgectl/commands"]),
            ("under", &["claude-plugin/forgectl/commands/next.md"]),
            ("sibling", &["claude-plugin/forgectl/commands-extra/x.md"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "sibling".to_string()]
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "under".to_string(),
                reason: SkipReason::Overlap {
                    with: "primary".to_string(),
                    paths: vec!["claude-plugin/forgectl/commands/next.md".to_string()],
                },
            }],
            "the narrower path is the shared one, and it is what gets reported"
        );

        // The other way round: the candidate holds the directory.
        let (features, groups) = wave(&[
            ("primary", &["claude-plugin/forgectl/commands/next.md"]),
            ("over", &["claude-plugin/forgectl/commands/"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.picks, vec!["primary".to_string()]);
        assert_eq!(
            batch.skipped[0].reason,
            SkipReason::Overlap {
                with: "primary".to_string(),
                paths: vec!["claude-plugin/forgectl/commands/next.md".to_string()],
            },
            "containment counts in both directions, trailing slash and all"
        );
    }

    /// Empty is not disjoint. `add-feature` writes an empty
    /// `expected_touchpoints` whenever nobody passes `--touchpoints`, so
    /// reading that as "conflicts with nothing" would hand out the widest
    /// parallelism on the least evidence.
    #[test]
    fn select_batch_never_offers_a_candidate_that_declares_no_files() {
        let (mut features, groups) =
            wave(&[("primary", &["src/lib.rs"]), ("blind", &["docs/x.md"])]);
        features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .clear();

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string()],
            "nothing shows blind disjoint from the wave, so it does not join it"
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "blind".to_string(),
                reason: SkipReason::Blind,
            }]
        );
        assert!(
            batch.skipped[0]
                .to_string()
                .contains("no expected_touchpoints"),
            "the exclusion says why: {}",
            batch.skipped[0]
        );

        // Declare something disjoint and the same feature is offered.
        features.get_mut("blind").unwrap().expected_touchpoints = vec!["docs/x.md".into()];
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "blind".to_string()]
        );
    }

    /// The same policy applied to the head of the wave. A blind primary is
    /// still the primary — plan order owns that pick — but nothing can be
    /// shown disjoint from it, so no speculative slot is filled beside it.
    #[test]
    fn a_primary_that_declares_no_files_gets_no_speculative_company() {
        let (mut features, groups) =
            wave(&[("primary", &["src/lib.rs"]), ("other", &["docs/x.md"])]);
        features
            .get_mut("primary")
            .unwrap()
            .expected_touchpoints
            .clear();

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string()],
            "the primary is untouched by this rule; what runs beside it is not"
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "other".to_string(),
                reason: SkipReason::BlindNeighbour {
                    with: "primary".to_string(),
                },
            }]
        );
    }

    /// Disjoint work is not penalised: every slot the caller asked for still
    /// gets filled, and raising the bound reaches the fourth feature.
    #[test]
    fn select_batch_fills_every_speculative_slot_when_the_files_are_disjoint() {
        let (features, groups) = wave(&[
            ("primary", &["src/a.rs"]),
            ("one", &["src/b.rs"]),
            ("two", &["src/c.rs"]),
            ("three", &["src/d.rs"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "one".to_string(), "two".to_string()],
            "two speculative slots asked for, two filled"
        );
        assert!(
            batch.skipped.is_empty(),
            "nothing overlaps, so nothing is refused: {:?}",
            batch.skipped
        );
        assert_eq!(
            select_batch(&features, &groups, &[], None, 0, 3).len(),
            4,
            "and a wider bound reaches the fourth"
        );
    }

    /// The documented hole, pinned so the docs cannot drift off it.
    ///
    /// `docs/architecture.md` and both plugin files now state that the head of
    /// the wave is ungated and that a `bump-now` head can be several features
    /// sharing a file. That is a claim about behaviour, so it gets a test: the
    /// head is built from `ordered[..bumped_count]` before the loop that
    /// compares touchpoints, so both bumped features come back and neither is
    /// recorded as a skip. If someone ever does gate the head, this test fails
    /// and points at the three prose sites that have to change with it.
    #[test]
    fn two_bumped_features_sharing_a_file_are_both_still_handed_out() {
        let (mut features, groups) = wave(&[("one", &["src/lib.rs"]), ("two", &["src/lib.rs"])]);
        for id in ["one", "two"] {
            features.get_mut(id).unwrap().bumped_now = true;
        }

        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["one".to_string(), "two".to_string()],
            "a bumped head is not filtered on touchpoints, shared file and all"
        );
        assert!(
            batch.skipped.is_empty(),
            "and nothing is reported as skipped, so there is no SKIP line either: {:?}",
            batch.skipped
        );

        // Un-bump the second and the same pair is separated, which is what
        // makes the first half of this test a statement about `bumped_now`
        // rather than about the two declarations.
        features.get_mut("two").unwrap().bumped_now = false;
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(batch.picks, vec!["one".to_string()]);
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "two".to_string(),
                reason: SkipReason::Overlap {
                    with: "one".to_string(),
                    paths: vec!["src/lib.rs".to_string()],
                },
            }],
            "as a speculative candidate the very same feature loses the slot"
        );
    }

    /// Pairwise, not star-shaped: a candidate is compared against every pick
    /// already in the wave, so two speculative picks cannot collide with each
    /// other while each stays clear of the primary.
    #[test]
    fn select_batch_compares_a_candidate_against_the_picks_it_already_accepted() {
        let (features, groups) = wave(&[
            ("primary", &["src/p.rs"]),
            ("first", &["src/shared.rs"]),
            ("second", &["src/shared.rs"]),
        ]);
        let batch = select_batch_with_skips(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            batch.picks,
            vec!["primary".to_string(), "first".to_string()]
        );
        assert_eq!(
            batch.skipped,
            vec![SpeculativeSkip {
                feature_id: "second".to_string(),
                reason: SkipReason::Overlap {
                    with: "first".to_string(),
                    paths: vec!["src/shared.rs".to_string()],
                },
            }],
            "the collision is with the accepted speculative pick, and is named as such"
        );
    }

    /// The reproduction from `wave-width-invisible`'s problem statement: nine
    /// of ten ready features are `parallel_safe = false` — the default
    /// `add-feature` leaves every feature with — so the wave is exactly one
    /// wide and [`SpeculativeSkip`] (touchpoint-only) says nothing about any
    /// of them. `select_batch_explain` is what names the real reason, nine
    /// times over.
    #[test]
    fn explain_names_not_parallel_safe_nine_times_over() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        for i in 0..10 {
            let id = format!("f{}", i);
            let mut f = touching(make_feature(&id), &[format!("src/{}.rs", id).as_str()]);
            f.parallel_safe = false;
            features.insert(id.clone(), f);
            let gid = format!("g{}", i);
            let mut g = make_group(&gid);
            g.children = vec![GroupChild::Feature(id.clone())];
            groups.insert(gid, g);
        }

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(
            explanation.picks,
            vec!["f0".to_string()],
            "nothing here is parallel_safe, so the wave never widens past the primary"
        );
        assert_eq!(explanation.skipped.len(), 9);
        let not_parallel_safe = explanation
            .skipped
            .iter()
            .filter(|s| matches!(s.reason, ExplainReason::NotParallelSafe))
            .count();
        assert_eq!(
            not_parallel_safe, 9,
            "every one of the nine left out is left out for the same reason: {:?}",
            explanation.skipped
        );
        assert_eq!(explanation.skipped[0].reason.explain(), "not parallel-safe");

        let (cause, count) = dominant_skip_cause(&explanation.skipped)
            .expect("nine identical reasons is a dominant cause");
        assert_eq!(cause, "not parallel-safe");
        assert_eq!(count, 9);
    }

    /// A candidate that is `parallel_safe` but sits in the primary's own
    /// group never reaches the touchpoint test — plan order already decided
    /// between the two — and `select_batch_with_skips` says nothing about it.
    /// `select_batch_explain` names it as `SameGroup`.
    #[test]
    fn explain_names_same_group_for_a_parallel_safe_sibling() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut primary = touching(make_feature("primary"), &["src/a.rs"]);
        primary.risk = 1;
        let mut sibling = touching(make_feature("sibling"), &["src/b.rs"]);
        sibling.risk = 2;
        sibling.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("sibling".to_string(), sibling);
        let mut g = make_group("g0");
        g.children = vec![
            GroupChild::Feature("primary".to_string()),
            GroupChild::Feature("sibling".to_string()),
        ];
        groups.insert("g0".to_string(), g);

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "sibling".to_string(),
                reason: ExplainReason::SameGroup {
                    primary: "g0".to_string(),
                },
            }],
            "parallel_safe alone does not earn a slot inside the primary's own group"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "same group as the primary (g0)"
        );
    }

    /// A candidate held by another caller never reaches `ready_ordered`
    /// (`selectable` drops it), so [`select_batch_with_skips`] never sees it
    /// at all. `select_batch_explain` widens the pool to `ready_features` —
    /// dependency-ready, claim-blind — precisely so a claimed feature is
    /// named rather than silently absent from the accounting.
    #[test]
    fn explain_names_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut taken = touching(make_feature("taken"), &["src/b.rs"]);
        taken.parallel_safe = true;
        taken.claimed_by = Some("agent-x".to_string());
        taken.claimed_at = Some(0);
        features.insert("primary".to_string(), primary);
        features.insert("taken".to_string(), taken);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("taken".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);

        // Claim-blind: `taken` never shows up as ready for this caller at all.
        assert_eq!(
            ready_ordered(&features, &groups, &[], Some("agent-y"), 1_000),
            vec!["primary".to_string()]
        );

        let explanation = select_batch_explain(&features, &groups, &[], Some("agent-y"), 1_000, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "taken".to_string(),
                reason: ExplainReason::Claimed {
                    by: "agent-x".to_string(),
                },
            }]
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "claimed by agent-x"
        );
    }

    /// A candidate that clears `parallel_safe` and the same-group test still
    /// loses on files: it reaches [`select_batch_with_skips`]'s touchpoint
    /// check, which records it as [`SkipReason::Overlap`], and
    /// `select_batch_explain` has to wrap that same record as
    /// `ExplainReason::Touchpoint` rather than falling through to some other
    /// arm. Every other `select_batch_explain` test above builds a candidate
    /// that never reaches the touchpoint test at all (not parallel-safe, same
    /// group, claimed) — none of them can tell the `Touchpoint` arm from a
    /// version that never took it. Proven: stubbing that arm's condition to
    /// `false` made the candidate fall through to `WaveFull` instead, and
    /// this test's `assert_eq!` on `explanation.skipped` then failed —
    /// `cargo test --workspace explain_names_touchpoint_for_a_parallel_safe_different_group_conflict`.
    #[test]
    fn explain_names_touchpoint_for_a_parallel_safe_different_group_conflict() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut conflict = touching(make_feature("conflict"), &["src/a.rs"]);
        conflict.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("conflict".to_string(), conflict);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("conflict".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);

        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 2);
        assert_eq!(explanation.picks, vec!["primary".to_string()]);
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "conflict".to_string(),
                reason: ExplainReason::Touchpoint(SkipReason::Overlap {
                    with: "primary".to_string(),
                    paths: vec!["src/a.rs".to_string()],
                }),
            }],
            "parallel-safe and a different group still loses on the shared touchpoint,\
             and the reason must come through as Touchpoint, not NotParallelSafe/SameGroup/WaveFull"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "touchpoints overlap primary at src/a.rs"
        );
    }

    /// A candidate that clears every other test — parallel-safe, a different
    /// group, declared touchpoints that do not collide with anything already
    /// accepted — can still miss the wave because `max_speculative` filled up
    /// before plan order reached it. `select_batch_with_skips` never looks at
    /// such a candidate at all (its loop breaks first), so it is absent from
    /// `skipped` too; `WaveFull` is `select_batch_explain`'s name for that
    /// silence. Proven: replacing that arm's `WaveFull` with a different
    /// reason made this test's `assert_eq!` on `explanation.skipped` fail —
    /// `cargo test --workspace explain_names_wave_full_for_a_candidate_the_speculative_loop_never_reached`.
    #[test]
    fn explain_names_wave_full_for_a_candidate_the_speculative_loop_never_reached() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let primary = touching(make_feature("primary"), &["src/a.rs"]);
        let mut admitted = touching(make_feature("admitted"), &["src/b.rs"]);
        admitted.parallel_safe = true;
        let mut crowded_out = touching(make_feature("crowded-out"), &["src/c.rs"]);
        crowded_out.parallel_safe = true;
        features.insert("primary".to_string(), primary);
        features.insert("admitted".to_string(), admitted);
        features.insert("crowded-out".to_string(), crowded_out);
        let mut g0 = make_group("g0");
        g0.children = vec![GroupChild::Feature("primary".to_string())];
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("admitted".to_string())];
        let mut g2 = make_group("g2");
        g2.children = vec![GroupChild::Feature("crowded-out".to_string())];
        groups.insert("g0".to_string(), g0);
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);

        // max_speculative = 1: the primary plus exactly one speculative slot.
        // `admitted` fills it; the loop then breaks (`result.len() >
        // max_speculative`) before it ever inspects `crowded-out`, even
        // though `crowded-out` would have passed every test `admitted` did.
        let explanation = select_batch_explain(&features, &groups, &[], None, 0, 1);
        assert_eq!(
            explanation.picks,
            vec!["primary".to_string(), "admitted".to_string()],
            "one speculative slot, filled by the first eligible candidate in plan order"
        );
        assert_eq!(
            explanation.skipped,
            vec![ExplainedSkip {
                feature_id: "crowded-out".to_string(),
                reason: ExplainReason::WaveFull,
            }],
            "crowded-out fails no test of its own; the wave was simply full by the time \
             plan order reached it, and that has to be named as WaveFull rather than \
             silently absent or misattributed to NotParallelSafe/SameGroup/Touchpoint"
        );
        assert_eq!(
            explanation.skipped[0].reason.explain(),
            "max_speculative was already filled before plan order reached it"
        );
    }

    /// `select_batch` and `check-clean` answer off one rule.
    ///
    /// `forgectl::features_claiming` — what `check-clean` and `tree-status`
    /// render a dirty path with — is a one-line forward to
    /// [`features_claiming`] here, and both it and [`shared_touchpoints`] test
    /// containment with [`touchpoint_covers`]. This pins the consequence: the
    /// path attribution that names both features and the scheduler refusal
    /// that separates them agree about the same directory-vs-file pair. A
    /// second matcher that dropped prefix awareness would break one half of
    /// this while leaving the other green.
    #[test]
    fn the_wave_check_and_the_dirty_path_attribution_use_the_same_rule() {
        let (features, groups) = wave(&[
            ("primary", &["claude-plugin/forgectl/commands"]),
            ("under", &["claude-plugin/forgectl/commands/next.md"]),
        ]);
        assert_eq!(
            features_claiming(&features, "claude-plugin/forgectl/commands/next.md"),
            vec!["primary".to_string(), "under".to_string()],
            "check-clean attributes that file to both features"
        );
        assert!(
            !select_batch(&features, &groups, &[], None, 0, 2).contains(&"under".to_string()),
            "so the scheduler must not put both in one wave"
        );
        assert_eq!(
            features_claiming(&features, "claude-plugin/forgectl/commands-extra/x.md"),
            Vec::<String>::new(),
            "and neither rule treats a sibling directory as covered"
        );
    }

    /// The containment rule itself, without a scheduler around it. The last
    /// two cases are what a plain `starts_with` would get wrong.
    #[test]
    fn a_touchpoint_covers_itself_and_what_sits_under_it() {
        assert!(touchpoint_covers("src/lib.rs", "src/lib.rs"), "exact match");
        assert!(
            touchpoint_covers("crates/core", "crates/core/src/dag.rs"),
            "a directory covers a file under it"
        );
        assert!(
            touchpoint_covers("crates/core/", "crates/core/src/dag.rs"),
            "a trailing slash on the declaration means the same thing"
        );
        assert!(
            !touchpoint_covers("crates/core/src/dag.rs", "crates/core"),
            "and not the other way round: a file does not cover its directory"
        );
        assert!(
            !touchpoint_covers("crates/core", "crates/core-extra/lib.rs"),
            "a sibling whose name merely starts the same is not covered"
        );
    }

    /// [`shared_touchpoints`] answers with the paths, so a caller can name
    /// them; and it answers the same whichever feature is `a`.
    #[test]
    fn shared_touchpoints_reports_the_narrower_path_from_either_side() {
        let broad = touching(make_feature("broad"), &["crates/core", "docs/"]);
        let narrow = touching(
            make_feature("narrow"),
            &["crates/core/src/dag.rs", "src/lib.rs"],
        );
        assert_eq!(
            shared_touchpoints(&broad, &narrow),
            vec!["crates/core/src/dag.rs".to_string()],
            "the file under the declared directory is the shared thing"
        );
        assert_eq!(
            shared_touchpoints(&narrow, &broad),
            shared_touchpoints(&broad, &narrow),
            "and the order of the arguments does not change the answer"
        );
        let elsewhere = touching(make_feature("elsewhere"), &["crates/core-extra/lib.rs"]);
        assert_eq!(
            shared_touchpoints(&broad, &elsewhere),
            Vec::<String>::new(),
            "a sibling directory is not shared territory"
        );
        assert_eq!(
            shared_touchpoints(&broad, &make_feature("blind")),
            Vec::<String>::new(),
            "an undeclared feature shares nothing, which is why an empty answer here is not a pass"
        );
    }

    #[test]
    fn select_batch_skips_spinning() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut a = make_feature("a");
        a.parallel_safe = true;
        a.branch_sha = Some("sha1".to_string());
        features.insert("a".to_string(), a);
        let mut g1 = make_group("p1");
        g1.children = vec![GroupChild::Feature("a".to_string())];
        groups.insert("p1".to_string(), g1);
        let history: Vec<SelectRecord> = (0..3)
            .map(|i| SelectRecord {
                feature_id: "a".to_string(),
                branch_sha: "sha1".to_string(),
                timestamp: i,
            })
            .collect();
        let batch = select_batch(&features, &groups, &history, None, 0, 2);
        assert!(batch.is_empty());
    }

    // --- Group nesting (new coverage: no equivalent existed for Phase/Release) ---

    #[test]
    fn group_complete_recurses_through_nested_groups() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.status = crate::model::FeatureStatus::Merged;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), make_feature("b"));

        let mut groups = HashMap::new();
        let mut leaf1 = make_group("leaf1");
        leaf1.children = vec![GroupChild::Feature("a".to_string())];
        let mut leaf2 = make_group("leaf2");
        leaf2.children = vec![GroupChild::Feature("b".to_string())];
        let mut top = make_group("top");
        top.children = vec![
            GroupChild::Group("leaf1".to_string()),
            GroupChild::Group("leaf2".to_string()),
        ];
        groups.insert("leaf1".to_string(), leaf1);
        groups.insert("leaf2".to_string(), leaf2);
        groups.insert("top".to_string(), top);

        // leaf1 done (a merged), leaf2 not done (b proposed) => top not done
        assert!(group_complete(&features, &groups, "leaf1"));
        assert!(!group_complete(&features, &groups, "leaf2"));
        assert!(!group_complete(&features, &groups, "top"));

        // finish b => leaf2 done => top done
        features.get_mut("b").unwrap().status = crate::model::FeatureStatus::Wontfix;
        assert!(group_complete(&features, &groups, "leaf2"));
        assert!(group_complete(&features, &groups, "top"));
    }

    #[test]
    fn completion_rule_any_child_done() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut b = make_feature("b");
        b.status = crate::model::FeatureStatus::Merged;
        features.insert("b".to_string(), b);

        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::AnyChildDone;
        g.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
        ];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        // zero children: AnyChildDone has nothing to be done, unlike AllChildrenDone's vacuous true
        let mut empty = make_group("empty");
        empty.completion = CompletionRule::AnyChildDone;
        groups.insert("empty".to_string(), empty);
        assert!(!group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn completion_rule_n_of_m() {
        let mut features = HashMap::new();
        for (id, done) in [("a", true), ("b", true), ("c", false)] {
            let mut f = make_feature(id);
            if done {
                f.status = crate::model::FeatureStatus::Merged;
            }
            features.insert(id.to_string(), f);
        }
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::NOfM(2);
        g.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
            GroupChild::Feature("c".to_string()),
        ];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        groups.get_mut("g").unwrap().completion = CompletionRule::NOfM(3);
        assert!(!group_complete(&features, &groups, "g"));
    }

    #[test]
    fn completion_rule_all_children_done_vacuous_for_empty() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        groups.insert("empty".to_string(), make_group("empty"));
        assert!(group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn group_complete_four_levels_deep() {
        let mut features = HashMap::new();
        features.insert("leaf".to_string(), make_feature("leaf"));
        let mut groups = HashMap::new();
        let mut g1 = make_group("g1");
        g1.children = vec![GroupChild::Feature("leaf".to_string())];
        let mut g2 = make_group("g2");
        g2.children = vec![GroupChild::Group("g1".to_string())];
        let mut g3 = make_group("g3");
        g3.children = vec![GroupChild::Group("g2".to_string())];
        let mut g4 = make_group("g4");
        g4.children = vec![GroupChild::Group("g3".to_string())];
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);
        groups.insert("g3".to_string(), g3);
        groups.insert("g4".to_string(), g4);

        assert!(!group_complete(&features, &groups, "g4"));
        features.get_mut("leaf").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "g1"));
        assert!(group_complete(&features, &groups, "g2"));
        assert!(group_complete(&features, &groups, "g3"));
        assert!(group_complete(&features, &groups, "g4"));
    }

    #[test]
    fn group_complete_asymmetric_depth_branches_independent() {
        let mut features = HashMap::new();
        features.insert("shallow".to_string(), make_feature("shallow"));
        features.insert("deep".to_string(), make_feature("deep"));
        let mut groups = HashMap::new();
        let mut shallow = make_group("shallow_leaf");
        shallow.children = vec![GroupChild::Feature("shallow".to_string())];
        let mut deep_leaf = make_group("deep_leaf");
        deep_leaf.children = vec![GroupChild::Feature("deep".to_string())];
        let mut deep_mid = make_group("deep_mid");
        deep_mid.children = vec![GroupChild::Group("deep_leaf".to_string())];
        let mut root = make_group("root");
        root.children = vec![
            GroupChild::Group("shallow_leaf".to_string()),
            GroupChild::Group("deep_mid".to_string()),
        ];
        groups.insert("shallow_leaf".to_string(), shallow);
        groups.insert("deep_leaf".to_string(), deep_leaf);
        groups.insert("deep_mid".to_string(), deep_mid);
        groups.insert("root".to_string(), root);

        features.get_mut("shallow").unwrap().status = crate::model::FeatureStatus::Merged;
        // shallow branch complete, deep branch not => root not complete
        assert!(group_complete(&features, &groups, "shallow_leaf"));
        assert!(!group_complete(&features, &groups, "deep_mid"));
        assert!(!group_complete(&features, &groups, "root"));

        features.get_mut("deep").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "root"));
    }

    #[test]
    fn group_depends_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        groups.insert("a".to_string(), make_group("a"));
        groups.insert("b".to_string(), make_group("b"));
        groups.insert("c".to_string(), {
            let mut g = make_group("c");
            g.depends_on = vec!["b".to_string()];
            g
        });
        // mirrors dag.rs's has_cycle_test: c already depends on b.
        assert!(!has_group_depends_cycle(&groups, "a", "b")); // a->b would not cycle back
        assert!(!has_group_depends_cycle(&groups, "a", "c")); // a->c->b, no path back to a
        assert!(has_group_depends_cycle(&groups, "a", "a")); // self
        assert!(has_group_depends_cycle(&groups, "b", "c")); // b->c->b would cycle
    }

    #[test]
    fn group_containment_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        let mut a = make_group("a");
        a.children = vec![GroupChild::Group("b".to_string())];
        let b = make_group("b");
        groups.insert("a".to_string(), a.clone());
        groups.insert("b".to_string(), b);
        // a contains b; does a contain a (direct self)?
        assert!(has_group_containment_cycle(&groups, "a", "a"));
        // does b transitively contain a, if we point b -> a?
        groups.get_mut("b").unwrap().children = vec![GroupChild::Group("a".to_string())];
        assert!(has_group_containment_cycle(&groups, "a", "b"));
        a.children = vec![];
        groups.insert("a".to_string(), a);
        groups.get_mut("b").unwrap().children = vec![];
        assert!(!has_group_containment_cycle(&groups, "a", "b"));
    }

    #[test]
    fn audit_groups_catches_dangling_group_child() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.children = vec![GroupChild::Group("missing".to_string())];
        groups.insert("g".to_string(), g);
        let issues = audit_groups(&features, &groups);
        assert!(issues.iter().any(|i| i.contains("missing group 'missing'")));
    }

    #[test]
    fn group_position_and_bump_to_soonest_at_three_level_nesting() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut groups = HashMap::new();
        let mut phase1 = make_group("phase1");
        phase1.children = vec![GroupChild::Feature("a".to_string())];
        let phase2 = make_group("phase2");
        let mut release = make_group("release");
        release.children = vec![
            GroupChild::Group("phase1".to_string()),
            GroupChild::Group("phase2".to_string()),
        ];
        groups.insert("phase1".to_string(), phase1);
        groups.insert("phase2".to_string(), phase2);
        groups.insert("release".to_string(), release);

        // group_position finds the leaf group ("phase1"), ignoring the non-leaf "release" wrapper
        let pos = group_position(&features, &groups, "a").unwrap();
        assert!(pos.starts_with("group phase1"), "pos was: {}", pos);

        // bump_to_soonest only considers leaf groups too — phase2 is the only other one
        let target = bump_to_soonest(&features, &groups, "a").unwrap();
        assert_eq!(target, "phase2");
    }

    fn make_merge_ready_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    // --- Claim/lease ---

    #[test]
    fn claim_blocks_other_callers_within_the_lease() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(is_claim_blocking(&f, Some("agent-2"), 1_000));
        assert!(is_claim_blocking(&f, None, 1_000));
    }

    #[test]
    fn claim_never_blocks_the_same_caller() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(
            !is_claim_blocking(&f, Some("agent-1"), 1_000),
            "the caller that holds a feature must be able to reclaim/resume it"
        );
    }

    #[test]
    fn claim_stops_blocking_once_the_lease_expires() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(is_claim_blocking(
            &f,
            Some("agent-2"),
            1_000 + CLAIM_LEASE_SECS - 1
        ));
        assert!(
            !is_claim_blocking(&f, Some("agent-2"), 1_000 + CLAIM_LEASE_SECS),
            "a lease that has fully elapsed must stop blocking other callers"
        );
    }

    #[test]
    fn claim_state_reads_unclaimed_held_and_expired_apart() {
        let mut f = make_feature("a");
        assert_eq!(claim_state(&f, 1_000), ClaimState::Unclaimed);

        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert_eq!(
            claim_state(&f, 1_000 + CLAIM_LEASE_SECS - 1),
            ClaimState::Held {
                by: "agent-1".to_string(),
                secs_held: CLAIM_LEASE_SECS - 1
            },
            "inside the lease the claim is held"
        );
        assert_eq!(
            claim_state(&f, 1_000 + CLAIM_LEASE_SECS + 60),
            ClaimState::Expired {
                by: "agent-1".to_string(),
                secs_ago: 60
            },
            "past the lease it is expired, and says by how long"
        );
    }

    #[test]
    fn a_done_feature_reports_its_claim_released_whatever_the_field_says() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        f.status = FeatureStatus::Merged;
        assert_eq!(
            claim_state(&f, 1_001),
            ClaimState::Released {
                by: "agent-1".to_string()
            },
            "finished work is never held, even inside the lease window — this is \
             what makes rows written before merge released claims read correctly"
        );
    }

    #[test]
    fn only_a_held_claim_is_not_reclaimable() {
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(!claim_state(&f, 1_000).is_reclaimable());
        assert!(claim_state(&f, 1_000 + CLAIM_LEASE_SECS).is_reclaimable());
        assert!(claim_state(&make_feature("b"), 1_000).is_reclaimable());
    }

    #[test]
    fn claim_state_agrees_with_the_selector_about_who_is_blocked() {
        // The two must not drift: a state the display calls expired is
        // exactly one the selector will hand to somebody else.
        let mut f = make_feature("a");
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        for now in [
            1_000,
            1_000 + CLAIM_LEASE_SECS - 1,
            1_000 + CLAIM_LEASE_SECS,
        ] {
            assert_eq!(
                claim_state(&f, now).is_reclaimable(),
                !is_claim_blocking(&f, Some("agent-2"), now),
                "display and selector disagreed at now={}",
                now
            );
        }
    }

    #[test]
    fn release_claim_clears_both_fields_and_reports_whether_it_had_to() {
        let mut f = make_feature("a");
        assert!(
            !release_claim(&mut f),
            "nothing to release on a fresh feature"
        );
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(release_claim(&mut f));
        assert_eq!(f.claimed_by, None);
        assert_eq!(f.claimed_at, None);
        assert_eq!(claim_state(&f, 1_000), ClaimState::Unclaimed);
    }

    #[test]
    fn select_next_excludes_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let groups = HashMap::new();

        assert_eq!(
            select_next(&features, &groups, &[], Some("agent-2"), 1_000),
            None
        );
        assert_eq!(
            select_next(&features, &groups, &[], Some("agent-1"), 1_000),
            Some("a".to_string())
        );
        assert_eq!(
            select_next(
                &features,
                &groups,
                &[],
                Some("agent-2"),
                1_000 + CLAIM_LEASE_SECS
            ),
            Some("a".to_string())
        );
    }

    #[test]
    fn select_batch_excludes_a_feature_claimed_by_someone_else() {
        let mut features = HashMap::new();
        let mut a = make_feature("a");
        a.parallel_safe = true;
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        features.insert("a".to_string(), a);
        let mut g = make_group("p1");
        g.children = vec![GroupChild::Feature("a".to_string())];
        let mut groups = HashMap::new();
        groups.insert("p1".to_string(), g);

        assert!(
            select_batch(&features, &groups, &[], Some("agent-2"), 1_000, 2).is_empty(),
            "a feature claimed by someone else must not appear as primary or speculative"
        );
        assert_eq!(
            select_batch(&features, &groups, &[], Some("agent-1"), 1_000, 2),
            vec!["a".to_string()]
        );
        assert_eq!(
            select_batch(
                &features,
                &groups,
                &[],
                Some("agent-2"),
                1_000 + CLAIM_LEASE_SECS,
                2
            ),
            vec!["a".to_string()]
        );
    }

    // --- recompute_status ---

    /// The whole point of the feature: a recorded merge commit *is* merged-ness,
    /// so a feature that lost the status to a schema wipe recovers it rather
    /// than falling through to Proposed.
    #[test]
    fn recompute_status_derives_merged_from_a_recorded_merge_commit() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Proposed;
        f.merge_commit = Some("abc123".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// Merged outranks every spec-shape signal below it. Without this, a merged
    /// feature with no criteria and no branch derives Proposed — which is
    /// exactly how seven merged features came to read as unstarted.
    #[test]
    fn merged_outranks_an_empty_spec() {
        let mut f = make_feature("x");
        f.acceptance_criteria.clear();
        f.branch_sha = None;
        f.merge_commit = Some("abc123".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// No merge commit, no merged status — the derivation must not be able to
    /// promote work that has not landed.
    #[test]
    fn recompute_status_without_a_merge_commit_never_derives_merged() {
        let mut f = make_feature("x");
        f.merge_commit = None;
        f.branch_sha = Some("deadbeef".to_string());
        recompute_status(&mut f, 0);
        assert_ne!(f.status, crate::model::FeatureStatus::Merged);
    }

    /// Wontfix is a human decision and outranks the derivation; nothing about
    /// git should be able to reopen it.
    #[test]
    fn wontfix_is_never_overridden_by_a_merge_commit() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Wontfix;
        f.merge_commit = Some("abc123".to_string());
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Wontfix);
    }

    /// Already-merged is a no-op, not a spurious change — callers report on the
    /// return value.
    #[test]
    fn recompute_status_on_an_already_merged_feature_reports_no_change() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Merged;
        f.merge_commit = Some("abc123".to_string());
        assert!(!recompute_status(&mut f, 0));
    }

    /// Absence of evidence must not demote. A feature merged before the marker
    /// existed — or whose merge git can no longer show — has to stay merged;
    /// falling through the ladder would hand back Proposed and destroy the very
    /// fact this derivation exists to protect.
    #[test]
    fn merged_without_a_recorded_marker_is_never_demoted() {
        let mut f = make_feature("x");
        f.status = crate::model::FeatureStatus::Merged;
        f.merge_commit = None;
        f.acceptance_criteria.clear();
        f.branch_sha = None;
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Merged);
    }

    #[test]
    fn recompute_status_leaves_terminal_statuses_alone() {
        for terminal in [
            crate::model::FeatureStatus::Merged,
            crate::model::FeatureStatus::Wontfix,
        ] {
            let mut f = make_feature("a");
            f.status = terminal;
            assert!(
                !recompute_status(&mut f, 0),
                "{:?} must never be recomputed",
                terminal
            );
            assert_eq!(f.status, terminal);
        }
    }

    #[test]
    fn recompute_status_no_criteria_no_branch_is_proposed() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.acceptance_criteria = Vec::new();
        f.branch_sha = None;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Proposed);
    }

    #[test]
    fn recompute_status_criteria_no_branch_unclaimed_is_specced() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Proposed;
        f.branch_sha = None;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_expired_claim_falls_through_to_specced() {
        // A lease that has fully elapsed must not keep pinning the feature at
        // in-progress; it falls through to whatever the branch facts alone say.
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = None;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(0);
        assert!(recompute_status(&mut f, CLAIM_LEASE_SECS));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_active_claim_is_in_progress_even_without_a_branch() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.branch_sha = None;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
    }

    /// A claim is what says work is underway, even with nothing committed
    /// yet — the case the old `held || draft` disjunct was reaching for, and
    /// the half of it that was right.
    #[test]
    fn recompute_status_claimed_draft_branch_is_in_progress() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Specced;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
    }

    /// This assertion used to run the other way, and that is the bug: `draft`
    /// means the branch has no commits of its own, so an unclaimed draft is a
    /// branch that was cut and abandoned. Reading it as `in-progress` left
    /// `ci-runs-unconfined` reporting work in flight, with no worker and no
    /// commits, and no command able to say otherwise.
    #[test]
    fn recompute_status_unclaimed_draft_branch_is_specced_not_in_progress() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    /// A lease running out has to clear the status the same way handing the
    /// claim back does, or the fix only works for workers that exit tidily.
    #[test]
    fn recompute_status_expired_claim_on_a_draft_branch_falls_back_to_specced() {
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("abc".to_string());
        f.draft = true;
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(1_000);
        // Well past CLAIM_LEASE_SECS.
        assert!(recompute_status(&mut f, 1_000 + 60 * 60 * 24));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    /// The whole point of the fix, phrased as the live case that found it: a
    /// feature stuck at `in-progress` comes back on its own once nobody holds
    /// it, with no hand-editing and no `wontfix`.
    #[test]
    fn a_stuck_in_progress_feature_clears_itself_when_the_claim_goes() {
        let mut f = make_feature("ci-runs-unconfined");
        f.status = crate::model::FeatureStatus::InProgress;
        f.branch_sha = Some("13b9006e".to_string());
        f.draft = true;
        f.claimed_by = Some("ultracode-iso".to_string());
        f.claimed_at = Some(1_000);
        // Still held: nothing changes.
        assert!(!recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::InProgress);
        // Released.
        f.claimed_by = None;
        f.claimed_at = None;
        assert!(recompute_status(&mut f, 1_000));
        assert_eq!(f.status, crate::model::FeatureStatus::Specced);
    }

    #[test]
    fn recompute_status_branch_with_commits_but_gates_not_green_is_coded() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.ci_checks_green = false;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Coded);
    }

    #[test]
    fn recompute_status_ci_green_but_stale_stays_coded_not_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        // CI is green, but against an old commit — branch has since moved on.
        f.ci_head_sha = Some("old-sha".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(
            f.status,
            crate::model::FeatureStatus::Coded,
            "stale-but-green CI must not be enough to reach qa"
        );
    }

    #[test]
    fn recompute_status_review_stale_stays_coded_not_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::InProgress;
        f.review_head_sha = Some("old-sha".to_string());
        assert!(recompute_status(&mut f, 0));
        assert_eq!(
            f.status,
            crate::model::FeatureStatus::Coded,
            "a stale review verdict must not be enough to reach qa"
        );
    }

    #[test]
    fn recompute_status_everything_green_and_fresh_is_qa() {
        let mut f = make_merge_ready_feature("a");
        f.status = crate::model::FeatureStatus::Coded;
        assert!(recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Qa);
    }

    #[test]
    fn recompute_status_returns_false_when_nothing_changed() {
        let mut f = make_merge_ready_feature("a"); // already qa
        assert!(!recompute_status(&mut f, 0));
        assert_eq!(f.status, crate::model::FeatureStatus::Qa);
    }
}
