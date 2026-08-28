use forge_core::{recompute_status, Database, FeatureStatus};

/// How much CI output to keep on a feature. Enough for a failure to be
/// diagnosable, bounded because it is persisted and pasted into prompts.
const CI_OUTPUT_LIMIT: usize = 4000;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
            return Ok(format!(
                "{}: branch '{}' gone; found '{}' in {} at {}{}",
                feature_id,
                branch,
                subject,
                trunk,
                &sha[..8],
                if changed {
                    format!(" status: {} -> {}", old_status, FeatureStatus::Merged)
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
        if f.merge_commit.is_none() && f.branch_sha.is_some() {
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

    let f = db.features.get_mut(feature_id).unwrap();
    f.branch_sha = Some(sha.clone());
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
    // proposed/specced/in-progress apart; reaching coded/qa needs CI and
    // review too, which is why `sync_all_feature` recomputes again at the end.
    let old_status = f.status;
    let status_note = if recompute_status(f, now_secs()) {
        format!(" status: {} -> {}", old_status, f.status)
    } else {
        String::new()
    };

    Ok(format!(
        "{}: branch='{}' sha={} merged={} ahead={} mergeable={}{}",
        feature_id,
        branch,
        &sha[..8],
        merged,
        ahead,
        mergeable,
        status_note
    ))
}

pub fn run_ci(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let ci_command = db.effective_ci_command().to_string();
    if ci_command.is_empty() {
        return Err("no ci_command configured (use set-ci-command)".to_string());
    }

    let f = db
        .features
        .get(feature_id)
        .ok_or_else(|| format!("feature {} not found", feature_id))?;
    let branch = f.branch_name.clone();
    let branch_sha = f.branch_sha.clone();
    let trunk = db.effective_default_branch().to_string();

    if !forge_git::git_branch_exists(&branch) {
        return Ok(format!(
            "{}: branch '{}' does not exist",
            feature_id, branch
        ));
    }

    // Both checked before a worktree exists or a log is opened, same as the
    // guard above: a refused run must cost the caller nothing, and there is
    // no unconfined fallback for either failure
    // (`docs/technical/universal-isolation.md`) — a host without Docker, or
    // one with Docker but no image named anywhere, gets exactly this message
    // instead of a host-run gate recorded as if it were confined.
    let image = db.effective_ci_image().to_string();
    if image.is_empty() {
        return Err(
            "no CI image configured: set `sandbox.image` or `ci.image` in .forgectl.yaml (or \
             ~/.config/forgectl/config.yaml), so run-ci has an image to confine the CI command \
             in \u{2014} there is no unconfined fallback"
                .to_string(),
        );
    }
    forge_sandbox::refuse_without_docker()?;
    let sandbox = forge_core::SandboxConfig {
        image,
        env: db.ci_env_names().to_vec(),
        docker_args: db.ci_docker_args().to_vec(),
        ..Default::default()
    };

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
                    }),
                );
                (Some(log), String::new())
            }
            // A log that cannot be written is reported, not fatal. CI answering
            // the gate matters more than the record of it, and a state directory
            // that is unwritable would otherwise take the gate down with it.
            Err(why) => (None, format!(" log=unwritten({})", why)),
        };

    // If the branch lives in a worktree, run CI *there*. Git refuses to check
    // out a branch that is already in a worktree, so the old checkout-in-place
    // approach failed for exactly the features being actively worked on — and
    // the gate silently never ran.
    let worktree = forge_git::git_worktree_for_branch(&branch);
    let ci = match &worktree {
        Some(dir) => forge_ci::run_ci_script_in(&ci_command, Some(dir), Some(&sandbox)),
        None => {
            if !forge_git::git_checkout(&branch) {
                return Err(format!("failed to checkout {}", branch));
            }
            let ci = forge_ci::run_ci_script(&ci_command, Some(&sandbox));
            let _ = forge_git::git_checkout(&trunk);
            ci
        }
    };
    let ended_at = now_secs();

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
        note(log.output("stdout", ended_at, &ci.stdout));
        note(log.output("stderr", ended_at, &ci.stderr));
        note(log.event(
            "run_end",
            ended_at,
            serde_json::json!({
                "green": ci.green,
                "duration_secs": ended_at.saturating_sub(started_at),
                "worktree": worktree,
            }),
        ));
        log_note = match trouble.first() {
            Some(why) => format!(" log={}(incomplete: {})", log.path().display(), why),
            None => format!(" log={}", log.path().display()),
        };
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
                workflow_hash: db.config().ci_workflow_hash(),
                image: db.effective_ci_image().to_string(),
            };
            let record = forge_core::plan::results::StepResultFile {
                format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
                sha: key.sha.clone(),
                workflow: key.workflow.clone(),
                workflow_hash: key.workflow_hash.clone(),
                image: key.image.clone(),
                step: "ci".to_string(),
                conclusion: if ci.green {
                    forge_core::StepConclusion::Success
                } else {
                    forge_core::StepConclusion::Failure
                },
                tests_collected: ci.tests_collected,
                tests_executed: ci.tests_executed,
                recorded_at: ended_at,
            };
            if let Err(why) = forge_core::plan::results::write_step_result(&store, &record) {
                log_note.push_str(&format!(" ci-result-write-failed({})", why));
            }
        }
    }

    let f = db.features.get_mut(feature_id).unwrap();
    f.ci_checks_green = ci.green;
    // Whatever the `ci_command` reported via `FORGECTL_CI_REPORT`
    // (`forge_ci::run_ci_script_in`, `ci-zero-tests-blocks-merge`) — `0` when
    // it wrote nothing, which is every `ci_command` today and stays read as
    // *unknown* rather than *failed* by `run_review`/`check_merge_ready`.
    f.ci_tests_collected = ci.tests_collected;
    f.ci_tests_executed = ci.tests_executed;
    // Stamp which commit CI actually ran against, so a later rebase can be
    // told apart from the commit this verdict is about — see "ci-stale" in
    // check_merge_ready.
    f.ci_head_sha = f.branch_sha.clone();
    // The link from this verdict back to the log that explains it — and the
    // only thing that stops retention deleting the partition it is in while
    // the feature is still in the active set.
    f.ci_run_id = run_log.as_ref().map(|log| log.run_id().to_string());
    f.ci_output = if combined.is_empty() {
        None
    } else {
        Some(truncate(&combined, CI_OUTPUT_LIMIT))
    };

    let retention_note = match enforce_log_policy(db, &log_root, ended_at) {
        Some(note) => format!(" retention: {}", note),
        None => String::new(),
    };

    let status_label = if ci.green { "PASS" } else { "FAIL" };
    let where_label = match &worktree {
        Some(dir) => format!(" in={}", dir),
        None => String::new(),
    };
    Ok(format!(
        "{}: ci={}{}{}{} stdout={} stderr={}",
        feature_id,
        status_label,
        where_label,
        log_note,
        retention_note,
        truncate(&ci.stdout, 200),
        truncate(&ci.stderr, 200),
    ))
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
    match forge_ci::log::prune(root, db, now, false) {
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

pub fn sync_review(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let sha = db
        .features
        .get(feature_id)
        .and_then(|f| f.branch_sha.clone())
        .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

    let f = db.features.get(feature_id).unwrap();
    let verdict = forge_ci::run_review(f.ci_tests_executed, f.ci_tests_collected, f.status);

    let f = db.features.get_mut(feature_id).unwrap();
    f.review_verdict = verdict;
    f.review_head_sha = Some(sha.clone());

    Ok(format!(
        "{}: review={} sha={}",
        feature_id,
        verdict,
        &sha[..8]
    ))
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
    /// A gate that ran and said "no" — CI red, review fail, a branch that does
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
    let mut gates = vec![
        ("sync-branch", sync_branch(db, feature_id)),
        ("ci", run_ci(db, feature_id)),
    ];
    // Review is asked for only once there is something to review. It reports
    // "no SHA (run sync-branch first)" as an error, which is the right answer
    // to `forgectl sync-review` run out of order but not to a proposed feature
    // whose branch does not exist yet — and counting that as a failed gate
    // would make `sync-all-features` red on every plan that has one.
    if db
        .features
        .get(feature_id)
        .is_some_and(|f| f.branch_sha.is_some())
    {
        gates.push(("review", sync_review(db, feature_id)));
    } else {
        gates.push((
            "review",
            Ok(format!("{}: review skipped: no branch yet", feature_id)),
        ));
    }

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
    // and review have also run does the feature have enough fresh state to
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
    use super::*;
    use forge_core::{Feature, FeatureKind, FeatureStatus, GateVerdict};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// These tests drive git through the *process* working directory, which is
    /// global state, so they must not run concurrently with each other.
    static CWD: Mutex<()> = Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        // A panicking test poisons the lock; the guarded state is just cwd, so
        // recovering is correct here rather than cascading failures.
        CWD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn skip_without_docker() -> bool {
        if forge_sandbox::docker_available() {
            return false;
        }
        eprintln!("skipping: no docker on this host");
        true
    }

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .expect("failed to run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn feature(id: &str, branch: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: branch.to_string(),
            status: FeatureStatus::Specced,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 1,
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

    /// `feature`, plus every field `check_merge_ready` checks that `run_ci`
    /// does not touch — so a test exercising the CI-derived reasons
    /// (`ci-report-missing`, `tests-did-not-execute`) does not also trip over
    /// `draft`, `acceptance-criteria-empty`, `review-fail` or a `branch_sha`/
    /// `review_head_sha` mismatch. `branch_sha` is a fictitious value rather
    /// than one read out of git: `run_ci` only ever copies it into
    /// `ci_head_sha`, never validates it, and the point here is a feature
    /// that would be merge-ready but for whatever the test's `ci_command`
    /// reports.
    fn merge_ready_feature(id: &str, branch: &str) -> Feature {
        let mut f = feature(id, branch);
        f.acceptance_criteria = vec!["it works".to_string()];
        f.branch_sha = Some("deadbeef".to_string());
        f.draft = false;
        f.mergeable = true;
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("deadbeef".to_string());
        f
    }

    /// Configure the CI command the way a committed `.forgectl.yaml` does.
    ///
    /// Since the configuration split, `run_ci` reads
    /// `Database::effective_ci_command`, and the project file is the layer
    /// that answers it in every real repository — so that is the layer these
    /// tests set. `Database::ci_command` is still consulted underneath, but it
    /// is the deprecated copy nothing writes any more, and a test that went on
    /// setting it would be exercising the path being retired.
    /// This host is documented to have Docker (`ci-runs-unconfined`'s test
    /// plan asks for real integration tests, not stubs), and `alpine:3` is
    /// small and already local wherever this suite has run before — so every
    /// `run_ci` test below runs a real, confined container rather than a
    /// mocked one.
    const TEST_CI_IMAGE: &str = "alpine:3";

    fn set_ci_command(db: &mut Database, command: &str) {
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: command.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ..Default::default()
        });
    }

    /// Build a repo on `main` plus a worktree holding `feature/x`, and return
    /// the repo root. The caller must run from inside it.
    ///
    /// The process id is part of the name because the first thing this does is
    /// delete the directory: two test binaries running at once would otherwise
    /// remove each other's fixture mid-test, which is the documented cause of
    /// the intermittent `plan::tests` failures.
    fn repo_with_worktree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(
            &repo,
            "echo ok > marker.txt && git add -A && git commit -qm init",
        );
        sh(&repo, "git worktree add -q ../wt-x -b feature/x main");
        repo
    }

    /// Regression: git refuses to check out a branch already held by a worktree.
    /// `run_ci` used to `git checkout` the branch in the main repo, so CI never
    /// ran for exactly the features being actively worked on — and
    /// `sync_all_feature` swallowed the error, leaving no trace.
    #[test]
    fn ci_runs_inside_the_worktree_holding_the_branch() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-worktree-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // Passes only in the worktree: the file exists solely on feature/x.
        sh(
            &repo.join("../wt-x"),
            "echo hi > only-in-worktree.txt && git add -A && git commit -qm wt",
        );
        set_ci_command(&mut db, "test -f only-in-worktree.txt");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            msg.contains("ci=PASS"),
            "CI should have run in the worktree, got: {}",
            msg
        );
        assert!(
            msg.contains("in="),
            "should report where it ran, got: {}",
            msg
        );
        assert!(db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 1, and the regression this whole feature exists to make
    /// structurally impossible: a `sync-all`/`run_ci` with `FORGECTL_AGENT` set
    /// in the caller's shell and one without return the same ci verdict for the
    /// same commit.
    ///
    /// Before confinement the command ran on the host and inherited the
    /// caller's whole environment (`AGENTS.md`'s gate warning names this exact
    /// variable), so a `ci_command` that reads it — this repository's own
    /// `cargo test --workspace` gate is two such tests away from being one —
    /// saw a different value depending on who called it. Guarded by
    /// `lock_cwd()`, the same mutex every other `cwd`-mutating test in this
    /// module takes, so mutating the process's own `FORGECTL_AGENT` here cannot
    /// race a concurrently running test in this binary.
    #[test]
    fn sync_all_returns_the_same_ci_verdict_with_or_without_forgectl_agent_set() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-env-parity-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // Green only if the container never saw the variable — the "same
        // command, two verdicts" bug in one line.
        set_ci_command(&mut db, "test -z \"$FORGECTL_AGENT\"");

        // SAFETY (of the test, not the language): serialized with every other
        // test in this module via `_guard`, so no other test observes this
        // process's environment while it is set.
        std::env::set_var("FORGECTL_AGENT", "ultracode-wave-x");
        let with_agent = run_ci(&mut db, "x").unwrap();
        std::env::remove_var("FORGECTL_AGENT");
        let without_agent = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            with_agent.contains("ci=PASS"),
            "FORGECTL_AGENT in the caller's shell leaked into the confined command: {}",
            with_agent
        );
        assert!(without_agent.contains("ci=PASS"), "got: {}", without_agent);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression: `draft` used to be `ahead > 0 && !merged`, so a branch
    /// earned "draft" precisely by having the commits that make it worth
    /// merging — and it was this very sync that set it, so the merge gate could
    /// never pass. A branch is a draft only while it has no work of its own.
    /// A merged branch reports `ahead == 0` exactly as a branch freshly cut
    /// from trunk does, so ancestry alone cannot tell them apart. The
    /// `merge: <id>` commit is what distinguishes them, and it must be
    /// consulted even while the branch still exists — an earlier version only
    /// looked for it once the branch was deleted, and left a merged feature
    /// reading as in-progress.
    #[test]
    fn a_merged_branch_that_still_exists_derives_merged() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-merged-live-branch");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        // Merge the way merge-feature does, but leave the branch in place.
        sh(&repo, "git merge feature/x --no-ff -m 'merge: x'");

        sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(status, FeatureStatus::Merged, "merged branch not derived");
        assert!(marker.is_some(), "merge commit not recorded");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The inverse, and the reason `ahead > 0` guards the ancestry fallback: a
    /// branch sitting on trunk with nothing on it is an ancestor of trunk, and
    /// must not be mistaken for merged work.
    #[test]
    fn an_empty_branch_on_trunk_is_never_merged() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-empty-branch-not-merged");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_ne!(status, FeatureStatus::Merged);
        assert!(marker.is_none(), "recorded a merge for an empty branch");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The backfill path: merge-feature deleted the branch, and trunk is the
    /// only remaining record. This is what recovers a status a schema wipe ate.
    #[test]
    fn a_deleted_branch_recovers_merged_from_the_trunk_commit() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-deleted-branch-backfill");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        sh(&repo, "git merge feature/x --no-ff -m 'merge: x'");
        sh(
            &repo,
            "git worktree remove ../wt-x --force && git branch -D feature/x",
        );

        let report = sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(status, FeatureStatus::Merged, "{}", report);
        assert!(marker.is_some(), "merge commit not recovered from trunk");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn a_branch_with_commits_is_not_a_draft() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-draft-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));

        // Fresh branch, no commits of its own yet.
        sync_branch(&mut db, "x").unwrap();
        assert!(db.features["x"].draft, "an empty branch is still a draft");

        // The agent commits something.
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        sync_branch(&mut db, "x").unwrap();
        let draft = db.features["x"].draft;
        std::env::set_current_dir(&previous).unwrap();

        assert!(!draft, "a branch with commits must not be marked draft");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `sync_branch` derives status as it goes and reports the change in its
    /// own message. The claim is what separates `specced` from `in-progress`:
    /// an empty branch is not evidence of work, so linking one on its own must
    /// not advance the status.
    #[test]
    fn sync_branch_derives_status_and_reports_the_change() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-derive-status-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        assert_eq!(db.features["x"].status, FeatureStatus::Specced);

        let unclaimed = sync_branch(&mut db, "x").unwrap();
        assert_eq!(
            db.features["x"].status,
            FeatureStatus::Specced,
            "an empty branch nobody holds is a branch that was cut, not work in flight"
        );
        assert!(
            !unclaimed.contains("status:"),
            "nothing changed, so nothing should be reported: {}",
            unclaimed
        );

        let f = db.features.get_mut("x").unwrap();
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(now_secs());
        let claimed = sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(
            db.features["x"].status,
            FeatureStatus::InProgress,
            "a claim is what says somebody is working, commits or not"
        );
        assert!(
            claimed.contains("status: specced -> in-progress"),
            "got: {}",
            claimed
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A branch that is gone and never landed leaves no pointer behind. This
    /// path used to write nothing at all, so deleting the branch was not a way
    /// to correct a record that pointed at it.
    #[test]
    fn sync_branch_clears_a_stale_pointer_when_the_branch_is_gone() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-gone-branch-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/does-not-exist"));
        let f = db.features.get_mut("x").unwrap();
        f.branch_sha = Some("deadbeef".to_string());
        f.draft = true;
        f.status = FeatureStatus::InProgress;
        // Specced rather than proposed once the pointer is gone: with no
        // criteria and no branch the first arm of the ladder correctly answers
        // `proposed`, which is a different case from the one under test.
        f.acceptance_criteria = vec!["it works".to_string()];

        let msg = sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(
            db.features["x"].branch_sha, None,
            "the pointer is stale, not history"
        );
        assert!(!db.features["x"].draft);
        assert_eq!(db.features["x"].status, FeatureStatus::Specced);
        assert!(
            msg.contains("cleared the stale branch pointer"),
            "got: {}",
            msg
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// CI output is kept so a failure can be handed back to the agent that
    /// caused it. Without it, a retry prompt is byte-identical to the first.
    #[test]
    fn ci_output_is_recorded_on_the_feature() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-output-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "echo 'FAILED test_login: expected 200'; exit 1");

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let out = db.features["x"].ci_output.as_deref().unwrap_or("");
        assert!(
            out.contains("expected 200"),
            "CI output was not kept: {:?}",
            out
        );
        assert!(!db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 2: a `ci_command` that tries to reach the plan store, the
    /// host state dir, or a sibling worktree cannot — the container gets one
    /// bind mount, the worktree the branch was checked out into, and nothing
    /// else (criterion 4).
    ///
    /// Two-phase per path, the way the rest of this feature's tests are: the
    /// same `ls` finds the file when it is run unconfined (proving the marker
    /// really is there, at the path the command is looking for) and fails to
    /// find it once `run_ci` confines the command — so the failure demonstrates
    /// containment rather than a typo in the test.
    #[test]
    fn a_ci_command_cannot_reach_the_plan_store_the_state_dir_or_a_sibling_worktree() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-confinement-boundary-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        // A second worktree, sibling to the one `feature/x` runs in — the
        // repository's other branches, criterion 4's third named thing.
        sh(
            &repo,
            "git worktree add -q ../wt-sibling -b feature/sibling main",
        );
        std::fs::write(repo.join("../wt-sibling/sibling-marker.txt"), "x").unwrap();

        // A plan store and a state dir, both outside the worktree.
        let store = repo.parent().unwrap().join("repo.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan-marker.txt"), "x").unwrap();
        let state = repo.parent().unwrap().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("state-marker.txt"), "x").unwrap();

        for (label, path) in [
            ("the plan store", store.join("plan-marker.txt")),
            ("the state dir", state.join("state-marker.txt")),
            (
                "a sibling worktree",
                repo.parent().unwrap().join("wt-sibling/sibling-marker.txt"),
            ),
        ] {
            // Unconfined: the marker really is there, at exactly this path —
            // otherwise a failure below would prove nothing.
            assert!(
                path.is_file(),
                "{} marker missing on the host: {:?}",
                label,
                path
            );

            let mut db = Database::new();
            db.add_feature(feature("x", "feature/x"));
            set_ci_command(&mut db, &format!("test -f {}", path.display()));
            let msg = run_ci(&mut db, "x").unwrap();
            assert!(
                !msg.contains("ci=PASS"),
                "a confined command could see {}: {}",
                label,
                msg
            );
        }

        std::env::set_current_dir(&previous).unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 3: a `ci_command` that runs a binary the image does not
    /// contain fails, rather than finding the host's copy. `cargo` is on this
    /// host (it is building this very workspace) and not in `alpine:3`, which
    /// ships no toolchain at all — so this is real evidence of containment,
    /// not a command chosen to fail on general principle.
    #[test]
    fn a_ci_command_cannot_find_a_binary_the_image_does_not_contain() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        assert!(
            std::process::Command::new("cargo")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false),
            "this test host is documented to have cargo; if this fails, the assertion below \
             proves nothing"
        );

        let repo = repo_with_worktree("forge-workflow-missing-binary-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "cargo --version");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            !msg.contains("ci=PASS"),
            "the confined command found a `cargo` it should not have: {}",
            msg
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The cache-mount escape hatch (`ci.docker_args`,
    /// `docs/technical/universal-isolation.md`'s "a cache mount is not
    /// optional ergonomics") is a real, working path to a bind mount
    /// `docker_argv` does not build by default — proved by mounting a host
    /// directory the default confinement (proved absent above and in
    /// `a_ci_command_cannot_reach_the_plan_store_the_state_dir_or_a_sibling_worktree`)
    /// could not otherwise reach, and reading a marker back out of it.
    #[test]
    fn ci_docker_args_can_mount_an_extra_host_directory() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-docker-args-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let cache = repo.parent().unwrap().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("cache-marker.txt"), "x").unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "test -f /cache/cache-marker.txt".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_docker_args: forge_core::config::Resolved {
                value: vec!["-v".to_string(), format!("{}:/cache", cache.display())],
                layer: forge_core::config::Layer::Project,
            },
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "got: {}", msg);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Retention is enforced by forgectl itself, on the occasion the log root
    /// last grew, rather than by a cron job running `find -delete`.
    ///
    /// The one test in this crate that configures a policy, deliberately:
    /// `enforce_log_policy` applies it once per process, so a second test
    /// setting one would race this for the single pass.
    #[test]
    fn a_ci_run_applies_the_configured_retention_policy_itself() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-retention-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        // A partition from well outside any plausible window, written the same
        // way a run would have written it a fortnight ago.
        let store = repo.parent().unwrap().join("repo.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan.yaml"), "features: {}\n").unwrap();

        let root = state.join("repo").join("logs").join("ci");
        let stale = now_secs() - 14 * 86_400;
        let old = forge_ci::log::RunLog::open(&root, "x", stale).unwrap();
        old.event("run_start", stale, serde_json::json!({}))
            .unwrap();
        let old_day = old.path().parent().unwrap().to_path_buf();
        assert!(old_day.is_dir());

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            log_retention_days: forge_core::config::Resolved {
                value: 3,
                layer: forge_core::config::Layer::Global,
            },
            // A prune refuses to run against a database with no plan behind
            // it, because such a database sees no gate verdicts and would find
            // every partition unreferenced. A real `forgectl` always has one.
            store_path: Some(store.clone()),
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            !old_day.exists(),
            "the stale partition survived a run that had a retention policy"
        );
        assert!(msg.contains("retention: 1 partition(s) removed"), "{}", msg);
        // And the run that just happened is still there to read. Every record
        // of it carries the run id, so a search for that finds the whole run
        // rather than one line of it.
        let fresh = db.features["x"].ci_run_id.clone().unwrap();
        let found = forge_ci::log::grep(&root, &fresh).unwrap();
        assert!(
            !found.matches.is_empty() && found.matches.iter().all(|hit| hit.run_id == fresh),
            "retention took the log of the run that triggered it: {:?}",
            found
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The whole point of the layout, exercised end to end through the one
    /// function every CI path goes through: a run writes a JSONL file into the
    /// partition for the day it started, one record per printed line, and
    /// stamps the feature with the id that names it.
    #[test]
    fn run_ci_writes_a_partitioned_log_and_stamps_the_run_id() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-log-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "echo 'first line'; echo 'second line'; echo oops >&2".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            // Absolute, so nothing here depends on the directory the test
            // happens to be standing in.
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let run_id = db.features["x"]
            .ci_run_id
            .clone()
            .expect("the run should have stamped its id on the feature");
        let day = forge_ci::log::run_day(&run_id).unwrap();
        let root = state.join("repo").join("logs").join("ci");
        let path = root
            .join(format!("{:04}", day.0))
            .join(format!("{:02}", day.1))
            .join(format!("{:02}", day.2))
            .join(format!("{}.jsonl", run_id));
        assert!(path.is_file(), "no log at {:?} (message was {})", path, msg);
        assert!(msg.contains(&format!("log={}", path.display())), "{}", msg);

        let text = std::fs::read_to_string(&path).unwrap();
        let kinds: Vec<String> = text
            .lines()
            .map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                record["kind"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["run_start", "stdout", "stdout", "stderr", "run_end"],
            "one record per printed line, bracketed by the run: {}",
            text
        );
        // Greppable as written, with no tooling — the criterion the layout is
        // built around.
        assert!(text.contains("second line"), "{}", text);

        // And the search finds it, which is the same question asked through
        // the command. Two hits, not one, and deliberately so: the pattern is
        // matched against the raw record exactly as `grep -r` matches it, so
        // the `run_start` record that carries the command text answers too.
        let found = forge_ci::log::grep(&root, "second line").unwrap();
        let hits = found.matches;
        assert_eq!(hits.len(), 2, "{:?}", hits);
        assert!(hits.iter().all(|hit| hit.run_id == run_id));
        assert_eq!(hits[0].kind, "run_start");
        assert_eq!(hits[1].kind, "stdout");
        assert_eq!(hits[1].line, "second line");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Whether this process can write through a mode that forbids it.
    fn permissions_are_enforced() -> bool {
        let probe =
            std::env::temp_dir().join(format!("forge-workflow-perm-{}", std::process::id()));
        let _ = std::fs::remove_file(&probe);
        std::fs::write(&probe, "x").unwrap();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&probe, mode).unwrap();
        let enforced = std::fs::OpenOptions::new()
            .append(true)
            .open(&probe)
            .is_err();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        let _ = std::fs::set_permissions(&probe, mode);
        let _ = std::fs::remove_file(&probe);
        enforced
    }

    /// Recursively find the first `*.jsonl` file under `dir`, or `None` if the
    /// tree does not exist yet or holds none. Used to catch a run's log file
    /// the moment `RunLog::open` creates it, without knowing its name (the run
    /// id) ahead of time.
    fn find_jsonl(dir: &Path) -> Option<PathBuf> {
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find_jsonl(&path) {
                    return Some(found);
                }
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                return Some(path);
            }
        }
        None
    }

    /// A log the run could not finish writing is named as incomplete rather
    /// than reported as though it were whole.
    ///
    /// The feature is about to claim this file as the evidence behind its
    /// verdict, so a disk that filled up half way through has to show up in the
    /// message. Still not fatal: the gate's answer matters more than the record
    /// of it.
    ///
    /// Before `ci-runs-unconfined` this sabotaged the log from *inside* the CI
    /// command (`chmod -w` on the log path, run as the command itself) — which
    /// depended on the command being able to reach a path outside its own
    /// worktree. Confinement makes that reach structurally impossible (the
    /// same property test-plan item 2 checks directly), so the run-log write
    /// itself is now sabotaged from the host, racing a background thread
    /// against `run_ci`: the log file is created (empty), on the host, before
    /// the confined command is even spawned, so the racer only has to win
    /// against however long the confined command then runs for — not against
    /// any part of Docker's own startup. The CI command below is a `sleep`
    /// long enough that the race is not close in practice.
    #[test]
    fn a_log_that_could_not_be_finished_is_reported_as_incomplete() {
        if skip_without_docker() {
            return;
        }
        // Root writes through a mode that forbids it, which would make this
        // vacuous rather than failing.
        if !permissions_are_enforced() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-log-broken-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                // The log file is created on the host before this command is
                // even spawned (see the doc comment above), so the racer only
                // has to notice the file and make it read-only before this
                // `sleep` returns and `run_ci` tries to append. Finding an
                // already-created file is a tight, no-sleep poll loop below —
                // typically sub-millisecond — so five whole seconds is a wide
                // margin even under a busy host, at a small fixed cost to
                // this test's runtime.
                value: "sleep 5".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        let log_root = state.join("repo").join("logs").join("ci");
        let racer = {
            let log_root = log_root.clone();
            std::thread::spawn(move || {
                // Finding the file (created eagerly, on the host, before the
                // command is spawned) never needs to wait on Docker at all,
                // so this deadline is generous for the unrelated case of a
                // loaded host being slow to schedule this thread at all — not
                // for the sabotage race itself, which the CI command's
                // `sleep` duration above is what actually guards.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if let Some(path) = find_jsonl(&log_root) {
                        let mut mode = std::fs::metadata(&path).unwrap().permissions();
                        mode.set_readonly(true);
                        let _ = std::fs::set_permissions(&path, mode);
                        return true;
                    }
                    std::thread::yield_now();
                }
                false
            })
        };

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        assert!(racer.join().unwrap(), "the racer never found a log file");

        assert!(
            msg.contains("incomplete: cannot append to"),
            "a log that could not be written was reported as whole: {}",
            msg
        );
        // And the run itself still answered, which is the point of the failure
        // being a note rather than an error.
        assert!(msg.contains("ci=PASS"), "{}", msg);

        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&state)
            .status();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression: `truncate` sliced bytes, so any multi-byte character landing
    /// on the cut panicked. CI output is arbitrary program output.
    #[test]
    fn truncate_cuts_on_character_boundaries() {
        let s = "é".repeat(100);
        let out = truncate(&s, 10);
        assert_eq!(out.chars().count(), 10 + 3, "10 chars plus the ellipsis");
        assert!(out.starts_with("éé"));
        // Short input is returned untouched.
        assert_eq!(truncate("short", 100), "short");
    }

    /// Failures must appear in the output rather than being dropped.
    #[test]
    fn sync_all_reports_gate_failures_instead_of_dropping_them() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-sync-report-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // No ci_command configured, so the CI gate errors.
        let report = sync_all_feature(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();

        let msgs = &report.messages;
        assert_eq!(msgs.len(), 3, "every gate should report: {:?}", msgs);
        assert!(
            msgs.iter()
                .any(|m| m.contains("ci FAILED") && m.contains("no ci_command")),
            "the CI failure should be visible, got: {:?}",
            msgs
        );
        assert!(
            !report.every_gate_ran(),
            "and the caller must be able to see it without reading prose: {:?}",
            msgs
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 4's other half, and item 5's "no gate is recorded": a
    /// `ci_command` with no image anywhere to resolve is refused by name,
    /// before a worktree exists or a log is opened — not run on the host as if
    /// that were confined.
    #[test]
    fn run_ci_refuses_by_name_when_no_image_is_configured_anywhere() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-no-image-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // `ci_command` configured, deliberately no `sandbox.image`/`ci.image`:
        // the point is the image check, not the command check above it.
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ..Default::default()
        });

        let err = run_ci(&mut db, "x").unwrap_err();
        std::env::set_current_dir(&previous).unwrap();

        assert!(err.contains("sandbox.image"), "{}", err);
        assert!(err.contains("ci.image"), "{}", err);
        assert!(
            err.contains("no unconfined fallback"),
            "the refusal must say there is no fallback: {}",
            err
        );
        assert!(!db.features["x"].ci_checks_green);
        assert!(
            db.features["x"].ci_run_id.is_none(),
            "a refusal must not stamp a run id, since no run happened"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A feature whose branch does not exist yet is the ordinary state of
    /// everything in a fresh plan. Every gate that applies to it ran, so
    /// `sync-all-features` over such a plan must not come back red.
    #[test]
    fn a_feature_with_no_branch_yet_fails_no_gate() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-sync-no-branch");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("unstarted", "feature/never-created"));
        set_ci_command(&mut db, "true");
        let report = sync_all_feature(&mut db, "unstarted");
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            report.every_gate_ran(),
            "nothing here is broken: {:?}",
            report.messages
        );
        assert!(
            report
                .messages
                .iter()
                .any(|m| m.contains("review skipped: no branch yet")),
            "and the skip is still said out loud: {:?}",
            report.messages
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `run_ci` must stamp which commit it actually ran against, so a later
    /// rebase can be told apart from the commit the green verdict is about.
    #[test]
    fn run_ci_stamps_ci_head_sha_to_branch_sha() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-head-sha-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        sync_branch(&mut db, "x").unwrap();
        let branch_sha = db.features["x"].branch_sha.clone();
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green);
        assert_eq!(
            db.features["x"].ci_head_sha, branch_sha,
            "ci_head_sha should record the commit CI actually ran against"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 1 and the test plan's first item, end to end through the
    /// real `run_ci`: a `ci_command` that writes a `FORGECTL_CI_REPORT` gets
    /// its counts onto the feature, and `check_merge_ready` sees them.
    #[test]
    fn run_ci_reads_a_written_report_onto_the_feature() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-report-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(
            &mut db,
            &format!(
                "echo '{{\"collected\": 9, \"executed\": 9}}' > \"${}\"",
                forge_ci::CI_REPORT_ENV
            ),
        );

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green, "{}", msg);
        assert_eq!(db.features["x"].ci_tests_collected, 9);
        assert_eq!(db.features["x"].ci_tests_executed, 9);
        assert!(
            !db.check_merge_ready("x").contains(&"tests-did-not-execute"),
            "9 of 9 executed must not read as a failure"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3, the regression guard, driven through the real `run_ci`
    /// rather than asserted against hand-set fields: `ci_command = 'true'`
    /// writes no report, and with `ci.require_test_evidence` at its default
    /// (unset, i.e. `false`) that still merges — every one of the plan's
    /// existing features, unconfigured, must keep merging exactly like this.
    #[test]
    fn run_ci_true_with_no_report_still_merges_by_default() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-true-default-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green);
        assert_eq!(db.features["x"].ci_tests_collected, 0);
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "unknown evidence must not block a merge by default"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `ci-results-keyed-by-config`, end to end through the real `run_ci`:
    /// with `ci.required_checks` set, a real run writes a config-keyed result
    /// file into a real plan store, and `check_merge_ready` — reading that
    /// file rather than the legacy `ci_checks_green` field — is satisfied by
    /// it. Then the project's `ci_command` changes (the whole scenario the
    /// test plan's first two unit-test items ask for) and the *same*
    /// already-recorded result no longer satisfies the gate, because it
    /// belongs to a workflow-hash key that no longer exists: `run_ci` has to
    /// run again under the new configuration before `check_merge_ready`
    /// clears.
    #[test]
    fn run_ci_writes_a_keyed_result_that_a_config_change_invalidates() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-keyed-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let store = repo.parent().unwrap().join("proj.plan");
        Database::new()
            .save(&store)
            .expect("bootstrap the plan store");

        // A commit on the branch itself: `repo_with_worktree` cuts
        // `feature/x` from `main` with nothing on it yet, which
        // `sync_branch` below would read as `draft` (zero commits ahead).
        sh(
            &repo.join("../wt-x"),
            "echo work > work.txt && git add -A && git commit -qm work",
        );

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            required_checks: forge_core::config::Resolved {
                value: vec!["ci".to_string()],
                layer: forge_core::config::Layer::Project,
            },
            store_path: Some(store.clone()),
            ..Default::default()
        });

        sync_branch(&mut db, "x").unwrap();
        // `sync_branch` reads the real branch tip from git, which is not the
        // fictitious sha `merge_ready_feature` set; carry it onto
        // `review_head_sha` too so this test's only variable is the CI gate,
        // exactly as `run_ci_stamps_ci_head_sha_to_branch_sha` does above.
        let branch_sha = db.features["x"].branch_sha.clone();
        db.get_feature_mut("x").unwrap().review_head_sha = branch_sha;
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "the run itself must be green"
        );
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "a real run's own key must satisfy the required check it just recorded"
        );

        // The config changes — a different `ci_command` — without a new run.
        // The file `run_ci` just wrote is untouched and still on disk; it
        // simply stops being *this* configuration's result.
        let mut changed = db.config().clone();
        changed.ci_command = forge_core::config::Resolved {
            value: "false".to_string(),
            layer: forge_core::config::Layer::Project,
        };
        db.set_config(changed);
        assert!(
            db.check_merge_ready("x")
                .contains(&"required-check-missing"),
            "a changed ci_command must not inherit the old run's green result"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Review finding (blocker): the test above builds `Config` directly in
    /// Rust, which never exercises `ProjectConfig::parse`/`validate` and so
    /// could not have caught that a real `.forgectl.yaml` with `ci.command`
    /// set and `required_checks: ['ci']` — the only shape `run_ci` can ever
    /// satisfy — used to fail validation outright (`ci.required_checks` names
    /// a step no `ci.workflow` declares, and `command`/`workflow` are
    /// mutually exclusive). This test starts from the literal YAML text a
    /// project commits, parses and resolves it exactly as `forgectl` does,
    /// and only then runs `run_ci` and checks the gate — so a regression that
    /// reintroduces the validation rejection fails *this* test even though
    /// `run_ci_writes_a_keyed_result_that_a_config_change_invalidates` above
    /// would keep passing.
    #[test]
    fn a_real_forgectl_yaml_with_required_checks_ci_validates_and_gates() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-real-yaml-required-check-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let store = repo.parent().unwrap().join("proj.plan");
        Database::new()
            .save(&store)
            .expect("bootstrap the plan store");

        sh(
            &repo.join("../wt-x"),
            "echo work > work.txt && git add -A && git commit -qm work",
        );

        // The literal text a project would commit at `.forgectl.yaml`. No
        // `ci.workflow` step named `ci` exists here — `command` and
        // `workflow` are mutually exclusive — so this parses only because
        // `"ci"` is the one check name a plain `ci.command` can satisfy.
        let yaml = format!(
            "forge_protocol_version: 1\n\
             ci:\n  \
             command: 'true'\n  \
             required_checks:\n    - 'ci'\n\
             sandbox:\n  image: '{TEST_CI_IMAGE}'\n"
        );
        let project = forge_core::config::ProjectConfig::parse(&yaml)
            .expect("a plain ci.command plus required_checks: ['ci'] must validate");
        let mut config = forge_core::config::resolve(
            &forge_core::config::Overrides::default(),
            &forge_core::config::Env::default(),
            Some(&project),
            None,
            None,
        )
        .expect("resolving a validated project config must not fail");
        config.store_path = Some(store.clone());

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(config);

        sync_branch(&mut db, "x").unwrap();
        let branch_sha = db.features["x"].branch_sha.clone();
        db.get_feature_mut("x").unwrap().review_head_sha = branch_sha;
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "the run itself must be green"
        );
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "a real run_ci execution, under a real validated .forgectl.yaml, must satisfy \
             the required check it names"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 4, and the hazard this feature is named for:
    /// `ci_command = 'true'` reads as merge-ready today because it satisfies
    /// every gate — with `ci.require_test_evidence: true`, the same run is
    /// blocked, and the reason names the missing report rather than the
    /// feature.
    #[test]
    fn run_ci_true_is_blocked_when_evidence_is_required() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-true-required-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_require_test_evidence: forge_core::config::Resolved {
                value: true,
                layer: forge_core::config::Layer::Project,
            },
            ..Default::default()
        });

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "ci_command='true' is green"
        );
        let reasons = db.check_merge_ready("x");
        assert!(reasons.contains(&"ci-report-missing"), "got: {:?}", reasons);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 5: `dag.rs:233`'s `collected > 0 && executed == 0` guard,
    /// reached by a real run rather than remaining dead code — a report that
    /// claims tests were collected but none executed.
    #[test]
    fn run_ci_report_of_collected_but_none_executed_blocks_the_merge() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-none-executed-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        set_ci_command(
            &mut db,
            &format!(
                "echo '{{\"collected\": 10, \"executed\": 0}}' > \"${}\"",
                forge_ci::CI_REPORT_ENV
            ),
        );

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(db.features["x"].ci_tests_collected, 10);
        assert_eq!(db.features["x"].ci_tests_executed, 0);
        assert!(
            db.check_merge_ready("x").contains(&"tests-did-not-execute"),
            "collected > 0 && executed == 0 must block, driven through a real run"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The gap this closes: a rebase moves `branch_sha` forward, but until CI
    /// runs again `ci_head_sha` still points at the old commit — that mismatch
    /// is what makes the staleness detectable by `check_merge_ready`.
    #[test]
    fn sync_branch_alone_leaves_ci_head_sha_pointing_at_the_old_commit() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-stale-sync-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        sync_branch(&mut db, "x").unwrap();
        run_ci(&mut db, "x").unwrap();
        let ci_head_sha_before = db.features["x"].ci_head_sha.clone();

        // A new commit lands on the branch (e.g. a rebase), but CI is not
        // re-run — only the branch sync happens.
        sh(
            &repo.join("../wt-x"),
            "echo more > more.txt && git add -A && git commit -qm more",
        );
        sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let branch_sha_after = db.features["x"].branch_sha.clone();
        assert_ne!(
            branch_sha_after, ci_head_sha_before,
            "the new commit should have moved branch_sha"
        );
        assert_eq!(
            db.features["x"].ci_head_sha, ci_head_sha_before,
            "ci_head_sha must not move without CI actually running again"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
}
