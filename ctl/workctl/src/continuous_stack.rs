// --- Stacked features in `workctl run` ---
//
// The glue between the dispatch loop and `stacking.rs`: how a unit settles a
// feature's stack, how a sync notes that the fast gate passed, and which
// stacked candidates a pick offers.

/// Whether a sync records the fast gate as passed at the head it observes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastGate {
    /// The round that earned this sync completed its flow, and the flow's
    /// precheck step runs `scripts/ci-gates.sh fast`: record the head.
    Passed,
    /// Only a trunk merge moved the head since the gate passed: move an
    /// existing record to the new head, and leave a feature without one alone.
    Carried,
    /// The head moved by a rebase nobody gated: record nothing.
    Untouched,
}

/// The head of the feature's worktree, when it has one.
fn worktree_head(forge: &str, db_path: &Path, feature_id: &str) -> Option<String> {
    let worktree = find_worktree(forge, db_path, feature_id).ok().flatten()?;
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&worktree)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !head.is_empty()).then_some(head)
}

/// [`forge_sync_or_conflict`], noting the fast gate first. The head is read
/// after trunk is merged in, because that is the head `sync-all` observes and
/// the one a dependent will be built on.
///
/// The note is made before the sync, not after: the sync runs CI for as long
/// as 33 minutes, and a feature is stackable for exactly that long.
fn sync_noting_fast_gate(
    db: &mut Database,
    db_path: &Path,
    forge: &str,
    feature_id: &str,
    gate: FastGate,
) -> Result<CommandOutcome, Vec<String>> {
    if let Some(paths) = merge_trunk_before_sync(db, db_path, forge, feature_id) {
        return Err(paths);
    }
    let note = match gate {
        FastGate::Passed => true,
        FastGate::Carried => forge_core::fast_gate_sha(db_path, feature_id).is_some(),
        FastGate::Untouched => false,
    };
    if note {
        if let Some(head) = worktree_head(forge, db_path, feature_id) {
            if let Err(e) = forge_core::record_fast_gate(db_path, feature_id, &head) {
                eprintln!("[sync] {}: could not note the passing fast gate: {}", feature_id, e);
            }
        }
    }
    Ok(observe(db, db_path, forge, feature_id))
}

/// A stack change that needs git: start the worktree on its dependency's
/// branch, rebase it onto a new head, or check it against trunk now that the
/// dependency merged. Runs as a unit of its own, under the execution-store
/// gate, because only one unit may change a feature's worktree.
fn settle_stack_unit(
    cfg: &DispatchConfig,
    db_path: &Path,
    db: &Database,
    feature_id: &str,
    caller: &str,
    stance: &stacking::Stance,
) -> DispatchOutcome {
    let execs = ExecutionStore::at(db_path);
    match execs.try_claim(feature_id, caller, now_secs(), cfg.stall_timeout_secs) {
        Ok(true) => {}
        Ok(false) => return DispatchOutcome::TakenByAnother,
        Err(e) => {
            return DispatchOutcome::Transient(format!(
                "could not acquire the execution-store gate for {}: {}",
                feature_id, e
            ))
        }
    }
    let settled = stacking::settle(&cfg.forge, db_path, db, feature_id, stance);
    let again = |execs: &ExecutionStore| {
        let _ = execs.release(feature_id);
        dispatch_one_unit_at(db_path.to_path_buf(), feature_id.to_string(), cfg.clone(), caller.to_string(), true)
    };
    match settled {
        stacking::Settled::Cleared => {
            println!("[stack] {}: its dependency merged and the branch carries it", feature_id);
            again(&execs)
        }
        stacking::Settled::Stacked { dep } => {
            println!("[stack] {}: started on the branch of {}", feature_id, dep);
            again(&execs)
        }
        stacking::Settled::CaughtUp { onto } => {
            println!("[stack] {}: rebased onto {}; syncing", feature_id, stacking::short(&onto));
            let outcome = match Database::load(db_path) {
                Err(e) => DispatchOutcome::Transient(format!("could not load the plan to sync: {}", e)),
                Ok(mut fresh) => match sync_noting_fast_gate(&mut fresh, db_path, &cfg.forge, feature_id, FastGate::Untouched) {
                    Err(paths) => trunk_conflict_outcome(&paths),
                    Ok(synced) if synced.succeeded() => DispatchOutcome::Progressed,
                    Ok(_) => DispatchOutcome::Transient(format!("{} could not be re-observed after the rebase", feature_id)),
                },
            };
            let _ = execs.release(feature_id);
            outcome
        }
        stacking::Settled::Conflict(paths) => {
            let _ = execs.release(feature_id);
            DispatchOutcome::NoProgress(format!(
                "its stack conflicts in {}; the rebase was aborted and the branch is as it was",
                paths.join(", ")
            ))
        }
        stacking::Settled::Failed(e) => {
            let _ = execs.release(feature_id);
            DispatchOutcome::Transient(format!("could not settle the stack of {}: {}", feature_id, e))
        }
    }
}

/// The stack check a unit makes between its agent round and the sync. The
/// round can take twenty minutes, and the dependency may have failed CI or
/// moved on meanwhile. `Some` ends the unit.
fn settle_stack_before_sync(
    cfg: &DispatchConfig,
    db_path: &Path,
    db: &mut Database,
    feature_id: &str,
    store: &stacking::StackStore,
    execs: &ExecutionStore,
) -> Option<DispatchOutcome> {
    let record = match store.get(feature_id) {
        Ok(record) => record,
        Err(e) => return Some(DispatchOutcome::Engineering(e)),
    };
    let stance = stacking::stance(db, db_path, feature_id, record.as_ref());
    match &stance {
        stacking::Stance::Ordinary | stacking::Stance::Current { .. } => None,
        stacking::Stance::Hold(reason) => {
            let _ = store.set_stale(feature_id, Some(reason.clone()));
            release_claim_and_save(db, db_path, feature_id);
            let _ = execs.release(feature_id);
            Some(DispatchOutcome::Waiting(reason.clone()))
        }
        _ => match stacking::settle(&cfg.forge, db_path, db, feature_id, &stance) {
            stacking::Settled::Cleared | stacking::Settled::Stacked { .. } | stacking::Settled::CaughtUp { .. } => None,
            stacking::Settled::Conflict(paths) => Some(DispatchOutcome::NoProgress(format!(
                "its stack conflicts in {}; the rebase was aborted and the branch is as it was",
                paths.join(", ")
            ))),
            stacking::Settled::Failed(e) => Some(DispatchOutcome::Transient(format!(
                "could not settle the stack of {}: {}",
                feature_id, e
            ))),
        },
    }
}

/// Features that are not ready but could start on a dependency's branch, in
/// pick order, that this run may offer and a worker has something to do for.
fn stack_candidates(db: &Database, ctx: &PickCtx) -> Vec<String> {
    let records = stacking::StackStore::at(ctx.db_path).all().unwrap_or_default();
    let gate = |id: &str| forge_core::fast_gate_sha(ctx.db_path, id);
    forge_core::stackable_ordered(
        &db.features,
        &db.gated(),
        &db.select_history,
        Some(ctx.caller),
        ctx.now,
        ctx.stack_depth,
        &gate,
    )
    .into_iter()
    .filter(|id| !ctx.held.contains(id) && !ctx.running.contains(id))
    .filter(|id| candidate_admitted(db, id, ctx.now, ctx.needs_operator, ctx.retry_state, ctx.execs, ctx.parking))
    .filter(|id| stacking::wants_a_unit(db, ctx.db_path, id, records.get(id)))
    .collect()
}
