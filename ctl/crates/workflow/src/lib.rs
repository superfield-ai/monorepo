use forge_core::{recompute_status, Database};

mod ci_cancel;
mod command_walk;
mod registry_sync;
pub use registry_sync::sync_registry;
mod ledger_adopt;
pub use ci_cancel::cancel_ci_run;
mod evidence_reuse;
mod package_scope;
mod scope;
pub use evidence_reuse::{evidence_reuse_lines, evidence_reuse_report, recorded_evidence_reuse};
pub use ledger_adopt::{adopt_ledger_verdict, adopt_ledger_verdict_from, ledger_project, Adoption};
pub use package_scope::{
    ci_attempt_lines, failing_checks, package_selection_lines, recorded_package_selection,
    verify_recorded_package_selection,
};
pub use scope::{
    expected_selection, recorded_ci_profile, recorded_ci_sandbox_label, verify_recorded_selection,
};
mod verdict_trunk;
pub use verdict_trunk::{trunk_gap, verdict_blocker, TrunkGap, VERDICT_BEHIND_TRUNK};
pub mod batch;
pub mod hosted_queue;
pub mod speculative_queue;
pub use speculative_queue::*;

/// How much CI output to keep on a feature. Enough for a failure to be
/// diagnosable, bounded because it is persisted and pasted into prompts.
const CI_OUTPUT_LIMIT: usize = 4000;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The `ci` step result `run_ci` records. Carries an executor receipt only
/// when the plan store has an executor trust policy, the run was green and
/// this node holds a receipt key (`executor-trust-receipts-producer`);
/// otherwise the record is the one written before receipts existed.
// Eight facts of one run; a struct would only rename the call site's one use.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ci_step_record(
    store: &std::path::Path,
    key: &forge_core::plan::results::ResultKey,
    ci: &forge_ci::CiResult,
    ended_at: u64,
    started_at: u64,
    selection: &[forge_core::ci_queue::CiSelection],
    profile: Option<&str>,
    // The node's receipt key, then the code repository and its trunk ref (the
    // latter two are read only for a policy that pins a manifest).
    (receipt_key, repo, trunk_ref): (
        Option<&forge_core::receipt_key::ReceiptKey>,
        &std::path::Path,
        &str,
    ),
) -> forge_core::plan::results::StepResultFile {
    // The local run leaves nothing of its own behind to clean up: it ran in
    // the feature's existing worktree or a checkout it restored.
    let receipt = forge_ci::receipt_producer::receipt_for_result(
        store,
        receipt_key,
        &forge_ci::receipt_producer::FinishedStep {
            sha: &key.sha,
            step: "ci",
            succeeded: ci.green,
            cleanup_confirmed: true,
            started_at,
            finished_at: ended_at,
            repo: Some(repo),
            trunk_ref: Some(trunk_ref),
        },
    );
    forge_core::plan::results::StepResultFile {
        format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
        sha: key.sha.clone(),
        workflow: key.workflow.clone(),
        workflow_hash: key.workflow_hash.clone(),
        image: key.image.clone(),
        step: "ci".to_string(),
        conclusion: if ci.green {
            forge_core::StepConclusion::Success
        } else if ci.interrupted {
            forge_core::StepConclusion::Interrupted
        } else {
            forge_core::StepConclusion::Failure
        },
        tests_collected: ci.tests_collected,
        tests_executed: ci.tests_executed,
        tests_skipped: ci.skipped.len() as u32,
        recorded_at: ended_at,
        receipt,
        selection: selection.to_vec(),
        profile: profile.map(str::to_string),
        job_evidence: None,
        sandbox: ci.cost.sandbox.clone(),
        prefetch: None,
        package_selection: ci.package_selection.clone(),
        // `docker-api-job-carries-trace-context`: the same trace context this
        // process handed flowd, recorded so a reader of this file alone can
        // find the run in the monorepo's trace store.
        trace_id: forge_core::trace_context::trace_id_from_env(),
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: ci.per_check.clone(),
        infrastructure_class: ci
            .infrastructure_class
            .as_ref()
            .map(|c| c.as_str().to_string()),
        attempts: Vec::new(),
    }
}

/// Drop the claim on a feature this sync found merged
/// (`merge-marker-accepts-batch-subject`): the work is on trunk, so a holder
/// left on it would read live until its lease ran out, and the agent that
/// held it may be gone.
fn release_claim_if_merged(f: &mut forge_core::Feature) {
    if f.status == forge_core::FeatureStatus::Merged {
        forge_core::release_claim(f);
    }
}

pub fn sync_branch(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let f = db
        .features
        .get(feature_id)
        .ok_or_else(|| format!("feature {} not found", feature_id))?;
    let branch = f.branch_name.clone();

    // The commit `merge-feature` writes is the authoritative signal, and it is
    // checked whether or not the branch still exists. Ancestry cannot stand in
    // for it: a fully merged branch reports `ahead == 0` exactly as a branch
    // freshly cut from trunk does, so ancestry alone cannot tell "landed" from
    // "nothing on it yet".
    let trunk = db.effective_default_branch().to_string();
    let merge_marker =
        forge_git::git_commit_with_subject(&trunk, &format!("merge: {}", feature_id));

    if !forge_git::git_branch_exists(&branch) {
        // A missing branch is not the same as no information. `merge-feature`
        // deletes the branch it merged, so the common reason a branch is gone
        // is that the work landed — and trunk still carries the commit it
        // wrote. Look for it before reporting nothing, which is what left
        // merged features reading as proposed.
        let subject = format!("merge: {}", feature_id);
        if let Some(sha) = merge_marker {
            let f = db.features.get_mut(feature_id).unwrap();
            f.merge_commit = Some(sha.clone());
            let old_status = f.status;
            let changed = recompute_status(f, now_secs());
            let status = f.status;
            release_claim_if_merged(f);
            return Ok(format!(
                "{}: branch '{}' gone; found '{}' in {} at {}{}",
                feature_id,
                branch,
                subject,
                trunk,
                &sha[..8],
                if changed {
                    format!(" status: {} -> {}", old_status, status)
                } else {
                    String::new()
                }
            ));
        }
        // No branch and no marker: the branch is gone and nothing says it
        // landed. Clearing is the point — this path used to write nothing at
        // all, so a deleted branch left `branch_sha` and `draft` frozen at
        // whatever the branch last was, and the derivation kept answering from
        // a branch that no longer exists. Deleting the branch was therefore
        // not a way to correct the record either.
        //
        // Guarded on `merge_commit`, because for a *merged* feature the sha is
        // the record of what landed and `merge-feature` deletes the branch on
        // its way out. Only an unmerged feature's pointer is stale rather than
        // historical.
        let f = db.features.get_mut(feature_id).unwrap();
        let mut cleared = false;
        if f.landed_commit().is_none() && f.branch_sha.is_some() {
            f.branch_sha = None;
            f.draft = false;
            f.mergeable = false;
            f.branch_behind = false;
            cleared = true;
        }
        let old_status = f.status;
        let changed = recompute_status(f, now_secs());
        return Ok(format!(
            "{}: branch '{}' does not exist{}{}",
            feature_id,
            branch,
            if cleared {
                "; cleared the stale branch pointer"
            } else {
                ""
            },
            if changed {
                format!(" status: {} -> {}", old_status, f.status)
            } else {
                String::new()
            }
        ));
    }

    let sha = forge_git::git_head_sha(&branch).ok_or("failed to get HEAD SHA")?;
    let merged = forge_git::git_is_ancestor(&branch, &trunk);
    let ahead = forge_git::git_branch_ahead(&branch, &trunk);
    let behind = forge_git::git_branch_behind(&branch, &trunk) > 0;
    let mergeable = if merged {
        true
    } else {
        forge_git::git_merge_dry_run(&branch)
    };

    // `ci-green-survives-docs-only-trunk-merge`: a head that moved past its
    // green only by clean trunk merges that changed no code keeps that green
    // for its code. Recorded as `ci_code_sha`, so `check_merge_ready` asks
    // for the docs run alone (`docs-ci-needed`) rather than a full one.
    let code_sha = match db.features.get(feature_id).and_then(scope::carry_base) {
        Some(base) if base != sha => {
            let dir = db.config().project_root.as_ref().and_then(|p| p.to_str());
            let profiles = scope::pinned_profiles(db, &trunk);
            scope::docs_only_trunk_merge(dir, &trunk, &base, &sha, &profiles)
                .ok()
                .map(|_| base)
        }
        _ => None,
    };
    let code_note = match &code_sha {
        Some(code) => format!(" ci-code-sha={}", &code[..code.len().min(8)]),
        None => String::new(),
    };

    let f = db.features.get_mut(feature_id).unwrap();
    f.branch_sha = Some(sha.clone());
    f.ci_code_sha = code_sha;
    // A branch is a draft while it has no commits of its own — there is simply
    // nothing to merge. This used to be `ahead > 0 && !merged`, which was
    // self-contradictory: a branch earned "draft" precisely by having the
    // commits that make it worth merging, so the merge gate could never pass,
    // and it was this very sync that set it.
    //
    // `merged` is deliberately not consulted: a freshly created branch sitting
    // on main's commit reports as merged, and that is still a draft.
    f.draft = ahead == 0;
    f.mergeable = mergeable;
    f.branch_behind = behind;
    if f.merge_commit.is_none() {
        if let Some(marker) = merge_marker {
            // merge-feature merged this and left the branch in place.
            f.merge_commit = Some(marker);
        } else if merged && ahead > 0 {
            // Merged by some route that left no marker — a fast-forward, or a
            // merge done by hand. The branch tip is in trunk and is what
            // landed, so record that. `ahead > 0` matters only on this path:
            // without a marker it is the one thing separating a merged branch
            // from one freshly cut off trunk with nothing on it.
            f.merge_commit = Some(sha.clone());
        }
    }

    // Enough is known here (branch existence, draft-ness) to tell
    // proposed/specced/in-progress apart; reaching coded/qa needs CI
    // too, which is why `sync_all_feature` recomputes again at the end.
    let old_status = f.status;
    let status_note = if recompute_status(f, now_secs()) {
        format!(" status: {} -> {}", old_status, f.status)
    } else {
        String::new()
    };
    release_claim_if_merged(f);

    Ok(format!(
        "{}: branch='{}' sha={} merged={} ahead={} mergeable={}{}{}",
        feature_id,
        branch,
        &sha[..8],
        merged,
        ahead,
        mergeable,
        code_note,
        status_note
    ))
}

/// The CI command `run_ci` actually executes, resolved the same
/// worktree-aware way [`forge_sandbox::resolve_image_in`] already resolves
/// the CI image spec (see `worktree`'s own doc comment in [`run_ci`]).
///
/// `db.effective_ci_command()` only ever reflects `.forgectl.yaml` as read
/// by *this process's own* config resolution (`Config::project_root`,
/// commonly the coordinator's main checkout) — never the target feature's
/// worktree. That is fine for a flag or environment override: `--ci-command`
/// / `FORGECTL_CI_COMMAND` name what *this invocation* wants, independent of
/// any checkout, so those two layers always win outright. Short of that,
/// `ci.command` is a per-branch setting a feature can (and, per
/// `eng-plan-tests`, does) change on its own branch — so re-read
/// `.forgectl.yaml` from the feature's own worktree, when one exists, and
/// prefer whatever it sets. Falls back to `db.effective_ci_command()` — the
/// caller's own resolved answer — whenever there is no worktree, the
/// worktree has no project file, or that file does not set `ci.command`;
/// this is the same "no worktree" fallback `resolve_image_in`'s `dir: None`
/// arm already establishes for the image spec, kept consistent here.
fn resolve_ci_command_in(db: &Database, worktree: Option<&str>) -> Result<String, String> {
    let fallback = db.effective_ci_command().to_string();
    let source = db.ci_command_source();
    if source == forge_core::config::Layer::Flag || source == forge_core::config::Layer::Env {
        return Ok(fallback);
    }
    if let Some(dir) = worktree {
        if let Some(project) = forge_core::config::ProjectConfig::load(std::path::Path::new(dir))? {
            if !project.ci.command.is_empty() {
                return Ok(project.ci.command);
            }
        }
    }
    Ok(fallback)
}

/// The gate flow file `ci.workflow` names, resolved the same worktree-aware
/// way [`resolve_ci_command_in`] resolves the command: the feature's own
/// `.forgectl.yaml` wins, then the caller's resolved answer. Empty means the
/// project names no flow file.
fn resolve_ci_workflow_in(db: &Database, worktree: Option<&str>) -> Result<String, String> {
    if let Some(dir) = worktree {
        if let Some(project) = forge_core::config::ProjectConfig::load(std::path::Path::new(dir))? {
            if !project.ci.workflow.is_empty() {
                return Ok(project.ci.workflow);
            }
        }
    }
    Ok(db.config().ci_workflow.value.clone())
}

/// The run steps of the gate flow file `path` as committed at `rev` in the
/// repository at `repo` (`None` is the current directory), read with the
/// parser flowd uses (`forge_flow::gate`). A node with no v2 listener runs
/// these in order; a node with one lets flowd resolve the same file from
/// trunk, so the two paths give the same ordered ids and commands
/// (`flowd-gate-steps-from-pinned-flow-file`).
pub fn gate_flow_steps_at(
    repo: Option<&str>,
    rev: &str,
    path: &str,
) -> Result<Vec<forge_flow::gate::GateStep>, String> {
    let out = forge_git::run_in("git", &["show", &format!("{rev}:{path}")], repo);
    if !out.exit_ok {
        return Err(format!(
            "ci.workflow names the gate flow file {path}, and it cannot be read at {rev}: {}",
            out.stderr.trim()
        ));
    }
    forge_flow::gate::gate_steps_from_flow_text(&out.stdout, path)
}

/// Refuse a run whose checkout holds uncommitted tracked changes, naming
/// every path (`run-ci-refuses-dirty-worktree`).
///
/// `worktree: None` is the checkout this process stands in, which `run_ci`
/// switches to the branch in place: git carries uncommitted changes across
/// that checkout, so they would be tested just the same. Untracked files,
/// ignored or not, never refuse (see [`forge_git::git_tracked_changes_in`]).
fn refuse_dirty_checkout(feature_id: &str, worktree: Option<&str>) -> Result<(), String> {
    let changes = forge_git::git_tracked_changes_in(worktree)?;
    if changes.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}: refused: checkout {} has uncommitted tracked changes, and CI would credit them \
         to a commit that lacks them; commit or stash them, then run CI again:\n  {}",
        feature_id,
        worktree.unwrap_or("."),
        changes.join("\n  ")
    ))
}

/// Refuse a run whose checkout HEAD is not the sha the plan recorded for the
/// branch (`run-ci-refuses-dirty-worktree`): the verdict is filed under that
/// sha, so it must be the commit under test. Without a worktree the branch
/// ref is what `run_ci` checks out, so that is what is compared.
fn refuse_head_not_recorded(
    feature_id: &str,
    worktree: Option<&str>,
    branch: &str,
    recorded: &str,
) -> Result<(), String> {
    let head = match worktree {
        Some(dir) => forge_git::git_head_sha_in(Some(dir)),
        None => forge_git::git_head_sha(branch),
    };
    let head = head.ok_or_else(|| {
        format!(
            "{}: refused: could not resolve HEAD of checkout {}",
            feature_id,
            worktree.unwrap_or(branch)
        )
    })?;
    if head == recorded {
        return Ok(());
    }
    Err(format!(
        "{}: refused: checkout {} is at {} but the plan records {} for branch '{}'; \
         run sync-branch {} to record the head, then run CI again",
        feature_id,
        worktree.unwrap_or(branch),
        head,
        recorded,
        branch,
        feature_id
    ))
}

/// How a CI run is asked to behave beyond what `.forgectl.yaml` says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CiOptions {
    /// `forgectl run-ci --no-fail-fast`: the gates keep going after the first
    /// failing test and report every failure. Off by default, so a run stops
    /// at the first failure (`forgectl-ci-shows-progress-cheapest-first`).
    pub no_fail_fast: bool,
}

/// The environment variable that tells the CI command to keep going after the
/// first failure. `scripts/ci-gates.sh` reads it.
pub const NO_FAIL_FAST_ENV: &str = "FORGE_CI_NO_FAIL_FAST";

/// The reason recorded on a feature whose `run-ci` found no commit ahead of
/// trunk (`ctl-no-change-ci-skip`).
pub const NO_CHANGE_REASON: &str = "no-change: the branch has no commits ahead of trunk";

/// Record a no-change result: no CI verdict, no green, no run id, and the
/// reason in `ci_output`. `check-merge-ready` then reports
/// `branch-has-no-commits`, not a missing CI report. Returns the line
/// `run-ci` prints.
fn record_no_change(db: &mut Database, feature_id: &str, branch: &str, trunk: &str) -> String {
    let f = db.features.get_mut(feature_id).unwrap();
    f.draft = true;
    f.ci_checks_green = false;
    f.ci_interrupted = false;
    f.ci_infrastructure_class = None;
    f.ci_tests_collected = 0;
    f.ci_tests_executed = 0;
    f.ci_tests_skipped = 0;
    f.ci_head_sha = None;
    f.ci_code_sha = None;
    f.ci_run_id = None;
    f.ci_output = Some(NO_CHANGE_REASON.to_string());
    format!(
        "{}: ci=NO-CHANGE branch '{}' has no commits ahead of {}: nothing to test or merge, no container started",
        feature_id, branch, trunk
    )
}

/// Stamp the feature as having a run in flight and save it at once, because
/// the caller saves only after the verdict, minutes later. The stamp names this
/// process, so `Feature::ci_run_active` reads false if it dies. A store that
/// does not exist on disk (an in-memory database) is not written.
fn mark_ci_run_live(db: &mut Database, feature_id: &str, started_at: u64) {
    if let Some(f) = db.features.get_mut(feature_id) {
        f.ci_run_started_at = Some(started_at);
        f.ci_run_pid = Some(std::process::id());
    }
    let path = forge_core::config::plan_store_path(db.config());
    if path.exists() {
        // Best effort: CI answering the gate matters more than this signal.
        let _ = db.save(&path);
    }
}

/// Undo [`mark_ci_run_live`] on a path that ends the run without a verdict.
fn clear_ci_run_live(db: &mut Database, feature_id: &str) {
    if let Some(f) = db.features.get_mut(feature_id) {
        f.ci_run_started_at = None;
        f.ci_run_pid = None;
    }
    let path = forge_core::config::plan_store_path(db.config());
    if path.exists() {
        let _ = db.save(&path);
    }
}

pub fn run_ci(db: &mut Database, feature_id: &str) -> Result<String, String> {
    run_ci_with(db, feature_id, CiOptions::default())
}

/// Run CI for `feature_id`, and run it once more when the first attempt was
/// lost to a named infrastructure class
/// (`ci-infrastructure-failure-classes-and-per-check-outcomes`). The second
/// attempt's record keeps both attempts; a second interruption is red and
/// names its class.
pub fn run_ci_with(
    db: &mut Database,
    feature_id: &str,
    options: CiOptions,
) -> Result<String, String> {
    with_one_infrastructure_rerun(feature_id, |prior| {
        let mut attempt = None;
        let message = run_ci_attempt(db, feature_id, options, prior, &mut attempt, None)?;
        Ok((message, attempt))
    })
}

/// The batch tip one CI attempt tests in place of a feature's branch
/// (`forgectl-batch-ci-through-flowd`). The tip is taken from the batch
/// record, never composed again.
pub(crate) struct BatchSubject {
    pub branch: String,
    pub tip: String,
    pub tree: String,
}

/// [`run_ci_with`] for the tip of batch `name`: the same run, the ledger line
/// under the tip sha, and the verdict on the batch record. No feature is
/// touched.
pub(crate) fn run_ci_batch_with(
    db: &mut Database,
    name: &str,
    subject: &BatchSubject,
    options: CiOptions,
) -> Result<String, String> {
    with_one_infrastructure_rerun(name, |prior| {
        let mut attempt = None;
        let message = run_ci_attempt(db, name, options, prior, &mut attempt, Some(subject))?;
        Ok((message, attempt))
    })
}

/// Did this attempt end in a named infrastructure class, and so earns the
/// one automatic rerun? A run flowd stopped on purpose has no class.
fn needs_infrastructure_rerun(attempt: &forge_core::plan::results::StepAttempt) -> bool {
    attempt.conclusion == forge_core::StepConclusion::Interrupted
        && attempt.infrastructure_class.is_some()
}

/// The rerun policy around one CI attempt: `run` is called with the attempts
/// before it (none for the first), and returns its message and, when it got
/// as far as a verdict, its own attempt. An attempt lost to an
/// infrastructure class is run once more, never twice.
pub(crate) fn with_one_infrastructure_rerun<F>(
    feature_id: &str,
    mut run: F,
) -> Result<String, String>
where
    F: FnMut(
        &[forge_core::plan::results::StepAttempt],
    ) -> Result<(String, Option<forge_core::plan::results::StepAttempt>), String>,
{
    let (first, attempt) = run(&[])?;
    let Some(attempt) = attempt.filter(needs_infrastructure_rerun) else {
        return Ok(first);
    };
    let class = attempt.infrastructure_class.clone().unwrap_or_default();
    let (second, _) = run(std::slice::from_ref(&attempt))?;
    Ok(format!(
        "{first}\n{feature_id}: infrastructure failure: {class}: running CI once more\n{second}"
    ))
}

/// Settle an attempt's outcome against the attempts before it. A rerun that
/// is lost to an infrastructure class again is red, not interrupted, and
/// keeps its class: the class is persistent, and a third run is not this
/// loop's to start (`docs/technical/agentic-development/08-failures-and-recovery.md`).
pub(crate) fn settle_attempt(
    ci: &mut forge_ci::CiResult,
    prior: &[forge_core::plan::results::StepAttempt],
) {
    let Some(class) = ci.infrastructure_class else {
        return;
    };
    if prior.is_empty() || !ci.interrupted {
        return;
    }
    ci.interrupted = false;
    ci.green = false;
    if !ci.stderr.is_empty() && !ci.stderr.ends_with('\n') {
        ci.stderr.push('\n');
    }
    ci.stderr.push_str(&format!(
        "forgectl: infrastructure failure: {class}: attempt {} of {} was lost too, so the run is red\n",
        prior.len() + 1,
        prior.len() + 1
    ));
}

/// The attempt record of a settled `ci`, the `attempt`-th of its run.
pub(crate) fn attempt_of(
    ci: &forge_ci::CiResult,
    attempt: u32,
    recorded_at: u64,
    run_id: Option<String>,
) -> forge_core::plan::results::StepAttempt {
    forge_core::plan::results::StepAttempt {
        attempt,
        conclusion: if ci.green {
            forge_core::StepConclusion::Success
        } else if ci.interrupted {
            forge_core::StepConclusion::Interrupted
        } else {
            forge_core::StepConclusion::Failure
        },
        recorded_at,
        infrastructure_class: ci.infrastructure_class.map(|c| c.as_str().to_string()),
        run_id,
    }
}

/// One CI attempt: everything `run_ci_with` did before the rerun. `prior`
/// is the attempts before this one; `attempt_out` gets this attempt once it
/// has an outcome, and stays `None` on a path that decided nothing. With a
/// `batch`, `feature_id` is the batch name and the attempt tests its tip.
fn run_ci_attempt(
    db: &mut Database,
    feature_id: &str,
    options: CiOptions,
    prior: &[forge_core::plan::results::StepAttempt],
    attempt_out: &mut Option<forge_core::plan::results::StepAttempt>,
    batch: Option<&BatchSubject>,
) -> Result<String, String> {
    // When this submission arrived, taken before anything can make it wait
    // (`ci-loop-measures-queue-wait-cpu-and-token-cost`).
    let submitted_at = now_secs();
    let (branch, branch_sha) = match batch {
        Some(b) => (b.branch.clone(), Some(b.tip.clone())),
        None => {
            let f = db
                .features
                .get(feature_id)
                .ok_or_else(|| format!("feature {} not found", feature_id))?;
            (f.branch_name.clone(), f.branch_sha.clone())
        }
    };
    let trunk = db.effective_default_branch().to_string();

    // Resolved relative to the feature's own worktree, when one exists — the
    // same directory `ci_command` itself runs in below (the `Some(dir)` arm
    // of the `match &worktree` further down), and the same directory
    // `resolve_ci_command_in` re-reads `.forgectl.yaml` from just below. A
    // `dockerfile:` spec (or a `ci.command`) read relative to this process's
    // own CWD/config instead would silently build (or run) from whatever the
    // *caller* (commonly the main checkout) has at that path, not the
    // feature branch's, the moment a feature edits its own `ci/Dockerfile`
    // or `.forgectl.yaml` and `run-ci` is invoked from elsewhere — see
    // `run-ci-dockerfile-cwd-resolution` and, for the command string itself,
    // `run-ci-command-not-worktree-scoped`. Computed once, up front — before
    // the branch-existence check below, which does not depend on it and
    // would find nothing here anyway for a branch with no worktree — and
    // reused for the command resolution below plus both `Some`/`None` arms
    // further down rather than calling `git_worktree_for_branch` twice.
    let worktree = forge_git::git_worktree_for_branch(&branch);

    // Checked before the branch-existence guard below, same as before the
    // configuration split introduced `resolve_ci_command_in`: a `run-ci`
    // with nothing configured anywhere refuses by name regardless of
    // whether the branch happens to exist yet, rather than reporting
    // "branch does not exist" for a feature that would have failed the same
    // way once it did.
    let ci_command = resolve_ci_command_in(db, worktree.as_deref())?;
    // Per-group commands come from the manifest at trunk, never from the
    // candidate's own `.forgectl.yaml` (`path-scoped-ci`).
    let group_commands = scope::pinned_group_commands(db, &trunk);
    let ci_workflow = resolve_ci_workflow_in(db, worktree.as_deref())?;
    if ci_command.is_empty() && group_commands.is_empty() && ci_workflow.is_empty() {
        return Err("no ci_command configured (use set-ci-command)".to_string());
    }
    // `flowd-gate-steps-from-pinned-flow-file`: a gate judged through a v2
    // listener has one step list, the flow file `ci.workflow` names, and
    // flowd resolves its steps from trunk. A project that sets only
    // `ci.command` has no file for flowd to read, so the run is refused
    // before an attempt begins.
    let v2_listener = forge_ci::v2_attempt::v2_listener_configured(db.config());
    if v2_listener && ci_workflow.is_empty() {
        return Err(format!(
            "{feature_id}: refused: this node names a flowd v2 listener, which resolves a gate's \
             steps from the flow file `ci.workflow` names in .forgectl.yaml, and this project \
             sets no `ci.workflow` (`ci.command` alone is for a node with no v2 listener). Set \
             `ci.workflow` to the gate flow file's path"
        ));
    }

    if !forge_git::git_branch_exists(&branch) {
        return Ok(format!(
            "{}: branch '{}' does not exist",
            feature_id, branch
        ));
    }

    // `run-ci-refuses-dirty-worktree`: the run tests the files on disk and
    // records its verdict against the branch sha, so a checkout holding
    // uncommitted tracked changes would credit them to a commit that lacks
    // them. Refused here, before the feature, a slot or a log is touched.
    refuse_dirty_checkout(feature_id, worktree.as_deref())?;

    // `ci-run-records-empty-sha`: only sync-branch records `branch_sha`, so a
    // run-ci with none used to start, submit and record its run under an
    // empty sha. Resolve the head from git as sync-branch does, record it on
    // the feature, and refuse by name before any worktree, log or flowd
    // request exists when git cannot name it.
    let branch_sha: Option<String> = match branch_sha {
        Some(sha) if !sha.is_empty() => Some(sha),
        _ => {
            let sha = forge_git::git_head_sha(&branch).filter(|s| !s.is_empty()).ok_or_else(|| {
                format!(
                    "{}: refused: could not resolve the head sha of branch '{}' (run sync-branch {})",
                    feature_id, branch, feature_id
                )
            })?;
            db.features.get_mut(feature_id).unwrap().branch_sha = Some(sha.clone());
            Some(sha)
        }
    };
    if let Some(sha) = branch_sha.as_deref() {
        refuse_head_not_recorded(feature_id, worktree.as_deref(), &branch, sha)?;
    }

    // `ctl-no-change-ci-skip`: a branch with no commit ahead of trunk has
    // nothing to test and nothing to merge. Decided before profile selection,
    // a slot, a log, an image or a container, so such a run costs nothing.
    // Any commit ahead, even one with an empty diff, still runs its profile
    // or the full command.
    if batch.is_none() && forge_git::git_branch_ahead(&branch, &trunk) == 0 {
        return Ok(record_no_change(db, feature_id, &branch, &trunk));
    }

    // Speculative queue composition: if this feature is in the queue,
    // build and test the speculative tree (trunk tip + entries ahead + branch).
    let is_queued = db.queue_position(feature_id).is_some();
    let speculative_info = if is_queued {
        let repo_dir = db
            .config()
            .project_root
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_string);
        match compose_speculative_tree(db, feature_id, repo_dir.as_deref().or(worktree.as_deref()))
        {
            Ok(comp) => Some(comp),
            Err(conflict) => {
                eject_entry_and_recompose(
                    db,
                    &conflict.conflicting_feature,
                    Some(conflict.conflicting_paths.clone()),
                    repo_dir.as_deref().or(worktree.as_deref()),
                );
                return Err(format!(
                    "{}: conflict while composing speculative tree: {}",
                    feature_id,
                    conflict.conflicting_paths.join(", ")
                ));
            }
        }
    } else {
        None
    };

    // Empty `selection` means the run is not scoped: one command, as ever.
    let selection: Vec<forge_core::ci_queue::CiSelection> = if group_commands.is_empty() {
        Vec::new()
    } else {
        let sha = branch_sha.clone().unwrap_or_else(|| branch.clone());
        let changed = scope::changed_paths(worktree.as_deref(), &trunk, &sha)?;
        let chosen = scope::expected_selection(db, &group_commands, &ci_command, &changed);
        if chosen.is_empty() {
            return Err("no ci_command configured (use set-ci-command)".to_string());
        }
        chosen
    };
    let scoped = !selection.is_empty();
    // `ci-green-survives-docs-only-trunk-merge`: when the head moved past a
    // green only by clean trunk merges that changed no code, the green still
    // covers the code and only the docs profile runs here. Checked again
    // from git now, whatever sync recorded, because this run is what makes
    // the feature ready. `carried` is the sha of the green that covers the
    // code.
    let carried: Option<(String, forge_core::ci_profile::CiProfile)> = if scoped {
        None
    } else {
        let base = db.features.get(feature_id).and_then(scope::carry_base);
        match (base, branch_sha.as_deref()) {
            (Some(base), Some(head)) if base != head => {
                let profiles = scope::pinned_profiles(db, &trunk);
                scope::docs_only_trunk_merge(worktree.as_deref(), &trunk, &base, head, &profiles)
                    .ok()
                    .map(|p| (base, p))
            }
            _ => None,
        }
    };
    // `ci-docs-only-profile`: with no group scoping in play, the first pinned
    // profile covering every changed path replaces the full command. Which
    // one ran is recorded on the result; the diff is never re-read for it.
    let profile: Option<forge_core::ci_profile::CiProfile> = if scoped {
        None
    } else if let Some((_, docs)) = &carried {
        Some(docs.clone())
    } else {
        let profiles = scope::pinned_profiles(db, &trunk);
        if profiles.is_empty() {
            None
        } else {
            let sha = branch_sha.clone().unwrap_or_else(|| branch.clone());
            let changed = scope::changed_paths(worktree.as_deref(), &trunk, &sha)?;
            forge_core::ci_profile::select_ci_profile(&profiles, &changed).cloned()
        }
    };
    // A node with no v2 listener runs the flow file's run steps in order, read
    // at the commit under test with flowd's own parser. A scoped selection or
    // a docs profile still names what it runs.
    let flow_commands: Option<Vec<String>> =
        if scoped || profile.is_some() || ci_workflow.is_empty() || v2_listener {
            None
        } else {
            let rev = branch_sha.clone().unwrap_or_else(|| branch.clone());
            let steps = gate_flow_steps_at(worktree.as_deref(), &rev, &ci_workflow)
                .map_err(|why| format!("{feature_id}: refused: {why}"))?;
            Some(steps.into_iter().map(|s| s.command).collect())
        };
    let commands_to_run: Vec<String> = if scoped {
        selection.iter().map(|s| s.command.clone()).collect()
    } else if let Some(p) = &profile {
        vec![p.command.clone()]
    } else if let Some(commands) = flow_commands {
        commands
    } else {
        vec![ci_command.clone()]
    };

    // Both checked before a worktree exists or a log is opened, same as the
    // guard above: a refused run must cost the caller nothing, and there is
    // no unconfined fallback for either failure
    // (`docs/technical/universal-isolation.md`) — a host without Docker, or
    // one with Docker but no image named anywhere, gets exactly this message
    // instead of a host-run gate recorded as if it were confined.
    let image_spec = db.effective_ci_image().to_string();
    if image_spec.is_empty() {
        return Err(
            "no CI image configured: set `sandbox.image` or `ci.image` in .forgectl.yaml (or \
             ~/.config/forgectl/config.yaml), so run-ci has an image to confine the CI command \
             in \u{2014} there is no unconfined fallback"
                .to_string(),
        );
    }
    // `flowd-ci-sandbox-without-docker`: a declared backend is probed, and
    // only it, before any worktree or log exists.
    if forge_core::ci_backend::is_declared(db.ci_sandbox(), db.ci_require()) {
        forge_sandbox::backend::select_backend(
            db.ci_sandbox(),
            db.ci_require(),
            forge_sandbox::backend::backend_available,
        )?;
        let base = worktree.clone().unwrap_or_else(|| ".".to_string());
        forge_core::ci_backend::refuse_unpinned_image(&image_spec, |path| {
            std::fs::read_to_string(std::path::Path::new(&base).join(path)).ok()
        })?;
    }
    forge_sandbox::refuse_without_docker()?;
    // `merge-ready-reasons-agree`: `peers` lists this run from here, not from
    // the slot after the image build, which can take minutes. Dropped with
    // the run, or when the slot below is held.
    let cfg = db.config().clone();
    let node_root = forge_ci::log::node_root(&cfg);
    // The enqueue stamp keeps the first submission's time across the retries a
    // `capacity busy (waiting)` refusal brings, so the wait is the real one.
    let enqueued_at = forge_ci::run_measures::stamp_enqueue(
        &node_root,
        feature_id,
        branch_sha.as_deref().unwrap_or(""),
        submitted_at,
    );
    let building = forge_ci::slots::BuildMarker::start(&node_root.join("slots"), feature_id);
    // `ctl-sandbox-build-prunes-live-run-tags`: the tag stays held until this
    // run returns, so another run's build never prunes it while this one is
    // queued, starting its container, or running.
    let forge_sandbox::ResolvedImage {
        image: resolved_image,
        hold: _image_hold,
    } = forge_sandbox::resolve_image_held_with(
        &image_spec,
        worktree.as_deref(),
        db.ci_docker_args(),
        &forge_sandbox::resolve_build_contexts(
            &db.config().ci_image_contexts.value,
            &db.config().build_context_grants.value,
        )?,
    )?;
    let mut sandbox = forge_core::SandboxConfig {
        image: resolved_image.clone(),
        env: db.ci_env_names().to_vec(),
        docker_args: db.ci_docker_args().to_vec(),
        ci_sandbox: db.ci_sandbox().to_vec(),
        ci_require: db.ci_require().to_string(),
        oci_images: db.config().ci_oci_images.value.clone(),
        ..Default::default()
    };
    // `rustc-cache-provided-by-forgectl`: refused here, before a slot, a log
    // or a container exists, when no static wrapper is installed.
    let rustc_wrapper = if db.config().ci_rustc_cache.value {
        let dir = db
            .config()
            .rustc_cache_bin_dir
            .clone()
            .or_else(forge_ci::rustc_cache::own_dir);
        let dir = dir.ok_or("ci.rustc_cache is set but forgectl cannot name its own directory")?;
        Some(forge_ci::rustc_cache::resolve(&dir)?)
    } else {
        None
    };
    let cost_workflow_hash = forge_ci::exec::cost_workflow_hash(
        &forge_ci::exec::ci_command_step(&ci_command, db.ci_capabilities(), db.ci_cache()),
        db.ci_env_names(),
        db.ci_docker_args(),
    )?;

    // --- capacity admission (computed, not typed) ---
    let slot_dir = node_root.join("slots");
    // Persistent build/dependency caches (`ci.cache`) — see
    // `forge_core::cache`'s module doc and
    // `docs/technical/universal-isolation.md`, "Per-step build caches".
    // Alongside `slot_dir`/`disk_dir` under this same per-repository
    // `node_root`, so a cache survives across `run-ci`/`sync-all`
    // invocations the same way this node's CI logs and slot files already
    // do.
    let cache_root = node_root.join("cache");
    // `ci-build-footprint-budget`: what CI keeps is bounded by a number the
    // operator sets. Evict the least recently used entries until the persistent
    // caches fit `ci.cache_budget_bytes` and the disk has
    // `ci.min_free_disk_bytes` free, or refuse this run by name. A live run's
    // directory is neither counted nor touched.
    // `ci-cache-auto-reclaim`: partitions of checkouts that are gone go first,
    // whatever the budget says, then the budget and the free-disk floor are
    // enforced; every removal is in the outcome that is logged and printed.
    let budget_outcome = {
        let free = || {
            forge_ci::capacity::free_bytes(&node_root)
                .or_else(|| forge_ci::capacity::free_bytes(&cfg.state_dir.value))
        };
        match forge_core::cache_budget::make_room(
            &cache_root,
            cfg.ci_cache_budget_bytes.value,
            cfg.ci_min_free_disk_bytes.value,
            &free,
            now_secs(),
            forge_core::cache_budget::IN_USE_GUARD_SECS,
            &forge_git::merged_into_trunk,
            forge_core::target_sweep::Policy {
                idle_days: cfg.ci_cache_sweep_idle_days.value,
                keep_runs: cfg.ci_cache_sweep_keep_runs.value,
            },
        ) {
            Ok(outcome) => outcome,
            Err((why, outcome)) => {
                for line in outcome.lines() {
                    eprintln!("{line}");
                }
                return Err(why);
            }
        }
    };
    if !budget_outcome.evicted.is_empty() || !budget_outcome.swept.is_empty() {
        for line in budget_outcome.lines() {
            eprintln!("{line}");
        }
    }
    let disk_dir = node_root.join("capacity").join("disk");
    let raw = forge_ci::capacity::observe_raw(&cfg.state_dir.value, &node_root);
    let usable =
        forge_ci::capacity::usable_from_raw(&raw, &forge_ci::capacity::headroom_from_config(&cfg));
    let pess = forge_ci::capacity::pessimistic_from_config(&cfg);
    let (total_slots, _which) = forge_ci::capacity::effective_slots(&cfg, &raw);
    // Estimate: p90 when history exists, else pessimistic default (never zero)
    let log_root_for_cost = forge_ci::log::log_root(&cfg);
    let estimate = {
        let report = forge_ci::log::costs(&log_root_for_cost, "ci").ok();
        let from_history = report.as_ref().and_then(|r| {
            r.estimates
                .iter()
                .find(|e| {
                    e.key.workflow_hash == cost_workflow_hash
                        && e.key.step == "ci"
                        && e.key.image == resolved_image
                })
                .and_then(forge_ci::capacity::JobEstimate::from_cost_estimate)
        });
        from_history.unwrap_or_else(|| forge_ci::capacity::JobEstimate::pessimistic(&pess))
    };
    let reserved = forge_ci::capacity::current_reserved(&slot_dir, &disk_dir);
    let holders = forge_ci::capacity::disk_holders_now(&disk_dir);
    if let Err(why) =
        forge_ci::capacity::can_admit_with_holders(&estimate, &usable, &reserved, Some(&holders))
    {
        return Err(format!("capacity busy (waiting): {}", why));
    }
    let mut slot =
        match forge_ci::slots::acquire_with_reservation(&slot_dir, total_slots, Some(&estimate)) {
            Ok(forge_ci::slots::Acquired::Slot(s)) => s,
            Ok(forge_ci::slots::Acquired::Busy { total }) => {
                return Err(format!(
                    "capacity busy: all {}/{} slot(s) held",
                    total, total
                ))
            }
            Err(e) => return Err(e),
        };
    drop(building);
    // The cpu cap this run's container gets, from what the other live runs
    // reserve right now (`forge_ci::cpu_cap`). Taken once the slot is held,
    // so the cap is recorded before any other run can read this one's share.
    let capped =
        forge_ci::cpu_cap::apply(&mut slot, &estimate, &usable, pess.cpu_millicores, &sandbox)?;
    let cpu_cap_millicores = capped.millicores;
    sandbox = capped.sandbox;

    // Taken once, before anything runs, and never taken again: it is the
    // partition this whole run is filed under, so a run that crosses midnight
    // stays in the directory it started in. The guards above have already
    // answered — a run that never happened gets no log.
    let started_at = now_secs();
    let log_root = forge_ci::log::log_root(db.config());
    let (run_log, mut log_note) =
        match forge_ci::log::RunLog::open(&log_root, feature_id, started_at) {
            Ok(log) => {
                // Written before the command is spawned, so a run killed halfway
                // still leaves a record of what was attempted.
                let _ = log.event(
                    "run_start",
                    started_at,
                    serde_json::json!({
                        "feature": feature_id,
                        "branch": branch,
                        "sha": branch_sha,
                        "command": ci_command,
                        "selection": selection,
                        "profile": profile.as_ref().map(|p| p.name.clone()),
                        "cpu_cap_millicores": cpu_cap_millicores,
                        "enqueued_at": enqueued_at,
                    }),
                );
                forge_ci::run_measures::clear_enqueue(&node_root, feature_id);
                // The cache budget's decision, in the run's own record.
                let _ = log.event(
                    "cache_budget",
                    started_at,
                    serde_json::to_value(&budget_outcome).unwrap_or_default(),
                );
                (Some(log), String::new())
            }
            // A log that cannot be written is reported, not fatal. CI answering
            // the gate matters more than the record of it, and a state directory
            // that is unwritable would otherwise take the gate down with it.
            Err(why) => (None, format!(" log=unwritten({})", why)),
        };

    // `forgectl-ci-shows-progress-cheapest-first`: the container carries a
    // name and labels naming the feature and the run, so `docker ps` and
    // `forgectl peers` tie a container to the run that owns it. The name goes
    // on the job's own container only, because one name is one container at a
    // time.
    let identity_run_id = match &run_log {
        Some(log) => log.run_id().to_string(),
        None => format!("{}-{}", started_at, feature_id),
    };
    sandbox
        .docker_args
        .extend(forge_ci::watch::label_args(feature_id, &identity_run_id));
    if options.no_fail_fast {
        sandbox.docker_args.push("-e".to_string());
        sandbox.docker_args.push(format!("{NO_FAIL_FAST_ENV}=1"));
    }
    // Unique on the shared daemon, not only within this state directory: two
    // projects or plan stores can mint the same run id in the same second.
    let job_name = forge_ci::watch::job_container_name(&identity_run_id);
    let watch = forge_ci::watch::start(
        forge_ci::watch::Config {
            feature: feature_id.to_string(),
            run_id: identity_run_id.clone(),
            log: run_log.clone(),
            note: Some(forge_ci::slots::live_path(slot.path())),
            // docker reads `--memory` units as binary: `12g` is 12 GiB.
            limit_hint: forge_sandbox::flag_value(&sandbox.docker_args, &["--memory", "-m"])
                .and_then(|v| forge_ci::watch::parse_memory_flag(&v)),
            memory_flag_basis: cfg.ci_memory_flag_basis.value,
            interval: std::time::Duration::from_secs(3),
        },
        std::sync::Arc::new(forge_ci::watch::CliDocker),
    );

    // If the branch lives in a worktree, run CI *there*. Git refuses to check
    // out a branch that is already in a worktree, so the old checkout-in-place
    // approach failed for exactly the features being actively worked on — and
    // the gate silently never ran. (`worktree` itself was already computed
    // above, before `resolved_image`, so image resolution and command
    // execution agree on which directory's content they use.)

    // The confined container is about to build/test whatever `worktree` (or,
    // absent one, this checkout after `git_checkout(&branch)` below) holds,
    // but it cannot compute its own sha: a bind-mounted worktree's `.git`
    // file points at a gitdir on the host the container cannot see, so both
    // `crates/core/build.rs`'s own live `git` call and
    // `tests/binary_version_stamp.rs`'s independent check would fail inside
    // it. Hand down the same answer computed out here — where the checkout
    // is actually reachable — instead: same `git rev-parse --short HEAD` /
    // `git status --porcelain` pair, just run on the host before the
    // container starts. See `FORGE_GIT_COMMIT_OVERRIDE` in both. Computed
    // per-arm below, not here: the `None` arm's checkout has not happened yet
    // at this point, so `dir: None` (this process's own cwd) would still
    // describe whatever branch was checked out *before* this call, not
    // `branch`.
    let with_override = |mut sandbox: forge_core::SandboxConfig, dir: Option<&str>| {
        if let Some(sha) = forge_git::git_describe_short_in(dir) {
            sandbox.docker_args.push("-e".to_string());
            sandbox
                .docker_args
                .push(format!("FORGE_GIT_COMMIT_OVERRIDE={}", sha));
        }
        sandbox
    };

    let capabilities = db.ci_capabilities().to_vec();
    let flowd_socket = db.config().flowd_socket.value.clone();
    let mut cache = db.ci_cache().to_vec();
    let rustc_events = match &rustc_wrapper {
        Some(w) => Some(forge_ci::rustc_cache::provision(
            w,
            forge_ci::rustc_cache::host_store().ok().as_deref(),
            forge_ci::rustc_cache::runs_privileged(&capabilities, &sandbox.docker_args),
            &node_root.join("rustc-cache-events"),
            &mut sandbox,
            &mut cache,
        )?),
        None => None,
    };
    let project = ledger_adopt::ledger_project(db);
    let ctx_sha = if let Some(ref spec) = speculative_info {
        spec.commit_sha.clone()
    } else {
        branch_sha.clone().unwrap_or_default()
    };
    let workflow_hash = db.config().ci_cost_workflow_hash();
    // `ci-run-outlives-submitter`: a light profile ran a different command
    // under the same hash, so the ledger line says which one. Ledger
    // adoption reads it back (`ledger_adopt::line_profile`).
    let workflow_source = ledger_adopt::with_profile_mark(
        db.config().ci_command.layer.describe(db.config()),
        profile.as_ref().map(|p| p.name.as_str()),
    );
    // The plan group this feature sits directly in (the lowest id when more
    // than one holds it), recorded on flowd's run ledger line. Nothing gates
    // on it: a plan group names no tag (`forgectl-groups-are-not-releases`).
    // Empty when it sits in none.
    let group = {
        let child = forge_core::GroupChild::Feature(feature_id.to_string());
        db.groups
            .values()
            .filter(|g| g.children.contains(&child))
            .map(|g| g.id.clone())
            .min()
            .unwrap_or_default()
    };
    let ledger_ctx = forge_ci::exec::RunLedgerContext {
        project: &project,
        sha: &ctx_sha,
        workflow_hash: &workflow_hash,
        workflow_source: &workflow_source,
        group: &group,
        allow_unconfined: false,
        run_id: "",
    };
    // `export-live-ci-run`: the plan says a run is in flight before the
    // command spawns, so a dashboard reading `forgectl export` can show it.
    mark_ci_run_live(db, feature_id, started_at);
    let checked_out_here = worktree.is_none();
    if let Some(ref spec) = speculative_info {
        if checked_out_here {
            if !forge_git::run_in("git", &["checkout", "--detach", &spec.commit_sha], None).exit_ok
            {
                clear_ci_run_live(db, feature_id);
                return Err(format!("failed to checkout {}", spec.commit_sha));
            }
        } else if let Some(ref wt) = worktree {
            let _ = forge_git::run_in("git", &["checkout", "--detach", &spec.commit_sha], Some(wt));
        }
    } else if checked_out_here && !forge_git::git_checkout(&branch) {
        clear_ci_run_live(db, feature_id);
        return Err(format!("failed to checkout {}", branch));
    }
    let run_dir = worktree.as_deref();
    let mut ci = forge_ci::CiResult {
        green: true,
        stdout: String::new(),
        stderr: String::new(),
        tests_collected: 0,
        tests_executed: 0,
        skipped: Vec::new(),
        package_selection: None,
        per_check: Vec::new(),
        cost: Default::default(),
        exit_code: None,
        interrupted: false,
        infrastructure_class: None,
    };
    // `flowd-ci-prefetch-step`: the networked prefetch and its verify run
    // first. A failure is a red run, and the job never starts.
    let mut prefetch_record: Option<forge_core::ci_prefetch::PrefetchRecord> = None;
    let mut job_ready = true;
    if !db.ci_prefetch().is_empty() {
        let prefetch_sandbox = with_override(sandbox.clone(), run_dir);
        let run = forge_ci::prefetch::PrefetchRun {
            entries: db.ci_prefetch(),
            cache: &cache,
            dir: run_dir.map(std::path::Path::new),
            sandbox: &prefetch_sandbox,
            flowd_socket: &flowd_socket,
            cache_root: Some(&cache_root),
            project: &project,
            sha: &ctx_sha,
            workflow_hash: &workflow_hash,
        };
        match run.run() {
            Ok((record, log)) => {
                ci.stdout.push_str(&log);
                cache = forge_ci::prefetch::job_cache(db.ci_prefetch(), &cache);
                prefetch_record = Some(record);
            }
            Err(failure) => {
                ci.stdout.push_str(&failure.stdout);
                ci.stderr.push_str(&failure.stderr);
                ci.stderr.push_str(&format!("{}\n", failure.message));
                ci.green = false;
                // A prefetch whose executor connection was lost decided
                // nothing either (`flowd-lazy-spawn-dies-silently`).
                ci.interrupted = forge_ci::executor_was_lost(&ci.stderr);
                if ci.interrupted {
                    ci.infrastructure_class = Some(forge_ci::InfrastructureClass::Executor);
                }
                job_ready = false;
            }
        }
    }
    // `forgectl-run-ci-uses-v2-execution-attempts`: a node that names a flowd
    // v2 listener runs the gate as one v2 execution attempt, and the receipt
    // flowd signed for it is the result's receipt. flowd resolves the steps
    // from the project it registered, so `commands_to_run` does not apply.
    // Only a node with no v2 listener takes the v1 `run_step` loop below.
    let mut v2_receipt: Option<forge_flowd_protocol::ExecutionReceipt> = None;
    if v2_listener && job_ready {
        let client_config = forge_ci::v2_attempt::client_config(db.config());
        let attempt =
            forge_ci::v2_attempt::run_v2_attempt(&forge_ci::v2_attempt::V2AttemptRequest {
                client_config: &client_config,
                project: &project,
                source_oid: &ctx_sha,
            });
        match attempt {
            Ok(done) => {
                ci.stdout.push_str(&done.log);
                ci.green = done.green;
                ci.interrupted = done.interrupted;
                ci.exit_code = done.exit_code;
                // A v2 attempt is lost when its exchange with flowd broke:
                // named by its log when the log says more, executor otherwise.
                if done.interrupted {
                    ci.infrastructure_class = Some(
                        forge_ci::classify_infrastructure_failure(
                            false,
                            done.exit_code,
                            &done.log,
                            0,
                        )
                        .filter(|c| *c != forge_ci::InfrastructureClass::Lost)
                        .unwrap_or(forge_ci::InfrastructureClass::Executor),
                    );
                }
                v2_receipt = done.receipt;
            }
            Err(why) => {
                // No attempt began, so nothing was decided: lost, not failed.
                ci.stderr.push_str(&format!("{why}\n"));
                ci.green = false;
                ci.interrupted = true;
                ci.infrastructure_class = Some(forge_ci::InfrastructureClass::Executor);
            }
        }
    }
    // `ci-flake-audit-and-recheck-log`: the open flake audits, for the CI
    // command's banner, its provisional skips and its expiry gate. A v2
    // attempt resolves its steps in flowd and does not carry them yet.
    let flake_env: Vec<(String, String)> =
        forge_core::flake_audit::ci_env_value(&db.flake_audits, feature_id, now_secs())
            .map(|v| vec![(forge_core::flake_audit::CI_ENV.to_string(), v)])
            .unwrap_or_default();
    if job_ready && !v2_listener {
        // The walk is the driver's: the commands are the steps of one chain
        // and the port below runs each (`command_walk`).
        let mut run_one = |command: &str| {
            let mut sandbox = with_override(sandbox.clone(), run_dir);
            sandbox.docker_args.push("--name".to_string());
            sandbox.docker_args.push(job_name.clone());
            // `forgectl-late-ci-record-keeps-counts`: a scoped run's ledger
            // lines name their command, so a later reader of the ledger can
            // tell that every group ran.
            let marked = ledger_adopt::with_command_mark(&workflow_source, command, scoped);
            let command_ctx = forge_ci::exec::RunLedgerContext {
                workflow_source: &marked,
                ..ledger_ctx
            };
            forge_ci::run_ci_script_in_with_grants_env(
                command,
                run_dir,
                Some(&sandbox),
                &capabilities,
                &flowd_socket,
                Some(&command_ctx),
                &cache,
                Some(&cache_root),
                &flake_env,
            )
        };
        let mut port = command_walk::V1Commands {
            ci: &mut ci,
            scoped,
            run_one: &mut run_one,
        };
        let walked = command_walk::walk_commands(&commands_to_run, true, &mut port);
        if let Err(why) = walked {
            // The walk itself broke, so no verdict was reached: red, not green.
            ci.stderr.push_str(&format!(
                "{why}
"
            ));
            ci.green = false;
        }
    }
    if checked_out_here {
        let _ = forge_git::git_checkout(&trunk);
    } else if speculative_info.is_some() {
        if let Some(ref wt) = worktree {
            let _ = forge_git::run_in("git", &["checkout", &branch], Some(wt));
        }
    }
    let rustc_report = rustc_wrapper
        .as_ref()
        .zip(rustc_events.as_ref())
        .map(|(w, p)| forge_ci::rustc_cache::collect(w, p));
    if let Some(r) = &rustc_report {
        ci.stdout.push_str(&format!(
            "\nforge-rustc-cache {} ({}): {} hit(s) ({} from the host store), {} miss(es); host store {}\n",
            r.version, r.sha, r.hits, r.host_hits, r.misses, r.host_store
        ));
    }
    let ended_at = now_secs();
    let watched = watch.finish();
    // `ci-run-records-oom-kill-as-infrastructure-failure`: the watcher reads
    // the container's `memory.events`, and ci/memory-guard.py prints the same
    // fact on stderr for a kill too short to poll. Either is memory
    // exhaustion, not a test verdict, whatever status or report the command
    // gave. The log line covers the v2 arm, whose attempt log is stdout.
    let memory_exhausted = watched.memory_exhausted()
        || forge_ci::memory_was_exhausted(&ci.stdout)
        || forge_ci::memory_was_exhausted(&ci.stderr);
    if memory_exhausted {
        ci.green = false;
        ci.interrupted = true;
        ci.infrastructure_class = Some(forge_ci::InfrastructureClass::Memory);
        forge_ci::name_infrastructure_class(&mut ci.stderr, forge_ci::InfrastructureClass::Memory);
    }
    // `ci-infrastructure-failure-classes-and-per-check-outcomes`: a rerun
    // lost again is red, and keeps its class.
    settle_attempt(&mut ci, prior);
    // The container's own cpu.stat, as the watcher read it. The executor's
    // figure wins when it has one. Unreadable stays `None`, never `0`.
    if ci.cost.cpu_time_usec.is_none() {
        ci.cost.cpu_time_usec = watched.cpu_time_usec;
    }
    // The slot — and with it the worktree share this run was admitted
    // against — goes back now: the container has exited. What the run still
    // holds is its retained log, reserved below once the log is written
    // (`ci-disk-reservations-never-released`).
    drop(slot);

    if let Some(log) = &run_log {
        // One record per printed line, so `grep -r` over the log root matches
        // a line somebody can read rather than a whole run escaped into one
        // JSON string.
        //
        // A write that fails is reported rather than swallowed. It is still
        // not fatal — the gate's answer matters more than the record of it —
        // but the feature is about to claim this log as the evidence behind
        // its verdict, and a disk that filled up half way through would
        // otherwise leave a truncated file that the message calls `log=<path>`
        // as if it were whole.
        let mut trouble: Vec<String> = Vec::new();
        let mut note = |result: Result<(), String>| {
            if let Err(why) = result {
                trouble.push(why);
            }
        };
        // A gate the watcher did not see in the live container (a run too
        // short to poll, or a container gone before the last look) is
        // written from the finished output.
        let missed: Vec<forge_ci::gates::GateEvent> = forge_ci::gates::events_in(&ci.stdout)
            .into_iter()
            .filter(|event| !watched.seen.has_seen_event(event))
            .collect();
        note(forge_ci::gates::write_events(log, &missed));
        note(log.output("stdout", ended_at, &ci.stdout));
        note(log.output("stderr", ended_at, &ci.stderr));
        if let Some(r) = &rustc_report {
            note(log.event(
                "rustc_cache",
                ended_at,
                serde_json::to_value(r).unwrap_or_default(),
            ));
        }
        let mut run_end = serde_json::json!({
            "green": ci.green,
            "duration_secs": ended_at.saturating_sub(started_at),
            "worktree": worktree,
            "selection": selection,
            "profile": profile.as_ref().map(|p| p.name.clone()),
            "cpu_cap_millicores": cpu_cap_millicores,
        });
        if let (Some(object), Some(extra)) = (
            run_end.as_object_mut(),
            watched.run_end_fields().as_object().cloned(),
        ) {
            object.extend(extra);
        }
        run_end["fail_fast"] = serde_json::json!(!options.no_fail_fast);
        if let Some(record) = &prefetch_record {
            run_end["prefetch"] = serde_json::to_value(record).unwrap_or_default();
        }
        note(log.event("run_end", ended_at, run_end));
        // A scoped run's cost is not the default command's cost, and the
        // estimate for the default is keyed by it, so only unscoped runs
        // feed that history.
        if !scoped {
            note(log.cost(
                ended_at,
                &forge_ci::log::CostSample {
                    format_version: forge_ci::log::COST_FORMAT_VERSION,
                    key: forge_ci::log::CostKey {
                        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
                        workflow_hash: cost_workflow_hash.clone(),
                        step: "ci".to_string(),
                        image: resolved_image.clone(),
                    },
                    conclusion: if ci.green {
                        "success".to_string()
                    } else if ci.interrupted {
                        "interrupted".to_string()
                    } else {
                        "failure".to_string()
                    },
                    cost: ci.cost.clone(),
                },
            ));
        }
        log_note = match trouble.first() {
            Some(why) => format!(" log={}(incomplete: {})", log.path().display(), why),
            None => format!(" log={}", log.path().display()),
        };
        // Persist what this finished run keeps holding: its retained log, as
        // measured now that it is written. Released by `forgectl ci prune`
        // once the log itself is gone.
        let _ = forge_ci::capacity::persist_disk_reservation(
            &disk_dir,
            log.run_id(),
            forge_ci::capacity::retained_log_reservation(log.path()),
        );
    }

    // Keep what CI said, so a failure can be handed back to the agent.
    // Bounded: this lands in the database and in a prompt.
    let mut combined = String::new();
    if !ci.stdout.trim().is_empty() {
        combined.push_str(ci.stdout.trim());
    }
    if !ci.stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(ci.stderr.trim());
    }

    let this_attempt = attempt_of(
        &ci,
        prior.len() as u32 + 1,
        ended_at,
        run_log.as_ref().map(|log| log.run_id().to_string()),
    );
    *attempt_out = Some(this_attempt.clone());

    // Record this run as a config-keyed step result in the plan repo, so a
    // project that has set `ci.required_checks` can be satisfied by an
    // actual `run_ci` execution and not only by a test writing the file
    // directly (`ci-results-keyed-by-config`). `run_ci` only ever executes
    // the single configured `ci_command`, so the step name is always `"ci"`
    // — the one step this function can produce evidence for; a project
    // whose `required_checks` name anything else is not satisfiable by this
    // path today, since `ci.workflow`'s named steps are declared but nothing
    // executes them yet (`CiSection::workflow`'s own doc comment). `ci.command`
    // plus `required_checks: ['ci']` — the one shape this function CAN
    // satisfy — is the shape `ProjectConfig::validate` accepts as the plain-
    // command special case (`crates/core/src/config.rs`, the `check ==
    // forge_core::plan::results::WORKFLOW_NAME` branch); naming anything else
    // in `required_checks` alongside a plain `ci.command` is refused at parse
    // time, before this function ever runs.
    //
    // Best-effort and silent on failure: the legacy `ci_checks_green` field
    // set just below is still the verdict of record for every project that
    // has not opted into `required_checks`, so a store that is not (yet) a
    // real plan repo — as in most of this function's own unit tests, which
    // construct a bare `Database` with no `store_path` — must not fail the
    // gate over a write this function's caller may not even be relying on.
    if let Some(store) = db.config().store_path.clone() {
        if let Some(sha) = branch_sha.clone() {
            let key = forge_core::plan::results::ResultKey {
                sha,
                workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
                workflow_hash: db.config().ci_cost_workflow_hash(),
                image: db.effective_ci_image().to_string(),
            };
            // On a v2 node the receipt is the one flowd signed for the
            // attempt, never one this process signs: no local key is read,
            // and a run flowd signed nothing for records no receipt.
            let receipt_key = if v2_listener {
                None
            } else {
                forge_ci::receipt_producer::node_key("forgectl-local")
            };
            let repo_dir = std::env::current_dir().unwrap_or_default();
            let mut record = ci_step_record(
                &store,
                &key,
                &ci,
                ended_at,
                started_at,
                &selection,
                profile.as_ref().map(|p| p.name.as_str()),
                (receipt_key.as_ref(), &repo_dir, &trunk),
            );
            record.prefetch = prefetch_record.clone();
            if v2_listener {
                record.receipt = v2_receipt.clone();
            }
            if let Some(ref spec) = speculative_info {
                record.speculative_tree = Some(spec.tree_sha.clone());
                record.speculative_entries = spec.entries_included.clone();
            }
            // A rerun keeps every attempt, the lost one first.
            if !prior.is_empty() {
                record.attempts = prior.to_vec();
                record.attempts.push(this_attempt.clone());
            }
            if let Err(why) = forge_core::plan::results::write_step_result(&store, &record) {
                log_note.push_str(&format!(" ci-result-write-failed({})", why));
            }
            // `ci-per-check-evidence-carry-forward`: in shadow mode, the
            // admission record of what reuse would have done. It gates nothing.
            // A batch tip is not a candidate reuse carries from.
            let reuse_note = batch
                .is_none()
                .then(|| {
                    evidence_reuse::record_shadow(
                        db,
                        evidence_reuse::ShadowRun {
                            source: db.features.get(feature_id).and_then(scope::carry_base),
                            worktree: worktree.as_deref(),
                            trunk: &trunk,
                            result: &record,
                            run_id: run_log.as_ref().map(|log| log.run_id()),
                            queued: speculative_info.is_some(),
                            decided: prior.is_empty()
                                && !ci.interrupted
                                && ci.infrastructure_class.is_none(),
                            commands: &commands_to_run,
                        },
                    )
                })
                .flatten();
            if let Some(note) = reuse_note {
                log_note.push_str(&format!(" {note}"));
            }
        }
    }

    let run_id = run_log.as_ref().map(|log| log.run_id().to_string());
    if let Some(subject) = batch {
        // `forgectl-batch-ci-through-flowd`: the verdict goes on the batch
        // record. No member's CI fields change.
        batch::store_run_verdict(db, feature_id, subject, &ci, run_id, ended_at);
        let label = match (ci.green, ci.interrupted) {
            (true, _) => "PASS",
            (false, true) => "INTERRUPTED",
            (false, false) => "FAIL",
        };
        return Ok(format!(
            "{feature_id}: batch ci={label} tip={}{log_note}",
            subject.tip
        ));
    }
    let f = db.features.get_mut(feature_id).unwrap();
    f.ci_run_started_at = None;
    f.ci_run_pid = None;
    f.ci_checks_green = ci.green;
    // `killed-ci-run-recorded-as-failure`: a run that ended by a signal or a
    // lost executor with no report is interrupted, not failed — a lost
    // outcome is Unknown. `check_merge_ready` names it `ci-interrupted`.
    f.ci_interrupted = ci.interrupted;
    f.ci_infrastructure_class = ci.infrastructure_class.map(|c| c.as_str().to_string());
    // Whatever the `ci_command` reported via `FORGECTL_CI_REPORT`
    // (`forge_ci::run_ci_script_in`, `ci-zero-tests-blocks-merge`) — `0` when
    // it wrote nothing, which is every `ci_command` today and stays read as
    // *unknown* rather than *failed* by `check_merge_ready`.
    f.ci_tests_collected = ci.tests_collected;
    f.ci_tests_executed = ci.tests_executed;
    f.ci_tests_skipped = ci.skipped.len() as u32;
    // Stamp which commit CI actually ran against, so a later rebase can be
    // told apart from the commit this verdict is about — see "ci-stale" in
    // check_merge_ready.
    f.ci_head_sha = f.branch_sha.clone();
    // A carried run covers only the documents of the merged head; the code
    // stays covered by the green it was carried from. Any other run covers
    // the code at its own head.
    f.ci_code_sha = carried.as_ref().map(|(code, _)| code.clone());
    // The link from this verdict back to the log that explains it — and the
    // only thing that stops retention deleting the partition it is in while
    // the feature is still in the active set.
    f.ci_run_id = run_id;
    f.ci_output = if combined.is_empty() {
        None
    } else {
        Some(truncate(&combined, CI_OUTPUT_LIMIT))
    };

    let retention_note = match enforce_log_policy(db, &log_root, ended_at) {
        Some(note) => format!(" retention: {}", note),
        None => String::new(),
    };

    if let Some(ref spec) = speculative_info {
        if ci.green {
            if let Some(entry) = db.queue_entry_mut(feature_id) {
                entry.speculative_tree = Some(spec.tree_sha.clone());
                entry.speculative_commit = Some(spec.commit_sha.clone());
                entry.speculative_entries = spec.entries_included.clone();
                entry.expected_trunk_parent = Some(spec.expected_trunk_parent.clone());
            }
        } else if !speculative_queue::is_in_recompose()
            && !needs_infrastructure_rerun(&this_attempt)
        {
            let repo_dir = db
                .config()
                .project_root
                .as_ref()
                .and_then(|p| p.to_str())
                .map(str::to_string);
            speculative_queue::eject_entry_and_recompose(
                db,
                feature_id,
                None,
                repo_dir.as_deref().or(worktree.as_deref()),
            );
        }
    }

    let status_label = match (ci.green, ci.interrupted, ci.infrastructure_class) {
        (true, _, _) => "PASS".to_string(),
        (false, true, Some(class)) => format!("INTERRUPTED({class})"),
        (false, true, None) => "INTERRUPTED".to_string(),
        (false, false, Some(class)) => format!("FAIL(infrastructure {class})"),
        (false, false, None) => "FAIL".to_string(),
    };
    let where_label = match &worktree {
        Some(dir) => format!(" in={}", dir),
        None => String::new(),
    };
    let selection_label = if scoped {
        format!(" selected=[{}]", scope::describe(&selection))
    } else {
        String::new()
    };
    let profile_label = match (&profile, &carried) {
        (Some(p), Some((code, _))) => format!(" profile={} code-covered-by={}", p.name, code),
        (Some(p), None) => format!(" profile={}", p.name),
        (None, _) => String::new(),
    };
    let memory_label = if memory_exhausted {
        format!(
            " memory=OOM-KILLED(oom_kill {}, working set {} of {} bytes)",
            watched.oom_kill.unwrap_or(0),
            watched
                .peak_working_set_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            watched.memory_limit_bytes.unwrap_or(0)
        )
    } else if watched.memory_high() {
        format!(
            " memory=HIGH(basis {}, peak {} of {} bytes, working set {} bytes, above {}%)",
            watched.memory_flag_basis.as_str(),
            watched.peak_memory_bytes.unwrap_or(0),
            watched.memory_limit_bytes.unwrap_or(0),
            watched
                .peak_working_set_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            forge_ci::watch::MEMORY_FLAG_PERCENT
        )
    } else {
        String::new()
    };
    // `ci-shell-gate-writes-no-test-report-reads-as-executed-zero`: the
    // stderr above is cut at 200 characters, so a green run with no report
    // says so on its own line, where a long gate log cannot hide it.
    let no_report_note = if ci.green && ci.tests_collected == 0 {
        format!("\n{}: {}", feature_id, forge_ci::NO_REPORT_WARNING.trim())
    } else {
        String::new()
    };
    Ok(format!(
        "{}: ci={}{}{}{}{}{}{} stdout={} stderr={}{}",
        feature_id,
        status_label,
        where_label,
        selection_label,
        profile_label,
        memory_label,
        log_note,
        retention_note,
        truncate(&ci.stdout, 200),
        truncate(&ci.stderr, 200),
        no_report_note,
    ))
}

/// Fold one `ci.command`'s result into the run's. The outcome — green,
/// exit status, and whether it was lost rather than decided — is the last
/// command's, since the loop stops at the first that is not green.
///
/// `flowd-lazy-spawn-dies-silently`: `interrupted` was dropped here, so a
/// flowd that died mid-exchange (`flowd protocol error: ... failed to fill
/// whole buffer`), which `forge_ci` already classifies as a lost executor,
/// reached the plan as a red run.
fn absorb_command_result(ci: &mut forge_ci::CiResult, one: forge_ci::CiResult) {
    ci.stdout.push_str(&one.stdout);
    ci.stderr.push_str(&one.stderr);
    ci.tests_collected += one.tests_collected;
    ci.tests_executed += one.tests_executed;
    ci.skipped.extend(one.skipped);
    ci.per_check.extend(one.per_check);
    // The last command's record stands, like its exit status: ci.command may
    // list several, and only the one that ran the packages writes a selection.
    if one.package_selection.is_some() {
        ci.package_selection = one.package_selection;
    }
    ci.cost = one.cost;
    ci.green = one.green;
    ci.exit_code = one.exit_code;
    ci.interrupted = one.interrupted;
    ci.infrastructure_class = one.infrastructure_class;
}

/// Whether this process has already applied the log policy.
///
/// Retention is enforced by forgectl rather than by a cron job running
/// `find -delete`, and a CI run is the natural moment: it is when the log root
/// last grew. Once per process, though — an auto loop running twenty features
/// should walk the partitions once, not twenty times.
static LOG_POLICY_APPLIED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Apply the configured retention and compression policy, and report it only
/// if something actually moved.
///
/// A node with no policy configured is left completely alone — `retention_days`
/// defaults to `0`, which means keep forever, and the flag is not even claimed
/// in that case so that a node which later configures one still gets its first
/// pass. A failure here is a note on the CI message and never an error: a
/// retention problem must not turn a green run red.
fn enforce_log_policy(db: &Database, root: &std::path::Path, now: u64) -> Option<String> {
    let config = db.config();
    if config.log_retention_days.value == 0 && !config.log_compress_beyond_horizon.value {
        return None;
    }
    if LOG_POLICY_APPLIED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let prune_result = forge_ci::log::prune(root, db, now, false);
    // Reconcile disk reservations: logs that disappeared free their disk reservation
    {
        let cfg = db.config();
        let node_root = forge_ci::log::node_root(cfg);
        let disk_dir = node_root.join("capacity").join("disk");
        let _ = forge_ci::capacity::reconcile_disk_reservations(&disk_dir, root);
    }
    match prune_result {
        Ok(report) if report.changed_nothing() => None,
        Ok(report) => Some(report.summary()),
        // What the pass managed before it stopped comes back with the error,
        // because by then it may already have removed directories and this
        // note is the only place that will ever say so.
        Err(failure) => Some(format!(
            "{} then stopped ({})",
            failure.report.summary(),
            failure.why
        )),
    }
}

/// What running every gate for one feature said, and whether they all ran.
///
/// The messages were the whole return value until callers started needing the
/// second half. `forgectl sync-all` printed them and exited 0 whatever they said,
/// which made `workctl`'s "do not merge on a state that would not refresh"
/// guard unreachable: the harness decides staleness from this command's exit
/// status, and the status could not go non-zero.
pub struct SyncReport {
    /// One line per gate, in the order they ran, plus any status change.
    pub messages: Vec<String>,
    /// Gates that returned an error rather than a verdict.
    pub failed_gates: usize,
}

impl SyncReport {
    /// Whether every gate that applies to this feature actually ran.
    ///
    /// A gate that ran and said "no" — CI red, a branch that does
    /// not exist yet — is not a failure: it is the answer, and the feature's
    /// own record now carries it.
    pub fn every_gate_ran(&self) -> bool {
        self.failed_gates == 0
    }
}

/// Run every gate for a feature, reporting what each one said.
///
/// Failures are reported, not dropped. Silently swallowing them hid a bug where
/// CI never ran for any feature that had a worktree, leaving `ci_checks_green`
/// false forever with nothing in the output to explain why.
pub fn sync_all_feature(db: &mut Database, feature_id: &str) -> SyncReport {
    // Order matters: sync_branch records the SHA the later gates report against.
    let gates = vec![
        ("sync-branch", sync_branch(db, feature_id)),
        ("ci", run_ci(db, feature_id)),
    ];

    let mut failed_gates = 0;
    let mut messages: Vec<String> = gates
        .into_iter()
        .map(|(gate, result)| match result {
            Ok(m) => m,
            Err(e) => {
                failed_gates += 1;
                format!("{}: {} FAILED: {}", feature_id, gate, e)
            }
        })
        .collect();

    // Recomputed again here, not just inside sync_branch above: only once CI
    // has also run does the feature have enough fresh state to
    // potentially reach `coded` or `qa`.
    if let Some(f) = db.features.get_mut(feature_id) {
        let old_status = f.status;
        if recompute_status(f, now_secs()) {
            messages.push(format!(
                "{}: status: {} -> {}",
                feature_id, old_status, f.status
            ));
        }
    }
    SyncReport {
        messages,
        failed_gates,
    }
}

/// Truncate to `max` characters.
///
/// Counted in characters, not bytes: CI output is arbitrary program output and
/// slicing it at a byte offset would panic the moment a test printed a
/// multi-byte character near the cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{}...", kept)
}

#[cfg(test)]
mod tests {
    include!("tests/sync.rs");
    include!("tests/sync_sweep.rs");
    include!("tests/sync_stale_head.rs");
    // See that file's own header comment for why this is a separate file
    // `include!`d into the same module rather than a `mod` of its own.
    include!("tests/ci_command_worktree.rs");
    include!("tests/scope.rs");
    include!("tests/package_scope.rs");
    include!("tests/verdict_trunk.rs");
    include!("tests/receipt.rs");
    include!("tests/empty_sha.rs");
    include!("tests/rustc_cache.rs");
    include!("tests/prefetch.rs");
    include!("tests/env_parity.rs");
    include!("tests/review_red_ci.rs");
    include!("tests/dirty_worktree.rs");
    include!("tests/docs_trunk_merge.rs");
    include!("tests/no_change.rs");
    include!("tests/export_live.rs");
    include!("tests/v2_attempt.rs");
    include!("tests/speculative_queue.rs");
    include!("tests/infrastructure_rerun.rs");
    include!("tests/evidence_reuse.rs");
    include!("tests/run_ci_walk.rs");
}
