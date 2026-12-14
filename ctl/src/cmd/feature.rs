use crate::*;

/// What `set-parallel-safe`, `set-group-parallel`,
/// `set-group-serialization-reason` and `add-feature --parallel-safe` print
/// before they refuse. Owner decision, 12 November 2026.
pub(crate) const REMOVED_SERIAL_FLAG: &str = "removed by owner decision 12 November 2026 \
     (ctl/docs/decisions.md): every feature is presumed parallel safe; record an ordering \
     with add-dependency";

/// What `set-parallel-group`, `add-parallel-group` and `remove-parallel-group`
/// print before they refuse. Owner decision, 12 November 2026.
pub(crate) const REMOVED_PARALLEL_GROUPS: &str = "removed by owner decision 12 November 2026 \
     (ctl/docs/decisions.md): forgectl stores and reports, integrators enforce; record an \
     ordering with add-dependency";

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::AddFeature { .. }
            | Commands::SetStatus { .. }
            | Commands::AdoptMerged { .. }
            | Commands::ForceClose { .. }
            | Commands::Reopen { .. }
            | Commands::RemoveFeature { .. }
            | Commands::SetBranch { .. }
            | Commands::SetCi { .. }
            | Commands::AddDependency { .. }
            | Commands::RemoveDependency { .. }
            | Commands::AddExternalDependency { .. }
            | Commands::RemoveExternalDependency { .. }
            | Commands::ResolveExternalDependency { .. }
            | Commands::RemovedSerialFlag { .. }
            | Commands::RemovedParallelGroups { .. }
            | Commands::SetKind { .. }
            | Commands::SetRisk { .. }
            | Commands::SetHandoff { .. }
            | Commands::SetProblem { .. }
            | Commands::SetSpecQuality { .. }
            | Commands::SetTouchpoints { .. }
            | Commands::SetTestSurfaces { .. }
            | Commands::SetCriteria { .. }
            | Commands::SetTestPlan { .. }
            | Commands::ListFeatures
            | Commands::ShowFeature { .. }
            | Commands::AddChecklistGroup { .. }
            | Commands::AddChecklistItem { .. }
            | Commands::CompleteChecklistItem { .. }
            | Commands::ReopenChecklistItem { .. }
            | Commands::SetChecklistEvidence { .. }
            | Commands::ShowChecklist { .. }
    )
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        Commands::AddFeature {
            id,
            problem,
            branch_name,
            status,
            acceptance_criteria,
            test_plan,
            agent_handoff,
            kind,
            risk,
            touchpoints,
            test_surfaces,
            removed_safety_flag,
        } => {
            // Refused before anything else is read, so nothing is written.
            if removed_safety_flag.is_some() {
                println!("--parallel-safe: {}", REMOVED_SERIAL_FLAG);
                return CommandOutcome::refused();
            }
            // The id becomes the name of a file in the plan store, so it is
            // checked here — before anything is added — to give a human the
            // message at the moment they can act on it. The save-time check in
            // `plan::schema::render` is the one that cannot be gone around;
            // this one is the one that reads well.
            if let Err(why) = forge_core::plan::schema::validate_entity_id("feature", &id) {
                println!("{}", why);
                return CommandOutcome::refused();
            }
            // The same rule `set-problem` enforces, applied to the other way
            // in: a feature added with a blank problem would be a feature
            // nothing downstream can distinguish from unspecified work, and
            // the only route back would be the command that refuses to create
            // it. Checked in argument order, after the id and before the risk.
            let problem = match clean_problem(&problem) {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            if risk == 0 || risk > 10 {
                println!("Risk must be 1-10, got {}", risk);
                return CommandOutcome::refused();
            }
            if db.features.contains_key(&id) {
                println!("Feature {} already exists", id);
                return CommandOutcome::refused();
            }
            let checklist =
                forge_core::checklist_with_legacy_migration(Vec::new(), &acceptance_criteria);
            let feature = Feature {
                id: id.clone(),
                problem,
                branch_name,
                status,
                archived_at: None,
                acceptance_criteria,
                checklist,
                test_plan,
                agent_handoff,
                dependencies: Vec::new(),
                kind,
                risk,
                expected_touchpoints: touchpoints,
                test_surfaces,
                branch_sha: None,
                merge_commit: None,
                pending_merge: None,
                draft: true,
                mergeable: false,
                branch_behind: false,
                adhoc: false,
                bumped_now: false,
                priority_rank: 0,
                barriers: Vec::new(),
                external_dependencies: Vec::new(),
                claimed_by: None,
                claim_override: None,
                claimed_at: None,
                claim_holder: None,
                ci_checks_green: false,
                ci_interrupted: false,
                ci_infrastructure_class: None,
                ci_tests_collected: 0,
                ci_tests_executed: 0,
                ci_tests_skipped: 0,
                ci_head_sha: None,
                ci_run_id: None,
                ci_run_started_at: None,
                ci_run_pid: None,
                ci_code_sha: None,
                spec_quality: None,
                ci_output: None,
                adopted_ci_evidence: None,
                superseded_merge_commits: Vec::new(),
                force_closes: Vec::new(),
            };
            db.add_feature(feature);
            println!("Added feature {}", id);
            CommandOutcome::changed()
        }

        Commands::SetStatus { id, status: _ } => {
            // Owner decision, 12 December 2026: a close without a gated merge
            // is `force-close`, marked unattested. Nothing is set by hand.
            println!("{}", set_status_refusal(&id));
            CommandOutcome::refused()
        }

        Commands::ForceClose {
            id,
            merged,
            wontfix: _,
            commit,
            reason,
        } => force_close_command(db, &id, merged, commit.as_deref(), &reason, agent, now),

        Commands::AdoptMerged {
            id,
            commit,
            ci_exit,
            replace,
        } => {
            // Every call, before anything else: its exit code and stdout stay
            // as they were until `forgectl-adopt-merged-removed`.
            eprintln!("{ADOPT_MERGED_DEPRECATED}");
            let trunk = db.effective_default_branch().to_string();
            let Some(sha) = resolve_commit(&commit) else {
                println!(
                    "adopt-merged refused (unknown-commit): {} does not name a commit in this \
                     repository. Fetch it first, then rerun. Nothing changed.",
                    commit
                );
                return CommandOutcome::refused();
            };
            let replaces = match replace.as_deref().map(resolve_commit) {
                Some(None) => {
                    println!(
                        "adopt-merged refused (unknown-commit): --replace {} does not name a \
                         commit in this repository. Nothing changed.",
                        replace.unwrap_or_default()
                    );
                    return CommandOutcome::refused();
                }
                Some(Some(old)) => Some(old),
                None => None,
            };
            // Plan-only: no flowd round trip. flowd only answered `done` and
            // this process writes the plan, so asking proved nothing and
            // started the daemon under planner only
            // (`forgectl-gate-authority-not-caller-chosen`).
            let on_trunk = forge_git::git_is_ancestor(&sha, &trunk);
            let branch = db
                .features
                .get(&id)
                .and_then(|f| local_branch_tip(&f.branch_name, &sha));
            // Read before the adoption, as merge-feature reads it before the merge.
            // The branch's recorded CI result describes the admission only when
            // the adopted tree is the tip's tree.
            let tested = branch
                .as_ref()
                .map(|b| b.tip.as_str())
                .filter(|tip| same_tree(tip, &sha));
            let admission = super::flake_audit::Admission::adopted(db, &id, tested);
            let adoption = forge_core::adopt::Adoption {
                sha: &sha,
                on_trunk,
                branch: branch.as_ref(),
                ci_exit,
                replaces: replaces.as_deref(),
            };
            match forge_core::adopt::adopt_merged(db, &id, &adoption, now) {
                Ok(forge_core::adopt::Adopted::Recorded) => {
                    match &replaces {
                        Some(old) => println!(
                            "Adopted {} as merged at {} (on {}), replacing {}.",
                            id, sha, trunk, old
                        ),
                        None => println!("Adopted {} as merged at {} (on {}).", id, sha, trunk),
                    }
                    // Build dirs go only with a complete feature.
                    if !report_open_items(db, &id) {
                        super::build_output::release_feature(db, &id, now);
                    }
                    // Only a new record is an admission: a repeat is
                    // `Unchanged` below and touches no audit. A contested
                    // feature or audit refuses the whole save, and the merge
                    // commit is cached only after the plan commit lands, so a
                    // rerun records both.
                    super::completion::flake_audits_after_merge(db, &id, &admission, now);
                    db.save_feature_with_flake_audits(&id);
                    if let Some(code) = ci_exit.filter(|c| *c != 0) {
                        println!(
                            "  advisory: external CI exited {}; recorded as evidence, not a block.",
                            code
                        );
                    }
                    CommandOutcome::changed()
                }
                Ok(forge_core::adopt::Adopted::Unchanged) => {
                    println!("{} is already adopted at {}. Nothing changed.", id, sha);
                    report_open_items(db, &id);
                    CommandOutcome::ok()
                }
                Err(why) => {
                    use forge_core::adopt::AdoptRefusal;
                    let detail = match &why {
                        AdoptRefusal::UnknownFeature => format!("feature {} not found", id),
                        AdoptRefusal::Wontfix => {
                            format!("{} is wontfix; reopen it first if the work did land", id)
                        }
                        AdoptRefusal::AlreadyDone { merge_commit } => format!(
                            "{} is already done (merge commit {})",
                            id,
                            merge_commit.as_deref().unwrap_or("none recorded")
                        ),
                        AdoptRefusal::AlreadyRecorded { merge_commit } => format!(
                            "{} already has the merge {} recorded and is waiting on its open \
                             checklist items; use --replace {} to correct the commit",
                            id, merge_commit, merge_commit
                        ),
                        AdoptRefusal::NotOnTrunk => format!(
                            "{} is not reachable from trunk '{}'; merge it there first",
                            sha, trunk
                        ),
                        AdoptRefusal::BranchNotContained { branch, tip, sha } => format!(
                            "branch {} tip {} is not contained in {}; the merge did not land \
                             the branch. Merge the branch into trunk, then adopt that commit",
                            branch, tip, sha
                        ),
                        AdoptRefusal::ReplaceMismatch { replaces, recorded } => format!(
                            "{} is not the recorded merge commit ({}); --replace must name \
                             the sha recorded now",
                            replaces,
                            recorded.as_deref().unwrap_or("none recorded")
                        ),
                    };
                    println!(
                        "adopt-merged refused ({}): {}. Nothing changed.",
                        why.reason(),
                        detail
                    );
                    CommandOutcome::refused()
                }
            }
        }

        Commands::Reopen { id } => match db.reopen_feature(&id) {
            Ok(()) => {
                // Dropped while its merge waited on the checklist: it is back
                // waiting, or complete if nothing is open any more.
                match db.features.get(&id).map(|f| f.status) {
                    Some(status @ FeatureStatus::MergedPendingCriteria) => {
                        println!("{id} is back in the active set as {status}, as before.");
                        report_open_items(db, &id);
                    }
                    Some(FeatureStatus::Merged) => announce_completion(db, &id, now),
                    _ => println!(
                        "{} is back in the active set as proposed. Its file leaves the \
                         archive when this command saves, and its group follows it out if \
                         that was the last open thing in it.",
                        id
                    ),
                }
                CommandOutcome::changed()
            }
            Err(why) => {
                println!("{}", why);
                CommandOutcome::refused()
            }
        },

        Commands::RemoveFeature { id } => match db.remove_feature(&id) {
            Ok(()) => {
                println!(
                    "Removed feature {}. Its file leaves the plan when this command \
                     saves, in one commit whose subject is this invocation — so \
                     `git -C <store> log` says what went and `git revert` puts it back.",
                    id
                );
                CommandOutcome::changed()
            }
            Err(why) => {
                println!("{}", why);
                CommandOutcome::refused()
            }
        },

        Commands::SetBranch { id, sha } => match db.get_feature_mut(&id) {
            // `set-branch-validates-sha`: the plan records the commit a CI
            // verdict is tied to, so anything but a 40-hex sha is refused
            // here, not found out after a run-ci has built its image.
            Some(_) if !is_commit_sha(&sha) => {
                println!(
                    "refused: '{}' is not a 40-hex commit sha; pass the commit sha \
                     (git rev-parse <branch>), or run sync-branch {} to record the head",
                    sha, id
                );
                CommandOutcome::refused()
            }
            Some(f) => {
                f.branch_sha = Some(sha);
                f.draft = false;
                println!("Linked branch to {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetCi {
            id,
            green,
            collected,
            executed,
        } => match db.get_feature_mut(&id) {
            Some(f) => {
                if let Some(g) = green {
                    f.ci_checks_green = g;
                }
                if let Some(c) = collected {
                    f.ci_tests_collected = c;
                }
                if let Some(e) = executed {
                    f.ci_tests_executed = e;
                }
                println!(
                    "Updated CI for {}: green={} collected={} executed={}",
                    id, f.ci_checks_green, f.ci_tests_collected, f.ci_tests_executed
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::AddDependency {
            feature,
            depends_on,
        } => {
            if !db.features.contains_key(&depends_on) {
                println!("Dependency {} not found", depends_on);
                return CommandOutcome::refused();
            }
            if db.has_cycle(&feature, &depends_on) {
                println!("Adding {} -> {} would create a cycle", feature, depends_on);
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&feature) {
                Some(f) => {
                    if !f.dependencies.contains(&depends_on) {
                        f.dependencies.push(depends_on.clone());
                    }
                    println!("{} now depends on {}", feature, depends_on);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", feature);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveDependency {
            feature,
            depends_on,
        } => match db.get_feature_mut(&feature) {
            Some(f) => {
                let len = f.dependencies.len();
                f.dependencies.retain(|d| d != &depends_on);
                if f.dependencies.len() == len {
                    println!("{} does not depend on {}", feature, depends_on);
                    CommandOutcome::ok()
                } else {
                    println!("Removed dependency {} from {}", depends_on, feature);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Feature {} not found", feature);
                CommandOutcome::refused()
            }
        },

        Commands::AddExternalDependency { feature, on } => {
            let dep = match forge_core::ExternalDependency::new(&on) {
                Ok(dep) => dep,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            match db.get_feature_mut(&feature) {
                Some(f) => {
                    if f.external_dependencies
                        .iter()
                        .any(|e| e.reference == dep.reference)
                    {
                        println!("{} already depends on external {}", feature, dep.reference);
                        return CommandOutcome::ok();
                    }
                    println!(
                        "{} now depends on external {} (unresolved)",
                        feature, dep.reference
                    );
                    f.external_dependencies.push(dep);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", feature);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveExternalDependency { feature, on } => match db.get_feature_mut(&feature) {
            Some(f) => {
                let on = on.trim();
                let len = f.external_dependencies.len();
                f.external_dependencies.retain(|e| e.reference != on);
                if f.external_dependencies.len() == len {
                    println!("{} does not depend on external {}", feature, on);
                    CommandOutcome::ok()
                } else {
                    println!("Removed external dependency {} from {}", on, feature);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Feature {} not found", feature);
                CommandOutcome::refused()
            }
        },

        Commands::ResolveExternalDependency {
            feature,
            on,
            evidence,
        } => {
            // An empty resolution would read as met with nothing to show for
            // it, so a dependency nobody can prove met never passes silently.
            let evidence = evidence.trim();
            if evidence.is_empty() {
                println!(
                    "resolve-external-dependency needs --evidence naming what shows {} is met \
                     (a merge commit, a tag, a link); empty evidence is refused",
                    on.trim()
                );
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&feature) {
                Some(f) => {
                    let on = on.trim();
                    match f
                        .external_dependencies
                        .iter_mut()
                        .find(|e| e.reference == on)
                    {
                        Some(dep) => {
                            dep.evidence = Some(evidence.to_string());
                            println!(
                                "Resolved external dependency {} of {}: {}",
                                on, feature, evidence
                            );
                            CommandOutcome::changed()
                        }
                        None => {
                            println!(
                                "{} has no external dependency {}; add it with \
                                 add-external-dependency first",
                                feature, on
                            );
                            CommandOutcome::refused()
                        }
                    }
                }
                None => {
                    println!("Feature {} not found", feature);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemovedSerialFlag { .. } => {
            println!("{}", REMOVED_SERIAL_FLAG);
            CommandOutcome::refused()
        }

        Commands::RemovedParallelGroups { .. } => {
            println!("{}", REMOVED_PARALLEL_GROUPS);
            CommandOutcome::refused()
        }

        Commands::SetKind { id, kind } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.kind = kind;
                println!("{} kind={}", id, f.kind);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetRisk { id, risk } => {
            if risk == 0 || risk > 10 {
                println!("Risk must be 1-10, got {}", risk);
                return CommandOutcome::refused();
            }
            match db.get_feature_mut(&id) {
                Some(f) => {
                    f.risk = risk;
                    println!("{} risk={}", id, risk);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::SetHandoff { id, handoff } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.agent_handoff = handoff;
                println!("Updated handoff for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetProblem { id, problem } => {
            // A problem statement can go stale, and until now the only cure
            // was hand-editing the store. It must not be curable by emptying
            // it either, which is what `clean_problem` refuses.
            //
            // The id is checked first even though the text is the cheaper
            // check: when both arguments are wrong, naming only the text would
            // send the operator to fix the argument that matters less and
            // leave them to discover the wrong id on the next attempt.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            let problem = match clean_problem(&problem) {
                Ok(text) => text,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            let feature = db
                .get_feature_mut(&id)
                .expect("the feature was found a few lines above");
            feature.problem = problem;
            println!("Updated problem for {}", id);
            CommandOutcome::changed()
        }

        Commands::SetSpecQuality { id, quality } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.spec_quality = quality.clone();
                println!(
                    "{} spec_quality={}",
                    id,
                    quality.as_deref().unwrap_or("none")
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTouchpoints { id, touchpoints } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.expected_touchpoints = touchpoints;
                println!("Updated touchpoints for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTestSurfaces { id, surfaces } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.test_surfaces = surfaces;
                println!("Updated test surfaces for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        // Criteria gate merges, so they must be settable after creation — not
        // only via add-feature. Repeated flags rather than a comma-delimited
        // list, since criteria routinely contain commas.
        Commands::SetCriteria { id, criteria } => match db.get_feature_mut(&id) {
            Some(f) => {
                // Keep the checklist model in step with the legacy field it
                // migrates from. `set_acceptance_criteria` synthesizes the
                // legacy group when there is no checklist yet, rebuilds an
                // all-pending legacy group from the new criteria, and refuses
                // — touching neither field — when a legacy item is already
                // complete, since the rewrite would discard that progress.
                // A feature with a checklist group of its own is untouched.
                if let Err(why) = f.set_acceptance_criteria(criteria) {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
                println!(
                    "Updated acceptance criteria for {} ({} item(s))",
                    id,
                    f.acceptance_criteria.len()
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetTestPlan { id, steps } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.test_plan = steps;
                println!(
                    "Updated test plan for {} ({} step(s))",
                    id,
                    f.test_plan.len()
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Feature {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::ListFeatures => {
            let mut archived = 0;
            for (id, feature) in &db.features {
                // The active set, which is what "the features" means once a
                // plan is old enough to have a history. `archive-status`
                // lists the rest, by the month each of them completed in.
                if db.feature_archived(id) {
                    archived += 1;
                    continue;
                }
                let deps = if feature.dependencies.is_empty() {
                    String::new()
                } else {
                    format!(" deps=[{}]", feature.dependencies.join(","))
                };
                let branch = feature
                    .branch_sha
                    .as_ref()
                    .map_or(String::new(), |s| format!(" branch={}", short_sha(s)));
                let ci = if feature.ci_checks_green {
                    " CI✓"
                } else {
                    ""
                };
                println!(
                    "{} [{}] {}{}{}{}",
                    id,
                    feature.status,
                    one_line(&feature.problem),
                    branch,
                    ci,
                    deps
                );
            }
            if archived > 0 {
                println!("({} archived — forgectl archive-status)", archived);
            }
            CommandOutcome::ok()
        }

        Commands::ShowFeature { id } => {
            // Criterion 3: an archived id answers exactly as an active one
            // does. The load left its body on disk; this is the one file that
            // reads it, and it is a no-op for everything else.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let completion = db.completion_fact(&id);
            match db.features.get(&id) {
                Some(f) => {
                    println!("Feature: {} ({})", f.id, f.kind);
                    println!("  Problem: {}", f.problem);
                    println!("  Branch: {}", f.branch_name);
                    println!("  Status: {}", f.status);
                    if let Some(line) = f.unattested_line() {
                        println!("  {}", line);
                    }
                    for close in f.force_closes.iter().filter(|c| c.reopened_at.is_some()) {
                        println!(
                            "  Force-close history: {} by {} at {}: {} (reopened at {})",
                            close.kind,
                            close.by,
                            forge_core::plan::schema::instant_label(close.at),
                            close.reason,
                            forge_core::plan::schema::instant_label(
                                close.reopened_at.unwrap_or_default()
                            )
                        );
                    }
                    if let Some(completion) = completion {
                        let when = match completion.resolution {
                            forge_core::plan::schema::CompletionResolution::Exact => {
                                forge_core::plan::schema::instant_label(completion.completed_at)
                            }
                            forge_core::plan::schema::CompletionResolution::Month => {
                                month_label(completion.completed_at)
                            }
                        };
                        println!(
                            "  Completed: {} ({}; {}; {})",
                            when,
                            completion.resolution.as_str(),
                            completion.source.as_str(),
                            f.status
                        );
                    }
                    println!("  Risk: {}/10", f.risk);
                    println!(
                        "  Priority rank: {} (lower first; 0 is the default)",
                        f.priority_rank
                    );
                    if let Some(ref q) = f.spec_quality {
                        println!("  Spec quality: {}", q);
                    }
                    if !f.acceptance_criteria.is_empty() {
                        println!("  Acceptance Criteria:");
                        for c in &f.acceptance_criteria {
                            println!("    - {}", c);
                        }
                    }
                    let checklist = f.effective_checklist();
                    if !checklist.is_empty() {
                        println!("  Checklist:");
                        print_checklist(&checklist, "    ");
                    }
                    if !f.test_plan.is_empty() {
                        println!("  Test Plan:");
                        for t in &f.test_plan {
                            println!("    - {}", t);
                        }
                    }
                    println!("  Agent Handoff: {}", f.agent_handoff);
                    if !f.dependencies.is_empty() {
                        println!("  Dependencies: {}", f.dependencies.join(", "));
                    }
                    if !f.external_dependencies.is_empty() {
                        println!("  External dependencies:");
                        for e in &f.external_dependencies {
                            match &e.evidence {
                                Some(ev) => println!("    {} (resolved: {})", e.reference, ev),
                                None => println!("    {} (unresolved)", e.reference),
                            }
                        }
                    }
                    if !f.barriers.is_empty() {
                        let open = db.open_barriers(&id);
                        let listed: Vec<String> = f
                            .barriers
                            .iter()
                            .map(|b| {
                                if open.contains(b) {
                                    format!("{} (open)", b)
                                } else {
                                    format!("{} (complete)", b)
                                }
                            })
                            .collect();
                        println!("  Barriers: {}", listed.join(", "));
                    }
                    if !f.expected_touchpoints.is_empty() {
                        println!("  Touchpoints: {}", f.expected_touchpoints.join(", "));
                    }
                    if !f.test_surfaces.is_empty() {
                        println!("  Test surfaces: {}", f.test_surfaces.join(", "));
                    }
                    match f.branch_sha {
                        Some(ref sha) => println!(
                            "  Branch: {} (sha={}, draft={}, mergeable={})",
                            f.branch_name,
                            short_sha(sha),
                            f.draft,
                            f.mergeable
                        ),
                        None => println!("  Branch: {} (not linked)", f.branch_name),
                    }
                    // `ci-infrastructure-failure-classes-and-per-check-outcomes`:
                    // the class that lost the run, interrupted or (on the
                    // rerun) red.
                    let infrastructure = f
                        .ci_infrastructure_class
                        .as_deref()
                        .map(|class| format!(" infrastructure={class}"))
                        .unwrap_or_default();
                    println!(
                        "  CI: green={}{}{} {} skipped={} (sha={}) profile={} {}",
                        f.ci_checks_green,
                        if f.ci_interrupted {
                            " interrupted=true"
                        } else {
                            ""
                        },
                        infrastructure,
                        // `ci-shell-gate-writes-no-test-report-reads-as-executed-zero`:
                        // no report reads as unknown, never as zero tests.
                        forge_core::ci_counts::ci_counts_label(
                            f.ci_tests_collected,
                            f.ci_tests_executed
                        ),
                        f.ci_tests_skipped,
                        f.ci_head_sha.as_deref().unwrap_or("none"),
                        forge_workflow::recorded_ci_profile(db, &id)
                            .unwrap_or_else(|| "full".to_string()),
                        forge_workflow::recorded_ci_sandbox_label(db, &id)
                    );
                    for line in forge_workflow::ci_attempt_lines(db, &id) {
                        println!("  CI {}", line);
                    }
                    for check in forge_workflow::failing_checks(db, &id) {
                        println!(
                            "  CI failing check: {} in package {} ({} failed, {} passed, {} ignored)",
                            check.test_binary, check.package, check.failed, check.passed, check.ignored
                        );
                    }
                    for line in forge_workflow::package_selection_lines(db, &id) {
                        println!("  CI {}", line);
                    }
                    for line in forge_workflow::evidence_reuse_lines(db, &id) {
                        println!("  CI {}", line);
                    }
                    if let Some(line) = forge_core::ci_profile::carried_green_line(f) {
                        println!("  CI coverage: {}", line);
                    }
                    if let Some(out) = forge_core::adopt::evidence_line(f) {
                        println!("  CI evidence: {}", out);
                    }
                    if let Some(sha) = &f.pending_merge {
                        let open: Vec<String> = f
                            .open_checklist_items()
                            .into_iter()
                            .map(|(group, item)| format!("{group}/{}", item.id))
                            .collect();
                        println!(
                            "  Merge recorded: {sha} (not complete; open: {})",
                            open.join(", ")
                        );
                    }
                    if !f.superseded_merge_commits.is_empty() {
                        println!(
                            "  Superseded merge commits: {}",
                            f.superseded_merge_commits.join(", ")
                        );
                    }
                    // `ci-loop-measures-queue-wait-cpu-and-token-cost`: what the
                    // newest run waited and burned, and what the agent rounds
                    // cost, read from the run log and workctl's measures file.
                    if let Some(run_id) = f.ci_run_id.as_deref() {
                        let log_root = forge_ci::log::log_root(db.config());
                        match forge_ci::run_measures::read(&log_root, run_id) {
                            Some(measures) => {
                                for line in measures.lines() {
                                    println!("{}", line);
                                }
                            }
                            None => {
                                println!("  CI queue wait: unknown (run log {} unreadable)", run_id)
                            }
                        }
                    }
                    if let Some(store) = db.config().store_path.as_deref() {
                        for line in forge_core::measures::summary(store, &id).lines() {
                            println!("{}", line);
                        }
                    }
                    match claim_line(&claim_state(f, now)) {
                        Some(line) => println!("  Claim: {}", line),
                        None => println!("  Claim: none"),
                    }
                    if let Some(note) = &f.claim_override {
                        println!("  Claim override (--allow-stale-release): {}", note);
                    }
                    if let Some(pos) = db.queue_position(&id) {
                        let entry = db.queue_entry(&id);
                        let tested_tree = entry
                            .and_then(|e| e.speculative_tree.as_deref())
                            .unwrap_or("none");
                        let entries = entry
                            .map(|e| e.speculative_entries.as_slice())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.join(", "))
                            .unwrap_or_else(|| "none".to_string());
                        println!("  Queue position: {}", pos);
                        println!("  Tested tree: {}", tested_tree);
                        println!("  Entries included: {}", entries);
                    }
                    if let Some(conflicts) = db.composition_conflicts.get(&id) {
                        if !conflicts.is_empty() {
                            println!("  Composition conflicts: {}", conflicts.join(", "));
                        }
                    }
                    // `ci-flake-audit-and-recheck-log`: every open audit, since
                    // a skip in force reduces what this feature's run proves.
                    for line in forge_core::flake_audit::open_audit_lines(&db.flake_audits, now) {
                        println!("  {}", line);
                    }
                    CommandOutcome::ok()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::AddChecklistGroup {
            feature_id,
            group_id,
            title,
            ordering,
        } => match db.get_feature_mut(&feature_id) {
            Some(f) => match f.add_checklist_group(group_id.clone(), title, ordering) {
                Ok(()) => {
                    println!(
                        "Added checklist group {} to {} ({})",
                        group_id, feature_id, ordering
                    );
                    CommandOutcome::changed()
                }
                Err(why) => {
                    println!("{}", why);
                    CommandOutcome::refused()
                }
            },
            None => {
                println!("Feature {} not found", feature_id);
                CommandOutcome::refused()
            }
        },

        Commands::AddChecklistItem {
            feature_id,
            group_id,
            item_id,
            text,
        } => match db.get_feature_mut(&feature_id) {
            Some(f) => match f.add_checklist_item(&group_id, item_id.clone(), text) {
                Ok(()) => {
                    println!(
                        "Added checklist item {} to {}/{}",
                        item_id, feature_id, group_id
                    );
                    CommandOutcome::changed()
                }
                Err(why) => {
                    println!("{}", why);
                    CommandOutcome::refused()
                }
            },
            None => {
                println!("Feature {} not found", feature_id);
                CommandOutcome::refused()
            }
        },

        Commands::CompleteChecklistItem {
            feature_id,
            group_id,
            item_id,
            evidence,
        } => match db.get_feature_mut(&feature_id) {
            Some(f) => {
                let caller = caller_of(agent).to_string();
                let pending = f.status == FeatureStatus::MergedPendingCriteria;
                match f.complete_checklist_item(&group_id, &item_id, &caller, now, evidence) {
                    Ok(()) => {
                        println!(
                            "Completed checklist item {} in {}/{} (by {})",
                            item_id, feature_id, group_id, caller
                        );
                        if pending {
                            settle_pending_merge(db, &feature_id, now);
                        }
                        CommandOutcome::changed()
                    }
                    Err(why) => {
                        println!("{}", why);
                        CommandOutcome::refused()
                    }
                }
            }
            None => {
                println!("Feature {} not found", feature_id);
                CommandOutcome::refused()
            }
        },

        Commands::ReopenChecklistItem {
            feature_id,
            group_id,
            item_id,
        } => match db.get_feature_mut(&feature_id) {
            Some(f) => match f.reopen_checklist_item(&group_id, &item_id) {
                Ok(()) => {
                    println!(
                        "Reopened checklist item {} in {}/{}",
                        item_id, feature_id, group_id
                    );
                    CommandOutcome::changed()
                }
                Err(why) => {
                    println!("{}", why);
                    CommandOutcome::refused()
                }
            },
            None => {
                println!("Feature {} not found", feature_id);
                CommandOutcome::refused()
            }
        },

        Commands::SetChecklistEvidence {
            feature_id,
            group_id,
            item_id,
            evidence,
        } => match db.get_feature_mut(&feature_id) {
            Some(f) => match f.set_checklist_item_evidence(&group_id, &item_id, Some(evidence)) {
                Ok(()) => {
                    println!(
                        "Updated evidence for checklist item {} in {}/{}",
                        item_id, feature_id, group_id
                    );
                    CommandOutcome::changed()
                }
                Err(why) => {
                    println!("{}", why);
                    CommandOutcome::refused()
                }
            },
            None => {
                println!("Feature {} not found", feature_id);
                CommandOutcome::refused()
            }
        },

        Commands::ShowChecklist { id } => {
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            match db.features.get(&id) {
                Some(f) => {
                    let checklist = f.effective_checklist();
                    if checklist.is_empty() {
                        println!("{} has no checklist groups.", id);
                        return CommandOutcome::ok();
                    }
                    println!("Checklist for {}:", id);
                    print_checklist(&checklist, "  ");
                    CommandOutcome::ok()
                }
                None => {
                    println!("Feature {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }
        _ => unreachable!("feature command dispatcher called for another domain"),
    }
}

/// Render every group in `checklist`, one line per group and one per item,
/// each line under `indent`. Shared by `show-feature`'s "Checklist:" section
/// and `show-checklist`'s dedicated listing, so the two surfaces can never
/// describe the same feature's progress differently.
/// Say that `id`'s recorded merge is waiting on open checklist items, and name
/// them. Returns whether it is.
fn report_open_items(db: &Database, id: &str) -> bool {
    let Some(f) = db.features.get(id) else {
        return false;
    };
    if f.pending_merge.is_none() {
        return false;
    }
    let open = f.open_checklist_items();
    println!(
        "  {} is not complete ({}): {} checklist item(s) open. It completes when the last one \
         is ticked.",
        id,
        f.status,
        open.len()
    );
    for (group, item) in open {
        println!("    [ ] {}/{} \u{2014} {}", group, item.id, item.text);
    }
    println!("  Tick one: forgectl complete-checklist-item {id} <group> <item> --evidence <text>");
    true
}

/// After a tick on a feature whose merge was recorded with items open: complete
/// it if none is left, or name the ones that are.
fn settle_pending_merge(db: &mut Database, id: &str, now: u64) {
    let Some(f) = db.features.get_mut(id) else {
        return;
    };
    forge_core::recompute_status(f, now);
    if !report_open_items(db, id) {
        announce_completion(db, id, now);
    }
}

/// What follows the completion of a feature whose merge was recorded with
/// items open.
fn announce_completion(db: &mut Database, id: &str, now: u64) {
    let Some(f) = db.features.get_mut(id) else {
        return;
    };
    forge_core::release_claim(f);
    println!(
        "  Every checklist item is complete: {} is {} at {}.",
        id,
        f.status,
        f.merge_commit.as_deref().unwrap_or("none recorded")
    );
    super::build_output::release_feature(db, id, now);
    // The merge commit is cached only after the plan commit lands.
    db.save_feature_with_flake_audits(id);
}

/// The full sha a commit-ish names in this repository, if it names one.
/// What `adopt-merged` prints on stderr on every call (owner decision,
/// 12 December 2026).
pub(crate) const ADOPT_MERGED_DEPRECATED: &str = "adopt-merged is deprecated and will be removed: \
     land with merge-feature, or close plan debris with force-close";

/// What `set-status` prints for every value it is given.
pub(crate) fn set_status_refusal(id: &str) -> String {
    format!(
        "set-status is removed (owner decision, 12 December 2026): every status is derived by \
         sync-branch/sync-all, or set by merge-feature. To close {id} without a gated merge, for \
         plan cleanup only: forgectl force-close {id} --wontfix --reason <text> (it is marked \
         UNATTESTED). If the record is junk rather than work, delete it instead: forgectl \
         remove-feature {id} (a close is a verdict, not a delete). Nothing changed."
    )
}

/// `force-close`: refuse what the plan says cannot be closed, ask flowd's
/// policy, then write the close (`forgectl-force-close-unattested`).
fn force_close_command(
    db: &mut Database,
    id: &str,
    merged: bool,
    commit: Option<&str>,
    reason: &str,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    use forge_core::force_close::{NotLanded, Refusal, Request};
    let kind = if merged {
        forge_core::ForceCloseKind::Merged
    } else {
        forge_core::ForceCloseKind::Wontfix
    };
    let caller = crate::caller_of(agent).to_string();
    let trunk = db.effective_default_branch().to_string();
    let branch_name = db
        .features
        .get(id)
        .map(|f| f.branch_name.clone())
        .unwrap_or_default();
    // `--merged` without `--commit` records the branch tip itself.
    let sha = match (merged, commit) {
        (false, _) => None,
        (true, Some(given)) => match resolve_commit(given) {
            Some(sha) => Some(sha),
            None => {
                println!(
                    "force-close refused (unknown-commit): {given} does not name a commit in \
                     this repository. Fetch it first, then rerun. Nothing changed."
                );
                return CommandOutcome::refused();
            }
        },
        (true, None) => forge_git::git_branch_exists(&branch_name)
            .then(|| forge_git::git_head_sha(&branch_name))
            .flatten(),
    };
    let branch = sha
        .as_deref()
        .and_then(|sha| local_branch_tip(&branch_name, sha));
    let landed = sha.as_deref().map(|sha| forge_core::force_close::Landed {
        sha,
        on_trunk: forge_git::git_is_ancestor(sha, &trunk),
        branch: branch.as_ref(),
    });
    let request = Request {
        kind,
        by: &caller,
        reason,
        landed,
    };
    let refuse = |why: Refusal| {
        let detail = match &why {
            Refusal::UnknownFeature => format!("feature {id} not found"),
            Refusal::BlankReason => "the reason must not be empty or blank".to_string(),
            Refusal::AlreadyDone { status } => format!("{id} is already {status}"),
            Refusal::NoCommit => format!(
                "{id} has no local branch '{branch_name}' to take a tip from; name the trunk \
                 commit with --commit"
            ),
            Refusal::NotLanded(NotLanded::NotOnTrunk) => format!(
                "{} is not reachable from trunk '{trunk}'",
                sha.as_deref().unwrap_or("the commit")
            ),
            Refusal::NotLanded(NotLanded::BranchNotContained { branch, tip, sha }) => format!(
                "branch {branch} tip {tip} is not contained in {sha}; the commit did not land \
                 the branch"
            ),
        };
        println!(
            "force-close refused ({}): {detail}. Nothing changed.",
            why.reason()
        );
        CommandOutcome::refused()
    };
    let recorded = match forge_core::force_close::check(db, id, &request) {
        Ok(recorded) => recorded,
        Err(why) => return refuse(why),
    };
    // flowd's policy decides who may close without a gated merge, and its
    // audit line names the caller, the kind and the reason. The plan write
    // stays here, as for `merge-feature --no-push`.
    if let Err(failure) = crate::send_gate(
        db.config(),
        "force-close",
        id,
        serde_json::json!({
            "kind": kind.as_str(),
            "caller": caller,
            "reason": reason,
            "commit": recorded,
        }),
    ) {
        eprintln!("{}", failure.message());
        return CommandOutcome::with_code(failure.exit_code());
    }
    if let Err(why) = forge_core::force_close::force_close(db, id, &request, now) {
        return refuse(why);
    }
    let at = match &recorded {
        Some(sha) => format!(" at {sha} (on {trunk})"),
        None => String::new(),
    };
    println!("Force-closed {id} as {kind}{at}. UNATTESTED: no gated merge; reason: {reason}");
    if let Some(f) = db.features.get(id) {
        let open = f.open_checklist_items();
        if !open.is_empty() {
            println!(
                "  {} acceptance item(s) stay open; nothing ticked them.",
                open.len()
            );
        }
    }
    CommandOutcome::changed()
}

fn resolve_commit(commit: &str) -> Option<String> {
    resolve_object(&format!("{}^{{commit}}", commit))
}

fn resolve_object(spec: &str) -> Option<String> {
    let resolved = forge_git::run("git", &["rev-parse", "--verify", "--quiet", spec]);
    resolved.exit_ok.then(|| resolved.stdout.trim().to_string())
}

/// Whether two commits hold the same tree. `false` when either will not resolve.
fn same_tree(a: &str, b: &str) -> bool {
    let tree = |commit: &str| resolve_object(&format!("{commit}^{{tree}}"));
    tree(a).is_some_and(|t| tree(b) == Some(t))
}

/// The feature's local branch, if it resolves here, with its tip and whether
/// `sha` contains that tip. A feature with no local branch (its work landed in
/// another repository, or its branch was deleted) has nothing to check.
fn local_branch_tip(branch: &str, sha: &str) -> Option<forge_core::adopt::BranchTip> {
    if !forge_git::git_branch_exists(branch) {
        return None;
    }
    let tip = forge_git::git_head_sha(branch)?;
    Some(forge_core::adopt::BranchTip {
        branch: branch.to_string(),
        sha_contains_tip: forge_git::git_is_ancestor(&tip, sha),
        tip,
    })
}

fn print_checklist(checklist: &[forge_core::ChecklistGroup], indent: &str) {
    for group in checklist {
        let (done, total) = group.progress();
        println!(
            "{}[{}] {} ({}) — {}/{} complete",
            indent, group.id, group.title, group.ordering, done, total
        );
        let item_indent = format!("{}  ", indent);
        for item in &group.items {
            let marker = if item.is_complete() { "x" } else { " " };
            print!("{}[{}] {} — {}", item_indent, marker, item.id, item.text);
            if let Some(by) = &item.completed_by {
                print!(" (by {}", by);
                if let Some(at) = item.completed_at {
                    print!(" at {}", forge_core::plan::schema::instant_label(at));
                }
                print!(")");
            }
            if let Some(evidence) = &item.evidence {
                print!(" [evidence: {}]", evidence);
            }
            println!();
        }
        if group.ordering == forge_core::ChecklistOrdering::Ordered {
            match group.next_actionable() {
                Some(next) => println!("{}next required: {}", item_indent, next.id),
                None => println!("{}next required: none — group complete", item_indent),
            }
        }
    }
}

/// Is `sha` a full 40-hex git commit sha.
fn is_commit_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `external-dependency-unresolved: <ref>, <ref>` for a feature that waits on
/// another plan's features with no recorded evidence, so the merge gate names
/// what it waits on (`forgectl-external-plan-dependency`). `None` when there
/// is nothing unresolved.
pub(crate) fn external_dependency_line(db: &Database, feature_id: &str) -> Option<String> {
    let f = db.features.get(feature_id)?;
    let open = forge_core::unresolved_external_dependencies(f);
    (!open.is_empty()).then(|| format!("external-dependency-unresolved: {}", open.join(", ")))
}

/// The first eight bytes of a sha, or the whole string when it is shorter or
/// the cut is not on a char boundary. A hand-edited sidecar can hold any
/// string, so slicing `[..8]` would panic (CTL-N-11).
pub(crate) fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}
