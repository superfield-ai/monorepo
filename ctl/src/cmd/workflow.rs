use crate::*;
use std::{fs, path::PathBuf};

fn default_worktree_path(feature_id: &str) -> Option<PathBuf> {
    let repo_root = forge_git::git_repo_root()?;
    let repo_name = std::path::Path::new(&repo_root).file_name()?;
    let path = forge_core::build_cleanup::default_worktrees_root()?
        .join(repo_name)
        .join(format!("wt-{}", feature_id));
    fs::create_dir_all(path.parent()?).ok()?;
    Some(path)
}

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Next(_)
            | Commands::SyncBranch { .. }
            | Commands::RunCi { .. }
            | Commands::SyncAll { .. }
            | Commands::SyncAllFeatures
            | Commands::EnsureWorktree { .. }
            | Commands::FindWorktree { .. }
            | Commands::CleanupWorktrees
            | Commands::WorktreeStatus
            | Commands::CheckClean
            | Commands::TreeStatus { .. }
            | Commands::SelectNext { .. }
            | Commands::SelectBatch { .. }
            | Commands::LeaseBatch { .. }
            | Commands::Claim { .. }
            | Commands::ReleaseClaim { .. }
            | Commands::PlanPosition { .. }
            | Commands::QueueAdd { .. }
            | Commands::QueueReconcile
            | Commands::StatusSummary
            | Commands::BootstrapCi { .. }
    )
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        // --- Tier 1: Local sync ---
        Commands::SyncBranch { id } => match forge_workflow::sync_branch(db, &id) {
            Ok(msg) => {
                println!("{}", msg);
                // `ci-run-outlives-submitter`: a verdict flowd recorded for
                // this branch head after its submitter died is adopted here.
                if let Some(note) = forge_workflow::adopt_ledger_verdict(db, &id).message {
                    println!("{}", note);
                }
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::failed()
            }
        },

        Commands::RunCi {
            id,
            no_fail_fast,
            batch: true,
        } => {
            // `forgectl-batch-ci-through-flowd`: the batch tip, through flowd.
            // A refusal comes before the run id: no run starts.
            if let Some(why) = forge_workflow::batch::batch_run_refusal(db, &id) {
                eprintln!("{}", why);
                return CommandOutcome::refused();
            }
            let handle = forge_ci::exec::run_handle();
            println!(
                "run-ci --batch {id}: run id {handle} (cancel with: forgectl ci cancel {handle})"
            );
            let options = forge_workflow::CiOptions { no_fail_fast };
            match forge_workflow::batch::run_ci_batch(db, &id, options) {
                Ok(msg) => {
                    println!("{}", msg);
                    CommandOutcome::changed()
                }
                Err(forge_workflow::batch::BatchRunError::Refused(why)) => {
                    eprintln!("{}", why);
                    CommandOutcome::refused()
                }
                Err(forge_workflow::batch::BatchRunError::Failed(why)) => {
                    println!("Error: {}", why);
                    CommandOutcome::failed()
                }
            }
        }
        Commands::RunCi {
            id, no_fail_fast, ..
        } => {
            // `forgectl-ci-cancel-command`: the run id comes first, so a
            // caller can cancel what it started.
            let handle = forge_ci::exec::run_handle();
            println!("run-ci {id}: run id {handle} (cancel with: forgectl ci cancel {handle})");
            match forge_workflow::run_ci_with(db, &id, forge_workflow::CiOptions { no_fail_fast }) {
                Ok(msg) => {
                    println!("{}", msg);
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::failed()
                }
            }
        }

        // Both of these report a gate that could not run the way their
        // single-gate siblings above do. They used to flatten every `Err` into
        // an ordinary line of output and exit 0, and `workctl` reads this
        // command's *status* to decide whether a feature's state is fresh
        // enough to merge on — so the guard that refuses to merge on a state
        // that would not refresh could never fire. A gate that ran and said
        // "no" is still exit 0: that is the answer, and it is on the feature.
        Commands::SyncAll { id } => {
            let report = forge_workflow::sync_all_feature(db, &id);
            for msg in &report.messages {
                println!("{}", msg);
            }
            if report.every_gate_ran() {
                CommandOutcome::changed()
            } else {
                CommandOutcome::failed().and_changed()
            }
        }

        Commands::SyncAllFeatures => {
            let ids: Vec<String> = db
                .features
                .keys()
                .filter(|id| db.features[*id].status.awaits_work())
                .cloned()
                .collect();
            let mut all_ran = true;
            for id in &ids {
                let report = forge_workflow::sync_all_feature(db, id);
                for msg in &report.messages {
                    println!("{}", msg);
                }
                all_ran &= report.every_gate_ran();
            }
            if all_ran {
                CommandOutcome::changed()
            } else {
                CommandOutcome::failed().and_changed()
            }
        }

        // --- Worktree lifecycle ---
        Commands::EnsureWorktree {
            id,
            allow_dirty,
            full,
        } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "ensure-worktree") {
                return CommandOutcome::refused();
            }
            // A stub's branch name is the empty string, and git rejects that
            // with a message about creating a worktree rather than about the
            // record never having been read. Ask for the record.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let f = match db.features.get(&id) {
                Some(f) => f.clone(),
                None => {
                    println!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let wt_path = match default_worktree_path(&id) {
                Some(path) => path,
                None => {
                    println!(
                        "{}: cannot determine HOME or repository root for worktree path",
                        id
                    );
                    return CommandOutcome::failed();
                }
            };
            let wt_path_string = wt_path.to_string_lossy().into_owned();
            let existing = forge_git::git_worktree_list();
            if existing.iter().any(|(_, b)| b == &f.branch_name) {
                // Exit 0: the command is `ensure`, and the state it exists to
                // ensure holds. `workctl`'s own `ensure_worktree` runs this and
                // then `find-worktree`, and treats a non-zero status here as a
                // hard error — a feature whose worktree already existed would
                // stop being workable the moment this became a refusal.
                println!(
                    "{}: worktree already exists for branch '{}'",
                    id, f.branch_name
                );
                // `--full` on a worktree that is already sparse restores the
                // whole tree in place.
                if full {
                    if let Some((path, _)) = existing.iter().find(|(_, b)| b == &f.branch_name) {
                        if forge_git::git_sparse_checkout_enabled_in(path) {
                            if !forge_git::git_sparse_checkout_disable_in(path) {
                                println!("{}: failed to restore the full tree at {}", id, path);
                                return CommandOutcome::failed();
                            }
                            println!("{}: sparse checkout removed, full tree at {}", id, path);
                            return CommandOutcome::changed();
                        }
                    }
                }
                return CommandOutcome::ok();
            }
            let trunk = db.effective_default_branch();
            let sparse = if full {
                None
            } else {
                match sparse_patterns(db, &id, &f.expected_touchpoints) {
                    Ok(patterns) => patterns,
                    Err(why) => {
                        println!("{}: {}", id, why);
                        return CommandOutcome::failed();
                    }
                }
            };
            let exists = forge_git::git_branch_exists(&f.branch_name);
            if let Some(patterns) = sparse {
                let base = if exists { None } else { Some(trunk) };
                if let Err(why) = forge_git::git_worktree_add_sparse(
                    &wt_path_string,
                    &f.branch_name,
                    base,
                    &patterns,
                ) {
                    println!("{}: failed to create sparse worktree: {}", id, why);
                    return CommandOutcome::failed();
                }
                println!(
                    "{}: worktree created at {} (sparse: {})",
                    id,
                    wt_path_string,
                    patterns.join(", ")
                );
                return CommandOutcome::changed();
            }
            if exists {
                if !forge_git::git_worktree_attach(&wt_path_string, &f.branch_name) {
                    println!("{}: failed to create worktree", id);
                    return CommandOutcome::failed();
                }
            } else {
                if !forge_git::git_worktree_create(&wt_path_string, &f.branch_name, trunk) {
                    println!("{}: failed to create worktree + branch", id);
                    return CommandOutcome::failed();
                }
            }
            println!("{}: worktree created at {}", id, wt_path_string);
            CommandOutcome::changed()
        }

        Commands::FindWorktree { id } => {
            // As in `ensure-worktree`: a stub has no branch name, and
            // `git_worktree_list` filters empty branch names out, so an
            // archived id would always be answered "no worktree found"
            // whatever the truth.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let f = match db.features.get(&id) {
                Some(f) => f,
                None => {
                    println!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            let worktrees = forge_git::git_worktree_list();
            match worktrees.iter().find(|(_, b)| b == &f.branch_name) {
                Some((path, _)) => println!("{}: {}", id, path),
                None => println!("{}: no worktree found", id),
            }
            CommandOutcome::ok()
        }

        Commands::CleanupWorktrees => {
            // The whole archive, and it is the point of the command rather
            // than an indulgence: a worktree is cleaned up when its feature is
            // *done*, so every feature this arm exists to act on is an
            // archived one, and the match is made on a branch name a stub does
            // not carry. Without this, every merged feature's worktree reads
            // as an orphan and is never removed.
            if let Err(why) = db.thaw_all() {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let worktrees = forge_git::git_worktree_list();
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                match feature_id {
                    Some(fid) => {
                        if db.features[&fid].status.is_done()
                            && forge_git::git_worktree_remove(path)
                        {
                            println!("Removed worktree for {} ({})", fid, path);
                            // A merge that kept this worktree dirty deferred
                            // the branch delete; finish it now it is clean.
                            if forge_git::git_branch_exists(branch) {
                                let _ = forge_git::git_branch_delete_freeing_worktree(branch);
                            }
                            cleaned += 1;
                        }
                    }
                    None => {
                        println!("Orphan worktree: {} (branch '{}')", path, branch);
                    }
                }
            }
            forge_git::git_worktree_prune();
            println!("Cleaned {} worktrees", cleaned);
            super::completion::sweep_worktree_targets();
            CommandOutcome::ok()
        }

        Commands::WorktreeStatus => {
            // Same reason as `cleanup-worktrees`: the id beside each worktree
            // is found by its branch name, which a stub does not have.
            if let Err(why) = db.thaw_all() {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let worktrees = forge_git::git_worktree_list();
            if worktrees.is_empty() {
                println!("No feature worktrees.");
                return CommandOutcome::ok();
            }
            for (path, branch) in &worktrees {
                let feature_id = db
                    .features
                    .iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.as_str())
                    .unwrap_or("?");
                let clean = forge_git::run("git", &["-C", path, "status", "--porcelain"])
                    .stdout
                    .is_empty();
                let head = forge_git::run("git", &["-C", path, "rev-parse", "--short", "HEAD"])
                    .stdout
                    .trim()
                    .to_string();
                let detached = forge_git::run("git", &["-C", path, "symbolic-ref", "HEAD"])
                    .stdout
                    .is_empty();
                let status = if detached {
                    "DETACHED"
                } else if clean {
                    "clean"
                } else {
                    "dirty"
                };
                println!(
                    "  {} [{}] branch={} head={} {} {}",
                    path,
                    feature_id,
                    branch,
                    head,
                    status,
                    worktree_claim_note(db, feature_id, now)
                );
            }
            CommandOutcome::ok()
        }

        // --- Tier 2: Selection ---
        Commands::CheckClean => {
            // Same report tree-status computes, rendered the way check-clean
            // has always rendered it. A second copy of "is trunk dirty" is
            // exactly the duplication that let the Stop hook drift.
            let report = tree_report(db);
            // Before the dirty list, because an empty one means two different
            // things. `tree_report` returns no dirty paths both when the trunk
            // really is clean and when it never looked — outside a repository,
            // inside a linked worktree, or on a branch that is not the trunk —
            // and this arm used to answer "<trunk> is clean." to all four. A
            // command answering confidently about a question it never asked is
            // the failure this whole table exists to close, and `tree-status`
            // has always said 128 for exactly these three.
            if let Some(reason) = &report.not_applicable {
                println!("not applicable: {}", reason.explain());
                return CommandOutcome::with_code(EXIT_NOT_APPLICABLE);
            }
            if report.dirty.is_empty() {
                println!("{} is clean.", report.trunk);
                return CommandOutcome::ok();
            }
            println!(
                "{} has {} uncommitted path(s):",
                report.trunk,
                report.dirty.len()
            );
            for (path, claims) in &report.dirty {
                match claims.as_slice() {
                    [] => println!("  {}", path),
                    ids => println!("  {}  (touchpoint of: {})", path, ids.join(", ")),
                }
            }
            println!("Capture them with: forgectl capture <id> [-- <paths>]");
            // Still exit 1, and still exactly 1: this predates the outcome
            // table and `plugins/forgectl/scripts/trunk-clean-check.sh`
            // matches the number. Renumbering a dirty trunk to the refusal
            // code would silently unblock the Stop hook it exists to drive.
            CommandOutcome::with_code(1)
        }

        Commands::TreeStatus { porcelain, json } => {
            print_tree_report(&tree_report(db), porcelain, json)
        }

        Commands::Next(NextArgs {
            n,
            claim,
            allow_dirty,
            allow_stale_release,
            json,
        }) => {
            if claim && refuse_on_dirty_trunk(db, allow_dirty, "next") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let n = n as usize;
            let sel = db.next_n(Some(caller), now, n);
            if json {
                // `overlaps` and `touchpoints_declared` are forgectl's report,
                // not a refusal: an integrator applies its own file policy.
                let pick = |i: usize, id: &String| {
                    let f = &db.features[id];
                    let report = &sel.reports[i];
                    serde_json::json!({
                        "id": id,
                        "role": if i == 0 { "primary" } else { "speculative" },
                        "status": f.status.to_string(),
                        "risk": f.risk,
                        "problem": f.problem,
                        "branch": f.branch_name,
                        "touchpoints": f.expected_touchpoints,
                        "touchpoints_declared": report.touchpoints_declared,
                        "overlaps": report.overlaps,
                        "position": db.group_position(id),
                    })
                };
                let out = serde_json::json!({
                    "n": n,
                    "order": forge_core::rank::ORDER_NOTE,
                    "picks": sel.picks.iter().enumerate().map(|(i, id)| pick(i, id)).collect::<Vec<_>>(),
                    "skipped": sel.skipped.iter().map(|s| serde_json::json!({
                        "id": s.id, "kind": s.reason.kind(), "reason": s.reason.explain(),
                    })).collect::<Vec<_>>(),
                    "beyond_n": sel.beyond,
                    "blocked": sel.blocked.iter().map(|(id, w)| serde_json::json!({
                        "id": id, "waits_on": w,
                    })).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                if sel.picks.is_empty() {
                    println!("No features ready to develop.");
                }
                for (i, id) in sel.picks.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!(
                        "  {} {} [{}] {} (risk={})",
                        label,
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                    if let Some(pos) = db.group_position(id) {
                        println!("    {}", pos);
                    }
                }
                for line in sel.reports.iter().flat_map(|r| r.lines()) {
                    println!("  {}", line);
                }
                if sel.picks.len() < n {
                    println!(
                        "  Asked for {}, found {}. Left out, and why:",
                        n,
                        sel.picks.len()
                    );
                }
                for s in &sel.skipped {
                    println!(
                        "  SKIP ({}) {}: {}",
                        s.reason.kind(),
                        s.id,
                        s.reason.explain()
                    );
                }
                if sel.beyond > 0 {
                    println!(
                        "  {} more ready beyond -n {} (forgectl show --ready)",
                        sel.beyond, n
                    );
                }
                for (id, waits) in sel.blocked.iter().take(5) {
                    println!("  SKIP (blocked) {}: waits on {}", id, waits.join(", "));
                }
                if sel.blocked.len() > 5 {
                    println!(
                        "  ... and {} more blocked (forgectl show --blocked)",
                        sel.blocked.len() - 5
                    );
                }
            }
            if !claim || sel.picks.is_empty() {
                return CommandOutcome::ok();
            }
            let Some(note) = release_gate(db, allow_stale_release) else {
                return CommandOutcome::refused();
            };
            for id in &sel.picks {
                let displaced = claim_feature(db, id, caller, now);
                record_claim_override(db, id, note.clone());
                if !json {
                    print_claim_taken(id, caller, displaced);
                }
            }
            CommandOutcome::changed()
        }

        Commands::SelectNext {
            allow_dirty,
            claim,
            allow_stale_release,
        } => {
            super::plan::deprecated("select-next", "next");
            if refuse_on_dirty_trunk(db, allow_dirty, "select-next") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let selected = db.select_next(Some(caller), now);
            match &selected {
                Some(id) => {
                    let f = &db.features[id];
                    println!(
                        "Next: {} [{}] {} (risk={})",
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                    if let Some(pos) = db.group_position(id) {
                        println!("  {}", pos);
                    }
                }
                None => println!("No features ready to develop."),
            }
            match selected {
                Some(id) if claim => {
                    let Some(note) = release_gate(db, allow_stale_release) else {
                        return CommandOutcome::refused();
                    };
                    let displaced = claim_feature(db, &id, caller, now);
                    record_claim_override(db, &id, note);
                    print_claim_taken(&id, caller, displaced);
                    CommandOutcome::changed()
                }
                _ => CommandOutcome::ok(),
            }
        }

        Commands::SelectBatch {
            allow_stale_release,
            max_speculative,
            allow_dirty,
            claim,
            explain,
            json,
        } => {
            super::plan::deprecated("select-batch", "next -n N");
            if refuse_on_dirty_trunk(db, allow_dirty, "select-batch") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let selection = db.select_batch_with_skips(Some(caller), now, max_speculative);
            let batch = selection.picks.clone();
            if json {
                // The wave and forgectl's report on each pick, and every ready
                // feature the wave left out. `--claim` still claims the
                // primary below.
                let explanation = db.select_batch_explain(Some(caller), now, max_speculative);
                let picks: Vec<serde_json::Value> = batch
                    .iter()
                    .zip(selection.reports.iter())
                    .enumerate()
                    .map(|(i, (id, r))| {
                        serde_json::json!({
                            "id": id,
                            "role": if i == 0 { "primary" } else { "speculative" },
                            "touchpoints": db.features[id].expected_touchpoints,
                            "touchpoints_declared": r.touchpoints_declared,
                            "overlaps": r.overlaps,
                        })
                    })
                    .collect();
                let skipped: Vec<serde_json::Value> = explanation
                    .skipped
                    .iter()
                    .map(|s| serde_json::json!({"id": s.feature_id, "reason": s.reason.explain()}))
                    .collect();
                let out = serde_json::json!({
                    "order": forge_core::rank::ORDER_NOTE,
                    "picks": picks,
                    "skipped": skipped,
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else if batch.is_empty() {
                println!("No features ready to develop.");
            } else {
                for (i, id) in batch.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!(
                        "  {} {} [{}] {} (risk={})",
                        label,
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                }
                // forgectl's report on the wave's files: one OVERLAP line per
                // pair of declarations that meet, one UNDECLARED line per pick
                // with none. Reported, not refused: the integrator decides.
                for line in selection.reports.iter().flat_map(|r| r.lines()) {
                    println!("  {}", line);
                }
                print_select_batch_accounting(
                    db,
                    caller,
                    now,
                    max_speculative,
                    explain,
                    batch.len(),
                );
            }
            // Only the primary is claimed: the speculative picks stay open
            // for whoever actually runs select-next/select-batch on them —
            // claiming every candidate here would lock out the very
            // parallelism speculative selection exists for.
            match batch.first() {
                Some(id) if claim => {
                    let id = id.clone();
                    let Some(note) = release_gate(db, allow_stale_release) else {
                        return CommandOutcome::refused();
                    };
                    let displaced = claim_feature(db, &id, caller, now);
                    record_claim_override(db, &id, note);
                    print_claim_taken(&id, caller, displaced);
                    CommandOutcome::changed()
                }
                _ => CommandOutcome::ok(),
            }
        }

        Commands::LeaseBatch {
            capacity,
            allow_dirty,
            json,
        } => {
            if refuse_on_dirty_trunk(db, allow_dirty, "lease-batch") {
                return CommandOutcome::refused();
            }
            let caller = caller_of(agent);
            let result = db.lease_batch(caller, now, capacity);
            if json {
                println!("{}", lease_batch_json(&result));
            } else {
                print_lease_batch_report(&result);
            }
            // Every mutation this operation can make — a new claim, a
            // renewed lease, or a reconciled status — lands in one of these
            // three lists; nothing else touches the database. A run that
            // filled none of them read, claimed and changed nothing.
            if result.assignments.is_empty()
                && result.renewed.is_empty()
                && result.merge_ready.is_empty()
            {
                CommandOutcome::ok()
            } else {
                CommandOutcome::changed()
            }
        }

        Commands::Claim {
            id,
            peers,
            allow_stale_release,
        } => {
            let caller = caller_of(agent);
            // Read the record before judging it. An archived feature loads as
            // a stub whose status is hardcoded `merged`
            // (`Feature::archived_stub`), so refusing off the stub told the
            // caller a `wontfix` feature was "merged" — a status nobody had
            // read. `show-feature` thaws first for the same reason.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let Some(f) = db.features.get(&id) else {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            };
            // Merged and wontfix work is refused rather than stamped. A claim
            // on a finished feature is the state `stale-claim-visibility` went
            // to the trouble of clearing on merge — 22 dead claims read live
            // because of it — and a command that could put one back would
            // reopen that hole from the other end.
            if f.status.is_done() {
                println!("{} is {} — finished work cannot be claimed.", id, f.status);
                return CommandOutcome::refused();
            }
            // The claim-owner rule runs only when this store records an owner,
            // so a store without one (every single-node and node-less
            // checkout) takes exactly the path it always did.
            if let Some(store) = db.config().store_path.clone() {
                let configured = match forge_core::claim_owner::read(&store) {
                    Ok(rec) => rec.is_some(),
                    Err(why) => {
                        println!(
                            "Refused {id}: claim owner record is unreadable: {why}. Not claimed."
                        );
                        return CommandOutcome::refused();
                    }
                };
                if configured {
                    let key_path = db.config().node_key_path.value.clone();
                    let Some(self_node) = node_id_or_refuse(&key_path) else {
                        return CommandOutcome::refused();
                    };
                    let peer_list = match parse_peers(&peers) {
                        Ok(p) => p,
                        Err(why) => {
                            println!("{why}");
                            return CommandOutcome::refused();
                        }
                    };
                    let pairs: Vec<(String, PathBuf)> = peer_list
                        .into_iter()
                        .map(|p| (p.node_id, p.store))
                        .collect();
                    if let Err(refusal) =
                        forge_core::claim_owner::authorize(&store, &self_node, &pairs)
                    {
                        println!("Refused {id}: {refusal}. Not claimed.");
                        return CommandOutcome::refused();
                    }
                }
            }
            let Some(f) = db.features.get(&id) else {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            };
            let state = claim_state(f, now);
            if let ClaimState::Held { by, .. } = &state {
                if by != caller {
                    print_live_claim(&id, &state);
                    // Both ways out are named because they are genuinely
                    // different situations: a session still running should be
                    // waited for, and one that is gone should say so by
                    // releasing. Guessing which it is from a bare refusal is
                    // what sent the operator to the sidecar with an editor.
                    println!(
                        "Refusing to claim it for {}. Wait for the lease to lapse, or have {} run `forgectl release-claim {}`.",
                        caller, by, id
                    );
                    // Both sides generated their own name: this is the shape a
                    // single unnamed user hits running two commands in a row,
                    // not necessarily two people. Say so, because `by` cannot
                    // be told apart from "yourself, a minute ago" without a
                    // name on at least one side.
                    if is_generated_name(caller) && is_generated_name(by) {
                        println!(
                            "  Both ids are generated names, unique to a process rather than a person: if {} is you a moment ago, set FORGECTL_AGENT (or a global agent_name) so this doesn't recur.",
                            by
                        );
                    }
                    return CommandOutcome::refused();
                }
            }
            let Some(note) = release_gate(db, allow_stale_release) else {
                return CommandOutcome::refused();
            };
            let displaced = claim_feature(db, &id, caller, now);
            record_claim_override(db, &id, note);
            print_claim_taken(&id, caller, displaced);
            CommandOutcome::changed()
        }

        Commands::ReleaseClaim { id, force } => {
            let caller = caller_of(agent);
            // Same reason as `claim` above: the closing line names the
            // feature's status, and a stub's status is a placeholder rather
            // than a fact. Doing it here also means a record too damaged to
            // read is refused by the store's own diagnostic instead of
            // failing later, deeper in.
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let Some(f) = db.features.get(&id) else {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            };
            let state = claim_state(f, now);
            match &state {
                // Exit 0, not a refusal, and on purpose: releasing what nobody
                // holds is the state the caller asked for. A session-end hook
                // that runs this after the lease has already lapsed must not
                // fail for having been beaten to it.
                ClaimState::Unclaimed => {
                    println!("{} is not claimed \u{2014} nothing to release.", id);
                    return CommandOutcome::ok();
                }
                // Only a *live* claim held by someone else is protected. An
                // expired one blocks nobody — `select-next` has always handed
                // those out — so refusing to tidy one away would be guarding
                // a lock that is not there.
                ClaimState::Held { by, .. } if by != caller && !force => {
                    print_live_claim(&id, &state);
                    println!(
                        "Refusing: {} is not the holder. Releasing a live claim out from under the session holding it is how two agents end up in one feature; re-run with --force only if you know that session is gone.",
                        caller
                    );
                    // Same shape as the claim refusal above: a lone unnamed
                    // caller cannot release its own earlier claim, because
                    // each process minted a distinct `anon-…` name. `by` here
                    // is that earlier claim's holder, so if `by` was this same
                    // caller a moment ago, `--force` is not a workaround for a
                    // stuck peer — it is the ordinary way an unnamed user gets
                    // their own claim back.
                    if is_generated_name(caller) && is_generated_name(by) {
                        println!(
                            "  Both ids are generated names, unique to a process rather than a person: if {} is you a moment ago, --force is expected here, and setting FORGECTL_AGENT (or a global agent_name) avoids needing it next time.",
                            by
                        );
                    }
                    return CommandOutcome::refused();
                }
                _ => {}
            }
            let holder = state
                .holder()
                .expect("the unclaimed arm returned a few lines above")
                .to_string();
            let forced = matches!(&state, ClaimState::Held { by, .. } if by != caller);
            // Refused, not unwrapped. Finding the record with
            // `db.features.get` above is not proof that `get_feature_mut` can
            // hand it over: the first is satisfied by an archive stub, while
            // the second reads the file behind it and answers `None` when that
            // read fails. Unwrapping here turned a damaged archived record
            // into a panic and exit 101, moments after the store had promised
            // that only the commands needing that one record are refused.
            let Some(f) = db.get_feature_mut(&id) else {
                println!("Refusing to release {}: its record could not be read.", id);
                return CommandOutcome::refused();
            };
            let before = f.status;
            forge_core::release_claim(f);
            // The claim was the only evidence that made the feature
            // `in-progress`, and `show-feature` re-derives status on read.
            // The line below reports that derived value, from a copy, so the
            // stored status stays as found and the words match what the next
            // `show-feature` prints.
            let mut after = f.clone();
            forge_core::recompute_status(&mut after, now);
            let status = after.status;
            println!("Released the claim {} held on {}.", holder, id);
            if forced {
                println!("  Forced past a lease that had not run out.");
            }
            // Said out loud because the two facts are easy to conflate: giving
            // up the claim is not giving up the work, and a feature that got
            // as far as `coded` still reads `coded` afterwards. Rewinding it
            // here would destroy the only record of how far the work got.
            //
            // Finished work is the exception, and it gets the opposite
            // sentence: `claim` refuses a merged or wontfix feature outright,
            // so telling the caller it is "selectable by anyone" would
            // promise what the sibling command immediately denies. Releasing
            // one is still worth doing — it is how the dead claims left on
            // already-merged features get tidied away.
            let shown = if status == before {
                format!("unchanged at {}", status)
            } else {
                format!("now {} (was {})", status, before)
            };
            if status.is_done() {
                println!(
                    "  Status is {}; the work is finished, so nobody can claim it again.",
                    shown
                );
            } else {
                println!("  Status is {}; it is now selectable by anyone.", shown);
            }
            CommandOutcome::changed()
        }

        Commands::PlanPosition { id } => {
            super::plan::deprecated("plan-position", "show --group <id>");
            // A feature's group is found by scanning every group's children
            // for a reference to it, and a stub group's children are empty —
            // so the group tree has to be real before the question can be
            // asked at all. Groups are bounded by the plan's shape, not by its
            // age, which is why this is affordable and reading every archived
            // feature would not be.
            db.thaw_groups();
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            match db.group_position(&id) {
                Some(pos) => {
                    println!("{}: {}", id, pos);
                    CommandOutcome::ok()
                }
                None => {
                    // A real feature that no group holds. That is an answer,
                    // so it is exit 0; only the unknown id above is a refusal.
                    println!("{}: not in any group", id);
                    CommandOutcome::ok()
                }
            }
        }

        Commands::QueueAdd { id } => {
            if let Err(why) = db.thaw_feature(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            let (branch, sha) = match db.features.get(&id) {
                Some(f) => {
                    let branch = f.branch_name.clone();
                    let sha = f
                        .branch_sha
                        .clone()
                        .or_else(|| forge_git::git_head_sha(&branch));
                    match sha {
                        Some(sha) => (branch, sha),
                        None => {
                            println!("{}: branch '{}' has no commit", id, branch);
                            return CommandOutcome::refused();
                        }
                    }
                }
                None => {
                    println!("Feature {} not found", id);
                    return CommandOutcome::refused();
                }
            };
            if let Some(batch) = db.live_batch_of(&id) {
                eprintln!(
                    "{}: is a member of the live batch {}; it lands with the batch",
                    id, batch.name
                );
                return CommandOutcome::refused();
            }
            let shared = db.records_shared;
            let known = db.queue_position(&id).is_some();
            let pos = db.queue_add(&id, &branch, &sha, now);
            if let Some(entry) = db.queue_entry_mut(&id).filter(|_| shared && !known) {
                entry.entered_by = agent.map(str::to_string);
            }
            println!("{}: queue position: {}", id, pos);
            CommandOutcome::changed()
        }

        Commands::QueueReconcile => {
            let repo_dir = db
                .config()
                .project_root
                .as_ref()
                .and_then(|p| p.to_str())
                .map(str::to_string);
            let queued = db.merge_queue.len();
            let mut reconciled =
                forge_workflow::speculative_queue::reconcile_queue(db, repo_dir.as_deref());
            let queue_reconciled = reconciled.len();
            // A batch that crashed after trunk moved finishes here too.
            reconciled.extend(forge_workflow::batch::reconcile_batches(db));
            // An entry can leave the queue without admitting anything: that is
            // a change to save too.
            let stale = queued - db.merge_queue.len() - queue_reconciled;
            if stale > 0 {
                println!("Removed {stale} stale queue entry(s)");
            }
            if !reconciled.is_empty() {
                println!("Reconciled: {}", reconciled.join(", "));
            } else if stale == 0 {
                println!("No queued features to reconcile");
                return CommandOutcome::ok();
            }
            CommandOutcome::changed()
        }

        Commands::StatusSummary => {
            super::plan::deprecated("status-summary", "show");
            let total = db.features.len();
            let done = db.features.values().filter(|f| f.status.is_done()).count();
            let ready = db.ready_ids(Some(caller_of(agent)), now, false).len();
            let total_groups = db.groups.len();
            let complete_groups = db.groups.keys().filter(|id| db.group_complete(id)).count();

            println!("Features: {}/{} done, {} ready", done, total, ready);
            // A single tally, not "phases" and "releases" separately: those
            // were the same AllChildrenDone check at two fixed levels, and
            // group_complete now answers it recursively at any depth.
            println!("Groups: {}/{} complete", complete_groups, total_groups);
            // A dashboard that reports a tidy plan while real work sits
            // unsaved is worse than one that says nothing.
            if let Some(dirt) = trunk_dirt(db) {
                if !dirt.is_empty() {
                    println!(
                        "Trunk: {} uncommitted path(s) — forgectl check-clean",
                        dirt.len()
                    );
                }
            }

            let by_status = |s: FeatureStatus| -> usize {
                db.features.values().filter(|f| f.status == s).count()
            };
            println!(
                "  proposed: {}  specced: {}  in-progress: {}  coded: {}  qa: {}",
                by_status(FeatureStatus::Proposed),
                by_status(FeatureStatus::Specced),
                by_status(FeatureStatus::InProgress),
                by_status(FeatureStatus::Coded),
                by_status(FeatureStatus::Qa)
            );
            CommandOutcome::ok()
        }
        Commands::BootstrapCi {
            command,
            include,
            image,
        } => bootstrap_ci(db, &command, &include, image.as_deref()),
        _ => unreachable!("workflow command dispatcher called for another domain"),
    }
}

/// The trailer `bootstrap-ci` stamps on the commit it makes. It is the evidence
/// that marks the commit as a bootstrap rather than a gated merge.
pub(crate) const BOOTSTRAP_TRAILER: &str = "Forgectl-Bootstrap: first-ci-config";

/// `bootstrap-ci <command> [--include <path>]...`: land a new repository's
/// first CI config on trunk (`consumer-first-gate`). The gate is pinned to
/// trunk's CI definition, so a repository with none has nothing to pin to.
/// This refuses the moment trunk already has a `ci.command`, so it cannot be
/// used to replace a pinned one.
///
/// `bootstrap-ci-lands-script-and-trunk`: the files the command needs (the
/// script it runs, say) land in the same commit through `--include`, so trunk
/// never names a script it lacks. The trunk it ran on is written to the file's
/// `trunk` key rather than left empty.
///
/// `consumer-melt-ci-image`: a config with no image is one `run-ci` cannot
/// run ("no CI image configured"), so the bootstrap refuses unless `--image`
/// supplies one, which it writes to `ci.image`, or a layer already sets
/// `ci.image` or `sandbox.image`.
fn bootstrap_ci(
    db: &mut Database,
    command: &str,
    include: &[String],
    image: Option<&str>,
) -> CommandOutcome {
    if command.trim().is_empty() {
        eprintln!("bootstrap-ci needs a non-empty CI command.");
        return CommandOutcome::refused();
    }
    let Some(root) = db.config().project_root.clone() else {
        eprintln!("bootstrap-ci edits .forgectl.yaml at the repository root: run it inside the repository.");
        return CommandOutcome::refused();
    };
    let included = match bootstrap_include_paths(&root, include) {
        Ok(paths) => paths,
        Err(why) => {
            eprintln!("bootstrap-ci refused: {}", why);
            return CommandOutcome::refused();
        }
    };
    let trunk = db.effective_default_branch().to_string();
    let git = |args: &[&str]| {
        forge_git::run(
            "git",
            &["-C", &root.display().to_string()]
                .iter()
                .chain(args.iter())
                .copied()
                .collect::<Vec<_>>(),
        )
    };
    let head = git(&["symbolic-ref", "--short", "HEAD"]);
    let current = head.stdout.trim().to_string();
    if !head.exit_ok || current != trunk {
        eprintln!(
            "bootstrap-ci commits on trunk: check out '{}' first (this checkout is on '{}').",
            trunk,
            if current.is_empty() {
                "no branch"
            } else {
                &current
            }
        );
        return CommandOutcome::refused();
    }
    // The included files are the one change a bootstrap is allowed to find:
    // they are what it commits. Anything else is someone's unfinished work.
    let excludes: Vec<String> = included
        .iter()
        .map(|p| format!(":(exclude,literal){}", p))
        .collect();
    let mut status_args = vec!["status", "--porcelain", "--untracked-files=all", "--", "."];
    status_args.extend(excludes.iter().map(String::as_str));
    let dirty = git(&status_args);
    if !dirty.exit_ok || !dirty.stdout.trim().is_empty() {
        eprintln!("bootstrap-ci needs a clean trunk checkout: commit or stash first.");
        return CommandOutcome::refused();
    }
    let name = forge_core::config::PROJECT_CONFIG_NAME;
    let shown = git(&["show", &format!("{}:{}", trunk, name)]);
    if shown.exit_ok {
        let has_ci = forge_core::config::ProjectConfig::parse(&shown.stdout)
            .map(|c| !c.ci.command.trim().is_empty())
            .unwrap_or(true);
        if has_ci {
            eprintln!(
                "bootstrap-ci refused: trunk '{}' already has a CI command in {}. The gate is \
                 pinned to it; change it through the normal gate, not a bootstrap.",
                trunk, name
            );
            return CommandOutcome::refused();
        }
    }
    for script in bootstrap_named_scripts(command) {
        let on_trunk = git(&["cat-file", "-e", &format!("{}:{}", trunk, script)]).exit_ok;
        let covered = included
            .iter()
            .any(|p| p == &script || script.starts_with(&format!("{}/", p)));
        if !on_trunk && !covered {
            eprintln!(
                "bootstrap-ci warning: the CI command names '{script}', which is not on trunk \
                 '{trunk}' and not in --include. Every feature's CI fails until it lands; pass \
                 --include {script} to commit it with the config."
            );
        }
    }
    let image = image.map(str::trim).filter(|i| !i.is_empty());
    if image.is_none() && db.effective_ci_image().trim().is_empty() {
        eprintln!(
            "bootstrap-ci refused: no CI image would be set. Neither ci.image nor sandbox.image is \
             set in any config layer, so run-ci would refuse every feature with 'no CI image \
             configured'. Pass --image <name@sha256:digest> to write ci.image (a Melt app names \
             its tag's image from melt/docs/design/consumer-ci.md)."
        );
        return CommandOutcome::refused();
    }
    let path = match forge_core::config::update_project(&root, |p| {
        p.ci.command = command.to_string();
        p.trunk = trunk.clone();
        if let Some(image) = image {
            p.ci.image = image.to_string();
        }
    }) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("Error: {}", e);
            return CommandOutcome::failed();
        }
    };
    let mut add_args = vec!["add", "--", name];
    add_args.extend(included.iter().map(String::as_str));
    let add = git(&add_args);
    let commit = if add.exit_ok {
        git(&[
            "commit",
            "-m",
            "bootstrap: first CI config",
            "-m",
            BOOTSTRAP_TRAILER,
        ])
    } else {
        add
    };
    if !commit.exit_ok {
        eprintln!(
            "bootstrap-ci wrote {} but could not commit it: {}",
            path.display(),
            commit.stderr.trim()
        );
        return CommandOutcome::failed();
    }
    let sha = git(&["rev-parse", "HEAD"]).stdout.trim().to_string();
    let with = if included.is_empty() {
        String::new()
    } else {
        format!(" with {}", included.join(", "))
    };
    println!(
        "Bootstrapped trunk '{}' with CI command '{}' in {}{} ({}). Marked: {}",
        trunk, command, name, with, sha, BOOTSTRAP_TRAILER
    );
    CommandOutcome::ok()
}

/// Each `--include` path as a repository-relative path, or why it is refused:
/// it must exist, and it must resolve inside the repository (symlinks
/// followed), never to the repository root itself or into `.git`.
fn bootstrap_include_paths(
    root: &std::path::Path,
    include: &[String],
) -> Result<Vec<String>, String> {
    let root = std::fs::canonicalize(root)
        .map_err(|e| format!("cannot resolve the repository root: {}", e))?;
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the cwd: {}", e))?;
    let mut out = Vec::new();
    for raw in include {
        let given = std::path::Path::new(raw);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            cwd.join(given)
        };
        let real = std::fs::canonicalize(&joined)
            .map_err(|_| format!("--include '{}' does not exist.", raw))?;
        let rel = match real.strip_prefix(&root) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel,
            _ => return Err(format!("--include '{}' is outside the repository.", raw)),
        };
        if rel.components().next() == Some(std::path::Component::Normal(".git".as_ref())) {
            return Err(format!("--include '{}' is inside .git.", raw));
        }
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !out.contains(&rel) {
            out.push(rel);
        }
    }
    Ok(out)
}

/// The repository-relative paths a CI command names: each word with a `/` in
/// it that is not absolute, not a flag, not a URL and not a parent-relative
/// path, with any `./` prefix and surrounding quotes taken off. A heuristic for
/// a warning, never a refusal.
fn bootstrap_named_scripts(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in command.split(|c: char| c.is_whitespace() || ";&|()".contains(c)) {
        let word = word.trim_matches(|c| c == '\'' || c == '"');
        let word = word.strip_prefix("./").unwrap_or(word);
        if word.is_empty()
            || !word.contains('/')
            || word.starts_with('/')
            || word.starts_with('-')
            || word.starts_with('~')
            || word.starts_with("..")
            || word.contains("://")
            || word.contains('$')
            || word.contains('=')
            || word.ends_with('/')
        {
            continue;
        }
        if !out.iter().any(|w| w == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// `lease-batch --json`'s whole output: one object naming the overall
/// outcome plus every list that fed it, so a caller does not have to
/// re-derive `outcome` from the arrays to trust it and does not lose detail
/// (a merge-ready claim sitting alongside a fresh dispatch, say) to whichever
/// single label `outcome` collapsed to.
///
/// Built by hand with `serde_json::json!`, the way `show-plan --json` builds
/// its own per-feature objects (`show_plan_feature_json`, `plan.rs`), rather
/// than deriving `Serialize` on `forge_core::LeaseBatchResult` itself: the
/// enums there (`FeatureStatus` included, elsewhere in this crate) derive
/// `Serialize` in PascalCase for their on-disk bincode encoding, which is not
/// the wire shape this flag promises — `"dispatch"`, not `"Dispatch"`.
fn lease_batch_json(result: &forge_core::LeaseBatchResult) -> String {
    let outcome = match result.outcome {
        forge_core::LeaseOutcome::Dispatch => "dispatch",
        forge_core::LeaseOutcome::MergeReady => "merge-ready",
        forge_core::LeaseOutcome::Wait => "wait",
        forge_core::LeaseOutcome::NeedsOperator => "needs-operator",
    };
    let assignments: Vec<serde_json::Value> = result
        .assignments
        .iter()
        .map(|a| {
            serde_json::json!({
                "feature_id": a.feature_id,
                "role": match a.role {
                    forge_core::AssignmentRole::Primary => "primary",
                    forge_core::AssignmentRole::Speculative => "speculative",
                },
                "branch_name": a.branch_name,
                "problem": a.problem,
                "risk": a.risk,
                "lease_expires_at": a.lease_expires_at,
                "touchpoints_declared": a.touchpoints_declared,
                "overlaps": a.overlaps,
            })
        })
        .collect();
    let merge_ready: Vec<serde_json::Value> = result
        .merge_ready
        .iter()
        .map(|m| serde_json::json!({"feature_id": m.feature_id, "branch_name": m.branch_name}))
        .collect();
    let renewed: Vec<serde_json::Value> = result
        .renewed
        .iter()
        .map(|r| {
            serde_json::json!({
                "feature_id": r.feature_id,
                "lease_expires_at": r.lease_expires_at,
            })
        })
        .collect();
    let blockers: Vec<serde_json::Value> = result
        .blockers
        .iter()
        .map(|b| {
            serde_json::json!({
                "feature_id": b.feature_id,
                "reason": b.reason,
                "retry_after_secs": b.retry_after_secs,
            })
        })
        .collect();
    serde_json::json!({
        "outcome": outcome,
        "order": forge_core::rank::ORDER_NOTE,
        "assignments": assignments,
        "merge_ready": merge_ready,
        "renewed": renewed,
        "blockers": blockers,
        "retry_after_secs": result.retry_after_secs,
    })
    .to_string()
}

/// `lease-batch`'s plain-text report — one line naming the outcome, then a
/// line per fact that fed it. Deliberately terser than `select-batch`/`tick`:
/// this command's real audience is `--json`, and the plain form exists so a
/// human running it by hand is not left reading raw JSON.
fn print_lease_batch_report(result: &forge_core::LeaseBatchResult) {
    let outcome = match result.outcome {
        forge_core::LeaseOutcome::Dispatch => "DISPATCH",
        forge_core::LeaseOutcome::MergeReady => "MERGE-READY",
        forge_core::LeaseOutcome::Wait => "WAIT",
        forge_core::LeaseOutcome::NeedsOperator => "NEEDS-OPERATOR",
    };
    println!("{}", outcome);
    for a in &result.assignments {
        let role = match a.role {
            forge_core::AssignmentRole::Primary => "PRIMARY",
            forge_core::AssignmentRole::Speculative => "SPEC",
        };
        println!(
            "  {} {} {} (risk={})",
            role,
            a.feature_id,
            one_line(&a.problem),
            a.risk
        );
    }
    // The same report `next` prints: claimed as picked, overlaps and empty
    // declarations named for the integrator to act on.
    for a in &result.assignments {
        let report = forge_core::PickReport {
            feature_id: a.feature_id.clone(),
            touchpoints_declared: a.touchpoints_declared,
            overlaps: a.overlaps.clone(),
        };
        for line in report.lines() {
            println!("  {}", line);
        }
    }
    for m in &result.merge_ready {
        println!("  MERGE-READY {} ({})", m.feature_id, m.branch_name);
    }
    for r in &result.renewed {
        println!(
            "  RENEWED {} (lease runs to {})",
            r.feature_id, r.lease_expires_at
        );
    }
    for b in &result.blockers {
        match b.retry_after_secs {
            Some(s) => println!(
                "  BLOCKED {}: {} (retry in {})",
                b.feature_id,
                b.reason,
                human_duration(s)
            ),
            None => println!("  BLOCKED {}: {}", b.feature_id, b.reason),
        }
    }
    if let Some(s) = result.retry_after_secs {
        println!("Retry after {}.", human_duration(s));
    }
}

/// `release-hygiene-gate`: refuse (or record the override) before a claim.
/// `Some(note)` when the claim may proceed, carrying the override to record.
fn release_gate(db: &mut Database, allow: bool) -> Option<Option<String>> {
    let root = forge_core::config::project_root();
    let socket = db.config().flowd_socket.value.clone();
    let refusals = crate::release_gate_refusals(root.as_deref(), &socket);
    let (ok, note) = crate::release_gate_allows(&refusals, allow);
    ok.then_some(note)
}

fn record_claim_override(db: &mut Database, id: &str, note: Option<String>) {
    if let Some(f) = db.features.get_mut(id) {
        f.claim_override = note;
    }
}

/// The part of `select-batch`'s text output that accounts for what the wave
/// left out: with `--explain`, every ready feature and why plus the ordering
/// inputs; without it, the single most common cause when the wave is down to
/// one of several ready.
fn print_select_batch_accounting(
    db: &Database,
    caller: &str,
    now: u64,
    max_speculative: usize,
    explain: bool,
    wave: usize,
) {
    if explain {
        // `select_batch_explain` reuses `select_batch_with_skips` and the
        // selectors' own predicates rather than re-deriving any of this —
        // see its doc comment in `dag.rs`.
        let explanation = db.select_batch_explain(Some(caller), now, max_speculative);
        if explanation.skipped.is_empty() {
            println!("EXPLAIN: nothing else was ready.");
        } else {
            println!("EXPLAIN");
            for skip in &explanation.skipped {
                println!("  {}", skip);
            }
        }
        // The ordering inputs per eligible candidate, in the order the
        // selector listed them: bump first, then priority_rank, then id.
        // See `forge_core::rank`.
        println!("ORDER (bump, then rank, then id; a listing, not a recommendation: the dev queue is workctl queue)");
        for key in &explanation.ordering {
            println!("  {}", key.explain());
        }
        return;
    }
    // When the wave narrowed all the way to one and more than one feature was
    // actually ready, name the single most common cause in one line.
    let ready = db.ready_ordered(Some(caller), now);
    if wave == 1 && ready.len() > 1 {
        let explanation = db.select_batch_explain(Some(caller), now, max_speculative);
        let ready_set: HashSet<&str> = ready.iter().map(|s| s.as_str()).collect();
        let relevant: Vec<ExplainedSkip> = explanation
            .skipped
            .into_iter()
            .filter(|s| ready_set.contains(s.feature_id.as_str()))
            .collect();
        if let Some((cause, count)) = dominant_skip_cause(&relevant) {
            println!(
                "  Wave is 1 of {} ready: most ({}) are {} — see --explain.",
                ready.len(),
                count,
                cause
            );
        }
    }
}
