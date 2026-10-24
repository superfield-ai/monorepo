// `workctl-restart-reclaims-dead-instance-claims`: reading a claim's
// recorded holder at startup. Included into the crate root with the other
// `include!`d files.

/// What startup can conclude about a foreign claim's recorded holder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HolderVerdict {
    /// Recorded on this node, and that process (pid and start time) is gone.
    Dead,
    /// Running on this node, or recorded on another host: never forced.
    Live { pid: u32, host: String },
    /// The claim records no process identity (an older build, or a CLI
    /// claim): never forced.
    Unverifiable,
}

/// The dead-holder decision, with the process check passed in so tests can
/// name every case. A claim is dead only when its host is this node and the
/// recorded pid is gone or now has a different start time.
fn judge_claim_holder(
    holder: Option<&forge_core::ClaimHolder>,
    local_host: &str,
    matches: impl Fn(u32, Option<&str>) -> bool,
) -> HolderVerdict {
    let Some(h) = holder else {
        return HolderVerdict::Unverifiable;
    };
    let live = || HolderVerdict::Live {
        pid: h.pid,
        host: h.host.clone(),
    };
    if h.host.is_empty() || local_host.is_empty() || h.host != local_host {
        return live();
    }
    if matches(h.pid, h.started.as_deref()) {
        live()
    } else {
        HolderVerdict::Dead
    }
}

/// How a skipped foreign claim's holder is named in the skip line.
fn claim_holder_detail(holder: Option<&forge_core::ClaimHolder>) -> String {
    match holder {
        Some(h) => format!("held by pid {} on host {}", h.pid, h.host),
        None => "its holder cannot be verified (no process identity recorded); \
                 `forgectl release-claim <id> --force` is the way out"
            .to_string(),
    }
}

/// The process identity a claim records for this workctl.
fn this_process_claim_holder() -> forge_core::ClaimHolder {
    let pid = std::process::id();
    forge_core::ClaimHolder {
        pid,
        started: process_start_time(pid),
        host: execution_store::local_host(),
    }
}

/// `workctl-restart-reclaims-dead-instance-claims`: before the foreign-claim
/// skip, read every other agent's Held claim and decide from the process
/// identity recorded in the claim itself. A holder verifiably dead on this
/// node loses the claim (its sandbox container is stopped first), so the
/// feature redispatches from the worktree's existing edits. A live or
/// other-host holder, or one with no recorded identity, is skipped with a
/// line that says why. Returns the ids this pass already reported.
fn reclaim_dead_holder_claims(
    db: &mut Database,
    db_path: &Path,
    caller: &str,
    execs: &ExecutionStore,
    now: u64,
    released_any: &mut bool,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> HashSet<String> {
    let mut handled = HashSet::new();
    let local_host = execution_store::local_host();
    let mut ids: Vec<String> = db.features.keys().cloned().collect();
    ids.sort();
    for id in ids {
        let Some(feature) = db.features.get(&id) else {
            continue;
        };
        let Some(claimant) = foreign_claimant_of(feature, caller, now) else {
            continue;
        };
        let holder = feature.claim_holder.clone();
        match judge_claim_holder(holder.as_ref(), &local_host, process_matches) {
            HolderVerdict::Live { .. } | HolderVerdict::Unverifiable => {
                on_event(&ContinuousEvent::ForeignClaimSkipped {
                    id: id.clone(),
                    claimant,
                    detail: claim_holder_detail(holder.as_ref()),
                });
                handled.insert(id);
            }
            HolderVerdict::Dead => {
                let record = execs.get(&id).ok().flatten();
                if let Some(worktree) = record
                    .as_ref()
                    .and_then(|r| r.worktree.as_deref())
                    .filter(|_| !db.sandbox.image.is_empty())
                {
                    if let Err(detail) = reconcile_worktree_container(Path::new(worktree)) {
                        let parking = ParkingStore::at(db_path);
                        let park_ctx = ParkCtx {
                            db: &*db,
                            execs,
                            parking: &parking,
                            base_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            probe_secs: STARTUP_UNCONFIRMED_PROBE.as_secs(),
                            written: &std::cell::RefCell::new(HashSet::new()),
                        };
                        park_unconfirmed(&park_ctx, &id, &detail, now, on_event);
                        handled.insert(id);
                        continue;
                    }
                }
                if let Some(record) = &record {
                    // Marked for recovery while its flow execution can still
                    // be resumed. With nothing to resume the record is
                    // deleted, so no later restart reports it again.
                    if nothing_to_resume(db, record) {
                        let _ = execs.release(&id);
                    } else {
                        let _ = execs.mark_worker_dead(&id, now);
                    }
                }
                let h = holder.expect("a dead verdict always has a holder");
                if let Some(f) = db.get_feature_mut(&id) {
                    forge_core::release_claim(f);
                    *released_any = true;
                }
                on_event(&ContinuousEvent::DeadClaimReclaimed {
                    id: id.clone(),
                    claimant,
                    pid: h.pid,
                    host: h.host,
                });
                handled.insert(id);
            }
        }
    }
    handled
}

/// Whether a dead worker's execution record has no unfinished flow behind it.
/// A finished or vanished execution can never be resumed, so its record is
/// only a corpse that every restart would classify and report again.
fn nothing_to_resume(db: &Database, record: &ExecutionRecord) -> bool {
    db.flow_executions
        .get(&record.exec_id)
        .map(|e| e.state.done)
        .unwrap_or(true)
}
