// --- Parallel batch execution ---

/// One feature being driven through a flow as part of a batch.
struct BatchItem {
    feature: Feature,
    exec_id: String,
    cwd: Option<PathBuf>,
    /// Each vendor of the run's policy under its own wrapper, `None` when the
    /// run is not sandboxed at all.
    sandbox: Option<vendor_policy::VendorSandboxes>,
    steps: u32,
    /// Set when the flow finished, errored, or hit the step budget.
    finished: bool,
    /// A failed vendor or flow step must never be followed by forge sync/CI.
    failed: bool,
    /// `workctl-claim-execution-map`: set when the attempt lost its claim and
    /// was told to stop mutating — no further round, and no checkpoint
    /// renewal either, since the mapping now says it stopped.
    stopped: bool,
}

/// What one round of `run_batch` did: which features it drove, and what the
/// process owes its caller for the ones it could not.
///
/// `run_batch` used to return only the ids, and `run_loop` discarded even
/// those — so a round in which every agent errored, every save was refused and
/// the vendor was missing entirely reported exactly what a clean round did.
struct BatchReport {
    /// The features this round actually started a flow for.
    worked: Vec<String>,
    /// Started features whose steps completed without an error.
    syncable: Vec<String>,
    /// Whether the round did what it was asked, and what to exit with if not.
    outcome: CommandOutcome,
}

impl BatchReport {
    /// A round that dispatched nobody, for the reason `outcome` carries.
    fn nothing(outcome: CommandOutcome) -> Self {
        BatchReport {
            worked: Vec::new(),
            syncable: Vec::new(),
            outcome,
        }
    }
}

/// Drive several features through a flow at once.
///
/// Only the slow part runs concurrently. Prompt building, flow advancement, and
/// saving stay serial — they all touch one `Database`, and the DB is a single
/// file rewritten wholesale, so concurrent writers would clobber each other.
/// Worktree creation is serial too: `git worktree add` mutates shared repo
/// state and is not safe to run concurrently against one repository.
///
/// Features advance in lockstep, one step per round. A fast feature waits for
/// the slowest in each round, which costs some wall clock but keeps the whole
/// thing free of shared mutable state during the agent calls.
fn run_batch(
    db: &mut Database,
    db_path: &Path,
    args: &LoopArgs,
    feature_ids: &[String],
    caller: &str,
    execs: &ExecutionStore,
) -> BatchReport {
    let resolved = match vendor_policy::resolve_policy(db, &vendor_policy::effective_spec(db, &args.flow, &args.vendor)) {
        Ok(r) => r,
        Err(e) => {
            // Refused, and said so in the status: a round that dispatched
            // nobody because the vendor does not exist used to be
            // indistinguishable from a round in which every agent worked.
            println!("{}", e);
            return BatchReport::nothing(CommandOutcome::refused());
        }
    };
    // Everything this round could not do. Each one is printed where it
    // happens and the batch carries on — that part is deliberate, one bad
    // feature must not strand the others — but the round as a whole is not a
    // success, and `run_loop` reads that from here.
    let mut failures = 0usize;
    // `workctl-credential-manager`: a login fetched from a credential manager
    // lives exactly as long as this round's items — held here, dropped (and
    // the file removed) when the batch returns.
    let mut login_leases: Vec<forge_agent::credentials::FetchedLogin> = Vec::new();

    // Serial setup: worktrees and flow executions.
    let mut items: Vec<BatchItem> = Vec::new();
    for id in feature_ids {
        let Some(feature) = db.features.get(id).cloned() else {
            // Unreachable from `run_loop`, which only ever passes ids the
            // forge just selected — which is exactly why it must not be
            // swallowed if it ever happens.
            eprintln!("[batch] skipping {}: not in the plan", id);
            failures += 1;
            continue;
        };
        let cwd = if args.worktree {
            match ensure_worktree(&args.forge, db_path, id) {
                Ok(path) => Some(path),
                Err(e) => {
                    eprintln!("[batch] skipping {}: {}", id, e);
                    // `run_loop` already claimed and saved every id in this
                    // batch before calling here (see its own comment on
                    // that), so a feature whose worktree never materialized
                    // is holding a claim no agent is about to justify.
                    // Released rather than left to expire — criterion 4.
                    release_claim_and_save(db, db_path, id);
                    failures += 1;
                    continue;
                }
            }
        } else {
            None
        };
        // Resolved per feature: each agent is confined to its own worktree,
        // and every vendor the policy can fail over to gets its own login.
        let vendor_ids = resolved.policy.vendor_ids();
        let sandbox = match sandboxes_for_policy(db, &vendor_ids, cwd.as_ref(), args.allow_unsandboxed) {
            Ok((s, leases)) => {
                login_leases.extend(leases);
                Some(s)
            }
            Err(e) => {
                eprintln!("[batch] skipping {}: {}", id, e);
                failures += 1;
                continue;
            }
        };
        // A feature `workctl-resumable-workers` has already seen — a
        // persisted, unfinished execution of *this* flow — is continued
        // rather than restarted: `resumable_exec_id` only answers yes when
        // the exec id's `FlowExecution` is for this exact flow and is not
        // yet `done`, so its `current_step`/`executed` history (durable in
        // `db.flow_executions`, criterion 9) picks up exactly where the
        // attempt that owned it last left off. This is what makes the
        // `Resumable` recovery state (`execution_store::classify`) more than
        // a label: the resumed round below drives the *same* execution.
        let exec_id = match resumable_exec_id(db, execs, id, &args.flow) {
            Some(exec_id) => exec_id,
            None => match db.flow_start(&args.flow) {
                Ok(exec_id) => exec_id,
                Err(e) => {
                    eprintln!("[batch] skipping {}: {}", id, e);
                    failures += 1;
                    continue;
                }
            },
        };
        items.push(BatchItem {
            feature,
            exec_id,
            cwd,
            sandbox,
            steps: 0,
            finished: false,
            failed: false,
            stopped: false,
        });
    }
    if items.is_empty() {
        return BatchReport::nothing(outcome_for(failures));
    }

    // Record every attempt's exec id, worktree and owner durably *before*
    // the first agent call below — criterion 2/3 of `workctl-resumable-workers`.
    // A failure here aborts the whole round rather than dispatching workers
    // this process has no durable record of, the same discipline the claim
    // save just below already applies to `claimed_by`.
    // `workctl-claim-execution-map`: the record also names the runtime that
    // will drive the worker — this process's pid, start time, host and a
    // per-spawn nonce — so a restart can re-identify it, not just its pid.
    let now = now_secs();
    for item in &items {
        let rec = ExecutionRecord {
            feature_id: item.feature.id.clone(),
            exec_id: item.exec_id.clone(),
            owner: caller.to_string(),
            worktree: item.cwd.as_ref().map(|p| p.display().to_string()),
            started_at: now,
            last_checkpoint_at: now,
            cooldown_until: None,
            stalled: false,
            runtime: Some(RuntimeIdentity::this_process(now)),
            worker_dead_at: None,
            stop: None,
        };
        if let Err(e) = execs.record_started(rec) {
            eprintln!(
                "[batch] could not durably record the execution attempt for {}: {} — no worker \
                 will be dispatched from an in-memory-only assignment",
                item.feature.id, e
            );
            return BatchReport::nothing(CommandOutcome::failed());
        }
    }

    let redact_names = db.sandbox.env.clone();
    if let Err(e) = db.save(db_path) {
        // Stop, exactly as `run_work` does with the same event. The comment on
        // the claim loop in `run_loop` says unclaimed features are features a
        // second `workctl loop --parallel` picks up underneath this one, and
        // that is true here too — dispatching agents anyway is running the
        // race the claim exists to close, and doing it in the path where two
        // processes racing for the same features actually matters.
        eprintln!(
            "Failed to save: {} — this round's claims are in memory only, so another \
             loop may pick the same features up",
            e
        );
        return BatchReport::nothing(CommandOutcome::with_code(
            db.last_save_outcome().failure_exit_code(),
        ));
    }

    println!(
        "[batch] {} feature(s) in flight: {}",
        items.len(),
        items
            .iter()
            .map(|i| i.feature.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    loop {
        // `workctl-claim-execution-map`: before every round, renew each live
        // attempt's claim explicitly within its lease, and stop any attempt
        // whose claim is no longer ours (taken by someone else, or lapsed).
        failures += renew_claims_or_stop(db, db_path, &mut items, caller, execs);

        // Build this round's prompts serially.
        let mut round: Vec<(usize, forge_agent::policy::FailoverRequest)> = Vec::new();
        for (idx, item) in items.iter_mut().enumerate() {
            if item.finished {
                continue;
            }
            if db
                .flow_executions
                .get(&item.exec_id)
                .map(|e| e.state.done)
                .unwrap_or(true)
            {
                item.finished = true;
                continue;
            }
            if item.steps >= args.max_steps {
                println!("[batch] {} hit the step budget", item.feature.id);
                item.finished = true;
                continue;
            }
            let prompt = match db.flow_current_prompt(&item.exec_id) {
                Ok(p) => {
                    let cfg = RunConfig {
                        vendor_id: args.vendor.clone(),
                        sandbox: item.sandbox.clone(),
                        timeout: args.timeout,
                        verbose: args.verbose,
                        max_steps: args.max_steps,
                        cwd: item.cwd.clone(),
                        target: None,
                        context: None,
                    };
                    match flow_engine::resolve_flow_references(db, db_path, &p, &item.exec_id, &cfg)
                    {
                        Ok(resolved) => resolved,
                        Err(e) => {
                            eprintln!("[batch] {}: {}", item.feature.id, e);
                            item.finished = true;
                            item.failed = true;
                            failures += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
                    item.failed = true;
                    failures += 1;
                    continue;
                }
            };
            let ctx = PromptContext::new(db, db_path, &item.feature);
            match interpolate_feature(&prompt, Some(&ctx)) {
                Ok(p) => {
                    if args.verbose {
                        println!("[batch] --- prompt for {} ---\n{}\n", item.feature.id, p);
                    }
                    item.steps += 1;
                    // The exactly-once request: the execution's recorded
                    // step count is the visit ordinal (it survives a
                    // restart; `item.steps` does not), and an `expect: json`
                    // step asks the policy for a vendor that serves json.
                    let (step_id, visit, required) = db
                        .flow_executions
                        .get(&item.exec_id)
                        .map(|e| {
                            let step = db
                                .flow_get(&e.flow_id)
                                .and_then(|f| f.steps.iter().find(|s| s.id == e.state.current_step));
                            (
                                e.state.current_step.clone(),
                                e.state.executed.len() as u32 + 1,
                                step.map(vendor_policy::required_capabilities).unwrap_or_default(),
                            )
                        })
                        .unwrap_or_default();
                    round.push((
                        idx,
                        forge_agent::policy::FailoverRequest {
                            exec_id: item.exec_id.clone(),
                            step_id,
                            step_number: visit,
                            prompt: p,
                            required_capabilities: required,
                        },
                    ));
                }
                Err(e) => {
                    eprintln!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
                    item.failed = true;
                    failures += 1;
                }
            }
        }
        if round.is_empty() {
            break;
        }

        // The only concurrent part: the agent calls themselves — each one a
        // full policy walk (failover, breaker, invocation records) on its
        // own thread. The sandbox import is left to the serial loop below
        // (`import_after: false`), for the reason given there.
        let replies: Vec<(usize, vendor_policy::StepCall)> = std::thread::scope(|scope| {
            let handles: Vec<_> = round
                .iter()
                .map(|(idx, request)| {
                    // The policy carries this feature's sandboxes, one per vendor.
                    let resolved = resolved.clone().with_sandboxes(items[*idx].sandbox.clone());
                    let opts = forge_agent::InvokeOptions {
                        timeout: Duration::from_secs(args.timeout),
                        cwd: items[*idx].cwd.clone(),
                        sandbox: None,
                    };
                    let idx = *idx;
                    let request = request.clone();
                    scope.spawn(move || (idx, vendor_policy::invoke_step_opts(db_path, &resolved, &opts, &request, false)))
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });

        // Apply replies serially.
        for (idx, result) in replies {
            let id = items[idx].feature.id.clone();
            let exec_id = items[idx].exec_id.clone();
            // Serial on purpose, unlike the agent calls above: the import
            // writes packs and moves refs in one shared repository, and this
            // loop is where the batch already does its shared-state work.
            let mut import_failed = None;
            if vendor_policy::any_sandboxed(items[idx].sandbox.as_ref()) {
                if let Some(cwd) = items[idx].cwd.clone() {
                    if let Err(e) = import_sandbox_work(&cwd) {
                        import_failed = Some(e);
                    }
                }
            }
            if let Some(e) = import_failed {
                // This feature is done for this run: its work never left the
                // container, so advancing the flow would prompt the next step
                // against a worktree that does not contain it.
                eprintln!("[batch] {} sandbox work did not come back: {}", id, e);
                items[idx].finished = true;
                items[idx].failed = true;
                failures += 1;
                continue;
            }
            let (reply, duration) = match result {
                vendor_policy::StepCall::Reply { reply, duration, recovered, vendor_id, .. } => {
                    if recovered {
                        println!("[batch] {} reply recovered from the invocation record ({}), not re-asked", id, vendor_id);
                    }
                    (reply, duration)
                }
                vendor_policy::StepCall::Exhausted { message, .. } => {
                    eprintln!("[batch] {} {}", id, message);
                    items[idx].finished = true;
                    items[idx].failed = true;
                    failures += 1;
                    continue;
                }
                vendor_policy::StepCall::Engineering { message } => {
                    eprintln!("[batch] {} vendor error: {}", id, message);
                    items[idx].finished = true;
                    items[idx].failed = true;
                    failures += 1;
                    continue;
                }
            };
            let reply = redact_secrets(&reply, &redact_names);
            if args.verbose {
                println!(
                    "[batch] --- reply from {} ({:.1}s) ---\n{}",
                    id,
                    duration.as_secs_f64(),
                    reply
                );
            } else {
                println!(
                    "[batch] {} ({:.1}s): {}",
                    id,
                    duration.as_secs_f64(),
                    first_line(&reply, 80)
                );
            }
            match db.flow_advance(&exec_id, &reply) {
                Ok(Some(next)) => println!("[batch] {} -> {}", id, next),
                Ok(None) => {
                    println!("[batch] {} -> done", id);
                    items[idx].finished = true;
                }
                Err(e) => {
                    eprintln!("[batch] {} could not advance: {}", id, e);
                    items[idx].finished = true;
                    items[idx].failed = true;
                    failures += 1;
                }
            }
        }
        // Persist after each round, and stop when it did not land: the manual
        // twin's comment applies unchanged here — an interrupted run stays
        // resumable only if the round it just paid for is on disk, and the
        // next round would be bought on top of a transcript nobody can resume.
        if let Err(e) = db.save(db_path) {
            eprintln!(
                "Failed to save: {} — this round's steps are in memory only, so the run \
                 stops rather than paying for another",
                e
            );
            return BatchReport {
                worked: items.into_iter().map(|i| i.feature.id).collect(),
                syncable: Vec::new(),
                outcome: CommandOutcome::with_code(db.last_save_outcome().failure_exit_code()),
            };
        }
        // Renew the checkpoint on everything this round actually saved —
        // never on a blind timer (criterion 5). Ordered after the save
        // above on purpose: a round whose steps did not land durably earns
        // no renewal, so a supervisor that crashes between the two still
        // reconciles from the last checkpoint that genuinely happened.
        // Best-effort: a lock hiccup here costs a slightly earlier
        // `RecoveryState::Resumable` classification on restart, never a
        // wrong one, so it must not abort a round whose flow-step save
        // already landed.
        let checkpointed_at = now_secs();
        for item in items.iter().filter(|i| !i.stopped) {
            if let Err(e) = execs.checkpoint(&item.feature.id, checkpointed_at) {
                eprintln!(
                    "[batch] could not renew the execution checkpoint for {}: {}",
                    item.feature.id, e
                );
            }
        }
    }

    let syncable = items.iter().filter(|i| !i.failed && !i.stopped).map(|i| i.feature.id.clone()).collect();
    BatchReport {
        worked: items.into_iter().map(|i| i.feature.id).collect(),
        syncable,
        outcome: outcome_for(failures),
    }
}

/// `workctl-claim-execution-map`: one explicit claim renewal per round, for
/// every attempt still running, against a *fresh* read of the plan — the
/// in-memory `db` only ever says what this process last wrote, never what
/// another caller has since done to the claim. An attempt whose claim is
/// still ours gets `claimed_at` refreshed (a renewal within the lease, saved
/// at once); one whose claim is held by someone else, or has lapsed, is told
/// to stop mutating — `finished` so no further round is issued for it — and
/// its mapping records the reason durably. Returns how many were stopped.
///
/// A claim here is only ever ownership of the right to keep working. It is
/// never an execution credential and never proof a gate passed: merging is
/// still `forgectl merge-feature`'s own decision, re-checked by the forge.
fn renew_claims_or_stop(
    db: &mut Database,
    db_path: &Path,
    items: &mut [BatchItem],
    caller: &str,
    execs: &ExecutionStore,
) -> usize {
    if items.iter().all(|i| i.finished) {
        return 0;
    }
    let fresh = match Database::load(db_path) {
        Ok(d) => d,
        Err(e) => {
            // Cannot tell either way: do not stop anyone on a read hiccup,
            // and do not renew on stale knowledge. The next round retries.
            eprintln!("[batch] could not re-read the plan to renew claims: {}", e);
            return 0;
        }
    };
    let now = now_secs();
    let mut stopped = 0usize;
    let mut renewed = false;
    for item in items.iter_mut().filter(|i| !i.finished) {
        let id = item.feature.id.as_str();
        let state = fresh
            .features
            .get(id)
            .map(|f| forge_core::claim_state(f, now))
            .unwrap_or(forge_core::ClaimState::Unclaimed);
        match state {
            forge_core::ClaimState::Held { ref by, .. } if by == caller => {
                claim_feature(db, id, caller, now);
                renewed = true;
            }
            forge_core::ClaimState::Held { by, .. } => {
                eprintln!(
                    "[batch] {}: claim is now held by {} — stopping this attempt, no further round",
                    id, by
                );
                let _ = execs.record_stop(id, StopReason::ClaimTakenBy { holder: by, at: now });
                item.finished = true;
                item.stopped = true;
                stopped += 1;
            }
            forge_core::ClaimState::Released { .. } => {
                // The forge now calls the feature done: whatever we were
                // about to write is written against finished work.
                eprintln!(
                    "[batch] {}: the feature is done, its claim released — stopping this attempt, no further round",
                    id
                );
                let _ = execs.record_stop(id, StopReason::ClaimLost { at: now });
                item.finished = true;
                item.stopped = true;
                stopped += 1;
            }
            forge_core::ClaimState::Unclaimed | forge_core::ClaimState::Expired { .. } => {
                // Nobody else holds it, and this process is the live worker
                // on it: a renewal here is a (re)claim, the same thing
                // `dispatch_one_unit`'s own `claim_feature` did at the start.
                claim_feature(db, id, caller, now);
                renewed = true;
            }
        }
    }
    if renewed {
        if let Err(e) = db.save(db_path) {
            eprintln!("[batch] could not save the claim renewal: {}", e);
        }
    }
    stopped
}

/// Whether `feature_id` already has a durable, unfinished execution of
/// `flow_id` — a prior attempt this process (or a restarted predecessor)
/// started but never finished. When it does, `run_batch` continues that
/// exact execution instead of calling `db.flow_start` again, which is what
/// makes a `Resumable` classification (`execution_store::classify`) actually
/// resume from the last checkpoint rather than merely being labeled that way.
///
/// Deliberately silent about *why* an execution is not reusable (wrong flow,
/// already done, or nothing on file) — every one of those is the same
/// answer from this function's point of view: start fresh.
fn resumable_exec_id(
    db: &Database,
    execs: &ExecutionStore,
    feature_id: &str,
    flow_id: &str,
) -> Option<String> {
    let record = execs.get(feature_id).ok().flatten()?;
    let exec = db.flow_executions.get(&record.exec_id)?;
    if exec.flow_id == flow_id && !exec.state.done {
        Some(record.exec_id)
    } else {
        None
    }
}

/// Whether a round that hit `failures` per-feature problems did its job.
fn outcome_for(failures: usize) -> CommandOutcome {
    if failures == 0 {
        CommandOutcome::ok()
    } else {
        CommandOutcome::failed()
    }
}

/// Merge a feature if the forge says every gate passed, reporting either way.
///
/// The harness never decides readiness — it asks, and `forgectl merge-feature`
/// re-checks for itself, so neither a harness bug nor an agent's claims can
/// produce a merge the forge would refuse.
/// Returns false if the merge was attempted and did not happen, so the caller
/// can stop retrying: a feature the forge calls ready stays ready, and a merge
/// that keeps failing would otherwise be attempted every iteration. "Did not
/// happen" now includes a forge that refused, which used to come back as
/// success and put the id straight back in the queue for the next iteration.
fn merge_if_ready(db: &mut Database, db_path: &Path, forge: &str, id: &str) -> bool {
    let blockers = db.check_merge_ready(id);
    if !blockers.is_empty() {
        println!("[loop] {} not merge-ready: {}", id, blockers.join(", "));
        return true;
    }
    println!("[loop] {} is merge-ready", id);
    // This loop has no `--override-checklist`, so no open checklist is accepted here.
    if let Some(hold) = merge_gate::merge_hold(db, db_path, id, &[]) {
        eprintln!("[loop] {} held from merge: {}", id, hold.reason());
        return false;
    }
    match merge_feature(forge, db_path, id) {
        Ok(msg) => {
            println!("[loop] {}", msg.trim());
            match Database::load(db_path) {
                Ok(fresh) => *db = fresh,
                Err(e) => eprintln!("Warning: could not reload after merge: {}", e),
            }
            true
        }
        Err(e) => {
            // stderr, because this line is the loop giving up on a feature and
            // the surrounding `[loop]` chatter is not.
            eprintln!("[loop] {} was not merged: {}", id, e);
            false
        }
    }
}

/// Ask the forge to merge a feature, and to clean up its now-dead worktree.
///
/// The forge owns merging: it re-checks readiness itself, so a harness bug
/// cannot talk it into merging something that is not ready.
///
/// **Merge authority lives entirely in flowd now (`flowd-gate-authority`).**
/// `merge-feature` used to be a family a caller's own `$FORGECTL_CAPS` could
/// grant itself, and this function used to pre-check that grant
/// (`granted_gate`, computed from `$FORGECTL_CAPS` at the CLI dispatch
/// boundary) before ever spawning the subprocess — `workctl-continuous-loop`
/// criterion 9's point, that merge authority must come from the operator's
/// own configuration and never something workctl grants itself. That
/// environment variable no longer grants `gate` at all: an operator now
/// grants it once, out of band, as a `policy.yaml` entry on the node's own
/// flowd, and every `forgectl merge-feature` invocation — this one included
/// — asks flowd for itself. There is nothing left here to pre-check locally,
/// and nothing this function could check would be more authoritative than
/// the same question `forgectl merge-feature` is about to ask flowd
/// directly, so this function no longer takes or inspects any local grant at
/// all: it always attempts the call, and the forge's own answer — exit code
/// plus the two-check contract below — is the entire verdict.
///
/// **Two checks, not one.** The status is the contract — `merge-feature` exits
/// [`EXIT_REFUSED`]/`EXIT_CAPABILITY` when it will not merge and
/// [`EXIT_FAILED`] when the merge itself broke. The announcement on stdout is
/// checked as well, and that is belt and braces on purpose: `--forge` names
/// *a* binary, not this build, so an older `forgectl` on `PATH` — one that
/// still reports a refusal as exit 0 — must not be able to talk this loop
/// into recording a merge that never happened. That is exactly the shape
/// this whole check is here to stop, and it is not hypothetical: the
/// previous version of this function trusted the status alone, so
/// `"slugify: NOT ready — checks-not-green"` came back as `Ok` and the loop
/// reloaded the plan as though a merge had landed.
fn merge_feature(forge: &str, db_path: &Path, feature_id: &str) -> Result<String, String> {
    let out = std::process::Command::new(forge)
        .args(["merge-feature", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        return Err(format!(
            "exit {}: {}",
            out.status.code().unwrap_or(-1),
            why_it_failed(&out.stderr, &stdout)
        ));
    }
    if !announces_a_merge(&stdout, feature_id) {
        return Err(format!(
            "{} exited 0 without reporting a merge of {}. Its output was: {}",
            forge,
            feature_id,
            stdout.trim()
        ));
    }
    // The branch is gone; its worktree would otherwise linger, and a stale
    // worktree makes the next ensure-worktree for that id ambiguous. Reported
    // and not returned: the merge has happened, and nothing about a worktree
    // that failed to go away can un-happen it — but the consequence this
    // comment names is one the next run meets, so somebody has to be told.
    if let Err(e) = cleanup_worktrees(forge, db_path) {
        eprintln!(
            "{} merged, but its worktree was not cleaned up: {}. The next \
             ensure-worktree for it may find two.",
            feature_id, e
        );
    }
    Ok(stdout)
}

/// Ask the forge to remove the worktrees of features that are done.
fn cleanup_worktrees(forge: &str, db_path: &Path) -> Result<(), String> {
    let out = std::process::Command::new(forge)
        .args(["cleanup-worktrees", "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    if out.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    Err(format!(
        "exit {}: {}",
        out.status.code().unwrap_or(-1),
        why_it_failed(&out.stderr, &stdout)
    ))
}

/// What the forge said about a subprocess that did not succeed.
///
/// stderr is where a refusal now goes, but "stderr is not empty" is useless as
/// a test for "the forge explained itself": `print_version_banner` writes one
/// line there on every single invocation. Reading that stream raw is how
/// `ensure-worktree failed: forgectl 0.1.0 (45477b3) · by superfield.co`
/// became the harness's account of a dirty trunk. The banner is dropped, and
/// only if nothing is left does this fall back to stdout — which is where an
/// older forge named by `--forge` put its reasons.
fn why_it_failed(stderr: &[u8], stdout: &str) -> String {
    let said: String = String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| !forge_core::is_version_banner(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if said.is_empty() {
        return stdout.trim().to_string();
    }
    said
}

/// Whether `merge-feature`'s output actually claims the merge happened.
///
/// It prints `Merged <id> (<branch>) into <trunk>. Branch deleted.` and prints
/// that line only after `git merge` returned successfully. Matching the line
/// rather than the whole blob keeps a refusal that merely *mentions* the word
/// from passing: `"<id>: NOT ready — ..."` does not start with `Merged`.
fn announces_a_merge(stdout: &str, feature_id: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with("Merged ") && line.contains(feature_id))
}

/// Ask the forge to create the feature's worktree if needed, and report its path.
///
/// Shelling out keeps `workctl` free of `forge-git`: worktree layout is the
/// forge's business, and the harness only needs the resulting directory.
fn ensure_worktree(forge: &str, db_path: &Path, feature_id: &str) -> Result<PathBuf, String> {
    let ensure = std::process::Command::new(forge)
        .args(["ensure-worktree", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    if !ensure.status.success() {
        return Err(format!(
            "forge ensure-worktree failed: {}",
            why_it_failed(&ensure.stderr, &String::from_utf8_lossy(&ensure.stdout))
        ));
    }

    let path = find_worktree(forge, db_path, feature_id)?.ok_or_else(|| {
        format!("no worktree for {} after ensure", feature_id)
    })?;
    if !path.is_dir() {
        return Err(format!(
            "forge reported worktree {} but it is not a directory",
            path.display()
        ));
    }
    Ok(path)
}

/// `find-worktree`'s answer for one feature: its path, or `None` when the forge
/// has no worktree for it.
fn find_worktree(forge: &str, db_path: &Path, feature_id: &str) -> Result<Option<PathBuf>, String> {
    let find = std::process::Command::new(forge)
        .args(["find-worktree", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    let out = String::from_utf8_lossy(&find.stdout);
    // `find-worktree` prints "<id>: <path>" or "<id>: no worktree found".
    Ok(out
        .split_once(':')
        .map(|(_, p)| p.trim())
        .filter(|p| !p.is_empty() && *p != "no worktree found")
        .map(PathBuf::from))
}

/// Bring the feature's branch up to trunk in its worktree, before the forge
/// observes that branch in `sync-all`.
///
/// A clean merge becomes the branch head. A conflict is aborted and kept as the
/// blocker the next agent round is given. Nothing here stops the sync: when the
/// merge is skipped, the forge observes the branch as it stands and reports
/// `branch-behind` itself.
fn merge_trunk_before_sync(db: &Database, db_path: &Path, forge: &str, feature_id: &str) {
    let worktree = match find_worktree(forge, db_path, feature_id) {
        Ok(Some(path)) => path,
        // No worktree means no branch checkout to merge into.
        Ok(None) => return,
        Err(e) => {
            eprintln!("[sync] {}: trunk merge skipped: {}", feature_id, e);
            return;
        }
    };
    let trunk = db.effective_default_branch();
    let conflicts = TrunkConflicts::at(db_path);
    let recorded = match trunk_merge::merge_trunk_into_branch(&worktree, trunk) {
        TrunkMerge::UpToDate => conflicts.clear(feature_id),
        TrunkMerge::Merged { sha } => {
            println!("[sync] {}: merged {} into the branch at {}", feature_id, trunk, sha);
            conflicts.clear(feature_id)
        }
        TrunkMerge::Conflict { paths } => {
            eprintln!(
                "[sync] {}: merging {} conflicts in {}; the next round is told",
                feature_id,
                trunk,
                paths.join(", ")
            );
            conflicts.set(feature_id, paths)
        }
        TrunkMerge::Skipped(reason) => {
            eprintln!("[sync] {}: trunk merge skipped: {}", feature_id, reason);
            Ok(())
        }
    };
    if let Err(e) = recorded {
        eprintln!("[sync] {}: could not record the trunk merge result: {}", feature_id, e);
    }
}

/// Current unix time for the selectors' claim-lease checks. workctl has no
/// long-lived dispatch loop of its own comparable to forgectl's `run()` — each
/// selection point just asks for the current time on the spot.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Resolve claims through the same node key and configuration layers as
/// forgectl. A bare `$FORGECTL_AGENT` name is not a forge caller id on a node
/// with a key, and an unnamed process must receive its own nonce.
///
/// Called once, at the command dispatcher, and the answer is threaded into
/// `run_work`/`run_loop` as an argument — the shape forgectl's own
/// `execute_command` already uses for its `agent` parameter. It used to be
/// called from inside those two functions instead, which made the ambient
/// environment an undeclared input to every test that drives them: with
/// `FORGECTL_AGENT` exported, `loop_claims_every_feature_it_dispatches_work_to`
/// and `work_claims_the_feature_it_selects_and_persists_it` both read back the
/// exported name where they asserted "unidentified" and failed. Since
/// `cargo test --workspace` is this repo's configured CI command, that turned
/// the merge gate red for anyone whose session had an agent identity — which
/// is precisely the setup the forgectl plugin tells operators to adopt.
///
/// Having the tests set `FORGECTL_AGENT` themselves was the alternative and it
/// loses twice: `std::env::set_var` is process-global, so it races the other
/// tests in the same binary running in parallel, and it would leave the
/// identity still arriving through a channel no caller declares.
fn caller_identity(db: &Database) -> String {
    forge_core::node::caller_identity(db.config()).id
}

/// Record `caller` as holding `feature_id`, refreshing the lease, and advance
/// status to in-progress only if the feature hasn't started yet — mirrors
/// forgectl's own `claim_feature` exactly. Duplicated rather than shared:
/// forgectl's version is a private CLI-layer helper, not something
/// `forge-core` exposes, and workctl already duplicates `caller_identity`/
/// `now_secs` above for the same reason. `select_next`/`select_batch` only
/// *respect* other callers' claims here (see their call sites); without this,
/// nothing ever stamps one, so two concurrent `workctl` processes would still
/// both be handed — and both start agent work on — the same feature.
fn claim_feature(db: &mut Database, feature_id: &str, caller: &str, now: u64) {
    if let Some(f) = db.get_feature_mut(feature_id) {
        f.claimed_by = Some(caller.to_string());
        f.claimed_at = Some(now);
        if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
            f.status = FeatureStatus::InProgress;
        }
    }
}

/// Ask the forge what to work on, run an agent through a flow against it, then
/// let the forge observe what actually happened.
///
/// Deliberately does **not** write feature status from the agent's reply. The
/// forge derives state from git and CI — deterministic checks — so a model
/// claiming "done" cannot move a feature. `--sync` shells out to the forge to
/// re-observe reality instead.
fn run_work(db: &mut Database, db_path: &Path, args: WorkArgs, caller: &str) -> CommandOutcome {
    if let Err(e) = vendor_policy::resolve_policy(db, &vendor_policy::effective_spec(db, &args.flow, &args.vendor)) {
        println!("{}", e);
        return CommandOutcome::refused();
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return CommandOutcome::refused();
    }

    // Resolved once, before selection ever runs — so a missing forge is
    // refused before this call can claim anything, not after (criterion 2 /
    // 4 of `eng-plan-standalone`). Only checked when this invocation could
    // actually reach forgectl: `--feature <id> --no-worktree` with no
    // `--sync` never shells out at all, and must keep working with no
    // forgectl on the machine (criterion 3) — see `docs/architecture.md`'s
    // "Coupling, precisely" section.
    let mut needs_forge: Vec<ForgeOp> = Vec::new();
    if args.worktree {
        needs_forge.extend([ForgeOp::EnsureWorktree, ForgeOp::FindWorktree]);
    }
    if args.sync {
        needs_forge.push(ForgeOp::SyncAll);
    }
    if !needs_forge.is_empty() {
        if let Err(outcome) = require_forge(&args.forge, "--forge", &needs_forge) {
            return outcome;
        }
    }

    // Selection: explicit feature, else ask the forge.
    let feature_id = match args.feature {
        Some(id) => {
            if !db.features.contains_key(&id) {
                println!("Feature not found: {}", id);
                return CommandOutcome::refused();
            }
            id
        }
        None => match db.select_next(Some(caller), now_secs()) {
            Some(id) => id,
            None => {
                println!("The forge has nothing ready to work on.");
                println!("Try `forgectl idle-work` to see what would unblock it.");
                return CommandOutcome::ok();
            }
        },
    };

    let feature = db.features[&feature_id].clone();
    println!("=== work: {} ===", feature.id);
    println!("problem: {}", feature.problem);
    println!(
        "status:  {}  risk: {}  branch: {}",
        feature.status, feature.risk, feature.branch_name
    );
    if let Some(pos) = db.group_position(&feature.id) {
        println!("plan:    {}", pos);
    }
    println!("flow:    {}   vendor: {}", args.flow, vendor_policy::effective_spec(db, &args.flow, &args.vendor));

    if args.dry_run {
        // `workctl-credential-config`: say which login this vendor would run
        // on, resolved exactly as the real dispatch resolves it, and refuse
        // here if it is missing — a dry run is where an operator checks that
        // the config file, `$CLAUDE_CONFIG_DIR` or the CLI default chose the
        // file they meant, before an agent is ever spawned on it.
        // A manager source is fetched into a private directory that lives
        // only for this block, so the dry run proves the manager answers and
        // the field parses as a login, then leaves nothing on the host.
        // Every vendor the run's policy names: a failover hop mounts its own
        // login, so each one's host file is shown, not only the command line's.
        let spec = vendor_policy::effective_spec(db, &args.flow, &args.vendor);
        if let Err(e) = print_dry_run_logins(db, &spec) {
            println!("Error: {}", e);
            return CommandOutcome::refused();
        }
        // @skill: references are left unresolved here rather than actually run —
        // resolving means spawning a vendor for real, which a dry run must not do.
        // A dry run previews only — no agent runs, so claiming it would be a lie.
        println!("\n--- resolved first prompt (dry run; @skill: references not run) ---");
        match db.flow_get(&args.flow).and_then(|f| f.steps.first()) {
            Some(step) => {
                let ctx = PromptContext::new(db, db_path, &feature);
                match interpolate_feature(&step.prompt, Some(&ctx)) {
                    Ok(p) => println!("{}", p),
                    Err(e) => {
                        println!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                }
            }
            None => println!("(flow has no steps)"),
        }
        return CommandOutcome::ok();
    }

    if let forge_core::ClaimState::Held { by, .. } = forge_core::claim_state(&feature, now_secs()) {
        if by != caller {
            eprintln!("{} is claimed by {}; refusing another worker", feature.id, by);
            return CommandOutcome::refused();
        }
    }
    let execs = ExecutionStore::at(db_path);
    match execs.try_claim(&feature.id, caller, now_secs(), args.timeout.max(300)) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("{} already has a live worker; refusing another dispatch", feature.id);
            return CommandOutcome::refused();
        }
        Err(e) => {
            eprintln!("Could not reserve {} before dispatch: {e}", feature.id);
            return CommandOutcome::failed();
        }
    }

    // Claim and persist immediately, before the agent runs: a second
    // `workctl work` invocation racing to pick the same feature must see this
    // claim, and it only can if it's on disk before that other process's own
    // selection reads the file. This is the same window `select-next --claim`
    // closes for forgectl's own CLI, just from the harness side.
    claim_feature(db, &feature_id, caller, now_secs());
    if let Err(e) = db.save(db_path) {
        // Discarding this used to make the comment above a wish: the claim
        // closes the window only if it is on disk, so a save that failed left
        // two processes free to pick the same feature while this one carried
        // on as though it had reserved it.
        eprintln!("Could not claim {}: {}", feature_id, e);
        let _ = execs.release(&feature_id);
        return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
    }
    // Re-read: claiming may have advanced status to in-progress, and the
    // agent's prompt context (`{{feature.status}}`) should see that, not the
    // stale snapshot taken before the claim.
    let feature = db.features[&feature_id].clone();

    // Feature work belongs in the feature's own checkout, not wherever the
    // harness was invoked. Without this, parallel features would trample one
    // working tree.
    let worktree = if args.worktree {
        match ensure_worktree(&args.forge, db_path, &feature.id) {
            Ok(path) => {
                println!("worktree: {}", path.display());
                Some(path)
            }
            Err(e) => {
                println!("Could not prepare a worktree for {}: {}", feature.id, e);
                // The claim just taken above never got to justify itself — no
                // agent ran — so it must not sit there until its lease
                // expires (criterion 4). See `release_claim_and_save`'s doc
                // comment for why this is the one place in `run_work` that
                // does this.
                release_claim_and_save(db, db_path, &feature.id);
                let _ = execs.release(&feature.id);
                return CommandOutcome::failed();
            }
        }
    } else {
        None
    };

    // The lease on a login fetched from a credential manager lives until this
    // function returns — the whole run, and nothing past it.
    let mut _login_lease: Vec<forge_agent::credentials::FetchedLogin> = Vec::new();
    // Every vendor the flow can run, not only the one named: a failover hop
    // or the flow's own `vendor:` field runs under its own login.
    let spec = vendor_policy::effective_spec(db, &args.flow, &args.vendor);
    let prepared = vendor_policy::resolve_policy(db, &spec).and_then(|resolved| {
        sandboxes_for_policy(db, &resolved.policy.vendor_ids(), worktree.as_ref(), args.allow_unsandboxed)
    });
    let sandbox = match prepared {
        Ok((s, lease)) => {
            _login_lease = lease;
            let mut ids: Vec<&String> = s.keys().collect();
            ids.sort();
            for id in ids {
                match &s[id] {
                    Some(w) => println!(
                        "sandbox: {} {} ({})",
                        id,
                        w.first().cloned().unwrap_or_default(),
                        sandbox_summary(&db.sandbox)
                    ),
                    None => println!("sandbox: {} NONE (--no-sandbox)", id),
                }
            }
            Some(s)
        }
        Err(e) => {
            println!("Error: {}", e);
            release_claim_and_save(db, db_path, &feature.id);
            let _ = execs.release(&feature.id);
            return CommandOutcome::failed();
        }
    };

    let completed = run_flow_auto(
        db,
        db_path,
        &args.flow,
        &AutoOptions {
            sandbox,
            max_steps: args.max_steps,
            timeout: args.timeout,
            verbose: args.verbose,
            feature: Some(&feature),
            cwd: worktree.clone(),
            ..AutoOptions::new(&args.vendor)
        },
    );
    if args.sync && completed.succeeded() {
        let synced = forge_sync(db, db_path, &args.forge, &feature.id);
        if let Err(e) = execs.release(&feature.id) {
            eprintln!("Could not release execution reservation for {}: {e}", feature.id);
            return CommandOutcome::failed();
        }
        // The forge owns the file now; saving our copy would undo its work, so
        // this returns clean whatever happened — but it still carries both
        // verdicts, because a run that broke and then synced cleanly is not a
        // run that worked.
        return CommandOutcome::with_code(completed.then(synced).exit_code());
    }

    if args.sync {
        eprintln!("Skipping forge sync for {}: the agent flow did not complete successfully; partial work remains unqualified", feature.id);
    }

    if !completed.succeeded() {
        release_claim_and_save(db, db_path, &feature.id);
    }

    if let Err(e) = execs.release(&feature.id) {
        eprintln!("Could not release execution reservation for {}: {e}", feature.id);
        return CommandOutcome::failed();
    }

    completed
}

/// Ask the forge to re-derive a feature's state from git and CI, then reload.
///
/// Shelling out keeps `workctl` free of `forge-git`/`forge-ci`: the harness asks
/// the forge to observe reality rather than asserting anything itself. The
/// reload matters — the forge rewrites the DB file, so a later save of our
/// in-memory copy would undo it.
/// Re-derive one feature's state from git and CI, by asking the forge.
///
/// Reports whether the refresh actually happened. The answer used to go
/// nowhere — a `sync-all` that exited non-zero was printed and the function
/// returned `()` — which mattered most in the loop, where the very next thing
/// it does is decide whether to merge, on a picture of the world it has just
/// failed to refresh.
fn forge_sync(db: &mut Database, db_path: &Path, forge: &str, feature_id: &str) -> CommandOutcome {
    merge_trunk_before_sync(db, db_path, forge, feature_id);
    println!("\n=== forge sync: {} ===", feature_id);
    let status = std::process::Command::new(forge)
        .args(["sync-all", feature_id, "--db"])
        .arg(db_path)
        .status();
    match status {
        Ok(s) if s.success() => match Database::load(db_path) {
            Ok(fresh) => {
                *db = fresh;
                if let Some(f) = db.features.get(feature_id) {
                    println!("now: status={} ci_green={}", f.status, f.ci_checks_green);
                }
                CommandOutcome::ok()
            }
            Err(e) => {
                // The forge wrote the store and this process cannot read what
                // it wrote, so every decision after this one is made against a
                // snapshot the forge has already superseded.
                eprintln!("Could not reload after sync: {}", e);
                CommandOutcome::failed()
            }
        },
        Ok(s) => {
            eprintln!(
                "Forge sync of {} exited with {}",
                feature_id,
                s.code().unwrap_or(-1)
            );
            CommandOutcome::failed()
        }
        Err(e) => {
            eprintln!("Could not run {}: {}", forge, e);
            CommandOutcome::failed()
        }
    }
}

// --- The autonomous loop ---

struct LoopArgs {
    vendor: String,
    flow: String,
    forge: String,
    /// Merge features the forge certifies as ready. Off by default: merging
    /// rewrites main, and that should be an explicit choice.
    merge: bool,
    max_iterations: u32,
    worktree: bool,
    max_steps: u32,
    timeout: u64,
    verbose: bool,
    /// Consecutive no-progress iterations on one feature before giving up on it.
    max_stalls: u32,
    /// How many features to work at once.
    parallel: usize,
    /// Run agents unconfined. Deliberate opt-out, never a fallback.
    allow_unsandboxed: bool,
}

/// A feature's observable state, used to tell progress from spinning.
///
/// Deliberately built from what the *forge* records — branch SHA and gate
/// verdicts — not from anything the agent said about itself.
#[derive(PartialEq, Eq)]
struct Progress {
    status: String,
    branch_sha: Option<String>,
    ci_green: bool,
    review: String,
}

fn progress_of(db: &Database, id: &str) -> Option<Progress> {
    let f = db.features.get(id)?;
    Some(Progress {
        status: f.status.to_string(),
        branch_sha: f.branch_sha.clone(),
        ci_green: f.ci_checks_green,
        review: f.review_verdict.to_string(),
    })
}

/// Repeatedly ask the forge for work and drive an agent through it.
///
/// Stops when the forge has nothing ready, the iteration budget is spent, or a
/// feature stalls: selected again and again with nothing the forge can observe
/// having changed. Without that last check the loop would happily burn tokens
/// re-attempting an impossible feature forever.
fn run_loop(db: &mut Database, db_path: &Path, args: LoopArgs, caller: &str) -> CommandOutcome {
    let args_ref = &args;
    let execs = ExecutionStore::at(db_path);
    if let Err(e) = vendor_policy::resolve_policy(db, &vendor_policy::effective_spec(db, &args.flow, &args.vendor)) {
        println!("{}", e);
        return CommandOutcome::refused();
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return CommandOutcome::refused();
    }

    // Resolved once, up front — before this run's first selection, let alone
    // its first claim (criterion 2 / 4). Unlike `run_work`, `loop` has no
    // no-forge mode to preserve: `forge_sync` below runs unconditionally on
    // anything a round works, regardless of `--worktree`/`--merge`, so this
    // command always needs a real forge to do anything but sit idle. That
    // makes checking unconditional a genuine simplification rather than a
    // guess — see `docs/architecture.md`'s "Coupling, precisely" section.
    if let Err(outcome) = require_forge(
        &args.forge,
        "--forge",
        &[
            ForgeOp::EnsureWorktree,
            ForgeOp::FindWorktree,
            ForgeOp::SyncAll,
            ForgeOp::MergeFeature,
            ForgeOp::CleanupWorktrees,
        ],
    ) {
        return outcome;
    }

    let mut stalls: HashMap<String, u32> = HashMap::new();
    let mut skip: HashSet<String> = HashSet::new();
    // Everything that went wrong along the way, folded. The loop keeps going
    // past most of it on purpose — one broken feature is not a reason to stop
    // working the rest — but the exit status has to carry it out.
    let mut trouble = CommandOutcome::ok();
    let mut reported_ready: HashSet<String> = HashSet::new();
    let mut iteration = 0;

    loop {
        if args.max_iterations > 0 && iteration >= args.max_iterations {
            println!(
                "\n=== stopped: reached --max-iterations {} ===",
                args.max_iterations
            );
            break;
        }
        iteration += 1;

        // Ask the forge what to do, skipping anything already given up on.
        //
        // select_next picks the primary; select_batch tops up with speculative
        // work. Both are needed: select_batch only considers features assigned
        // to a phase, so on its own it never picks up unphased work.
        // A feature the forge already considers ready has nothing left for an
        // agent to do. Selection does not know that — `select_next` scores by
        // phase and risk, not by merge readiness — so without this check a
        // finished feature stays selectable and the loop pays an agent to
        // redo work that is already done.
        let done_here = |db: &Database, id: &String| -> bool {
            !skip.contains(id) && db.check_merge_ready(id).is_empty()
        };

        let now = now_secs();
        let mut batch: Vec<String> = Vec::new();
        let mut finished: Vec<String> = Vec::new();
        if let Some(primary) = db
            .select_next(Some(caller), now)
            .filter(|id| !skip.contains(id))
        {
            if done_here(db, &primary) {
                finished.push(primary);
            } else {
                batch.push(primary);
            }
        }
        if args.parallel > 1 {
            // `select_batch` is `select_batch_with_skips(..).picks`: the
            // touchpoint refusals it recorded are dropped on the way out, so a
            // round that comes back short here says nothing about why. That is
            // a real gap in this loop's reporting, not a claim that the
            // narrowing does not happen — `forgectl select-batch` and `forgectl tick`
            // print a `SKIP <id>: <reason>` line off the same selection.
            for id in db.select_batch(Some(caller), now, args.parallel - 1) {
                if batch.len() >= args.parallel {
                    break;
                }
                if skip.contains(&id) || batch.contains(&id) || finished.contains(&id) {
                    continue;
                }
                if done_here(db, &id) {
                    finished.push(id);
                } else {
                    batch.push(id);
                }
            }
        }

        // Reserve each execution before preparing a sandbox. The forge claim
        // alone is not an atomic check-and-set across workctl processes.
        batch.retain(|id| match execs.try_claim(id, caller, now, args.timeout.max(300)) {
            Ok(true) => true,
            Ok(false) => {
                eprintln!("[loop] {} already has a live worker; skipping", id);
                false
            }
            Err(e) => {
                eprintln!("[loop] could not reserve {}: {}", id, e);
                skip.insert(id.clone());
                trouble = trouble.then(CommandOutcome::failed());
                false
            }
        });

        // Claim everything about to receive agent work this round, and persist
        // right away. Unlike select-batch's speculative candidates in
        // forgectl's own CLI (deliberately left open for whoever selects
        // them), every id in `batch` here is about to actually be dispatched
        // by *this* process via `run_batch` below — leaving them unclaimed
        // would let a second `workctl loop --parallel` process pick up the
        // same features mid-run.
        if !batch.is_empty() {
            for id in &batch {
                claim_feature(db, id, caller, now);
            }
            if let Err(e) = db.save(db_path) {
                // As in `run_work`: unclaimed features are features a second
                // `workctl loop --parallel` will pick up underneath this one.
                eprintln!("Could not claim this round's batch: {}", e);
                return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
            }
        }

        // Report them once rather than every iteration: with --merge they are
        // about to be merged anyway, and without it the user needs to know why
        // the loop is idle while features still look outstanding.
        for id in &finished {
            if !reported_ready.contains(id) {
                println!("[loop] {} is already ready; no agent work needed", id);
                reported_ready.insert(id.clone());
            }
        }

        // Merge anything that became ready without needing this round's work.
        if args.merge && !finished.is_empty() {
            for id in &finished {
                if !merge_if_ready(db, db_path, &args.forge, id) {
                    println!("[loop] giving up on {}: it is ready but will not merge", id);
                    skip.insert(id.clone());
                }
            }
            continue;
        }

        if batch.is_empty() {
            if !finished.is_empty() {
                println!(
                    "\n=== idle: {} feature(s) ready to merge, but --merge is off ===",
                    finished.len()
                );
                println!("Merge them with: forgectl merge-feature <id>");
            } else if skip.is_empty() {
                println!("\n=== idle: the forge has nothing ready ===");
            } else {
                println!(
                    "\n=== idle: nothing ready except {} stalled feature(s) ===",
                    skip.len()
                );
            }
            break;
        }

        println!(
            "\n########## iteration {} : {} ##########",
            iteration,
            batch.join(", ")
        );
        let before: Vec<Option<Progress>> = batch.iter().map(|id| progress_of(db, id)).collect();

        // The round's own verdict, folded into the loop's. Discarding it left
        // `loop --max-iterations 1` reporting success after a round in which
        // every agent failed to spawn — the only thing that could ever make
        // this command non-zero was a feature stalling `--max-stalls` times.
        let round = run_batch(db, db_path, args_ref, &batch, caller, &execs);
        trouble = trouble.then(round.outcome);
        // A save this round could not make is not something the next round
        // recovers from: it is the same store, and the next round would buy
        // more work on top of a claim and a transcript that are not on disk.
        if matches!(
            round.outcome.exit_code(),
            forge_core::plan::EXIT_SAVE_REFUSED | forge_core::plan::EXIT_SAVE_FAILED
        ) {
            return trouble;
        }

        // Re-observe reality for everything worked this round. A feature whose
        // refresh failed is not merged on this pass: `check_merge_ready` would
        // be answering from the state this loop already knows is stale, and a
        // "ready" derived from it is the harness certifying its own guess.
        let mut stale: HashSet<String> = HashSet::new();
        // A feature the round could not even start is exactly as unrefreshed
        // as one whose sync failed: nothing observed it, so nothing may be
        // merged on the strength of what the loop already believed.
        for id in batch.iter().filter(|id| !round.syncable.contains(id)) {
            if round.worked.contains(id) {
                eprintln!("[loop] {}: agent round failed; skipping forge sync and CI", id);
            }
            stale.insert(id.clone());
            release_claim_and_save(db, db_path, id);
        }
        for id in &round.syncable {
            let synced = forge_sync(db, db_path, &args.forge, id);
            if !synced.succeeded() {
                eprintln!(
                    "[loop] {}: not merging on a state that would not refresh",
                    id
                );
                stale.insert(id.clone());
                // And it counts against the run. A loop asked to drive a
                // feature to a merge that then refuses to merge it, because it
                // could not tell what state the feature is in, has not done
                // what it was asked however quietly it stopped.
                trouble = trouble.then(synced);
            }
        }

        // Merge only what the forge certifies — the harness never second-guesses
        // that verdict, and never merges on the agent's say-so.
        if args.merge {
            for id in batch.iter().filter(|id| !stale.contains(*id)) {
                if !merge_if_ready(db, db_path, &args.forge, id) {
                    println!("[loop] giving up on {}: it is ready but will not merge", id);
                    skip.insert(id.clone());
                }
            }
        }

        // Did anything the forge can see actually change, per feature?
        for (id, before) in batch.iter().zip(before) {
            if before == progress_of(db, id) {
                let count = stalls.entry(id.clone()).or_insert(0);
                *count += 1;
                println!(
                    "[loop] no observable progress on {} ({}/{})",
                    id, count, args.max_stalls
                );
                if *count >= args.max_stalls {
                    println!(
                        "[loop] giving up on {} after {} stalled attempts",
                        id, count
                    );
                    skip.insert(id.clone());
                }
            } else {
                stalls.remove(id);
                println!("[loop] {} advanced", id);
            }
        }
    }

    if !skip.is_empty() {
        println!(
            "\nStalled features (skipped): {}",
            skip.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        println!("Inspect with: forgectl check-merge-ready <id>");
        // Non-zero, because the loop was asked to drive these to a merge and
        // stopped trying. A feature merely waiting on a gate is not in here:
        // `skip` only collects the ones whose agent run failed, whose merge
        // failed, or that hit --max-stalls without moving.
        return trouble.then(CommandOutcome::failed());
    }
    trouble
}

// --- Feature context interpolation ---
//
// This is the bridge between the two halves: the forge decides *what* to work
// on, and these placeholders carry that decision into the agent's prompt.

/// What a prompt can be filled in from: the feature, plus the forge's current
/// verdict on it.
///
/// The verdict is what turns a retry into a repair. Without it the loop
/// re-prompts a stalled feature with byte-identical text, and the agent never
/// learns that its last attempt failed or why.
pub struct PromptContext<'a> {
    pub feature: &'a Feature,
    /// Why the feature cannot merge right now; empty means it can.
    pub blockers: Vec<&'static str>,
    /// The paths the last trunk merge conflicted on, kept until a later merge
    /// or sync clears them. Empty when there is no such conflict.
    pub trunk_conflict: Vec<String>,
}

impl<'a> PromptContext<'a> {
    fn new(db: &Database, db_path: &Path, feature: &'a Feature) -> Self {
        let trunk_conflict = match TrunkConflicts::at(db_path).get(&feature.id) {
            Ok(paths) => paths,
            Err(e) => {
                eprintln!("could not read the trunk merge record for {}: {}", feature.id, e);
                Vec::new()
            }
        };
        Self {
            blockers: db.check_merge_ready(&feature.id),
            trunk_conflict,
            feature,
        }
    }
}

/// Substitute `{{feature.*}}` placeholders in a prompt.
///
/// Returns an error naming any placeholder it cannot resolve. Leaving a literal
/// `{{feature.problem}}` in a prompt sent to an agent would silently produce
/// nonsense work, so an unknown or unbound placeholder must fail loudly.
fn interpolate_feature(prompt: &str, ctx: Option<&PromptContext>) -> Result<String, String> {
    if !prompt.contains("{{") {
        return Ok(prompt.to_string());
    }
    let Some(ctx) = ctx else {
        return Err("prompt uses {{feature.*}} but no feature is bound — \
                    pass --feature <id> or --select"
            .to_string());
    };

    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // Unclosed brace: emit the rest verbatim.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let key = after[..end].trim();
        out.push_str(&resolve_feature_key(key, ctx)?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_feature_key(key: &str, ctx: &PromptContext) -> Result<String, String> {
    let f = ctx.feature;
    let value = match key {
        "feature.id" => f.id.clone(),
        "feature.problem" => f.problem.clone(),
        "feature.branch" => f.branch_name.clone(),
        "feature.status" => f.status.to_string(),
        "feature.kind" => f.kind.to_string(),
        "feature.risk" => f.risk.to_string(),
        "feature.handoff" => f.agent_handoff.clone(),
        "feature.criteria" => bullet_list(&f.acceptance_criteria),
        "feature.test_plan" => bullet_list(&f.test_plan),
        "feature.touchpoints" => bullet_list(&f.expected_touchpoints),
        "feature.test_surfaces" => bullet_list(&f.test_surfaces),
        "feature.dependencies" => bullet_list(&f.dependencies),

        // The forge's verdict. These are what let a retry differ from the first
        // attempt: what is still wrong, and what the tests actually said.
        "feature.blockers" => {
            let mut lines: Vec<String> = ctx.blockers.iter().map(|b| format!("- {}", b)).collect();
            if !ctx.trunk_conflict.is_empty() {
                lines.push(format!(
                    "- trunk-merge-conflict: {}; merge trunk into the branch and resolve these paths",
                    ctx.trunk_conflict.join(", ")
                ));
            }
            if lines.is_empty() {
                "(none — this feature is ready to merge)".to_string()
            } else {
                lines.join("\n")
            }
        }
        "feature.ci_status" => if f.ci_checks_green {
            "passing"
        } else {
            "failing"
        }
        .to_string(),
        "feature.ci_output" => f
            .ci_output
            .clone()
            .unwrap_or_else(|| "(CI has not run yet)".to_string()),

        other => {
            return Err(format!(
                "unknown placeholder {{{{{}}}}}. Known: feature.id, .problem, .branch, .status, \
             .kind, .risk, .handoff, .criteria, .test_plan, .touchpoints, .test_surfaces, \
             .dependencies, .blockers, .ci_status, .ci_output",
                other
            ))
        }
    };
    Ok(value)
}

fn bullet_list(items: &[String]) -> String {
    if items.is_empty() {
        return "(none)".to_string();
    }
    items
        .iter()
        .map(|i| format!("- {}", i))
        .collect::<Vec<_>>()
        .join("\n")
}

/// First line of `s`, truncated, for single-line progress output.
fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    let has_more = s.lines().count() > 1;
    if line.chars().count() > max {
        let kept: String = line.chars().take(max).collect();
        format!("{}…", kept)
    } else if has_more {
        format!("{} …", line)
    } else {
        line.to_string()
    }
}

// --- Supervisor process tracking ---
//
// The supervisor runs in the foreground, so `status` and `stop` in another
// terminal need somewhere to look. We record the supervisor's own PID and its
// current vendor child's PID beside the plan store. The child PID is rewritten
// on every restart, so `stop` can take down both rather than orphaning the
// forge.

/// Path of the PID file for a given store, e.g. `.forgectl.plan.supervisor.pid`.
///
/// The store is a directory now, so this is a sibling of it rather than of a
/// file. Because `--db` still names the store, appending still lands the PID
/// file beside `ctl.plan` exactly where it used to land beside the old
/// single-file store — no change here, and none in the supervisor.
fn pid_file_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".supervisor.pid");
    PathBuf::from(name)
}

/// PIDs recorded for a running supervisor, each with the start time it had
/// when recorded — the identity check that keeps a stale record from
/// signaling whatever unrelated process the OS has since handed that PID to.
struct SupervisorPids {
    supervisor: u32,
    supervisor_started: Option<String>,
    vendor: Option<u32>,
    vendor_started: Option<String>,
}

/// Each line is `pid:started`, `started` empty when unavailable. A bare `pid`
/// with no colon (the pre-identity-check format) still parses: `splitn`
/// yields it whole as the first field either way.
fn write_pid_file(path: &Path, pids: &SupervisorPids) {
    let mut contents = format!(
        "{}:{}
",
        pids.supervisor,
        pids.supervisor_started.as_deref().unwrap_or("")
    );
    if let Some(vendor) = pids.vendor {
        contents.push_str(&format!(
            "{}:{}
",
            vendor,
            pids.vendor_started.as_deref().unwrap_or("")
        ));
    }
    if let Err(e) = std::fs::write(path, contents) {
        eprintln!("Warning: could not write {}: {}", path.display(), e);
    }
}

fn read_pid_file(path: &Path) -> Option<SupervisorPids> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut lines = contents.lines();

    let mut sup_parts = lines.next()?.trim().splitn(2, ':');
    let supervisor = sup_parts.next()?.parse().ok()?;
    let supervisor_started = sup_parts
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (vendor, vendor_started) = match lines.next() {
        Some(line) => {
            let mut parts = line.trim().splitn(2, ':');
            match parts.next().and_then(|p| p.parse().ok()) {
                Some(pid) => (
                    Some(pid),
                    parts.next().filter(|s| !s.is_empty()).map(str::to_string),
                ),
                None => (None, None),
            }
        }
        None => (None, None),
    };

    Some(SupervisorPids {
        supervisor,
        supervisor_started,
        vendor,
        vendor_started,
    })
}

/// Whether a PID is alive, via `kill -0` (no signal sent).
///
/// Shelling out avoids a `libc` dependency, consistent with how `forge-git` and
/// `forge-ci` already invoke external tools.
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// A live PID's start time, as `ps` reports it — an opaque identity token,
/// not parsed into a real timestamp. Used only for exact-match comparison
/// against what was recorded when the PID was first tracked.
fn process_start_time(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Whether `pid` is both alive and still the process we recorded — not just
/// some unrelated process the OS has since handed the same PID to. A PID
/// space wraps around on a long-running host; `process_alive` alone cannot
/// tell "the process we tracked" from "a different process that happens to
/// have this number now".
///
/// `expected_started: None` means no start time was ever recorded (`ps` was
/// unavailable, or this is a pre-identity-check PID file) — identity can't be
/// verified in that case, so this falls back to the plain aliveness check
/// rather than refusing to ever signal a legitimately-tracked process.
fn process_matches(pid: u32, expected_started: Option<&str>) -> bool {
    if !process_alive(pid) {
        return false;
    }
    match expected_started {
        None => true,
        Some(expected) => process_start_time(pid).as_deref() == Some(expected),
    }
}

/// Send SIGTERM to a PID. Returns whether the signal was delivered.
fn terminate(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Signal `pid`'s whole process group rather than just `pid` — `forge-supervisor`
/// spawns the vendor into its own new group precisely so this can reap
/// anything it shelled out to (a CI command, say) instead of orphaning it.
/// `-<pid>` is POSIX for "the process group led by pid".
fn terminate_group(pid: u32) -> bool {
    // `--` is load-bearing: confirmed by hand that procps-ng's `kill` exits 0
    // and signals nothing for `kill -TERM -<pid>` without it — the pid's
    // leading `-` gets eaten by its own argument parser instead of being read
    // as "negative pid means process group". `kill -TERM -- -<pid>` works.
    std::process::Command::new("kill")
        .args(["-TERM", "--", &format!("-{}", pid)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn execute_sandbox(db: &mut Database, command: SandboxCommands) -> CommandOutcome {
    match command {
        SandboxCommands::Set {
            image,
            docker_args,
            env,
            network,
            cpus,
            memory,
            pids,
            nested_containers,
        } => {
            // Storing a secret in the database would persist it in plaintext and
            // leak it to anyone who can read the file. Names only.
            if let Some(bad) = env.iter().find(|e| e.contains('=')) {
                println!("Error: --env takes a NAME, not NAME=value (got {:?}).", bad);
                println!(
                    "The host's value is forwarded at run time, so the secret is never stored."
                );
                println!("To set a literal value anyway: --arg=-e --arg={}", bad);
                return CommandOutcome::refused();
            }
            let candidate = forge_core::SandboxConfig {
                image,
                docker_args,
                env,
                network: network.unwrap_or_default(),
                cpus: cpus.unwrap_or_default(),
                memory: memory.unwrap_or_default(),
                pids: pids.unwrap_or_default(),
                nested_containers,
                ..Default::default()
            };
            // A credential in a container that cannot reach anything is a
            // credential the agent can read for nothing. Refusing the pair
            // makes the operator say which of the two they actually meant,
            // rather than quietly forwarding a secret that never works.
            if !candidate.env.is_empty() && effective_network(&candidate) == "none" {
                println!(
                    "Error: --env {} with no network. The credential would reach the agent \
                     and reach nothing else.",
                    candidate.env.join(", ")
                );
                println!("Either drop the --env, or say --network bridge and accept that the");
                println!("agent can then reach the whole network with that credential.");
                return CommandOutcome::refused();
            }
            db.sandbox = candidate;
            println!("Sandbox image: {}", db.sandbox.image);
            println!("Confinement:   {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags:   {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            println!("\nThe image must contain the agent CLI. See docker/agent.Dockerfile");
            println!("for a reference image; you are expected to supply your own.");
            CommandOutcome::changed()
        }

        SandboxCommands::Show { workdir } => {
            if !db.sandbox.is_configured() {
                println!("No sandbox configured. Agents refuse to run without --no-sandbox.");
                println!("Set one up: workctl sandbox set --image <image-with-the-agent-cli>");
                return CommandOutcome::ok();
            }
            println!("Image:       {}", db.sandbox.image);
            println!("Confinement: {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags: {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            println!(
                "Git:         the shared git directory is never mounted; the container gets a \
                 copy, and what it commits is fetched back as a verified pack."
            );
            if let Some(dir) = workdir {
                match docker_wrapper(&db.sandbox, &dir) {
                    Ok(argv) => println!("\nFor {}:\n  {}", dir.display(), argv.join(" ")),
                    Err(e) => println!("\nCannot expand for {}: {}", dir.display(), e),
                }
            }
            CommandOutcome::ok()
        }

        SandboxCommands::Clear => {
            db.sandbox = forge_core::SandboxConfig::default();
            println!("Sandbox cleared. Agents now refuse to run without --no-sandbox.");
            CommandOutcome::changed()
        }
    }
}

fn execute_supervisor(db_path: &Path, command: SupervisorCommands) -> CommandOutcome {
    let pid_path = pid_file_path(db_path);
    let pids = read_pid_file(&pid_path);

    match command {
        SupervisorCommands::Status => {
            match pids {
                None => println!("No supervisor running (no {}).", pid_path.display()),
                Some(pids)
                    if !process_matches(pids.supervisor, pids.supervisor_started.as_deref()) =>
                {
                    if process_alive(pids.supervisor) {
                        println!(
                            "No supervisor running: pid {} is alive but is not the process that \
                             was recorded (a stale record, reused after that supervisor exited) \
                             — removing.",
                            pids.supervisor
                        );
                    } else {
                        println!("No supervisor running.");
                        println!(
                            "Stale PID file at {} (pid {} is gone) — removing.",
                            pid_path.display(),
                            pids.supervisor
                        );
                    }
                    let _ = std::fs::remove_file(&pid_path);
                }
                Some(pids) => {
                    println!("Supervisor running (pid {}).", pids.supervisor);
                    match pids.vendor {
                        // Only reachable from a PID file an older `workctl`
                        // wrote, before `workctl-continuous-loop`: the
                        // current `run_continuous` never records a separate
                        // vendor child, since agent and forge subprocesses
                        // are ordinary calls this process makes and waits on
                        // directly rather than a single long-lived child
                        // worth tracking.
                        Some(vendor) if process_matches(vendor, pids.vendor_started.as_deref()) => {
                            println!("Forge running (pid {}) — from an older PID file.", vendor)
                        }
                        Some(vendor) => println!(
                            "Forge not running (pid {} exited, or was reused by another process) \
                             — from an older PID file.",
                            vendor
                        ),
                        None => println!(
                            "Agents and forge calls run as direct subprocesses of the \
                             supervisor; no separate child is tracked."
                        ),
                    }
                }
            }
            CommandOutcome::ok()
        }

        SupervisorCommands::Stop => {
            let Some(pids) = pids else {
                println!("No supervisor running (no {}).", pid_path.display());
                return CommandOutcome::ok();
            };
            if !process_matches(pids.supervisor, pids.supervisor_started.as_deref()) {
                if process_alive(pids.supervisor) {
                    println!(
                        "Not stopping: pid {} is alive but is not the supervisor that was \
                         recorded — refusing to signal an unrelated process. Removing the stale \
                         PID file.",
                        pids.supervisor
                    );
                } else {
                    println!("No supervisor running; removing stale PID file.");
                }
                let _ = std::fs::remove_file(&pid_path);
                return CommandOutcome::ok();
            }
            // Stop the forge first so killing the supervisor cannot orphan it.
            // Its whole process group, not just its own pid: forge-supervisor
            // spawns it into a new group specifically so a CI command it
            // shelled out to gets reaped too, rather than left running.
            if let Some(vendor) = pids.vendor {
                if process_matches(vendor, pids.vendor_started.as_deref())
                    && terminate_group(vendor)
                {
                    println!(
                        "Sent SIGTERM to forge (pid {}) and its process group.",
                        vendor
                    );
                } else if process_alive(vendor) {
                    println!(
                        "Not signaling forge pid {}: alive but not the process that was \
                         recorded.",
                        vendor
                    );
                }
            }
            if terminate(pids.supervisor) {
                println!("Sent SIGTERM to supervisor (pid {}).", pids.supervisor);
            } else {
                println!("Failed to signal supervisor (pid {}).", pids.supervisor);
            }
            CommandOutcome::failed()
        }
    }
}
