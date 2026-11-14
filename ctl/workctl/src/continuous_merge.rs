// --- `workctl run`: the merge turn and the merge path of one unit ---

/// A feature the forge already calls ready when it is selected: nothing an
/// agent round would add, so this either merges it (if asked to) or reports
/// why it did not, without touching a worktree or spending an agent call.
fn attempt_merge_only(cfg: &DispatchConfig, db_path: &Path, feature_id: &str) -> DispatchOutcome {
    if !cfg.merge {
        return DispatchOutcome::NoProgress(
            "already ready to merge, but this run was not started with --merge".to_string(),
        );
    }
    match attempt_merge(cfg, db_path, feature_id) {
        Ok(()) => DispatchOutcome::Progressed,
        Err(outcome) => outcome,
    }
}

/// Try the merge itself, classifying a failure the way the rest of this
/// module's retry/needs-operator split expects: a spawn failure ("could not
/// run <forge>: ...") is infra-shaped and worth retrying; everything else —
/// including flowd refusing the gate action, which `forgectl merge-feature`
/// itself now asks flowd about on every call (`flowd-gate-authority`) — is
/// not. There is no local capability grant to pre-check any more: merge
/// authority lives entirely in flowd's own `/etc/flowd/policy.yaml`, an
/// operator sets it once out of band, and this function simply attempts the
/// call and trusts `merge_feature`'s own two-check contract (exit code plus
/// stdout announcement) to say whether it happened.
fn attempt_merge(cfg: &DispatchConfig, db_path: &Path, feature_id: &str) -> Result<(), DispatchOutcome> {
    // Checked here as well as in `dispatch_one_unit`, so that no path to
    // `merge-feature` skips the gate. The plan is read fresh: this may run
    // after a round has just written an agent report.
    let db = Database::load(db_path).map_err(|e| {
        DispatchOutcome::Transient(format!("could not load the plan to check the merge gate: {}", e))
    })?;
    // A stacked feature never lands before the branch it stands on.
    if matches!(stacking::StackStore::at(db_path).get(feature_id), Ok(Some(_))) {
        if let Some(reason) = stacking::merge_block(&db, feature_id) {
            return Err(DispatchOutcome::Waiting(reason));
        }
    }
    if let Some(hold) = merge_gate::merge_hold(&db, db_path, feature_id, &cfg.override_checklist) {
        return Err(DispatchOutcome::NoProgress(format!("held from merge: {}", hold.reason())));
    }
    // One merge at a time per plan, however many workers run. The forge then
    // sees every later merge on a trunk that already moved, and refuses it as
    // behind trunk until it has been through CI on the new trunk.
    let Some(turn) = take_merge_turn(db_path) else {
        return Err(DispatchOutcome::MergeQueued);
    };
    let merged = merge_feature(&cfg.forge, db_path, feature_id);
    drop(turn);
    match merged {
        Ok(_) => Ok(()),
        Err(e) if e.starts_with("could not run ") => Err(DispatchOutcome::Transient(e)),
        Err(e) if e.starts_with(&format!("exit {}:", forge_core::exit::EXIT_CAPABILITY)) => {
            Err(DispatchOutcome::Permanent(e))
        }
        Err(e) if is_behind_trunk_refusal(&e) => Err(resync_behind_trunk(cfg, db_path, feature_id, &e)),
        Err(e) if e.starts_with("exit ") => Err(DispatchOutcome::MergeRefused(e)),
        Err(e) => Err(DispatchOutcome::Permanent(e)),
    }
}

/// How long a unit waits for another unit's merge before it gives the turn up
/// and is offered again later. A merge is seconds; a wedged one must not make
/// every other unit of the run time out behind it.
const MERGE_QUEUE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(15);

/// The merge turn of each plan this process runs, keyed by plan path so that
/// two plans in one process (the unit tests) never queue behind each other.
/// A flag rather than a `Mutex`, because the turn is taken by polling.
static MERGE_TURNS: std::sync::Mutex<Vec<(std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicBool>)>> =
    std::sync::Mutex::new(Vec::new());

/// Holds one plan's merge turn until dropped.
struct MergeTurn(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for MergeTurn {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Wait up to `MERGE_QUEUE_PATIENCE` for the plan's merge turn. `None` when
/// the turn stayed taken, or when this unit was asked to stop meanwhile.
fn take_merge_turn(db_path: &Path) -> Option<MergeTurn> {
    let taken = {
        let mut turns = MERGE_TURNS.lock().unwrap_or_else(|e| e.into_inner());
        match turns.iter().find(|(path, _)| path == db_path) {
            Some((_, flag)) => std::sync::Arc::clone(flag),
            None => {
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                turns.push((db_path.to_path_buf(), std::sync::Arc::clone(&flag)));
                flag
            }
        }
    };
    let deadline = std::time::Instant::now() + MERGE_QUEUE_PATIENCE;
    loop {
        if forge_agent::current_runtime_cancel().is_some_and(|c| c.is_requested()) {
            return None;
        }
        if taken
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            return Some(MergeTurn(taken));
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether a `merge-feature` refusal says the branch, or its green verdict,
/// does not contain trunk. That is the one refusal this harness can clear
/// itself: merge trunk into the branch and re-sync.
fn is_behind_trunk_refusal(refusal: &str) -> bool {
    ["verdict-behind-trunk", "branch-behind", "does not contain trunk"]
        .iter()
        .any(|needle| refusal.contains(needle))
}

/// The trunk-merge-and-resync path for a behind-trunk merge refusal:
/// `forge_sync` merges trunk into the branch (`workctl-merges-trunk-before-sync`)
/// and has the forge observe it again, which reruns CI on the new head. The
/// next cycle retries the merge. Not a park: nothing is wrong that waiting
/// would fix, and nothing an operator has to do.
fn resync_behind_trunk(cfg: &DispatchConfig, db_path: &Path, feature_id: &str, refusal: &str) -> DispatchOutcome {
    println!("[run] {} is behind trunk; merging trunk and re-syncing before the next merge", feature_id);
    let mut db = match Database::load(db_path) {
        Ok(db) => db,
        Err(e) => return DispatchOutcome::Transient(format!("could not load the plan to re-sync: {}", e)),
    };
    let before = progress_of(&db, feature_id);
    match sync_noting_fast_gate(&mut db, db_path, &cfg.forge, feature_id, FastGate::Carried) {
        Err(paths) => return trunk_conflict_outcome(&paths),
        Ok(synced) if synced.succeeded() => {}
        Ok(_) => {
            return DispatchOutcome::Transient(format!(
                "{} could not be re-synced after a behind-trunk merge refusal",
                feature_id
            ))
        }
    }
    if progress_of(&db, feature_id) != before {
        DispatchOutcome::Progressed
    } else {
        DispatchOutcome::NoProgress(format!(
            "merge refused behind trunk, and merging trunk and re-syncing changed nothing: {}",
            refusal
        ))
    }
}

/// A trunk merge that conflicted stopped the sync before CI. The agent can
/// resolve it, so it is no progress for the next round to fix, not a backoff.
fn trunk_conflict_outcome(paths: &[String]) -> DispatchOutcome {
    DispatchOutcome::NoProgress(format!(
        "merging trunk into the branch conflicts in {}; sync and CI stopped, and the next round is told",
        paths.join(", ")
    ))
}

