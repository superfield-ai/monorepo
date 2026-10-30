// --- `workctl run`: abandoning stalled executions and startup reconciliation ---

/// Everything `record_no_progress` needs to durably abandon a feature that
/// exhausts its `max_stalls` budget, bundled so the function stays under
/// clippy's argument-count lint rather than growing a ninth/tenth positional
/// parameter for what is really one grouped concern (where the durable
/// execution store lives, and how long its cooldown should run).
struct AbandonCtx<'a> {
    db_path: &'a Path,
    execs: &'a ExecutionStore,
    /// Whose claim this run may release: never another agent's.
    caller: &'a str,
    cooldown_secs: u64,
    park: &'a ParkCtx<'a>,
}

/// Shared by the `NoProgress` and per-unit-timeout paths: both count against
/// the same `max_stalls` budget before a feature becomes needs-operator,
/// since from the loop's point of view a hang and a stall are the same
/// event — this attempt did not move the feature forward.
fn record_no_progress(
    abandon: &AbandonCtx,
    feature_id: &str,
    reason: String,
    no_progress: &mut HashMap<String, u32>,
    needs_operator: &mut HashMap<String, String>,
    max_stalls: u32,
    on_event: &mut impl FnMut(&ContinuousEvent),
) {
    let count = no_progress.entry(feature_id.to_string()).or_insert(0);
    *count += 1;
    on_event(&ContinuousEvent::NoProgress {
        id: feature_id.to_string(),
        count: *count,
        max: max_stalls,
        reason: reason.clone(),
    });
    if max_stalls > 0 && *count >= max_stalls {
        let msg = format!("no progress after {} attempt(s): {}", count, reason);
        no_progress.remove(feature_id);
        on_event(&ContinuousEvent::NeedsOperator {
            id: feature_id.to_string(),
            reason: msg.clone(),
        });
        needs_operator.insert(feature_id.to_string(), msg.clone());
        // A spin is a spin unless the round's own reason names a vendor
        // budget problem, which wants a backoff rather than a wait-for-input.
        let reason_kind = match classify_refusal(&reason) {
            ParkReason::VendorExhausted => ParkReason::VendorExhausted,
            _ => ParkReason::Spin,
        };
        park_feature(abandon.park, feature_id, reason_kind, &msg, now_secs(), on_event);
        abandon_execution(abandon.db_path, abandon.execs, feature_id, abandon.caller, now_secs(), abandon.cooldown_secs);
    }
}

/// Give up on `feature_id`'s current attempt, durably: the forge-side claim
/// is released (so `forge_core::claim_state` reads it as free for anyone,
/// same as `release_claim_and_save` already does for a pre-agent-start
/// failure in `governance.rs`) and its execution record is either dropped
/// entirely or left behind with a cooldown — criterion 5's "either released
/// or durably cooled down".
///
/// Loads its own fresh `Database` rather than trusting the caller's, which
/// may be a cycle stale relative to whatever `dispatch_one_unit` itself
/// wrote on its own, separately-loaded copy (it runs on a spawned thread —
/// see `spawn_cancellable`). Best-effort throughout: a lock or
/// save hiccup here is reported and left for the claim's own lease/this
/// record's own next reconciliation to eventually resolve, never something
/// that can wedge the loop.
fn abandon_execution(
    db_path: &Path,
    execs: &ExecutionStore,
    feature_id: &str,
    caller: &str,
    now: u64,
    cooldown_secs: u64,
) {
    let mut db = match Database::load(db_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "[run] could not reload the plan to release {}'s claim: {}",
                feature_id, e
            );
            return;
        }
    };
    // Whether this attempt ever actually did anything, as judged by the one
    // durable fact that can answer it: did its execution take at least one
    // step (`FlowExecutedStep`, `crates/core/src/types.rs`)? A record with
    // zero executed steps has nothing worth preserving for a future resume,
    // so it is released outright rather than cooled down.
    let had_progress = execs
        .get(feature_id)
        .ok()
        .flatten()
        .and_then(|r| db.flow_executions.get(&r.exec_id).map(|e| !e.state.executed.is_empty()))
        .unwrap_or(false);

    // Never give back a claim another agent now holds: that would hand its
    // live work to the next caller who asks.
    if let Some(claimant) = db.features.get(feature_id).and_then(|f| foreign_claimant_of(f, caller, now)) {
        println!("[run] left {}'s claim alone: it belongs to {}", feature_id, claimant);
        return;
    }
    if let Some(f) = db.get_feature_mut(feature_id) {
        forge_core::release_claim(f);
    }
    if let Err(e) = db.save(db_path) {
        eprintln!(
            "[run] could not release the claim on {}: {}. It will sit until its lease expires ({}s).",
            feature_id,
            e,
            forge_core::ClaimState::lease_secs()
        );
        // The claim itself did not move, so touching the execution record's
        // cooldown/release now would let `pick_candidate` re-offer this
        // feature while `forge_core` still (correctly) reads it as claimed
        // by us — leaving both files in step is more useful than releasing
        // one on its own.
        return;
    }

    let result = if had_progress {
        execs.cooldown(feature_id, now, cooldown_secs)
    } else {
        execs.release(feature_id)
    };
    if let Err(e) = result {
        eprintln!(
            "[run] could not update the execution record for {}: {}",
            feature_id, e
        );
    }
}

/// Startup reconciliation (criterion 7): classify every durable execution
/// record purely from persisted state — this record plus a fresh
/// `forge_core::claim_state` read — and act on it before the loop's first
/// cycle, never from anything an agent said or a prior process remembered.
///
/// A record whose feature carries a live forgectl claim under another agent
/// id is skipped before any of this, and reported once as
/// `ForeignClaimSkipped` (`workctl-run-adopts-foreign-claims`). Everything
/// below applies only to features this `caller` holds or nobody holds.
///
/// `Live` is left untouched (another process may genuinely still be
/// driving it). `Resumable` is also left untouched *here*: nothing needs
/// reclaiming when this loop's own `caller` already owns the claim (the
/// common restart case — `forge_core::is_claim_blocking` never excludes a
/// caller from its own claim), and `resumable_exec_id` in `governance.rs`
/// picks the same execution back up the next time ordinary selection reaches
/// it. `Expired` is cleared: the forge-side claim is released (idempotent —
/// harmless if it had already lapsed on its own) and the stale record is
/// dropped, so it reads as plainly available rather than lingering with
/// misleading `owner`/`exec_id` fields.
///
/// `workctl-claim-execution-map`: a record that carries a runtime identity
/// is checked against the live OS first, and that answer wins over checkpoint
/// age. A verifiably live worker in another process is `Adopted` — left
/// alone, and kept out of selection by `pick_candidate`/`try_claim` for as
/// long as it lives. A dead one is marked (`mark_worker_dead`), the forge-side
/// claim it was holding is released at once, and its record is then deleted
/// (`workctl-clean-stop-and-cleanup`), so the next dispatch does not wait out
/// a lease nobody is using and no later restart reports it again. Before that claim is released, a
/// sandboxed dead worker's named container is stopped; if that cannot be
/// confirmed the feature is parked with its claim held. This runs before the
/// loop's first selection, by construction.
fn reconcile_executions_on_startup(
    db: &mut Database,
    db_path: &Path,
    caller: &str,
    execs: &ExecutionStore,
    now: u64,
    stall_timeout_secs: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) {
    let mut released_any = false;
    let handled_foreign =
        reclaim_dead_holder_claims(db, db_path, caller, execs, now, &mut released_any, on_event);
    let records = match execs.all() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[run] could not read the execution store to reconcile: {}", e);
            if released_any {
                let _ = db.save(db_path);
            }
            return;
        }
    };
    for record in records {
        let Some(feature) = db.features.get(&record.feature_id) else {
            // The feature itself is gone from the plan (removed, archived) —
            // nothing left for a future claimant to ever resume this record
            // against.
            let _ = execs.release(&record.feature_id);
            continue;
        };
        // Another agent's live claim makes the feature that agent's, whatever
        // this record says about a worker: no adoption, no dead-marking, no
        // release, no cleanup. That agent's own restart reconciles it.
        if let Some(claimant) = foreign_claimant_of(feature, caller, now) {
            if !handled_foreign.contains(&record.feature_id) {
                on_event(&ContinuousEvent::ForeignClaimSkipped {
                    id: record.feature_id.clone(),
                    claimant,
                    detail: claim_holder_detail(feature.claim_holder.as_ref()),
                });
            }
            continue;
        }
        let claim = forge_core::claim_state(feature, now);
        // Already marked dead by an earlier restart and no longer claimed:
        // its claim was released then. It waits for a dispatch to resume it,
        // so a restart has nothing new to say about it.
        if record.worker_dead_at.is_some()
            && !matches!(claim, forge_core::ClaimState::Held { .. })
            && !nothing_to_resume(db, &record)
        {
            continue;
        }
        let liveness = record.runtime.as_ref().map(RuntimeIdentity::liveness);
        let state = classify_with_liveness(&record, &claim, now, stall_timeout_secs, liveness);
        on_event(&ContinuousEvent::Reconciled {
            id: record.feature_id.clone(),
            state,
        });
        match state {
            RecoveryState::Adopted => continue,
            RecoveryState::Dead => {
                let _ = execs.mark_worker_dead(&record.feature_id, now);
                // The worker's pid is gone, but a sandboxed container it
                // started can outlive it. Stop that container before the
                // claim is released, so no dispatch starts beside a writer.
                if let Some(worktree) = record.worktree.as_deref().filter(|_| !db.sandbox.image.is_empty()) {
                    if let Err(detail) = reconcile_worktree_container(Path::new(worktree)) {
                        let parking = ParkingStore::at(db_path);
                        let park_ctx = ParkCtx {
                            db: &*db,
                            execs,
                            parking: &parking,
                            base_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            probe_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            // Startup, before the loop's first cycle: these
                            // parks are on disk by the time it reads the
                            // store, so its own read picks them up.
                            written: &std::cell::RefCell::new(HashSet::new()),
                        };
                        park_unconfirmed(&park_ctx, &record.feature_id, &detail, now, on_event);
                        continue;
                    }
                }
                let held_by_dead = matches!(&claim, forge_core::ClaimState::Held { by, .. } if *by == record.owner);
                if held_by_dead {
                    if let Some(f) = db.get_feature_mut(&record.feature_id) {
                        forge_core::release_claim(f);
                        released_any = true;
                    }
                }
                // Dead worker, stopped container, claim released. With no
                // unfinished execution behind it the record is deleted, so
                // the next restart does not report the same corpse again. An
                // unfinished one stays marked dead for the next dispatch to
                // resume, and is not reported again either (see above).
                if nothing_to_resume(db, &record) {
                    let _ = execs.release(&record.feature_id);
                    continue;
                }
            }
            _ => {}
        }
        // `Live` and `Resumable` need no action here: `forge_core`'s own
        // `is_reclaimable`/`is_claim_blocking` already makes an `Expired`
        // claim selectable to anyone with no extra write, and a `Resumable`
        // one is already selectable to this same `caller` (a claim never
        // blocks its own holder) — `resumable_exec_id` in `governance.rs`
        // picks the same execution back up the moment ordinary selection
        // reaches it. The only cleanup worth doing here is dropping a
        // record whose execution has actually finished, so it stops
        // lingering once nothing could ever resume it.
        let finished = db
            .flow_executions
            .get(&record.exec_id)
            .map(|e| e.state.done)
            .unwrap_or(true);
        if finished {
            let _ = execs.release(&record.feature_id);
        }
    }
    if released_any {
        if let Err(e) = db.save(db_path) {
            eprintln!(
                "[run] could not release the claims of dead workers: {} — they sit until their lease expires",
                e
            );
        }
    }
}
