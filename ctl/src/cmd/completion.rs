use crate::*;

/// `release-tag <group> <version>`: ask flowd to push `<group>/v<version>` at
/// one exact commit. Everything that decides whether the tag may exist (a
/// green run recorded for this group, sha and hash, the commit being on trunk,
/// the tag never moving) is flowd's; this sends the request and prints the tag
/// and signed receipt it returns. Nothing is tagged locally.
fn release_tag(db: &mut Database, group: &str, version: &str, sha: Option<&str>) -> CommandOutcome {
    let head_sha = match sha {
        Some(s) => s.to_string(),
        None => match forge_git::git_head_sha("HEAD") {
            Some(s) => s,
            None => {
                eprintln!("release-tag: cannot resolve HEAD; pass --sha <commit>");
                return CommandOutcome::failed();
            }
        },
    };
    let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let output = match send_gate(
        db.config(),
        "release-tag",
        group,
        serde_json::json!({
            "project": gate_project_name(db.config()),
            "repo": repo.display().to_string(),
            "group": group,
            "version": version,
            "head_sha": head_sha,
            "workflow_hash": db.config().ci_cost_workflow_hash(),
            "trunk": db.effective_default_branch(),
        }),
    ) {
        Ok(out) => out,
        Err(failure) => {
            eprintln!("{}", failure.message());
            return CommandOutcome::with_code(failure.exit_code());
        }
    };
    // A flowd that predates release-tag answers an unknown gate command with a
    // bare "permitted" line and tags nothing. Only a tag receipt is a tag.
    let parsed: Option<serde_json::Value> = serde_json::from_str(&output).ok();
    let (Some(tag), Some(receipt)) = (
        parsed
            .as_ref()
            .and_then(|v| v.get("tag"))
            .and_then(|v| v.as_str()),
        parsed.as_ref().and_then(|v| v.get("receipt")),
    ) else {
        eprintln!(
            "release-tag: flowd answered without a tag receipt ({output:?}); it may predate \
             release-tag support, and nothing was confirmed tagged"
        );
        return CommandOutcome::with_code(forge_core::exit::EXIT_FAILED);
    };
    println!("tag: {tag}");
    println!("commit: {head_sha}");
    println!(
        "receipt: {}",
        serde_json::to_string(receipt).unwrap_or_default()
    );
    CommandOutcome::ok()
}

/// `ci-cache-auto-reclaim`: the merge removes the feature's worktree, and with
/// it the only checkout its CI cache partition serves. Reclaim that partition
/// now, and any other whose checkout is gone, instead of leaving them for an
/// operator to find on a full disk.
/// The path of the worktree `branch` is checked out in, if any.
fn worktree_of(branch: &str) -> Option<String> {
    forge_git::git_worktree_list()
        .into_iter()
        .find(|(_, b)| b == branch)
        .map(|(p, _)| p)
}

fn reclaim_cache_after_merge(db: &Database, released_worktree: Option<&str>) {
    let cache_root = forge_ci::log::node_root(db.config()).join("cache");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (gone, failed) = forge_core::cache_budget::reclaim_dead(
        &cache_root,
        now,
        forge_core::cache_budget::IN_USE_GUARD_SECS,
        released_worktree.map(std::path::Path::new),
        &forge_git::merged_into_trunk,
    );
    if !gone.is_empty() {
        let bytes: u64 = gone.iter().map(|e| e.bytes).sum();
        println!(
            "cache: reclaimed {} per-checkout partition(s) of removed checkouts, {} bytes",
            gone.len(),
            bytes
        );
    }
    for why in failed {
        eprintln!("cache: {why}");
    }
    sweep_worktree_targets();
}

/// `superfield-build-cleanup`: a merge or a worktree removal is when a
/// worktree's build output becomes garbage. Delete the `target/` of every
/// worktree of **this repo** (`<root>/<repo>` only,
/// `build-cleanup-scope-own-repo-only`) that is provably its own and whose
/// branch is merged or whose worktree is removed; a live, unmerged, dirty,
/// building or unprovable worktree is never touched.
pub(crate) fn sweep_worktree_targets() {
    if let Some(root) = forge_core::build_cleanup::default_worktrees_root() {
        sweep_worktree_targets_in(&root);
    }
}

/// The hooks' sweep of `root`: only this repo's own folder, `<root>/<repo>`.
pub(crate) fn sweep_worktree_targets_in(root: &std::path::Path) {
    if let Some(common) = forge_git::git_common_dir() {
        sweep_repo_targets(root, &common);
    }
}

/// The sweep of the repo whose git common dir is `common`, under `root`.
fn sweep_repo_targets(root: &std::path::Path, common: &std::path::Path) {
    let Some(scope) = forge_core::build_cleanup::Scope::for_repo(root, common) else {
        return;
    };
    // Only a repository that keeps its worktrees under that root sweeps it:
    // a scratch repository (a test fixture, say) has no folder there.
    if !scope.repo_dir.is_dir() {
        return;
    }
    let (lines, _) = forge_core::build_cleanup::sweep(&scope, false, &crate::build_cleanup_probe());
    for line in lines {
        println!("build-cleanup:{line}");
    }
}

#[cfg(test)]
mod build_cleanup_scope_tests {
    /// `build-cleanup-scope-own-repo-only`: the armed hook sweep runs over
    /// this repo's own folder, and another project's leftover `target/`
    /// under the same root survives it, as does an unprovable one in ours.
    #[test]
    fn the_armed_hook_sweep_leaves_other_projects_targets_alone() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(format!(
                "forgectl-build-cleanup-scope-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&root);
        // A scratch repo `proj` and a worktree of it in its own folder: the
        // ambient checkout is never consulted (in the CI container its
        // `.git` points outside the mount).
        let repo = root.join("src/proj");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                ])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}: {o:?}");
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let wt = root.join("proj/wt");
        std::fs::create_dir_all(root.join("proj")).unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt",
                wt.to_str().unwrap(),
                "main",
            ],
        );
        let common = repo.join(".git");
        let scope = forge_core::build_cleanup::Scope::for_repo(&root, &common).unwrap();
        assert_eq!(scope.repo_dir, root.join("proj"));
        // Our folder exists, so the sweep is armed and really runs.
        let ours = scope.repo_dir.join("stray/target");
        // A folder that is no longer a git worktree: the old sweep's
        // "removed" case deleted its target/ whoever made it.
        let theirs = root.join("someone-elses-project/old-worktree/target");
        for t in [&ours, &theirs] {
            std::fs::create_dir_all(t).unwrap();
            std::fs::write(t.join("artifact"), b"x").unwrap();
            // An hour old: outside the in-use guard, so only scope and
            // ownership stand between it and the sweep.
            std::fs::File::options()
                .write(true)
                .open(t.join("artifact"))
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
                .unwrap();
        }
        super::sweep_repo_targets(&root, &common);
        for t in [&ours, &theirs] {
            assert!(
                t.join("artifact").exists(),
                "the hook sweep deleted {}",
                t.display()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Merge `branch` into the local `trunk` in this checkout, record the merge
/// commit, mark `id` merged and delete the branch. The shared landing of
/// `--no-push` and of a merge whose push is pending. Prints the
/// `Merged <id> (<branch>) into <trunk>. Branch deleted.` line on success.
fn land_locally(
    db: &mut Database,
    id: &str,
    branch: &str,
    trunk: &str,
) -> Result<(), CommandOutcome> {
    if db.queue_position(id).is_some() {
        let repo_dir = db
            .config()
            .project_root
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_string);
        match forge_workflow::speculative_queue::promote_queued_feature(db, id, repo_dir.as_deref())
        {
            Ok(commit) => {
                println!("Speculatively merged {} to trunk: {}", id, commit);
                return Ok(());
            }
            Err(why) => {
                eprintln!("{}", why);
                return Err(CommandOutcome::failed());
            }
        }
    }
    let branch_head = forge_git::git_head_sha(branch);
    let current = forge_git::git_current_branch().unwrap_or_default();
    if current != trunk {
        let r = forge_git::run("git", &["checkout", trunk]);
        if !r.exit_ok {
            eprintln!("Failed to checkout {}: {}", trunk, r.stderr);
            return Err(CommandOutcome::failed());
        }
    }
    let r = forge_git::run(
        "git",
        &["merge", branch, "--no-ff", "-m", &format!("merge: {}", id)],
    );
    if !r.exit_ok {
        eprintln!("Merge failed: {}", r.stderr);
        if current != trunk {
            let _ = forge_git::run("git", &["checkout", &current]);
        }
        return Err(CommandOutcome::failed());
    }
    // Record the commit just written, so merged-ness is a fact from
    // here on rather than a status someone set.
    let merge_sha = forge_git::git_head_sha(trunk);
    if let Some(f) = db.features.get_mut(id) {
        f.merge_commit = merge_sha;
        f.status = FeatureStatus::Merged;
        forge_core::release_claim(f);
    }
    // A worktree still checked out at `branch` (`ensure-worktree`'s,
    // most commonly) is the one thing that makes this delete fail
    // silently — freeing it first is safe, since the commit is
    // already part of the branch's history in the shared object
    // database regardless of which worktree, if any, still reflects
    // it. See `git_branch_delete_freeing_worktree`'s own doc.
    let worktree = worktree_of(branch);
    if let (Some(path), Some(head)) = (worktree.as_deref(), branch_head.as_deref()) {
        forge_git::record_merged_worktree(path, head);
    }
    let _ = forge_git::git_branch_delete_freeing_worktree(branch);
    println!("Merged {} ({}) into {}. Branch deleted.", id, branch, trunk);
    reclaim_cache_after_merge(db, worktree.as_deref());
    for line in crate::release_reminders_after_merge(db, id, trunk) {
        println!("{line}");
    }
    Ok(())
}

/// `ci-flake-audit-and-recheck-log`: log the admission on every audit whose
/// skip it ran under, and lift the skip of every audit `id` repairs.
fn flake_audits_after_merge(
    db: &mut Database,
    id: &str,
    admission: &super::flake_audit::Admission,
    now: u64,
) {
    let commit = db
        .features
        .get(id)
        .and_then(|f| f.merge_commit.clone())
        .unwrap_or_default();
    for line in super::flake_audit::after_merge(db, id, &commit, admission, now) {
        println!("{line}");
    }
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        // --- Tier 3: Mutation workflows ---
        //
        // `flowd-gate-authority`: the merge commit and the push are no longer
        // this process's own `git merge`/`git push` — they are flowd's own
        // work, in flowd's own private clone, under flowd's own push
        // credential (`docs/technical/daemon.md` §2, §7.1). Readiness
        // computation and the re-verify-before-merge check below are
        // unchanged; what changes is what happens once they pass.
        //
        // `--no-push` is not in daemon.md's own `merge-feature` table (which
        // only ever advances shared trunk), but the command stays
        // gate-family either way — declaring a feature merged is "a stronger
        // claim than recording what git/CI actually did"
        // (`src/fragments/capabilities.rs`'s own doc comment on the family),
        // whether or not a push follows it. Since nothing about a `--no-push`
        // merge ever reaches shared trunk, flowd's role for it is the same
        // "policy plus audit only" shape §7.1 already specifies for
        // `set-ci`/`set-review`/`set-default-branch`/`import`: no run-ledger
        // match required, no private clone touched, and the caller performs
        // the merge itself, in its own worktree, exactly as this arm always
        // has. This is a deliberate reading of an underspecified corner, not
        // daemon.md's own text — flagged in this feature's report for the
        // coordinator to confirm.
        Commands::ReleaseTag {
            group,
            tag_version,
            sha,
        } => release_tag(db, &group, &tag_version, sha.as_deref()),
        Commands::MergeFeature { id, no_push } => {
            // Every way out of this arm short of an actual merge goes to
            // stderr and takes a non-zero status with it, for the reason
            // `backup` gives: the only callers of merge-feature that are not a
            // human are `workctl`'s loop and the plugin's `/forgectl:done`,
            // neither of which reads stdout for a verdict. A refusal that
            // arrived as exit 0 with the reason on stdout is precisely how a
            // correct "not ready" was being read downstream as a merge.
            //
            // `ci-run-outlives-submitter`: a passing verdict flowd recorded
            // for the branch head after its submitter died is adopted first.
            if let Some(note) = forge_workflow::adopt_ledger_verdict(db, &id).message {
                eprintln!("{}", note);
            }
            let reasons = db.check_merge_ready(&id);
            if !reasons.is_empty() {
                eprintln!("{}: NOT ready — {}", id, reasons.join(", "));
                for why in db.job_evidence_refusals(&id) {
                    eprintln!("  {}", why);
                }
                eprintln!("Run `forgectl sync-all {}` to refresh state.", id);
                return CommandOutcome::refused();
            }
            // `ci-green-survives-docs-only-trunk-merge`: name both runs a
            // carried green rests on before the merge lands.
            if let Some(line) = db
                .features
                .get(&id)
                .and_then(forge_core::ci_profile::carried_green_line)
            {
                println!("{}: CI coverage: {}", id, line);
            }
            // `path-scoped-ci`: a scoped CI result counts only when its
            // selection is what the pinned manifest selects for this diff.
            if let Err(why) = forge_workflow::verify_recorded_selection(db, &id) {
                eprintln!("{}: NOT ready — ci-selection-mismatch: {}", id, why);
                eprintln!("Run `forgectl sync-all {}` to refresh state.", id);
                return CommandOutcome::refused();
            }
            // `ci-selection-verified-and-shown-by-forgectl`: a package-scoped
            // run counts only when its recorded packages include everything
            // trunk's selector chooses for this diff.
            for line in forge_workflow::package_selection_lines(db, &id) {
                println!("{}: CI {}", id, line);
            }
            // `ci-per-check-evidence-carry-forward`: what reuse would have
            // done, in shadow mode. Printed only; it never gates.
            for line in forge_workflow::evidence_reuse_lines(db, &id) {
                println!("{}: CI {}", id, line);
            }
            if let Err(why) = forge_workflow::verify_recorded_package_selection(db, &id) {
                eprintln!("{}: NOT ready — ci-package-selection-mismatch: {}", id, why);
                eprintln!("Run `forgectl sync-all {}` to refresh state.", id);
                return CommandOutcome::refused();
            }
            let (branch, gated_sha) = match db.features.get(&id) {
                Some(f) => (f.branch_name.clone(), f.branch_sha.clone()),
                None => {
                    eprintln!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let trunk = db.effective_default_branch().to_string();
            // `ci-flake-audit-and-recheck-log`: the admission's package
            // selection, read while the recorded result is still the head's.
            let admission = super::flake_audit::Admission::of(db, &id);
            // `merge-feature-checks-merged-tree`: a green verdict only
            // describes the tree that lands when its commit contains the
            // current trunk tip. Trunk may have moved since the run.
            match forge_workflow::trunk_gap(db, &id) {
                Ok(None) => {}
                Ok(Some(gap)) => {
                    eprintln!("{}", gap.refusal(&id, &branch));
                    return CommandOutcome::refused();
                }
                Err(why) => {
                    eprintln!("{}: NOT ready — verdict-behind-trunk: {}", id, why);
                    return CommandOutcome::refused();
                }
            }
            // The re-verify half of `gate-sha-binding`: `check_merge_ready`
            // above judged `gated_sha`, but that judgement was made against
            // whatever `db` last synced, which can be older than this exact
            // moment by however long an agent loop, a claim, or a second
            // process take to reach here. Re-resolving the branch's actual
            // tip right before the merge — rather than trusting `gated_sha`
            // all the way to the merge itself — closes the window where a
            // commit pushed onto `branch` after the gate ran, and never
            // itself gated, would otherwise be merged as if it had been.
            // This is deliberately the *last* git-reading step before the
            // merge, not the first thing in this arm, so it covers as much
            // of the window as this command can.
            let actual_tip = forge_git::git_head_sha(&branch);
            if actual_tip != gated_sha {
                eprintln!(
                    "{}: branch '{}' moved since the gates were evaluated (gated {}, now {}) — \
                     refusing to merge a commit nothing has gated. Run `forgectl sync-all {}` \
                     and re-check.",
                    id,
                    branch,
                    gated_sha.as_deref().unwrap_or("none"),
                    actual_tip.as_deref().unwrap_or("none"),
                    id
                );
                return CommandOutcome::refused();
            }

            if no_push {
                match send_gate(
                    db.config(),
                    "merge-feature",
                    &id,
                    serde_json::json!({"no_push": true}),
                ) {
                    Ok(_) => {}
                    Err(failure) => {
                        eprintln!("{}", failure.message());
                        return CommandOutcome::with_code(failure.exit_code());
                    }
                }
                if let Err(outcome) = land_locally(db, &id, &branch, &trunk) {
                    return outcome;
                }
                flake_audits_after_merge(db, &id, &admission, now);
                // Silent: --no-push is an explicit request to stay local.
                return CommandOutcome::changed();
            }

            // The real push case: flowd performs the merge and the push
            // itself, in its own private clone, gated on its own run-ledger
            // match for `gated_sha` (§7.1) — never this process's `git
            // merge`/`git push`. `trunk_before` is this caller's own last
            // known trunk tip, the same role it always played for
            // force-with-lease, now sent to flowd as `expected_trunk_sha`
            // instead of being used for a local push.
            let trunk_before = forge_git::git_head_sha(&trunk).unwrap_or_default();
            let workflow_hash = db.config().ci_cost_workflow_hash();
            let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let output = match send_gate(
                db.config(),
                "merge-feature",
                &id,
                serde_json::json!({
                    "project": gate_project_name(db.config()),
                    "repo": repo.display().to_string(),
                    "head_sha": gated_sha,
                    "branch": branch,
                    "workflow_hash": workflow_hash,
                    "workflow_source": db
                        .config()
                        .ci_command
                        .layer
                        .describe(db.config()),
                    "expected_trunk_sha": trunk_before,
                    "trunk": trunk,
                }),
            ) {
                Ok(out) => out,
                Err(failure) => {
                    eprintln!("{}", failure.message());
                    // Trunk moved under the tested candidate: the CI verdict
                    // no longer describes what would land, so the feature
                    // must be tested again before it can merge.
                    if let Some(f) = db.features.get_mut(&id) {
                        if void_tested_candidate(
                            &mut f.ci_checks_green,
                            &mut f.ci_head_sha,
                            failure.message(),
                        ) {
                            eprintln!(
                                "{}: the recorded CI result is void; run CI again, then retry merge-feature.",
                                id
                            );
                            return CommandOutcome::with_code(failure.exit_code()).and_changed();
                        }
                    }
                    return CommandOutcome::with_code(failure.exit_code());
                }
            };

            // flowd did not push (no `push:` section, an unusable key, or a
            // failed push): the merge still lands on the local trunk, the push
            // is recorded as pending, and `forgectl backup` is the retry
            // (`merge-lands-without-push-credential`). flowd already judged
            // everything that concerns the work.
            if output.starts_with(forge_core::bound::wire::PUSH_PENDING_MARKER) {
                if let Err(outcome) = land_locally(db, &id, &branch, &trunk) {
                    return outcome;
                }
                flake_audits_after_merge(db, &id, &admission, now);
                let merge_sha = forge_git::git_head_sha(&trunk).unwrap_or_default();
                if let Err(e) = forge_git::record_pending_push(&trunk, &merge_sha, &output) {
                    eprintln!("could not record the pending push: {e}");
                }
                println!("{}", output);
                return CommandOutcome::changed();
            }

            // flowd pushed; this process now does exactly the "local
            // bookkeeping" daemon.md §7.1 assigns the caller: fetch,
            // fast-forward its own trunk, delete the branch, update the plan
            // store. Never a `git merge`/`git push` of its own — the commit
            // already exists on the remote flowd just pushed to.
            let arbiter = db.config().arbiter.value.trim().to_string();
            let remote = if arbiter.is_empty() {
                "origin".to_string()
            } else {
                arbiter.clone()
            };
            let current = forge_git::git_current_branch().unwrap_or_default();
            if current != trunk {
                let r = forge_git::run("git", &["checkout", &trunk]);
                if !r.exit_ok {
                    eprintln!(
                        "flowd pushed {}/{} successfully, but this checkout could not switch to \
                         '{}' to fast-forward: {}. Run `git fetch {} {}` and fast-forward by hand.",
                        remote, trunk, trunk, r.stderr, remote, trunk
                    );
                    return CommandOutcome::failed();
                }
            }
            let fetch = forge_git::run("git", &["fetch", &remote, &trunk]);
            if !fetch.exit_ok {
                eprintln!(
                    "flowd pushed {}/{} successfully, but fetching it back failed: {}. The \
                     remote has the merge; this checkout does not yet.",
                    remote, trunk, fetch.stderr
                );
                return CommandOutcome::failed();
            }
            let ff = forge_git::run(
                "git",
                &["merge", "--ff-only", &format!("{}/{}", remote, trunk)],
            );
            if !ff.exit_ok {
                eprintln!(
                    "flowd pushed {}/{} successfully, but fast-forwarding this checkout failed: \
                     {}. Run `git merge --ff-only {}/{}` by hand.",
                    remote, trunk, ff.stderr, remote, trunk
                );
                return CommandOutcome::failed();
            }
            let merge_sha = forge_git::git_head_sha(&trunk);
            if let Some(f) = db.features.get_mut(&id) {
                f.merge_commit = merge_sha;
                f.status = FeatureStatus::Merged;
                forge_core::release_claim(f);
            }
            // See the `--no-push` arm above: a linked worktree, not a
            // stubborn branch, is almost always why this delete would
            // otherwise fail.
            let worktree = worktree_of(&branch);
            if let (Some(path), Some(head)) = (worktree.as_deref(), gated_sha.as_deref()) {
                forge_git::record_merged_worktree(path, head);
            }
            let _ = forge_git::git_branch_delete_freeing_worktree(&branch);
            println!("Merged {} ({}) into {}. Branch deleted.", id, branch, trunk);
            reclaim_cache_after_merge(db, worktree.as_deref());
            println!("{}", output);
            // `release-tag-cadence`: the moment a group completes is the
            // moment its tag is due, and nothing downstream says so.
            for line in crate::release_reminders_after_merge(db, &id, &trunk) {
                println!("{line}");
            }
            flake_audits_after_merge(db, &id, &admission, now);
            CommandOutcome::changed()
        }

        Commands::Backup { branch } => {
            let report = backup(db, branch);
            if report.exit_code() == 0 {
                println!("{}", report.message());
                CommandOutcome::ok()
            } else {
                // A failure goes to stderr and takes a non-zero status with
                // it: the only reason to run this command is to learn whether
                // the push landed, and a caller that has to parse stdout to
                // find out is a caller that will miss it. It is handed back
                // rather than exited on, so the same refusal inside `forgectl
                // shell` ends the command instead of the session.
                eprintln!("{}", report.message());
                CommandOutcome::with_code(report.exit_code())
            }
        }

        Commands::ValidateFeature { id } => {
            // Validation is about the record, so the record has to be here.
            // Judging an archived feature by the stub the load left in its
            // place would report a missing problem, a missing test plan and a
            // risk out of range for a feature whose file has all three — and
            // the groups too, because "not assigned to any group" is answered
            // by scanning every group's children and a stub group has none.
            db.thaw_groups();
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            // The unknown-id exception, before the issue list. `validate_feature`
            // reports "feature 'x' not found" as an ordinary issue line, so the
            // deliberate exit 0 below — right for a real feature with real
            // problems — also covered a typo, and answered it as though the
            // record had been read and found wanting.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            let issues = db.validate_feature(&id);
            if issues.is_empty() {
                println!("{}: validated OK", id);
            } else {
                for i in &issues {
                    println!("  {}: {}", id, i);
                }
            }
            // Exit 0 either way, like `check-merge-ready` and the audits: this
            // reports on a record, it does not gate anything, and
            // `/forgectl:add` and `/forgectl:spec` both run it expecting a
            // list rather than a verdict on their own success.
            CommandOutcome::ok()
        }

        // --- Priority management ---
        Commands::Bump { id } => match db.bump_to_soonest(&id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::BumpNow { id } => match db.bump_now(&id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::ClearBumpNow { id } => {
            db.clear_bump_now(&id);
            println!("{}: bump_now cleared", id);
            CommandOutcome::changed()
        }

        Commands::SetPriorityRank { id, rank } => match db.set_priority_rank(&id, rank) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        // --- Adhoc work ---
        Commands::Capture {
            id,
            message,
            push,
            dry_run,
            pathspecs,
        } => {
            let trunk = db.effective_default_branch().to_string();
            let branch = format!("feature/{}", id);

            // Every refusal below returns before anything is staged, switched
            // or written: capture runs `git add`, which makes it the most
            // destructive thing forgectl does, so a bad invocation has to be a
            // no-op rather than a partial one.
            if db.features.contains_key(&id) {
                println!("Error: feature {} already exists — pick another id", id);
                return CommandOutcome::refused();
            }
            // `-m` is both the commit subject and the new feature's problem
            // statement, so an empty one would write a blank subject and file
            // the work under a problem nothing downstream can read. Refused
            // here, with the other argument checks, because the alternative is
            // discovering it after `git add` has already run.
            let message = match message.as_deref().map(clean_problem).transpose() {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            if forge_git::git_is_linked_worktree() {
                println!(
                    "Error: this is a linked worktree, not the {} checkout.",
                    trunk
                );
                println!("  Capture commits trunk's working tree; run it from the main checkout.");
                return CommandOutcome::refused();
            }
            if let Some(op) = forge_git::git_operation_in_progress() {
                println!("Error: a {} is in progress — finish or abort it first.", op);
                println!("  Capturing now would commit its intermediate state.");
                return CommandOutcome::refused();
            }
            match forge_git::git_current_branch() {
                Some(b) if b == trunk => {}
                Some(b) => {
                    println!(
                        "Error: HEAD is on '{}', not the configured trunk '{}'.",
                        b, trunk
                    );
                    println!("  Work on a feature branch is already captured — commit it there.");
                    return CommandOutcome::refused();
                }
                None => {
                    println!(
                        "Error: HEAD is detached; capture needs to be on '{}'.",
                        trunk
                    );
                    return CommandOutcome::refused();
                }
            }
            if forge_git::git_branch_exists(&branch) {
                println!("Error: branch '{}' already exists", branch);
                return CommandOutcome::refused();
            }
            if forge_git::git_is_worktree_clean() {
                // Exit 0: nothing to capture because there is nothing wrong.
                // The pathspec case below is the opposite — the caller named
                // paths and none of them exist, which is a request that could
                // not be honoured.
                println!("Nothing to capture: {} is clean.", trunk);
                return CommandOutcome::ok();
            }

            // Ignored files never appear here — `git status --porcelain` omits
            // them. The plan store no longer needs that: it is a sibling of
            // the repo root, outside this worktree entirely, so a capture
            // structurally cannot see plan churn or commit it.
            // Ask git which paths the pathspecs actually select, rather than
            // matching them here: a prefix match gets globs, directories and
            // renames wrong, and capture would then report a different set
            // than the one it committed.
            let captured = forge_git::git_dirty_paths_for(&pathspecs);
            if captured.is_empty() {
                println!("Nothing to capture: no dirty path matches the given pathspecs.");
                return CommandOutcome::refused();
            }
            let subject = message
                .clone()
                .unwrap_or_else(|| format!("Capture in-flight work as {}", id));
            let commit_msg = format!("{}\n\nforgectl-feature: {}\n", subject, id);

            if dry_run {
                println!("Would capture onto '{}' from '{}':", branch, trunk);
                for path in &captured {
                    println!("  {}", path);
                }
                let untouched = forge_git::git_dirty_paths().len() - captured.len();
                if untouched > 0 {
                    println!("Leaving {} other dirty path(s) on {}.", untouched, trunk);
                }
                println!("Commit subject: {}", subject);
                println!("Nothing was changed.");
                return CommandOutcome::ok();
            }

            if !forge_git::git_switch_new_branch(&branch) {
                println!("Error: could not create branch '{}'", branch);
                return CommandOutcome::failed();
            }
            // From here a failure must put HEAD back on trunk, or the caller is
            // left on a branch they did not ask to be on.
            let restore = |why: &str| -> CommandOutcome {
                println!("Error: {}", why);
                if !forge_git::git_checkout(&trunk) {
                    println!(
                        "  and could not switch back to '{}' — you are on '{}'",
                        trunk, branch
                    );
                } else {
                    forge_git::git_delete_branch(&branch);
                }
                CommandOutcome::failed()
            };
            if !forge_git::git_add(&pathspecs) {
                return restore("git add failed; nothing was committed");
            }
            if !forge_git::git_commit(&commit_msg) {
                return restore("git commit failed (nothing staged?); nothing was committed");
            }
            let sha = forge_git::git_head_sha(&branch);
            if !forge_git::git_checkout(&trunk) {
                println!(
                    "Warning: committed to '{}' but could not switch back to '{}'",
                    branch, trunk
                );
            }

            if let Err(e) = db.adhoc_start(&id, &branch) {
                println!(
                    "Warning: work is committed on '{}' but the ledger rejected it: {}",
                    branch, e
                );
                return CommandOutcome::failed();
            }
            if let Some(f) = db.features.get_mut(&id) {
                f.branch_sha = sha.clone();
                f.draft = false;
                if let Some(m) = message {
                    f.problem = m;
                }
                f.expected_touchpoints = captured.clone();
            }

            println!(
                "{}: captured {} path(s) onto '{}'",
                id,
                captured.len(),
                branch
            );
            let left = forge_git::git_dirty_paths().len();
            if left > 0 {
                println!(
                    "  {} path(s) still dirty on {} — capture them separately",
                    left, trunk
                );
            }
            if let Some(sha) = sha {
                println!("  commit {}", &sha[..sha.len().min(8)]);
            }
            if push {
                // A failed push does not fail the capture, for the reason
                // `merge-feature` gives: the commit already exists on the
                // branch, and that has to stay true whatever the network did.
                // `capture` is asked to get the work off the trunk and onto a
                // branch; pushing it is the part `forgectl backup` is the retry
                // for, and backup is the command that exits 1 when a push is
                // the whole of the job.
                if forge_git::git_push(&branch) {
                    println!("  pushed to origin/{}", branch);
                } else {
                    println!("  push failed — the work is committed locally; retry with git push");
                }
            }
            CommandOutcome::changed()
        }

        Commands::AdhocStart { id, branch } => match db.adhoc_start(&id, &branch) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        Commands::AdhocStatus => {
            let adhoc: Vec<&Feature> = db.features.values().filter(|f| f.adhoc).collect();
            if adhoc.is_empty() {
                println!("No adhoc features.");
            } else {
                for f in &adhoc {
                    println!(
                        "{} [{}] {} branch={}",
                        f.id, f.status, f.problem, f.branch_name
                    );
                }
            }
            CommandOutcome::ok()
        }

        Commands::AdhocIntegrate { id, group } => match db.adhoc_integrate(&id, &group) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        // --- Tier 4: Auto loop ---
        Commands::Tick { allow_dirty } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "tick") {
                return CommandOutcome::refused();
            }
            // Phase 1: Cleanup — remove worktrees for merged features
            let worktrees = forge_git::git_worktree_list();
            // A merged feature is dormant until thawed, so a worktree whose
            // branch matches no live feature may belong to one; thaw before
            // matching, as cleanup-worktrees does.
            if worktrees
                .iter()
                .any(|(_, b)| !db.features.values().any(|f| &f.branch_name == b))
            {
                if let Err(why) = db.thaw_all() {
                    println!("{}", why);
                    return CommandOutcome::failed();
                }
            }
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                if let Some(fid) = feature_id {
                    if db.features[&fid].status.is_done() && forge_git::git_worktree_remove(path) {
                        if forge_git::git_branch_exists(branch) {
                            let _ = forge_git::git_branch_delete_freeing_worktree(branch);
                        }
                        cleaned += 1;
                    }
                }
            }
            if cleaned > 0 {
                forge_git::git_worktree_prune();
                println!("Cleaned {} stale worktrees.", cleaned);
            }

            // Phase 2: Sync all non-terminal features
            let ids: Vec<String> = db
                .features
                .keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned()
                .collect();

            // Folded rather than printed and forgotten, for the reason
            // `sync-all` gives above: a tick whose gates could not run has not
            // observed the reality the rest of the tick then selects against.
            let mut synced = CommandOutcome::ok();
            if !ids.is_empty() {
                println!("Syncing {} features...", ids.len());
                for id in &ids {
                    let report = forge_workflow::sync_all_feature(db, id);
                    for msg in &report.messages {
                        println!("  {}", msg);
                    }
                    if !report.every_gate_ran() {
                        synced = synced.then(CommandOutcome::failed());
                    }
                }
            }

            // Phase 3: Select — primary + speculative. Through `caller_of`,
            // which is also what the `SelectNext`, `SelectBatch`, `Claim`,
            // `ReleaseClaim`, `ShowReady` and `ShowPlan` arms above call — grep
            // `caller_of(` for the list. An absent identity has to resolve to
            // the same string in all seven, or a feature claimed via
            // `select-next --claim` reads here as held by someone else instead
            // of the same caller resuming.
            let caller = caller_of(agent);
            let selection = db.select_batch_with_skips(Some(caller), now, 2);
            let batch = selection.picks;
            if batch.is_empty() {
                // Phase 6: Idle — suggest what to unblock
                println!("\nNo features ready to develop.");
                let open: Vec<(&String, &Feature)> = db
                    .features
                    .iter()
                    .filter(|(_, f)| !f.status.is_done())
                    .collect();
                if open.is_empty() {
                    println!("All features done.");
                } else {
                    let mut blocked_features: Vec<(&String, Vec<&String>)> = Vec::new();
                    for (id, f) in &open {
                        let missing: Vec<&String> = f
                            .dependencies
                            .iter()
                            .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                            .collect();
                        if !missing.is_empty() {
                            blocked_features.push((id, missing));
                        }
                    }
                    if !blocked_features.is_empty() {
                        println!("Blocked features:");
                        for (id, deps) in &blocked_features {
                            let names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                            println!("  {} waiting on: {}", id, names.join(", "));
                        }
                    }
                }
            } else {
                // Phase 4: Dispatch — report what to work on
                for (i, id) in batch.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!(
                        "\n  {} {} [{}] {} (risk={})",
                        label,
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                    if let Some(pos) = db.group_position(id) {
                        println!("    {}", pos);
                    }
                    let reasons = db.check_merge_ready(id);
                    if !reasons.is_empty() {
                        println!("    merge-blocked: {}", reasons.join(", "));
                    } else {
                        println!("    READY TO MERGE");
                    }
                    db.record_select(id);
                }
                // Why the wave is as wide as it is. `select-batch` prints
                // the same lines from the same `SelectedBatch.skipped`, so the
                // two surfaces a human reads agree. They are not the only
                // callers of the selector: `workctl loop --parallel` calls
                // `Database::select_batch`, which returns `.picks` alone, so
                // that loop still narrows without saying so — see the comment
                // on its selection block. One blank line ahead of the block
                // rather than one per line: the picks above are stanzas, the
                // skips are a list.
                if !selection.skipped.is_empty() {
                    println!();
                    for skip in &selection.skipped {
                        println!("  SKIP {}", skip);
                    }
                }
                // Phase 5: Compact — agent handles commit/push
                println!("\nAgent: commit, push, then run `forgectl sync-all <id>`.");
            }
            CommandOutcome::changed().then(synced)
        }

        Commands::AutoLoop { max, allow_dirty } => {
            let mut count = 0;
            // Every tick's outcome, folded. Dropping them is what this loop
            // used to do, and it cost more than a status: a tick records
            // selections and sync results, so the loop reported "not dirty",
            // `run` skipped the save, and a bounded auto-loop threw away
            // everything all of its ticks had learned.
            let mut so_far = CommandOutcome::ok();
            loop {
                count += 1;
                if max > 0 && count > max {
                    break;
                }
                println!("=== tick {} ===", count);
                let tick = execute_command(db, Commands::Tick { allow_dirty }, agent, now_secs());
                so_far = so_far.then(tick);
                if auto_loop_stops_here(max, tick) {
                    break;
                }
                if max == 0 {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                }
            }
            so_far
        }

        Commands::RetryStalled => {
            let stalled: Vec<String> = db
                .features
                .keys()
                .filter(|id| {
                    let f = &db.features[*id];
                    !f.status.is_done() && !f.ci_checks_green && f.branch_sha.is_some()
                })
                .cloned()
                .collect();
            if stalled.is_empty() {
                println!("No stalled features.");
                return CommandOutcome::ok();
            }
            let mut outcome = CommandOutcome::changed();
            for id in &stalled {
                match forge_workflow::run_ci(db, id) {
                    Ok(msg) => println!("  {}", msg),
                    Err(e) => {
                        // The other features' results are still worth saving,
                        // so this stays dirty; what it stops doing is claiming
                        // that every stalled feature was retried.
                        eprintln!("  {} error: {}", id, e);
                        outcome = outcome.then(CommandOutcome::failed().and_changed());
                    }
                }
            }
            outcome
        }

        Commands::Remediate { id } => {
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() {
                println!("{}: already ready", id);
                // `clear_remediation` removes the attempt counter, so this arm
                // reports a dirty database rather than a clean one. It used to
                // say "nothing to save" and the reset was thrown away with the
                // process — the same discarded-result defect as everywhere
                // else here, just pointing the other way.
                db.clear_remediation(&id);
                return CommandOutcome::changed();
            }
            let max_attempts = 3;
            let attempts = db.remediation_attempts(&id);
            if attempts >= max_attempts {
                println!(
                    "{}: max remediation attempts ({}) reached, needs human intervention",
                    id, max_attempts
                );
                return CommandOutcome::refused();
            }
            println!(
                "{}: remediation attempt {}/{}",
                id,
                attempts + 1,
                max_attempts
            );
            for reason in &reasons {
                match *reason {
                    "checks-not-green" => {
                        println!("  re-running CI...");
                        if let Ok(msg) = forge_workflow::run_ci(db, &id) {
                            println!("    {}", msg);
                        }
                    }
                    "review-missing" | "review-stale" | "review-fail" => {
                        println!("  re-running review...");
                        if let Ok(msg) = forge_workflow::sync_review(db, &id) {
                            println!("    {}", msg);
                        }
                    }
                    "branch-not-mergeable" | "branch-behind" => {
                        println!("  attempting rebase...");
                        let f = match db.features.get(&id) {
                            Some(f) => f,
                            None => continue,
                        };
                        let branch = f.branch_name.clone();
                        let trunk = db.effective_default_branch().to_string();
                        let r = forge_git::run("git", &["checkout", &branch]);
                        if r.exit_ok {
                            let r2 = forge_git::run("git", &["rebase", &trunk]);
                            if !r2.exit_ok {
                                let _ = forge_git::run("git", &["rebase", "--abort"]);
                            }
                            let _ = forge_git::run("git", &["checkout", &trunk]);
                        }
                    }
                    _ => println!("  no auto-remediation for: {}", reason),
                }
            }
            db.record_remediation(&id);
            CommandOutcome::changed()
        }

        Commands::IdleWork => {
            let ready = db.ready_features();
            if !ready.is_empty() {
                println!("Features ready to develop:");
                for id in &ready {
                    let f = &db.features[id];
                    println!("  {} [{}] {}", id, f.status, f.problem);
                }
                return CommandOutcome::ok();
            }

            let open: Vec<(&String, &Feature)> = db
                .features
                .iter()
                .filter(|(_, f)| !f.status.is_done())
                .collect();
            if open.is_empty() {
                println!("No open features.");
                return CommandOutcome::ok();
            }

            let mut blockers: Vec<(&String, Vec<&String>)> = Vec::new();
            for (id, f) in &open {
                let missing: Vec<&String> = f
                    .dependencies
                    .iter()
                    .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                    .collect();
                if !missing.is_empty() {
                    blockers.push((id, missing));
                }
            }

            if blockers.is_empty() {
                println!("Nothing ready but no obvious blockers. Check phase dependencies:");
                for (id, _) in &open {
                    if let Some(pos) = db.group_position(id) {
                        println!("  {}: {}", id, pos);
                    }
                }
            } else {
                println!("Features blocked by open dependencies:");
                for (id, deps) in &blockers {
                    let dep_names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                    println!("  {} waiting on: {}", id, dep_names.join(", "));
                }
            }
            CommandOutcome::ok()
        }

        // --- Tier 5: Audit ---
        Commands::AuditFeatures => {
            let issues = db.audit_features_pure();
            if issues.is_empty() {
                println!("All features OK.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::AuditGroups => {
            let issues = db.audit_groups();
            if issues.is_empty() {
                println!("All groups OK.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::AuditGates => {
            let issues = db.audit_gates();
            if issues.is_empty() {
                println!("All gates fresh.");
            } else {
                for i in &issues {
                    println!("  {}", i);
                }
            }
            CommandOutcome::ok()
        }

        Commands::SetCiCommand { command } => {
            if !db.config().is_flowd_v1() {
                match send_gate(
                    db.config(),
                    "set-ci",
                    "",
                    serde_json::json!({"command": command}),
                ) {
                    Ok(out) => {
                        if !out.is_empty() {
                            println!("{}", out);
                        } else {
                            println!("CI command updated via gate.");
                        }
                        CommandOutcome::ok()
                    }
                    Err(failure) => {
                        eprintln!("{}", failure.message());
                        CommandOutcome::with_code(failure.exit_code())
                    }
                }
            } else {
                let path = match edit_project_config(db, "set-ci-command", |p| {
                    p.ci.command = command.clone()
                }) {
                    Ok(path) => path,
                    // Reported and handed back, never exited on: this arm is
                    // reached from the `forgectl shell` prompt as well as from the
                    // command line, and see [`edit_project_config`] for what
                    // exiting from here used to do to a session.
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                };
                println!("CI command updated in {}.", path.display());
                // The plan store's copy is now the stale one. Clearing it is the
                // migration, and it is the only reason this arm reports a dirty
                // database at all — the setting itself no longer lives there.
                let migrated = !db.ci_command.is_empty();
                db.ci_command.clear();
                CommandOutcome::from_dirty(migrated)
            }
        }
        Commands::ShowCiCommand => {
            let command = db.effective_ci_command().to_string();
            if command.is_empty() {
                println!("No CI command configured.");
            } else {
                println!("{}", command);
            }
            // Provenance on stderr, never stdout: the plugin's Stop hook, the
            // skill and the backup command all parse this command's stdout,
            // and it has to stay the bare value it has always been.
            eprintln!(
                "{}",
                provenance(
                    &CI_COMMAND_KEY,
                    &command,
                    db.ci_command_source(),
                    db.config()
                )
            );
            CommandOutcome::ok()
        }
        Commands::SetDefaultBranch { branch } => {
            // A node that names no flowd has no protected executor to ask:
            // edit the project config locally (`consumer-first-gate`).
            if !db.config().is_flowd_v1() && node_names_a_flowd(db.config()) {
                match send_gate(
                    db.config(),
                    "set-default-branch",
                    "",
                    serde_json::json!({"branch": branch}),
                ) {
                    Ok(out) => {
                        if !out.is_empty() {
                            println!("{}", out);
                        } else {
                            println!("Default branch set via gate.");
                        }
                        CommandOutcome::ok()
                    }
                    Err(failure) => {
                        eprintln!("{}", failure.message());
                        CommandOutcome::with_code(failure.exit_code())
                    }
                }
            } else {
                let path = match edit_project_config(db, "set-default-branch", |p| {
                    p.trunk = branch.clone()
                }) {
                    Ok(path) => path,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                };
                println!("Default branch set to {} in {}.", branch, path.display());
                let migrated = !db.default_branch.is_empty();
                db.default_branch.clear();
                CommandOutcome::from_dirty(migrated)
            }
        }
        Commands::ShowDefaultBranch => {
            let trunk = db.effective_default_branch().to_string();
            println!("{}", trunk);
            eprintln!(
                "{}",
                provenance(&TRUNK_KEY, &trunk, db.trunk_source(), db.config())
            );
            CommandOutcome::ok()
        }
        Commands::ShowCapabilities => show_capabilities(agent),
        // `run()` exits on this arm directly for an ordinary invocation —
        // the same optimization `CiExec` gets, and for the same reason
        // (`run_git_serve` reads no plan config to answer). `forgectl shell`
        // reaches here instead, the same way it reaches `CiExec`'s arm just
        // above: a session must survive this the way it survives any other
        // command's exit code, per `CommandOutcome`'s own doc comment on why
        // nothing in this dispatcher calls `std::process::exit`.
        Commands::GitServe { node, repo } => CommandOutcome::with_code(run_git_serve(&node, &repo)),
        // Unreachable in practice — `run()` intercepts this variant and exits
        // before `execute_command` is ever called, the same as `GitServe`
        // just above. Handled the same way for the same reason: `Commands`
        // must match exhaustively, and calling the real handler here rather
        // than `unreachable!()` means a refactor that ever did reach this arm
        // would still behave correctly instead of panicking.
        Commands::PlanMergeDriver {
            ancestor,
            current,
            other,
            marker_size,
            path,
        } => CommandOutcome::with_code(run_plan_merge_driver(
            &ancestor,
            &current,
            &other,
            &marker_size,
            &path,
        )),
        _ => unreachable!("completion command dispatcher called for another domain"),
    }
}

/// When flowd reports the destination moved, void the feature's recorded CI
/// result so `check_merge_ready` demands a retest. Returns whether it did.
fn void_tested_candidate(green: &mut bool, ci_sha: &mut Option<String>, message: &str) -> bool {
    if !message.contains(forge_git::RETEST_REQUIRED_MARKER) {
        return false;
    }
    *green = false;
    *ci_sha = None;
    true
}

#[cfg(test)]
mod conditional_push_caller_tests {
    use super::*;

    #[test]
    fn a_trunk_moved_failure_voids_ci_so_the_feature_must_be_retested() {
        let (mut green, mut sha) = (true, Some("abc".to_string()));
        let msg = format!(
            "trunk moved; candidate rebuild and {}",
            forge_git::RETEST_REQUIRED_MARKER
        );
        assert!(void_tested_candidate(&mut green, &mut sha, &msg));
        assert!(!green);
        assert!(sha.is_none());
    }

    #[test]
    fn an_unknown_push_state_does_not_void_ci_and_is_never_a_retest() {
        let (mut green, mut sha) = (true, Some("abc".to_string()));
        let msg = format!("lost reply; {}", forge_git::PUSH_UNKNOWN_MARKER);
        assert!(!void_tested_candidate(&mut green, &mut sha, &msg));
        assert!(green);
        assert!(sha.is_some());
    }
}
