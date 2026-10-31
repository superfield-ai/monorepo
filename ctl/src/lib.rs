use clap::{Parser, Subcommand};
use forge_core::exit::{CommandOutcome, EXIT_NOT_APPLICABLE, EXIT_REFUSED};
use forge_core::plan::schema;
use forge_core::{dominant_skip_cause, ExplainedSkip};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

mod cmd;
pub use cmd::flake_audit::FlakeAuditCommands;

pub use forge_core::claim_state;
pub use forge_core::config;
pub use forge_core::config::{Layer, ProjectConfig};
pub use forge_core::exit;
pub use forge_core::plan;
pub use forge_core::{
    ChecklistError, ChecklistGroup, ChecklistItem, ChecklistItemState, ChecklistOrdering,
    ClaimState, CompletionRule, Database, Feature, FeatureKind, FeatureStatus, Group, GroupChild,
    ParallelGroup, SCHEMA_VERSION,
};
pub use forge_git;

// --- CLI ---

#[derive(Parser)]
#[command(name = "forgectl")]
#[command(about = "Local forge for engineering project coordination")]
#[command(version = forge_core::version_static(env!("CARGO_PKG_VERSION")))]
pub struct Cli {
    #[arg(long, global = true)]
    pub db: Option<PathBuf>,

    /// Trunk branch for this invocation, overriding `.forgectl.yaml`.
    ///
    /// The flag layer of the `trunk` configuration key — the top of the
    /// precedence chain in [`forge_core::config`]. Global, like `--db`, and for
    /// the same reason: the branch every worktree, merge and sync is measured
    /// against is not a property of one subcommand.
    #[arg(long, global = true)]
    pub trunk: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

/// Resolve the plan store to use for this invocation.
///
/// `--db` still names the store; the store is now a directory — the plan
/// checkout, a sibling of the code repo's root named `<stem>.plan`. An
/// explicit `--db` always wins.
///
/// The resolution itself lives in `forge_core::plan::resolve_plan_path` so
/// that `forgectl` and `workctl` cannot disagree about which ledger they are
/// editing. It performs the same git-common-dir walk that used to live here,
/// bare-repo anchor branch and all: `forgectl ensure-worktree` checks features out
/// into linked git worktrees whose cwd holds no store of its own, and
/// resolving a bare relative default there used to load as an empty database
/// and let the next mutating command silently fork a second, disconnected
/// plan. Going through git's common dir finds the main checkout root from any
/// worktree, so every worktree shares the one real store.
///
/// What changed with the configuration split is only where the explicit path
/// comes from: `--db` and `$FORGECTL_DB` are the flag and environment layers
/// of the `plan_path` key, and `.forgectl.yaml` can name it too, so this asks
/// the resolved configuration rather than reading the flag itself. The derived
/// sibling remains the answer when no layer has one.
///
/// The shared function moved down one step with the key: it is
/// `config::plan_store_path`, which `workctl` calls too, rather than
/// `plan::resolve_plan_path`, which knows nothing about the configuration
/// layers and would therefore have `workctl` deriving a sibling store in a
/// repository whose project file names another one.
pub fn resolve_db_path(config: &forge_core::config::Config) -> PathBuf {
    forge_core::config::plan_store_path(config)
}

/// Current unix time for claim stamps and lease checks. `dag`/`db` stay pure
/// and take this as a plain `u64` rather than calling `SystemTime::now()`
/// themselves — this is the one place in the CLI layer that does.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The identity a command acts under, given whatever `run` resolved.
///
/// `run` resolves one for every real invocation — `caller_identity`, whose
/// `id` it hands on as `Some(..)` to `execute_command` and `run_shell` alike —
/// so nothing that reaches a terminal arrives here with `None`. The `None` arm
/// is for the unit tests below, which call `execute_command` directly; it is
/// here so that they cannot each answer "no identity" differently from the way
/// the binary does.
///
/// What an absent identity resolves to is this process's own generated name and
/// never a shared literal, which is §7's point: the old `unidentified` fallback
/// made every anonymous caller one caller, so a second session was handed the
/// feature the first had claimed and the lease check was defeated without
/// anybody having done anything wrong. A per-process name cannot collide with
/// another process's.
pub fn caller_of(agent: Option<&str>) -> &str {
    match agent {
        Some(id) => id,
        None => forge_core::node::process_generated_name(),
    }
}

/// Record `caller` as holding `feature_id`, refreshing the lease. Advances
/// status to `in-progress` only if the feature hasn't started yet —
/// reclaiming an already-`coded`-or-further feature to resume it must not
/// regress it back to square one.
/// Returns the claim it displaced, when that was somebody else's — so the
/// caller can say so. An agent that silently inherits an expired claim has no
/// way to know it is resuming part-finished work rather than starting clean,
/// and `claim_feature` deliberately does not reset the status it finds, so
/// that half-done state is exactly what it gets.
pub fn claim_feature(
    db: &mut Database,
    feature_id: &str,
    caller: &str,
    now: u64,
) -> Option<ClaimState> {
    let mut displaced = None;
    if let Some(f) = db.get_feature_mut(feature_id) {
        let prior = claim_state(f, now);
        if prior.holder().is_some_and(|by| by != caller) {
            displaced = Some(prior);
        }
        f.stamp_claim(caller, now, None);
        if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
            f.status = FeatureStatus::InProgress;
        }
    }
    displaced
}

/// What `select-next --claim`, `select-batch --claim` and `claim` print on
/// taking a feature, including the takeover note when one is owed.
pub fn print_claim_taken(id: &str, caller: &str, displaced: Option<ClaimState>) {
    println!("Claimed {} for {}", id, caller);
    match displaced {
        Some(ClaimState::Expired { by, secs_ago }) => println!(
            "  Took over an expired claim from {} (lease ran out {} ago) \u{2014} this work may be part-finished; read its branch and status before starting.",
            by,
            human_duration(secs_ago)
        ),
        Some(ClaimState::Released { by }) => {
            println!("  Reclaimed from {}, whose claim was already released.", by)
        }
        _ => {}
    }
}

/// What both refusals say about the claim standing in the caller's way: who
/// holds it, and whether waiting for it is realistic.
///
/// One function rather than a copy in each arm, for the reason `claim_line`
/// was extracted for — two copies of the same sentence are two sentences that
/// will eventually disagree about the same feature. The lease left is read off
/// the state rather than defaulted, so there is no arm in which this prints a
/// duration it has not actually computed: `0s left` and `4h left` call for
/// opposite decisions from the operator reading them.
/// True when an agent id's name half is a generated nonce rather than
/// something a person or config chose — the `anon-` prefix
/// `node::caller_identity` mints for a caller that named itself nothing.
/// Checked on the name half only, via `rsplit` on the separator, so it reads
/// both the keyed form (`<node-id>/anon-…`) and the no-key form (`anon-…`)
/// the same way; grepped from `node::GENERATED_NAME_PREFIX` rather than
/// spelled out here a second time.
fn is_generated_name(id: &str) -> bool {
    id.rsplit(forge_core::node::AGENT_ID_SEPARATOR)
        .next()
        .is_some_and(|name| name.starts_with(forge_core::node::GENERATED_NAME_PREFIX))
}

fn print_live_claim(id: &str, state: &ClaimState) {
    if let (ClaimState::Held { by, secs_held }, Some(left)) = (state, state.secs_remaining()) {
        println!(
            "{} is claimed by {} ({} ago) \u{2014} {} of the lease still to run.",
            id,
            by,
            human_duration(*secs_held),
            human_duration(left)
        );
    }
}

/// A problem statement as it should be stored, or the reason it must not be.
///
/// Every route by which a problem statement reaches a feature goes through
/// here, because the rule is a property of the store rather than of one
/// command: a blank problem is worse than a false one, since nothing
/// downstream can tell an emptied statement apart from work nobody has
/// specified yet. Leaving that rule to `set-problem` alone would let
/// `add-feature ""` create the state `set-problem` refuses to create, and
/// `capture -m ""` blank one that already reads true.
///
/// The text is trimmed on the way in as well as tested, so a statement pasted
/// out of an editor is not stored wrapped in the whitespace that came with it.
pub fn clean_problem(text: &str) -> Result<String, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Problem must not be empty");
    }
    Ok(trimmed.to_string())
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    // --- Feature commands ---
    AddFeature {
        id: String,
        #[arg(allow_hyphen_values = true)]
        problem: String,
        #[arg(allow_hyphen_values = true)]
        branch_name: String,
        #[arg(long, default_value = "proposed")]
        status: FeatureStatus,
        /// One criterion per flag. Repeat the flag for multiple criteria.
        #[arg(long, allow_hyphen_values = true)]
        acceptance_criteria: Vec<String>,
        /// One test step per flag. Repeat the flag for multiple steps.
        #[arg(long, allow_hyphen_values = true)]
        test_plan: Vec<String>,
        #[arg(long, default_value = "", allow_hyphen_values = true)]
        agent_handoff: String,
        #[arg(long, default_value = "feature", value_parser = kind_value_parser())]
        kind: FeatureKind,
        #[arg(long, default_value = "5")]
        risk: u8,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        touchpoints: Vec<String>,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        test_surfaces: Vec<String>,
    },
    SetStatus {
        id: String,
        status: FeatureStatus,
    },
    /// Record a feature whose work merged outside forgectl (a PR in another
    /// repo, say). Refuses unless `--commit` is on trunk and contains the
    /// feature's local branch tip, when that branch exists. `--ci-exit` is
    /// advisory evidence, never a block. `--replace <old>` swaps the merge
    /// commit already recorded for `--commit`; `<old>` is kept as superseded.
    AdoptMerged {
        id: String,
        #[arg(long)]
        commit: String,
        #[arg(long, allow_hyphen_values = true)]
        ci_exit: Option<i32>,
        #[arg(long)]
        replace: Option<String>,
    },
    /// Take a wontfix feature back out of the archive and into the active set.
    ///
    /// Its own verb rather than a widening of `set-status`, so that status
    /// stays forward-only everywhere else. Merged is refused: merged-ness is
    /// read back from git, so reopening it would not stick.
    Reopen {
        id: String,
    },
    /// Delete a feature's record from the plan. `wontfix` is a verdict, not a
    /// delete — reach for whichever of the two fits.
    ///
    /// `set-status <id> wontfix` says a decision was taken about real work: the
    /// record moves to the archive, `archive-status` counts it, and `reopen`
    /// undoes the decision. `remove-feature` says the record should never have
    /// existed — a mistyped id, a throwaway from exercising the CLI, a
    /// duplicate filed by two sessions — and leaves nothing behind to count or
    /// reopen. Using `wontfix` for the second corrupts what both of those
    /// answers mean.
    ///
    /// Refused while another feature depends on the id, or a group lists it as
    /// a child, names it as its scout feature, or has it in a parallel group —
    /// the refusal says which of those holds it. Undo one with
    /// `git -C <store> revert`: the plan is a git repository and the delete is
    /// one commit.
    RemoveFeature {
        id: String,
    },
    SetBranch {
        id: String,
        sha: String,
    },
    SetCi {
        id: String,
        #[arg(long)]
        green: Option<bool>,
        #[arg(long)]
        collected: Option<u32>,
        #[arg(long)]
        executed: Option<u32>,
    },
    AddDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    RemoveDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    /// `--safe` takes an explicit true/false: clearing the flag has to be
    /// expressible, and clap's default `bool` action is a valueless SetTrue.
    SetParallelSafe {
        id: String,
        #[arg(long, action = clap::ArgAction::Set)]
        safe: bool,
    },
    SetParallelGroup {
        id: String,
        #[arg(long)]
        group: Option<String>,
    },
    SetKind {
        id: String,
        #[arg(value_parser = kind_value_parser())]
        kind: FeatureKind,
    },
    SetRisk {
        id: String,
        risk: u8,
    },
    SetHandoff {
        id: String,
        #[arg(allow_hyphen_values = true)]
        handoff: String,
    },
    SetProblem {
        id: String,
        #[arg(allow_hyphen_values = true)]
        problem: String,
    },
    SetSpecQuality {
        id: String,
        #[arg(allow_hyphen_values = true)]
        quality: Option<String>,
    },
    SetTouchpoints {
        id: String,
        #[arg(value_delimiter = ',', allow_hyphen_values = true)]
        touchpoints: Vec<String>,
    },
    SetTestSurfaces {
        id: String,
        #[arg(value_delimiter = ',', allow_hyphen_values = true)]
        surfaces: Vec<String>,
    },
    /// Set acceptance criteria (repeat --criterion for values containing commas).
    /// A criterion may begin with a dash — describing a flag is the common case.
    SetCriteria {
        id: String,
        #[arg(long = "criterion", allow_hyphen_values = true)]
        criteria: Vec<String>,
    },
    /// Set the test plan (repeat --step for values containing commas). A step
    /// may begin with a dash, same as a criterion.
    SetTestPlan {
        id: String,
        #[arg(long = "step", allow_hyphen_values = true)]
        steps: Vec<String>,
    },
    ListFeatures,
    ShowFeature {
        id: String,
    },

    // --- Checklist commands ---
    //
    // The structured, stateful replacement for `acceptance_criteria` prose:
    // named groups of individually completable items. See
    // `docs/architecture.md`'s "Checklists" section for the model and
    // `forge_core::types::ChecklistGroup` for the implementation. Creating a
    // group or item reshapes the spec, so it needs `spec`, same as
    // `set-criteria`; completing, reopening and attaching evidence record an
    // agent's or operator's own account of its progress rather than
    // reshaping anything, so — like `set-branch` and the `sync-*` family —
    // they are ungated.
    /// Create a checklist group on a feature. `--ordering unordered` (the
    /// default) lets any pending item complete independently; `ordered`
    /// permits completion only in list order.
    AddChecklistGroup {
        feature_id: String,
        group_id: String,
        #[arg(long, allow_hyphen_values = true)]
        title: String,
        #[arg(long, default_value = "unordered", value_parser = ordering_value_parser())]
        ordering: forge_core::ChecklistOrdering,
    },
    /// Append a new, pending item to a checklist group, at the end of its
    /// list — the position that decides completion order in an `ordered`
    /// group.
    AddChecklistItem {
        feature_id: String,
        group_id: String,
        item_id: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Mark a checklist item complete, recording the caller (`$FORGECTL_AGENT`
    /// or a per-process generated name, the same identity `claim` records) and
    /// the current time. Refused for an item already complete, or — in an
    /// `ordered` group — for any item before which an earlier one is still
    /// pending; either refusal names what to do instead.
    CompleteChecklistItem {
        feature_id: String,
        group_id: String,
        item_id: String,
        /// A reference to what proves this item done — a PR url, a test
        /// name, a log path, free text.
        #[arg(long, allow_hyphen_values = true)]
        evidence: Option<String>,
    },
    /// Move a completed checklist item back to pending, clearing who
    /// completed it and when. In an `ordered` group this also reopens every
    /// later item that is complete, since it could only have been completed
    /// because this one was.
    ReopenChecklistItem {
        feature_id: String,
        group_id: String,
        item_id: String,
    },
    /// Attach or replace a checklist item's evidence, independent of its
    /// completion state — before, at, or after the item is marked complete.
    SetChecklistEvidence {
        feature_id: String,
        group_id: String,
        item_id: String,
        #[arg(allow_hyphen_values = true)]
        evidence: String,
    },
    /// Show every checklist group on a feature: ordering mode, each item's
    /// state, actor, timestamp and evidence, and — for an `ordered` group —
    /// the next item that may be completed.
    ShowChecklist {
        id: String,
    },

    // --- Group commands ---
    /// Create a group. Default completion rule is "all children done"; pass
    /// --completion any for "any child done", or --n-of-m <N> for "at least
    /// N children done" (overrides --completion).
    AddGroup {
        id: String,
        #[arg(long, allow_hyphen_values = true)]
        name: String,
        #[arg(long, allow_hyphen_values = true)]
        goal: String,
        #[arg(long, default_value = "all")]
        completion: String,
        #[arg(long)]
        n_of_m: Option<u32>,
    },
    /// Update a group's display name in place, mirroring `set-problem`'s
    /// shape for features: the id is checked, the name is replaced, nothing
    /// else on the group — children, depends_on, parallel_groups, completion
    /// — is touched.
    SetGroupName {
        id: String,
        #[arg(allow_hyphen_values = true)]
        name: String,
    },
    /// Update a group's goal text in place. Same shape as `set-group-name`,
    /// for the field beside it — this is the fix for a goal that has gone
    /// stale without disturbing the group's wiring.
    SetGroupGoal {
        id: String,
        #[arg(allow_hyphen_values = true)]
        goal: String,
    },
    /// Update a group's completion rule in place: `--completion all|any`, or
    /// `--n-of-m <N>` for "at least N children done" (overrides
    /// `--completion`, same as `add-group`). Reuses `add-group`'s own
    /// parsing and validation of these two flags rather than duplicating it,
    /// so an unknown `--completion` value or `--n-of-m 0` is refused the
    /// same way `add-group` refuses it.
    SetGroupCompletion {
        id: String,
        #[arg(long, default_value = "all")]
        completion: String,
        #[arg(long)]
        n_of_m: Option<u32>,
    },
    /// Set the path globs a group owns, replacing any it had; give none to
    /// clear them. Globs are repo-relative (`*`, `?`, `**`), and a directory
    /// owns everything beneath it. `audit-groups` reads them.
    SetGroupPaths {
        group_id: String,
        #[arg(allow_hyphen_values = true)]
        paths: Vec<String>,
    },
    GroupAddFeature {
        group_id: String,
        feature_id: String,
    },
    GroupRemoveFeature {
        group_id: String,
        feature_id: String,
    },
    /// Nest `child_id` inside `parent_id` (what used to be release-add-phase,
    /// generalized to any depth).
    GroupAddChild {
        parent_id: String,
        child_id: String,
    },
    GroupRemoveChild {
        parent_id: String,
        child_id: String,
    },
    SetGroupDepends {
        group_id: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    RemoveGroupDepends {
        group_id: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    SetGroupParallel {
        group_id: String,
        #[arg(long, action = clap::ArgAction::Set)]
        parallel: bool,
    },
    SetGroupSerializationReason {
        group_id: String,
        #[arg(allow_hyphen_values = true)]
        reason: Option<String>,
    },
    SetGroupScoutFeature {
        group_id: String,
        feature_id: Option<String>,
    },
    AddParallelGroup {
        group_id: String,
        group_name: String,
        #[arg(value_delimiter = ',')]
        feature_ids: Vec<String>,
    },
    RemoveParallelGroup {
        group_id: String,
        group_name: String,
    },
    ListGroups,
    ShowGroup {
        id: String,
    },

    // --- Milestone barriers (see forge_core::barrier) ---
    /// Create a milestone barrier: a frozen set of prerequisite feature ids
    /// with an all-complete condition. `--from-group` snapshots the group's
    /// descendant features *now*; later group edits never change the barrier.
    AddBarrier {
        id: String,
        #[arg(long)]
        name: String,
        /// Copy this group's current descendant feature ids as prerequisites.
        #[arg(long)]
        from_group: Option<String>,
        /// A prerequisite feature id; repeatable, combinable with --from-group.
        #[arg(long = "prerequisite")]
        prerequisite: Vec<String>,
    },
    ShowBarrier {
        id: String,
    },
    ListBarriers,
    /// Make a feature wait on a barrier. Readiness then requires the barrier
    /// to be complete, exactly like an open dependency. Cycles through the
    /// barrier's prerequisites are refused.
    SetFeatureBarrier {
        feature: String,
        #[arg(long)]
        barrier: String,
    },
    RemoveFeatureBarrier {
        feature: String,
        #[arg(long)]
        barrier: String,
    },

    /// Read-only preview of migrating group scheduling (`Group.depends_on`,
    /// leaf-group order) to explicit `priority_rank` values plus barriers.
    /// Runs the actual legacy selector and the proposed plan side by side
    /// over simulated completions; exit 6 if any divergence lacks a recorded
    /// resolution. Never writes to the plan store.
    MigrateGroups {
        /// Required: this command only previews. Applying is a later command.
        #[arg(long)]
        preview: bool,
        /// Read the plan files as they were at this plan-store commit
        /// (`git show`), instead of the checkout.
        #[arg(long)]
        at: Option<String>,
        /// Dump the proposed ranks, barriers, diagnostics and divergences as
        /// YAML to this file (outside the plan store).
        #[arg(long, value_name = "FILE")]
        write_plan: Option<std::path::PathBuf>,
        /// A YAML file `resolutions: {<diagnostic-id>: <text>}` recording the
        /// operator's decision for each ambiguity.
        #[arg(long, value_name = "FILE")]
        resolutions: Option<std::path::PathBuf>,
        /// Complete at most this many legacy picks in the simulation;
        /// default runs until the legacy selector has nothing left.
        #[arg(long)]
        steps: Option<usize>,
        /// `select-batch`'s speculative width for the wave comparison.
        #[arg(long, default_value_t = 2)]
        max_speculative: usize,
    },

    // --- Query commands ---
    /// The plan, as a tree of the groups and features that are not done.
    ///
    /// The one read subcommand (owner decision, 31 October 2026). Filters
    /// compose by intersection: `--ready --unclaimed`, `--claimed --blocked`.
    /// The header counts are computed from the rows printed under it, and
    /// `next` draws from the same functions, so the two cannot disagree.
    ///
    /// Marks: `+` done, `>` ready, `=` unblocked but held by someone else,
    /// `~` spinning (the spin guard dropped it), `.` blocked.
    Show {
        /// Only ready features: unblocked, barrier-complete, unclaimed by
        /// anyone else, in pick order.
        #[arg(long)]
        ready: bool,
        /// With `--ready`: also list unblocked features another caller holds.
        #[arg(long)]
        include_claimed: bool,
        /// Only done features (merged or wontfix).
        #[arg(long)]
        completed: bool,
        /// Only features with a live claim, whoever holds it.
        #[arg(long)]
        claimed: bool,
        /// Only features with no live claim.
        #[arg(long)]
        unclaimed: bool,
        /// Only features waiting on a dependency, a group or a barrier.
        #[arg(long)]
        blocked: bool,
        /// Only features at any depth under this group.
        #[arg(long)]
        group: Option<String>,
        /// Only features in this status (proposed, specced, in-progress,
        /// coded, qa, wontfix, merged).
        #[arg(long)]
        status: Option<String>,
        /// Do not hide done features.
        #[arg(long)]
        all: bool,
        /// The same rows as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// The next N features to work: touchpoint-safe and parallel-safe, by the
    /// rule `select-batch` always used. Read-only unless `--claim`.
    ///
    /// Names why a feature was left out (claimed, conflict, blocked) so a
    /// short answer is explained. Draws from the same ready set as `show
    /// --ready`, so every pick is listed there.
    Next {
        /// How many features to pick.
        #[arg(short = 'n', long = "count", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        n: u32,
        /// Take the picks: record this caller as `claimed_by` on each and
        /// advance them to `in-progress` if they have not started.
        #[arg(long)]
        claim: bool,
        /// Hand out work even though trunk has uncommitted changes.
        #[arg(long)]
        allow_dirty: bool,
        /// `release-hygiene-gate`: see `claim --allow-stale-release`.
        #[arg(long)]
        allow_stale_release: bool,
        /// The same answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Deprecated alias of `show --ready`; prefer `show`.
    ShowReady,
    /// Deprecated alias of `show`; prefer `show`.
    ShowWaterfall,
    /// Deprecated: prefer `show` (and `next`). The whole plan in one call:
    /// counts, what is ready, the group/feature DAG, and the loop to work it.
    ///
    /// Deliberately self-teaching. An agent handed only this output should be
    /// able to act correctly with no skill installed and no other context —
    /// which is why it prints the commands rather than assuming they are
    /// known. Read-only, and safe to run at any time.
    ShowPlan {
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    CheckMergeReady {
        id: String,
    },
    CheckGroupComplete {
        id: String,
    },
    /// What the archive holds, by the month each record completed in.
    ///
    /// The query the `archive/<YYYY>/<MM>` layout exists to answer — "what
    /// shipped in August" — and the counterpart of the plan views, which show
    /// only what is still open. Read-only, and it opens no file and spawns no
    /// git: a load already read the archive's directory names, which is the
    /// whole of what this reports.
    ArchiveStatus {
        /// One month, as `YYYY-MM`, listed by id instead of counted.
        #[arg(long)]
        month: Option<String>,
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// The CI logs this node has written, and the policy that trims them.
    ///
    /// A group rather than two flat commands because both halves address the
    /// same log root, and because §2 of the multimaster design names more of
    /// them (`forgectl ci log <run-id>`) than this ships.
    Ci {
        #[command(subcommand)]
        command: CiCommands,
    },
    /// The host compile store every superfield build shares
    /// (`superfield-shared-compile-cache`, docs/technical/rustc-cache.md).
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },
    /// The node OCI registry flowd hosts (`oci_registry:` in its config).
    ///
    /// A group for the same reason `ci` and `cache` are: the registry is this
    /// node's own store, and nothing here touches the plan.
    Registry {
        #[command(subcommand)]
        command: RegistryCommands,
    },
    /// This node's identity: the Ed25519 key whose fingerprint is the node id.
    ///
    /// A group for the same reason `ci` is one, and because §9 of the
    /// multimaster design names more of it (`node pair | join | list |
    /// remove`) than this ships: those are admission and discovery, and they
    /// land with the roster.
    Node {
        #[command(subcommand)]
        command: NodeCommands,
    },
    /// This node's own protocol-version report (§8, §9): announce this
    /// node's resolved `forge_protocol_version` into its own plan store, as
    /// `refs/forge/<node-id>/protocol-version`, and print it alongside the
    /// range of versions this build will still sync with.
    ///
    /// Named to match `docs/technical/multimaster-forge.md`'s own command
    /// (`ssh <peer> forgectl peer-status`), though nothing here dials ssh
    /// yet — see `forge_core::protocol`'s module docs for why a ref stands
    /// in for that channel today. `node sync-plan` is the command that reads
    /// this ref back out of a peer's plan store.
    ///
    /// Needs this node's key the same way `node claim` does: the ref it
    /// writes lives in this node's own namespace, and there is no namespace
    /// without an id.
    PeerStatus,
    /// Show fleet capacity: each node's total, free and what it is running.
    ///
    /// Reads `peer-status` capacity announcements and liveness the same way
    /// claims do: a stale or unreachable peer reads as zero capacity rather
    /// than its last known value, so work is never placed on a node that
    /// stopped answering. Explains placement after the fact — which resource
    /// was short on every node for a step that fits nowhere.
    Peers {
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
        /// A peer to check liveness for, as `<node-id>=<path-to-its-plan-store>`.
        /// Repeatable; unreachable peers are shown as zero capacity.
        #[arg(long = "peer")]
        peers: Vec<String>,
    },
    /// Run one CI step at one commit on this node, and say what it concluded.
    ///
    /// Deliberately stateless: `(sha, step, image)` in, a conclusion out. It
    /// takes no feature id, reads no plan, and `run()` answers it *before* the
    /// plan store is loaded — so a machine holding none of this project's
    /// bookkeeping can be dispatched to over ssh with the step definition on
    /// stdin — `ssh builder 'cd /srv/ctl && forgectl ci-exec --sha <sha> --step -'
    /// < step.yaml`. A fenced block is deliberately not used: clap renders this
    /// doc comment as `--help` text, where one would arrive as literal
    /// backticks on a single joined line.
    ///
    /// Passing `--db` alongside it is refused rather than ignored, because a
    /// caller who thinks this reads the plan has misunderstood what it is for.
    ///
    /// Exit status follows the table in `forge_core::exit`: a step that ran is
    /// an answered question, so both conclusions exit 0 and the conclusion is
    /// on stdout — the same split `run-ci` already makes. A node with no free
    /// slot exits 6, having done nothing at all.
    CiExec {
        /// The commit to test. Anything `git worktree add` accepts.
        #[arg(long)]
        sha: String,
        /// A step definition in flow YAML (a `steps:` list of exactly one).
        /// `-` reads it from stdin.
        #[arg(long)]
        step: String,
        /// The container image the step is meant to run in.
        ///
        /// Recorded in the run log and nothing else today: the step is spawned
        /// on the host. `ci-runs-unconfined` is the feature that makes this
        /// load-bearing, and `forge_ci::exec` names the one call it wraps.
        #[arg(long)]
        image: Option<String>,
        /// Repository to make the throwaway worktree from. Defaults to the
        /// working directory, which is what an ssh caller lands in.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// How many CI steps this node runs at once.
        ///
        /// The flag is the whole of the setting: nothing in the plan or the
        /// config file names a slot count, because a node's capacity is a
        /// property of the node and this command cannot read the plan.
        #[arg(long, default_value_t = 1)]
        slots: usize,
        /// Where the JSONL run log goes. Defaults to this node's CI log root.
        #[arg(long)]
        log_root: Option<PathBuf>,
        /// Where the throwaway worktree is made. Defaults to this node's
        /// scratch directory.
        #[arg(long)]
        work_root: Option<PathBuf>,
        /// Where the slot files live. Defaults to this node's scratch
        /// directory. Two callers sharing a node must share this.
        #[arg(long)]
        slot_dir: Option<PathBuf>,
        /// Where this node keeps persistent step caches (`cache:`/
        /// `ci.cache`), restored before a step runs and saved as it runs —
        /// see `forge_core::cache`'s module doc and
        /// `docs/technical/universal-isolation.md`, "Per-step build caches".
        /// Defaults to this node's scratch directory, alongside `--work-root`
        /// and `--slot-dir`.
        #[arg(long)]
        cache_root: Option<PathBuf>,
        /// Emit the report as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// Publish a step so any node's `ci-worker` can pull it — the enqueuing
    /// half of `ci-worker-pull-loop`
    /// (`docs/technical/multimaster-forge.md` §6).
    ///
    /// Reads and writes the plan store (`--db`), unlike `ci-exec`: a queue
    /// entry is coordination state, and coordination state is what the plan
    /// store's ephemeral ref namespaces are for
    /// (`forge_core::ci_queue`'s module docs).
    ///
    /// **Non-negotiable ordering** (criterion 2): every `--peer-repo` is
    /// pushed the named job ref *before* the queue entry is written, and if
    /// any one push fails, nothing is queued at all — see
    /// `forge_core::ci_queue::enqueue`'s doc comment for why reversing this
    /// is the "job visible but tree unreachable" race the whole design
    /// exists to prevent, and `crates/core/src/ci_queue.rs`'s own tests for a
    /// demonstration of what the reversed order actually does.
    CiEnqueue {
        /// The commit to queue. Anything `git worktree add` accepts.
        #[arg(long)]
        sha: String,
        /// A step definition in flow YAML (a `steps:` list of exactly one),
        /// same shape `ci-exec --step` reads. `-` reads it from stdin.
        #[arg(long)]
        step: String,
        /// The workflow name a recorded result is filed under
        /// (`ci/<sha>/<workflow>-<hash>/<step>.yaml`,
        /// `forge_core::plan::results`). Defaults to `"ci"`, the one name
        /// this project's own `CiSection` can produce today.
        #[arg(long, default_value = "ci")]
        workflow: String,
        /// The container image a worker runs the step in. Required, the same
        /// reason `ci-exec --image` is: there is no unconfined fallback
        /// (`ci-runs-unconfined`).
        #[arg(long)]
        image: Option<String>,
        /// Repository the commit already lives in. Defaults to the working
        /// directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// A peer whose *code* repository must have `sha` pushed to it before
        /// this job is queued, as `<node-id>=<path-to-its-code-repo>`.
        /// Repeatable. Deliberately a different flag from `--peer` (which
        /// names a peer's *plan store*): the two repositories are not
        /// interchangeable — see `forge_core::ci_queue`'s module docs.
        #[arg(long = "peer-repo")]
        peer_repos: Vec<String>,
        /// Emit the queued job as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim and run one queued step, pulled rather than dispatched — the
    /// worker half of `ci-worker-pull-loop`
    /// (`docs/technical/multimaster-forge.md` §6): "every node runs a
    /// `ci-worker` loop that claims queued steps whose `runs-on` labels it
    /// has and for which it has a free slot."
    ///
    /// One invocation is one pass, the same short-lived shape as every other
    /// forgectl command: it looks at every job this node and its named peers
    /// have queued, keeps the ones this node's labels satisfy, and claims and
    /// runs the earliest one nobody else already holds — see
    /// `forge_ci::worker`'s module docs for exactly how "claims" and "runs"
    /// are the acknowledged claim protocol and `ci-exec`, not new mechanisms.
    /// A loop that keeps capacity fed is an operator's `while true; do
    /// forgectl ci-worker …; done`, not something this command does itself.
    CiWorker {
        /// A peer this node can reach, as `<node-id>=<path-to-its-plan-store>`
        /// — the same `--peer` shape `node claim`/`who-holds`/`sync-plan`
        /// already use. Repeatable: both where this node looks for queued
        /// jobs beyond its own namespace, and who the claim-ack round trip
        /// asks.
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// How many CI steps this node runs at once. Same flag and the same
        /// meaning as `ci-exec --slots`.
        #[arg(long, default_value_t = 1)]
        slots: usize,
        /// The code repository to build a worktree from. Defaults to the
        /// working directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Seconds to wait for a peer to answer a claim before treating it as
        /// unreachable (§5's `T`). Same default as `node claim`.
        #[arg(long, default_value_t = 30)]
        ack_timeout_secs: u64,
        /// Seconds an owner may go unreachable before its claim on a job
        /// expires (§5's `X`). Same default as `node claim`.
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
        /// Where the JSONL run log goes. Defaults to this node's CI log root.
        #[arg(long)]
        log_root: Option<PathBuf>,
        /// Where the throwaway worktree is made. Defaults to this node's
        /// scratch directory.
        #[arg(long)]
        work_root: Option<PathBuf>,
        /// Where the slot files live. Defaults to this node's scratch
        /// directory — the same default `ci-exec` uses, so a worker and a
        /// manual `ci-exec` on one node share one capacity count rather than
        /// each believing it owns the whole of it.
        #[arg(long)]
        slot_dir: Option<PathBuf>,
        /// Where this node keeps persistent step caches — the same default
        /// (and the same directory) `ci-exec --cache-root` uses, so a queued
        /// job's cache survives whether it lands on the worker loop or a
        /// manual `ci-exec` on this node.
        #[arg(long)]
        cache_root: Option<PathBuf>,
        /// Emit the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The forced ssh command an admitted peer's `authorized_keys` entry
    /// names (`docs/technical/multimaster-forge.md` §7) — "the honest sense
    /// in which forgectl is a git server" (this feature's handoff note).
    ///
    /// Reads `SSH_ORIGINAL_COMMAND` the way sshd sets it for a forced
    /// command, refuses anything but `git-upload-pack`/`git-receive-pack` on
    /// exactly `--repo`, and execs the real `git` subprocess with stdio
    /// inherited so the client on the other end of the pipe is talking to
    /// git itself. `--node` names whose namespace a `receive-pack` may write
    /// to (`refs/forge/<node>/*`); it is not authenticated here — the ssh
    /// key that reached this forced command already *is* the authentication,
    /// the same as any `authorized_keys` forced command anywhere.
    ///
    /// Never run by a human directly: `forgectl node join`/`node pair` write
    /// the `command="…"` line that invokes this, and an operator only ever
    /// sees it in `cat authorized_keys`.
    GitServe {
        /// The node id this key was admitted under — whose `refs/forge/*`
        /// namespace a `receive-pack` through this invocation may write to.
        #[arg(long)]
        node: String,
        /// The one bare repository this key may reach. A request naming any
        /// other path is refused, even if it is also a forge repo this host
        /// serves.
        #[arg(long)]
        repo: PathBuf,
    },
    /// The `git merge-driver` for the plan repo's per-entity YAML files —
    /// registered via `merge.forgectl-plan.driver` (see
    /// `forge_core::plan::merge_driver::configure`) and dispatched by
    /// `.gitattributes`, never typed by a human. Positional order matches
    /// git's own contract for `merge.<name>.driver`: `%O %A %B %L %P`
    /// (ancestor, current, other, conflict-marker size, pathname).
    ///
    /// Handled at the very top of `run()`, ahead of config resolution and any
    /// database load — like `GitServe`, this reads no plan config, and it is
    /// invoked by git from an arbitrary working directory during a merge, not
    /// from wherever a `--db` would resolve against.
    PlanMergeDriver {
        ancestor: PathBuf,
        current: PathBuf,
        other: PathBuf,
        marker_size: String,
        path: String,
    },
    Export,
    /// Import a database previously produced by `export`, restoring it from JSON.
    ///
    /// Handled before the normal database load in `run()`, so it works even
    /// when the on-disk database is unreadable — the schema-mismatch case
    /// this exists to fix. Only an exact schema-version match imports today;
    /// there is no cross-version migration yet.
    Import {
        /// JSON file to import; omit to read from stdin.
        path: Option<PathBuf>,
        /// Overwrite an existing database file.
        #[arg(long)]
        force: bool,
    },
    #[command(hide = true)]
    GhMap,
    Shell,

    // --- Tier 1: Local sync ---
    /// Sync feature branch state from local git
    SyncBranch {
        id: String,
    },
    /// Run CI command on feature branch
    RunCi {
        id: String,
        /// Keep going after the first failing test and report every failure.
        /// A run stops at the first failure without it.
        #[arg(long)]
        no_fail_fast: bool,
    },
    /// Full sync: branch + CI
    SyncAll {
        id: String,
    },
    /// Sync all non-terminal features
    SyncAllFeatures,

    // --- Worktree lifecycle ---
    /// Create worktree + branch from main if not exists
    EnsureWorktree {
        id: String,
        #[arg(long)]
        allow_dirty: bool,
        /// Check out the whole tree instead of the feature's group paths
        /// plus the project's `sparse.shared` paths.
        #[arg(long)]
        full: bool,
    },
    /// Show worktree path for a feature
    FindWorktree {
        id: String,
    },
    /// Remove worktrees for merged/wontfix features
    CleanupWorktrees,
    /// Show dirty/detached status for all feature worktrees
    WorktreeStatus,

    // --- Tier 2: Selection ---
    /// Report uncommitted work sitting in the trunk working tree.
    ///
    /// Exits non-zero when the tree is dirty, so a script or hook can branch
    /// on it. Names the feature whose declared touchpoints each path falls in,
    /// so the report says where the work probably belongs.
    CheckClean,
    /// Where the working tree stands relative to the forge. Exit code is the
    /// answer: 0 clean, 1 dirty, 128 not applicable.
    TreeStatus {
        /// Stable line-oriented `key value` output for scripts.
        #[arg(long, conflicts_with = "json")]
        porcelain: bool,
        /// The same content as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Deprecated: prefer `next`. Pick the best feature to develop next
    SelectNext {
        /// Hand out work even though trunk has uncommitted changes.
        #[arg(long)]
        allow_dirty: bool,
        /// Take the selected feature: record this caller as `claimed_by` and
        /// advance it to `in-progress` if it hasn't started yet.
        #[arg(long)]
        claim: bool,
        /// `release-hygiene-gate`: see `claim --allow-stale-release`.
        #[arg(long)]
        allow_stale_release: bool,
    },
    /// Deprecated: prefer `next -n N`. Pick primary + speculative features
    SelectBatch {
        #[arg(long, default_value = "2")]
        max_speculative: usize,
        #[arg(long)]
        allow_dirty: bool,
        /// Claim the primary pick (not the speculative ones — those stay
        /// available for whoever actually calls select-next/select-batch on
        /// them next).
        #[arg(long)]
        claim: bool,
        /// `release-hygiene-gate`: see `claim --allow-stale-release`.
        #[arg(long)]
        allow_stale_release: bool,
        /// List every ready feature the wave left out and the full reason —
        /// not parallel-safe, same group as the primary, a touchpoint
        /// conflict (naming the paths), or claimed by someone else. Answers
        /// "why is my wave narrow" in full; the plain output only names the
        /// touchpoint conflicts and, when the wave is down to one, the
        /// single most common cause.
        #[arg(long)]
        explain: bool,
    },
    /// Reconcile this caller's existing claims, renew whatever leases it
    /// still owns, select a touchpoint-safe wave (the same computation
    /// `select-batch` uses), and claim every feature the wave returns —
    /// primary and speculative alike, atomically, with nothing claimed
    /// unless the whole wave is.
    ///
    /// A thin wrapper over `forge_core::Database::lease_batch`, kept for the
    /// plugin-loop-stopgap's wave dispatch: `select-batch --claim` claims
    /// only the primary, so a caller that wants every speculative pick too
    /// had to fan out into `claim <id>` per feature, racing every other
    /// caller doing the same over the same wave. `workctl` links the same
    /// forge-core operation directly rather than shelling out to this.
    LeaseBatch {
        /// The most features this run may newly claim, primary included.
        /// `0` runs the reconcile/renew half only, selecting and claiming
        /// nothing new — a read-only peek at what the caller already holds.
        #[arg(long, default_value = "2")]
        capacity: usize,
        /// Hand out work even though trunk has uncommitted changes.
        #[arg(long)]
        allow_dirty: bool,
        /// Emit the result as structured JSON — assignments, merge-ready and
        /// renewed leases, blockers with retry timing, and the overall
        /// outcome (`dispatch`, `merge-ready`, `wait` or `needs-operator`) —
        /// instead of the human-readable report.
        #[arg(long)]
        json: bool,
    },
    /// Take the claim on the feature named here, rather than on whatever the
    /// selectors would have picked.
    ///
    /// The selectors take no id: `select-next` and `select-batch` choose by
    /// plan order and risk, so an operator fanning out across a wave they
    /// picked themselves — by touchpoint, which is the method the workflow
    /// skill prescribes and which nothing in forgectl computes — could reach
    /// their features only by claiming everything ahead of them in the ready
    /// order first. On 2026-08-24 three features were worked in parallel
    /// worktrees while the ledger showed all three unclaimed, and the
    /// workaround was hand-writing `claimed_by`/`claimed_at` into the derived
    /// sidecar. This is the command that makes that unnecessary.
    ///
    /// Deliberately *not* subject to the dirty-trunk refusal that
    /// `select-next`, `select-batch` and `ensure-worktree` carry. That guard
    /// exists because starting fresh work on a dirty trunk strands the edits
    /// already sitting there; claiming hands out no work, creates no branch
    /// and no worktree — it records who holds a feature, which is a fact worth
    /// recording precisely when the tree is in a state somebody has to sort
    /// out.
    ///
    /// `--peer` matters only on a store with a claim owner configured
    /// (`forgectl node claim-owner`): the owner rule is then applied before the
    /// claim is stamped, and it needs the peers it may ask. With no owner
    /// configured the flag is unused and the claim behaves as it always did.
    Claim {
        id: String,
        /// One peer this node can reach, as `<node-id>=<path-to-its-plan-store>`.
        /// Repeatable.
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// `release-hygiene-gate`: claim even though a release tag is due, a
        /// promoted binary differs from trunk, or the running flowd is older
        /// than this client. Recorded on the claim and shown by show-feature.
        #[arg(long)]
        allow_stale_release: bool,
    },
    /// Give up a claim, without merging the feature or waiting out its lease.
    ///
    /// Until this existed the only two exits from a live claim were
    /// `merge-feature` and the four-hour lease expiring, so an agent that
    /// ended a session cleanly without finishing — or decided the feature was
    /// misspecified — left it locked to itself for four hours, with no
    /// recourse but waiting or hand-editing the sidecar.
    ///
    /// Status is left exactly as found: a feature that reached `coded` is
    /// still coded once nobody holds it, and rewinding it here would throw
    /// away the one record of how far the work actually got.
    ReleaseClaim {
        id: String,
        /// Release a claim somebody else still holds. The refusal without
        /// this flag is the whole safety of the command — two sessions each
        /// releasing the other's claim is the race a lease exists to prevent —
        /// but an operator clearing up after a session that died still needs
        /// a way through, and hand-editing the sidecar was the way before.
        #[arg(long)]
        force: bool,
    },
    /// Deprecated: prefer `show`. Show where a feature sits in the execution queue
    PlanPosition {
        id: String,
    },
    /// Add a feature to the speculative merge queue
    QueueAdd {
        id: String,
    },
    /// Reconcile crashes across the speculative merge queue
    QueueReconcile,
    /// Deprecated: prefer `show`. Dashboard: counts by status, group completion
    StatusSummary,

    // --- Tier 3: Mutation workflows ---
    /// Merge a ready feature's branch into main
    MergeFeature {
        id: String,
        /// Keep the merge local; skip the push to origin that otherwise
        /// follows a successful merge automatically.
        #[arg(long)]
        no_push: bool,
    },
    /// Ask flowd to push the release tag `<group>/v<version>` for a commit
    /// that is already green for that group and already on trunk
    ReleaseTag {
        /// The plan group being released.
        group: String,
        /// The version: the tag becomes `<group>/v<version>`. Not named
        /// `version`, which is clap's own argument id for `--version`.
        #[arg(value_name = "VERSION")]
        tag_version: String,
        /// The commit to tag. Defaults to this checkout's HEAD, which must
        /// already be on trunk.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Push a branch to origin — the configured trunk unless one is named
    Backup {
        /// The branch to push. Defaults to the configured trunk, which this
        /// command resolves itself: naming one is for backing up a
        /// long-running feature branch that is not merge-ready yet.
        branch: Option<String>,
    },
    /// Validate a feature (check deps, phase assignment, criteria)
    ValidateFeature {
        id: String,
    },

    // --- Tier 4: Auto loop ---
    /// One iteration of the auto loop
    Tick {
        #[arg(long)]
        allow_dirty: bool,
    },
    /// Run auto loop for N iterations (default: forever)
    AutoLoop {
        #[arg(long, default_value = "0")]
        max: u32,
        #[arg(long)]
        allow_dirty: bool,
    },
    /// Re-run CI on stalled features
    RetryStalled,
    /// Auto-fix based on merge-ready reasons
    Remediate {
        id: String,
    },
    /// Deprecated: prefer `show --blocked`. Suggest what to unblock when
    /// nothing is ready
    IdleWork,

    // --- Tier 5: Audit ---
    /// Check all features for compliance
    AuditFeatures,
    /// Check all groups for compliance
    AuditGroups,

    // --- Priority management ---
    /// Move feature to earliest phase where deps are satisfied
    Bump {
        id: String,
    },
    /// Mark feature for immediate parallel execution (bypasses phase ordering)
    BumpNow {
        id: String,
    },
    /// Clear bumped_now flag
    ClearBumpNow {
        id: String,
    },
    /// Set a feature's explicit scheduling rank: lower runs first, default 0.
    /// Orders eligible work only — it never bypasses a dependency or a group
    /// gate, and `bump-now` still comes ahead of every rank.
    SetPriorityRank {
        id: String,
        #[arg(long, allow_hyphen_values = true)]
        rank: i64,
    },

    // --- Adhoc work ---
    /// Capture uncommitted trunk work as a feature branch.
    ///
    /// The path back into the plan for work that was done before anyone
    /// registered a feature for it: commits the working tree onto a new
    /// branch, leaves trunk clean, and records the result in the ledger.
    Capture {
        id: String,
        /// Commit subject. Defaults to one naming the feature.
        #[arg(long, short = 'm', allow_hyphen_values = true)]
        message: Option<String>,
        /// Push the new branch to origin. Off by default: capture is local.
        #[arg(long)]
        push: bool,
        /// Report what would be captured and stop.
        #[arg(long)]
        dry_run: bool,
        /// Limit the capture to these paths; the rest stays dirty on trunk.
        #[arg(last = true, allow_hyphen_values = true)]
        pathspecs: Vec<String>,
    },
    /// Create adhoc feature (no phase, minimal metadata, for exploration)
    AdhocStart {
        id: String,
        branch: String,
    },
    /// List all adhoc features
    AdhocStatus,
    /// Integrate adhoc feature into a group after exploration
    AdhocIntegrate {
        id: String,
        group: String,
    },

    // --- Configuration ---
    /// Set the CI command (shell command run on feature branch)
    SetCiCommand {
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Land a new repository's first CI config on trunk, marked as a bootstrap
    BootstrapCi {
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Show the current CI command
    ShowCiCommand,
    /// Set the trunk branch (default: main) worktrees/merge/sync target
    SetDefaultBranch {
        branch: String,
    },
    /// Show the effective trunk branch (main if unset)
    ShowDefaultBranch,
    /// Show which capabilities this caller holds and what they unlock
    ShowCapabilities,
    /// Read the approved gate policy from a trunk ref and print the
    /// `pinned_policy:` YAML block a flowd project entry takes
    /// (`policy-pinned-manifest-wiring`). Never reads the working tree.
    PinPolicy {
        /// Repository to read the policy from. Defaults to the working directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// The ref whose `.forgectl.yaml` is the approved policy. Defaults to
        /// the configured trunk.
        #[arg(long)]
        trunk_ref: Option<String>,
        /// Execution profile recorded in the policy.
        #[arg(long)]
        profile: String,
        /// `sha1` or `sha256`.
        #[arg(long, default_value = "sha1")]
        object_format: String,
        /// Policy version recorded in the policy.
        #[arg(long)]
        policy_version: String,
        /// An approved secret version, as `NAME=VERSION`. Repeatable.
        #[arg(long = "secret")]
        secrets: Vec<String>,
        /// A candidate commit to check against the pinned policy: the
        /// command refuses when it removes or alters a gate step or asks for
        /// an unapproved secret.
        #[arg(long)]
        candidate: Option<String>,
        /// Project id used when building the candidate manifest.
        #[arg(long, default_value = "pin-policy-check")]
        project_id: String,
    },
    /// Convert a legacy workflow file to the versioned grammar, with a diff.
    ///
    /// Adds `format_version` and `mode`, proves the result means the same as
    /// the legacy file by parsing both with the real parsers and comparing
    /// the step lists, and prints the diff. Anything it cannot prove is
    /// refused by name, with the first difference. It writes nothing unless
    /// `--write` names a new path, and it never overwrites a file.
    WorkflowConvert {
        /// The legacy workflow file to read.
        file: PathBuf,
        /// Show the conversion and write nothing. This is also the default.
        #[arg(long, conflicts_with = "write")]
        preview: bool,
        /// Print the converted YAML instead of the diff.
        #[arg(long, conflicts_with_all = ["json", "write"])]
        emit: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
        /// Write the converted file to this new path. Refused if it exists.
        #[arg(long, value_name = "NEW_PATH")]
        write: Option<PathBuf>,
    },

    /// Flake audits: a suspected flake graded, skipped provisionally, and
    /// every admission the skip let through logged for a recheck.
    FlakeAudit {
        #[command(subcommand)]
        command: FlakeAuditCommands,
    },

    /// Forge-native recovery alias for GitHub-trained agents.
    #[command(hide = true)]
    Pr {
        #[command(subcommand)]
        command: PrCommands,
    },
}

#[derive(Subcommand, Debug)]
pub enum PrCommands {
    /// Hidden forgectl pr list maps forge feature state to documented PR-shaped output.
    List,
    /// Hidden forgectl pr checks distinguishes green, failing, and unavailable recorded CI/review evidence.
    Checks { id: String },
    /// Hidden forgectl pr merge invokes only the canonical gated merge workflow and never creates GitHub objects.
    Merge {
        id: String,
        #[arg(long)]
        no_push: bool,
    },
}

/// The `forgectl ci` group: what this node's CI logs hold, and what may leave.
///
/// The first nested subcommand in the binary. `command_name` derives the
/// printed name from the derived `Debug`, so a refusal would call either of
/// these "ci" rather than "ci grep" — cosmetic only, because both are ungated
/// and nothing else prints it.
#[derive(Subcommand, Debug)]
pub enum CiCommands {
    /// Estimate the retained cost of a step for each workflow/image
    /// configuration observed on this node.
    Cost {
        step: String,
        /// Emit the estimates as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Search every CI log partition for a substring, oldest run first.
    ///
    /// A substring, not a regular expression: what this adds over `grep -r`
    /// over the same root is the run id, the date, and reading the compressed
    /// partitions — so an answer never depends on how old a file is. An
    /// operator who wants a pattern has `grep -rE` and the layout is built to
    /// keep that working.
    Grep {
        #[arg(allow_hyphen_values = true)]
        pattern: String,
        /// Emit the same content as JSON, for consumption rather than reading.
        #[arg(long)]
        json: bool,
    },
    /// Apply the configured retention and compression policy to the log root.
    ///
    /// The operator's handle on the same pass a CI run applies for itself.
    /// Retention lives here rather than in a cron job running `find -delete`
    /// because this is the code that knows which day still holds the run a
    /// live gate verdict came out of.
    Prune {
        /// Say what would go, and remove nothing.
        #[arg(long)]
        dry_run: bool,
        /// `ci-cache-partitions-reclaimed`: also reclaim per-checkout cache
        /// partitions not used for at least this many seconds, even when
        /// their checkout still exists. Without it only partitions whose
        /// checkout is gone are reclaimed.
        #[arg(long, value_name = "SECS")]
        idle_secs: Option<u64>,
    },
    /// Delete the target/ of every worktree of this repo (its own folder
    /// under ~/tmp/superfield-worktrees, never another repo's) whose branch
    /// is merged or whose worktree is removed, and the CI cache partitions of
    /// such checkouts. A live, unmerged, dirty, building or unprovable
    /// worktree is never touched.
    BuildCleanup {
        /// List exactly what would be deleted, and delete nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Cancel a running CI run through flowd.
    ///
    /// `run_id` is the run id `run-ci` prints on its first line, or one full
    /// step run id. Only the uid that submitted the run may cancel it, and
    /// only from a repo of the same project. Reports stopping, already
    /// finished, or unknown run.
    Cancel { run_id: String },
    /// Report the evidence-reuse shadow sample: payoff, full reruns, misses.
    EvidenceReuse,
    /// Show host capacity, reservations and which limit is in force.
    Capacity {
        /// Emit the same content as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Lint a GitHub Actions workflow file for constructs forgectl will not run.
    ///
    /// Reports every unsupported action, trigger, or construct with file and
    /// line, and exits non-zero when any finding is not auto-rewritable. The
    /// point is to answer "would this work" before committing to anything.
    Lint {
        /// Path to the workflow YAML file (e.g., .github/workflows/ci.yml).
        file: PathBuf,
        /// Emit findings as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Import a GitHub Actions workflow file as a forgectl flow.
    ///
    /// Emits the equivalent forgectl flow YAML, or the list of reasons it
    /// cannot be imported. Usable against a real .github/workflows file with
    /// no forgectl-specific edits first.
    Import {
        /// Path to the workflow YAML file (e.g., .github/workflows/ci.yml).
        file: PathBuf,
        /// Emit the flow as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Actions of `forgectl node claim-owner`.
#[derive(Subcommand, Debug)]
pub enum ClaimOwnerAction {
    /// Print the current owner and epoch.
    Show,
    /// Name the first owner (epoch 1). Refused once an owner exists.
    Set { owner: String },
    /// Hand ownership to another node, raising the epoch by one. Only the
    /// current owner can run it.
    Handover { to: String },
}

/// Actions of `forgectl node executor-trust`.
#[derive(Subcommand, Debug)]
pub enum ExecutorTrustAction {
    /// Print the merge policy's trusted and revoked executor keys.
    Show,
    /// Trust an executor receipt key for the project. Raises the generation.
    Trust {
        /// Project id every accepted receipt must be bound to.
        #[arg(long)]
        project: String,
        #[arg(long)]
        key_id: String,
        /// Hex-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
        /// Execution profile the key may attest (repeatable; none means any).
        #[arg(long = "profile")]
        profiles: Vec<String>,
    },
    /// Revoke a key. Raises the generation.
    Revoke {
        #[arg(long)]
        key_id: String,
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Record a node's enrolled authorities and acknowledged generation.
    Record {
        #[arg(long)]
        node: String,
        #[arg(long = "authority")]
        authorities: Vec<String>,
        #[arg(long)]
        generation: u64,
        /// The id of the policy commit that wrote `--generation` (see
        /// `git log` of executor-trust/policy.yaml). Required above zero.
        #[arg(long, default_value = "")]
        proof: String,
    },
    /// Set the receipt bindings the gate enforces: policy revision, pinned
    /// manifest digest and freshness window. Raises the generation.
    Bind {
        #[arg(long, default_value = "")]
        policy_version: String,
        #[arg(long, default_value = "")]
        manifest_digest: String,
        /// Seconds a receipt stays fresh after it finished (0 means no limit).
        #[arg(long, default_value_t = 0)]
        freshness_secs: u64,
    },
    /// Set the job evidence rules: cache reuse, its maximum age and the jobs
    /// whose required skip is allowed. Replaces all three. Raises the generation.
    SetJobEvidence {
        /// Allow a job success from an earlier run of the graph (needs a
        /// non-zero `--cache-max-age-secs`).
        #[arg(long)]
        allow_cache_reuse: bool,
        /// Seconds a reused receipt stays acceptable.
        #[arg(long, default_value_t = 0)]
        cache_max_age_secs: u64,
        /// A job whose required skip does not fail the gate (repeatable).
        #[arg(long = "allow-skipped")]
        allow_skipped: Vec<String>,
    },
    /// Fleet inventory against the roster: who acknowledged the current
    /// generation. A node with no record is unknown, never revoked.
    Fleet,
}

/// Actions of `forgectl node revoke`.
#[derive(Subcommand, Debug)]
pub enum RevokeAction {
    /// Persist a revocation and its target set (every roster and fleet node
    /// plus each `--target`). Does not claim anything is revoked yet.
    Issue {
        /// `executor-key`, `grant` or `secret`.
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subject: String,
        #[arg(long, default_value = "")]
        reason: String,
        /// Freshness lease for a higher-risk secret: an unacknowledged node
        /// counts as contained once this many seconds have passed.
        #[arg(long)]
        lease_secs: Option<u64>,
        /// Extra node to require an acknowledgement from (repeatable).
        #[arg(long = "target")]
        targets: Vec<String>,
    },
    /// Report acknowledged, unreachable, failed, pending and lease-expired
    /// targets separately. Exits non-zero while incomplete.
    Status { id: String },
    /// Every revocation and whether it is complete.
    List,
    /// Record a node's acknowledgement (what its authority returned).
    Ack {
        id: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        applied_generation: u64,
        #[arg(long, default_value_t = 0)]
        sessions_revoked: u32,
        #[arg(long, default_value_t = 0)]
        runs_cancelled: u32,
        /// The authority did not deny new use of the subject.
        #[arg(long)]
        not_denied: bool,
    },
    /// Record that a node could not be reached.
    Unreachable {
        id: String,
        #[arg(long)]
        node: String,
        #[arg(long, default_value = "")]
        detail: String,
    },
    /// Record that a node answered and did not apply the order.
    Fail {
        id: String,
        #[arg(long)]
        node: String,
        #[arg(long, default_value = "")]
        detail: String,
    },
    /// Deliver the order to every target that has not acknowledged, over the
    /// authenticated network transport, and record each outcome itself. A
    /// target with no `--addr`, a refused connection or a timeout is
    /// unreachable. An answered refusal or short ack is failed. Only a valid
    /// ack is acknowledged. Exits non-zero while incomplete.
    Deliver {
        id: String,
        /// `node=host:port` of a node's revocation listener (repeatable).
        #[arg(long = "addr")]
        addrs: Vec<String>,
        /// Shared key the listeners authenticate with (at least 16 bytes).
        #[arg(long)]
        key_file: std::path::PathBuf,
    },
    /// Set (or with `--renew`, a freshness check-in that renews) a lease on
    /// each `--addr` node. A node that stops being renewed refuses delivery
    /// of the subject on expiry by itself. Exits non-zero if any node failed.
    Lease {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subject: String,
        #[arg(long)]
        lease_secs: u64,
        /// Renew an existing lease instead of setting one.
        #[arg(long)]
        renew: bool,
        /// `node=host:port` of a node's revocation listener (repeatable).
        #[arg(long = "addr")]
        addrs: Vec<String>,
        #[arg(long)]
        key_file: std::path::PathBuf,
    },
    /// A node installs the latest revocation generation (a new node does this
    /// before it is sent any material).
    Install {
        #[arg(long)]
        node: String,
    },
    /// May this node be sent this subject? Exits non-zero when not.
    Gate {
        #[arg(long)]
        node: String,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subject: String,
    },
}

/// The `forgectl node` group: this node's key, and what is built on it.
/// `forgectl registry`: the node OCI registry flowd hosts.
#[derive(Subcommand, Debug)]
pub enum RegistryCommands {
    /// Fill every `oci_registry.images` pin of flowd's config now, one line
    /// per pin, without restarting flowd.
    ///
    /// A pin added to the config is served by the host listener and by new
    /// runs as soon as its line reads `fetched` or `already held`. Exit status
    /// is nonzero when any pin did not end held in full. Adding the first
    /// `oci_registry:` section still needs one restart, since the listener is
    /// bound at startup.
    Sync,
}

/// `forgectl cache`: route host cargo builds through forge-rustc-cache and
/// report on the store in `$XDG_CACHE_HOME/forge-rustc-cache`.
#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// Write the managed `.cargo/config.toml` at each root, so every cargo
    /// build below it compiles through the shared store.
    Enable {
        /// A worktree folder to cover (repeatable). Default: this repo's own
        /// `$HOME/tmp/superfield-worktrees/<repo>`. A checkout is always
        /// refused.
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        /// The wrapper to name. Default: forge-rustc-cache next to forgectl.
        #[arg(long)]
        wrapper: Option<PathBuf>,
        /// Write even in a worktree folder holding something other than this
        /// repo's worktrees. Never overrides the checkout refusal.
        #[arg(long)]
        force: bool,
    },
    /// Remove the managed config at each root (a file forgectl did not write
    /// is left alone).
    Disable {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
    },
    /// The store's size, budget, hits and misses, and the recent builds.
    Status {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        /// How many recent builds to list.
        #[arg(long, default_value_t = 10)]
        builds: usize,
    },
    /// Set the store's size budget (`40G`, `512M`, bytes).
    Budget { size: String },
    /// Evict least recently used entries until the store fits its budget.
    Evict,
}

#[derive(Subcommand, Debug)]
pub enum NodeCommands {
    /// Generate this node's Ed25519 key if it does not have one, and print it.
    ///
    /// Idempotent: run twice, and the second run reads the first key back
    /// rather than replacing the identity. Nothing else in forgectl creates a
    /// key, and nothing requires one — a checkout that never runs this selects,
    /// merges and saves as it always did, with the bare agent name in place of
    /// `<node-id>/<agent-name>`. Claims are the one thing that did change, and
    /// not because of the key: an unnamed caller is now one *process*, so it
    /// cannot take a claim another unnamed process holds, nor give its own back
    /// without `--force`. Running this early is what makes a later `node join` a
    /// config change rather than a re-identify.
    Init,
    /// Print this node's id, its fingerprint, its public key, and what signs
    /// with it.
    Show,
    /// Open a one-time pairing listener (§7): a joiner that presents the
    /// printed code within the TTL is admitted to the whole fleet.
    ///
    /// Defaults are the security, not conveniences, per §7: loopback bind,
    /// a ten-minute TTL, one claim then closed. `--listen` is the explicit
    /// opt-in to bind beyond loopback — never the default in any code path.
    /// `--port 0` (the default) asks the OS for an ephemeral port; a fixed
    /// port is only ever what the operator names.
    Pair {
        /// Bind beyond loopback, at this address — an explicit opt-in.
        /// Absent means `127.0.0.1`.
        #[arg(long)]
        listen: Option<String>,
        /// Port to bind. `0` (the default) asks the OS for an ephemeral one;
        /// the bound address is printed either way.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Minutes the listener stays open for an unclaimed code.
        #[arg(long, default_value_t = 10)]
        ttl_mins: u64,
        /// Also accept the unattended door (`--unattended` on `node join`):
        /// `HMAC(secret, pubkey ‖ timestamp)`, where `secret` comes from the
        /// env var `cluster.secret_env` names in the global config — never
        /// written to a file, and used for admission only. Refused up front
        /// when that key names no env var, or the env var is unset, so this
        /// flag is never a silent no-op.
        #[arg(long)]
        allow_unattended: bool,
        /// Seconds of clock skew an unattended proof's timestamp may carry.
        #[arg(long, default_value_t = 300)]
        max_skew_secs: u64,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default — see `resolve_authorized_keys_path` for why a default
        /// pointing at a real credentials file is refused on purpose.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Present a pairing code (or the unattended secret) to `addr` — the
    /// `host:port` [`NodeCommands::Pair`] printed — and be admitted.
    ///
    /// On success, both sides learn the other: the pairing node commits
    /// `peers/<this-node-id>.yaml` to its own plan store and reconciles its
    /// `authorized_keys`; this node commits `peers/<pairing-node-id>.yaml` to
    /// *its* plan store and reconciles its own `authorized_keys` too — the
    /// fleet's trust is uniform, so admission runs both directions from one
    /// exchange.
    Join {
        /// `host:port` of the peer's open `node pair` listener.
        addr: String,
        /// The code `node pair` printed. Required unless `--unattended`.
        #[arg(long)]
        code: Option<String>,
        /// Use the unattended door instead of a code: the env var
        /// `cluster.secret_env` names, read fresh at the moment of the
        /// attempt and never written anywhere.
        #[arg(long)]
        unattended: bool,
        /// This node's label in the roster entry the pairing node writes.
        #[arg(long, default_value = "")]
        label: String,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// List the fleet roster committed in the plan store, and classify this
    /// project's bootstrap seeds (`.forgectl.yaml`'s `peers:`) against it —
    /// §7's "a URL whose key is not in the roster is refused, like an
    /// unknown `known_hosts` entry".
    List,
    /// Revoke `id`: remove its roster entry and commit the removal.
    ///
    /// "Revocation is removing the roster entry" (§7) — every node drops the
    /// key on its next [`NodeCommands::ReconcileKeys`], which this also runs
    /// for this node's own `authorized_keys` immediately.
    Remove {
        id: String,
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Rewrite this node's managed block of `authorized_keys` so it holds
    /// exactly one forced-command line per current roster entry.
    ///
    /// The primitive "every node drops the key on its next sync" (§7) is
    /// built on: there is no sync daemon in this workspace yet (see
    /// `tests/support/multinode.rs`), so "next sync" is the next time a node
    /// pulls the roster and runs this.
    ReconcileKeys {
        /// Where this node's own `authorized_keys` lives. Required, with no
        /// default.
        #[arg(long)]
        authorized_keys: Option<PathBuf>,
    },
    /// Attempt to hold `task` under the peer-acknowledged claim protocol
    /// (`docs/technical/multimaster-forge.md` §2 and §5): write this node's
    /// own `refs/forge/<node-id>/claim/<task>`, ask every named peer, and
    /// hold only once every peer that answered has acked.
    ///
    /// A separate mechanism from `claim`/`release-claim`: those record a
    /// single-store lease on a *feature*; this is the multi-node, git-ref
    /// protocol for a *task* (a feature id or a CI step, per §2's ref
    /// layout) that several isomorphic nodes may race for. Peers are named
    /// explicitly with `--peer` because §7's roster and pairing have not
    /// landed — there is no discovery yet, only the direct channel this
    /// flag stands in for.
    ///
    /// Exits [`forge_core::exit::EXIT_REFUSED`] and prints the winner on a
    /// nack: the loser must not start the work it asked to hold.
    Claim {
        /// The task id: a feature id, or any other name the caller and its
        /// peers agree on.
        task: String,
        /// One peer this node can reach, as `<node-id>=<path-to-its-plan-store>`.
        /// Repeatable. `<path>` is read and written directly (see the
        /// module docs on `forge_core::claim_ack` for why a filesystem path
        /// stands in for an ssh peer here).
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// Seconds to wait for a peer to answer before treating it as
        /// unreachable and skipping it (§5's `T`).
        #[arg(long, default_value_t = 30)]
        ack_timeout_secs: u64,
        /// Seconds an owner may go unreachable before its claim on this task
        /// expires and becomes claimable (§5's `X`). Liveness-based: a
        /// reachable owner's claim never expires however old it is.
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
    },
    /// Show, set, or hand over the project's claim owner. With an owner set,
    /// only it grants claims and peers that cannot reach it get none.
    /// `handover` is the only way to change the owner and raises the epoch
    /// by one. `--peer` names stores to write the handover into (the new
    /// owner's).
    ClaimOwner {
        #[command(subcommand)]
        action: ClaimOwnerAction,
        #[arg(long = "peer", global = true)]
        peers: Vec<String>,
    },
    /// Manage which executor receipt keys the merge gate trusts, and the
    /// fleet inventory of who acknowledged the policy. With a policy set, a
    /// green CI result needs a receipt from a trusted key.
    ExecutorTrust {
        #[command(subcommand)]
        action: ExecutorTrustAction,
    },
    /// Revoke a key, grant or secret across every enrolled node, tracking
    /// which nodes acknowledged. An unreachable node is pending, never
    /// revoked.
    Revoke {
        #[command(subcommand)]
        action: RevokeAction,
    },
    /// Delete every claim this node's own namespace holds whose recorded
    /// agent is `agent` — "a node releases the claims of any local agent
    /// that dies" (§5). This node's own refs only: a node has no way to
    /// release a claim it does not own.
    ///
    /// Nothing calls this automatically today; it is the primitive whatever
    /// detects a local agent's death is meant to call. See
    /// `forge_core::claim_ack::release_claims_of_dead_agent`.
    ReleaseAgentClaims { agent: String },
    /// Fold every namespace this node can currently see for `task` and print
    /// who holds it — read-only: writes nothing, asks no peer. `--peer`
    /// controls only which other nodes' reachability this counts toward the
    /// liveness lease, the same as `claim`.
    WhoHolds {
        task: String,
        #[arg(long = "peer")]
        peers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        lease_secs: u64,
    },
    /// Pull the plan branch from one peer's plan store into this node's own
    /// — the production twin of `tests/support/multinode.rs`'s
    /// `Node::sync_from`, gated by protocol-version compatibility (§8,
    /// criterion 2 of `protocol-version-negotiation`): refused outright,
    /// before any git operation touches this node's plan store, when the
    /// peer's declared protocol is outside the range `forge_core::protocol`
    /// accepts, or when the peer has never announced one at all (`forgectl
    /// peer-status` must have run there first — an unannounced peer is
    /// refused the same as an incompatible one, since compatibility cannot
    /// be confirmed either way and half-merging on a guess is exactly what
    /// this feature exists to rule out).
    ///
    /// The peer's version is read the same way `claim`'s ack round-trip
    /// reads a peer's claims today: directly out of its plan-store git
    /// repository (see `forge_core::protocol`'s module docs), because there
    /// is no live channel yet for the real `peer-status` probe to run over.
    ///
    /// Once the version check clears, the actual pull runs through
    /// [`forge_core::plan::sync_plan_from`], not a bare `git pull` — that is
    /// what gives this command `plan-merge-driver`'s whole-graph dependency
    /// cycle check for free: a cycle spanning two different feature files,
    /// which no per-file merge driver ever sees (see `merge_driver`'s module
    /// docs), is caught here and the merge is undone with `git reset --hard`
    /// rather than left in the plan. This is the one production path that
    /// exercises that check — `tests/plan_merge_driver.rs` proves it against
    /// this real subcommand, not just against the library function.
    SyncPlan {
        /// The one peer to pull from, as `<node-id>=<path-to-its-plan-store>`
        /// — the same `--peer` shape `claim`/`who-holds` already use.
        #[arg(long = "peer")]
        peer: String,
    },
}

// --- Capabilities ---
//
// Some commands re-wire the plan itself rather than record what happened to it.
// Those are gated behind a capability the caller has to present, so that an
// agent handed a single feature to implement cannot quietly reorder the DAG it
// was handed a slice of.
//
// Capabilities come from $FORGECTL_CAPS (comma- or space-separated). The value
// `all` grants everything. Leaving the variable UNSET grants the default set
// (`spec` + `plan`) so ordinary work needs no setup; setting it to the empty
// string grants nothing, which is the read-only posture.
//
// This is a guardrail, not a security boundary: any caller that can set its own
// environment can grant itself `replan`. The point is that doing so is an
// explicit, greppable act rather than an accident. $FORGECTL_AGENT, if set, is
// carried into the refusal message so the log says who was refused.
include!("fragments/capabilities.rs");
include!("fragments/gate.rs");
/// Run one command without terminating the caller's process.
pub fn execute_command(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    cmd::execute(db, command, agent, now)
}
include!("fragments/local_support.rs");
include!("fragments/ci_support.rs");
include!("fragments/ci_capacity_cli.rs");
include!("fragments/rustc_cache_cli.rs");
include!("fragments/job_evidence_cli.rs");
include!("fragments/revoke_support.rs");
include!("fragments/workflow_lint.rs");
include!("fragments/workflow_convert.rs");
include!("fragments/view_support.rs");
include!("fragments/release_support.rs");
include!("fragments/triggered_runs.rs");
include!("fragments/release_gate.rs");
include!("fragments/runtime.rs");
include!("fragments/value_parsers.rs");
