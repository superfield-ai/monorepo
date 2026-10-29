// --- `workctl run`: refusal classification, parking and candidate admission ---

/// Map a refusal's text to a typed [`ParkReason`]. Text-shaped on purpose:
/// the refusals this loop sees arrive as strings from `merge_feature`'s
/// two-check contract and from the forge's stderr, and the exit codes they
/// embed (`exit 3` is `EXIT_CAPABILITY`) are the most reliable signal in
/// them. Anything unrecognized is `Unknown`, which parks under the slow
/// probe — never a tight retry.
fn classify_refusal(reason: &str) -> ParkReason {
    let lower = reason.to_ascii_lowercase();
    let capability_exit = format!("exit {}:", forge_core::exit::EXIT_CAPABILITY);
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    // Vendor exhaustion first: its message names the vendor *policy*, which
    // must not read as a flowd policy denial.
    // `429` only as a word of its own: refusals quote commit lists, and a
    // short sha such as `57429d3` must not read as an HTTP status.
    let status_429 = lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "429");
    if status_429 || has(&["quota", "rate limit", "rate-limit", "exhausted the vendor", "vendor exhausted"]) {
        ParkReason::VendorExhausted
    } else if lower.contains(&capability_exit) || has(&["capabilit", "policy", "denied", "not granted", "no grant"]) {
        ParkReason::PolicyDenied
    } else if has(&["no longer in the plan", "invalid spec", "spec is", "is a draft", "draft feature"]) {
        ParkReason::InvalidSpec
    } else if has(&["not runnable", "could not run", "taken by another", "busy", "holding it"]) {
        ParkReason::Busy
    } else {
        ParkReason::Unknown
    }
}

/// A stable digest of everything about a feature's *spec* that an operator
/// would edit to fix an `InvalidSpec` refusal. Changing any of it changes the
/// fingerprint, which resumes the parked feature at once.
fn spec_revision(feature: &Feature) -> String {
    parking_store::fingerprint(&[
        &feature.problem,
        &feature.acceptance_criteria.join("\n"),
        &feature.test_plan.join("\n"),
        &feature.agent_handoff,
        &feature.expected_touchpoints.join("\n"),
        &feature.dependencies.join("\n"),
        &feature.draft.to_string(),
    ])
}

/// The observable inputs a `Spin` is stuck on: the same fields `progress_of`
/// compares, plus the spec. If none of these moved, re-running the agent
/// round is expected to spin identically.
fn inputs_revision(feature: &Feature) -> String {
    parking_store::fingerprint(&[
        &spec_revision(feature),
        &feature.status.to_string(),
        feature.branch_sha.as_deref().unwrap_or(""),
        &feature.ci_checks_green.to_string(),
        &feature.review_verdict.to_string(),
        &feature.mergeable.to_string(),
        &feature.branch_behind.to_string(),
    ])
}

/// The causal fingerprint of one refusal, per reason. `detail` is the
/// refusal text for the reasons whose cause lives outside anything this
/// harness can read (a flowd policy, a vendor's quota): for those a changed
/// *message* is the only locally visible revision, and the slow probe covers
/// the rest. For `InvalidSpec` and `Spin`/`Unknown` the inputs are the
/// feature's own fields, which this loop reloads every cycle.
fn refusal_fingerprint(feature: Option<&Feature>, reason: ParkReason, detail: &str) -> String {
    let id = feature.map(|f| f.id.as_str()).unwrap_or("");
    match reason {
        ParkReason::Busy | ParkReason::VendorExhausted => parking_store::fingerprint(&[id, reason.as_str()]),
        ParkReason::PolicyDenied => parking_store::fingerprint(&[id, reason.as_str(), &strip_digits(detail)]),
        ParkReason::InvalidSpec => {
            let rev = feature.map(spec_revision).unwrap_or_default();
            parking_store::fingerprint(&[id, reason.as_str(), &rev])
        }
        ParkReason::Spin | ParkReason::MergeRefused | ParkReason::Unknown => {
            let rev = feature.map(inputs_revision).unwrap_or_default();
            parking_store::fingerprint(&[id, reason.as_str(), &rev])
        }
    }
}

/// Refusal text with digits removed, so a message that embeds a pid, a
/// timestamp, or an attempt count still fingerprints as the same refusal.
fn strip_digits(text: &str) -> String {
    text.chars().filter(|c| !c.is_ascii_digit()).collect()
}

/// Everything `park_feature` needs beyond the refusal itself.
struct ParkCtx<'a> {
    db: &'a Database,
    execs: &'a ExecutionStore,
    parking: &'a ParkingStore,
    base_secs: u64,
    probe_secs: u64,
    /// Features whose durable park this process has written, as it writes
    /// them. The loop compares it against the store at the top of each cycle
    /// to see what an operator's `workctl unpark` released out of band — so a
    /// park must enter this set the moment it lands on disk, not a cycle
    /// later, or a release that arrives in between is never noticed.
    ///
    /// A park the store *refused* is deliberately absent: its only exclusion
    /// is this process's own `needs_operator` memory, and nothing should
    /// mistake a failed write for an operator's decision.
    written: &'a std::cell::RefCell<HashSet<String>>,
}

/// Durably park `feature_id` for `reason`, emitting `Parked`. Returns the
/// record's `retry_after` so a caller that cannot persist (a store error) can
/// still fall back to an in-memory exclusion of the same length.
fn park_feature(
    ctx: &ParkCtx,
    feature_id: &str,
    reason: ParkReason,
    detail: &str,
    now: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    let policy = reason.default_policy(ctx.base_secs, ctx.probe_secs);
    park_feature_with_policy(ctx, feature_id, reason, detail, now, policy, on_event)
}

/// Park `feature_id` because its runtime may still be writing. The claim is
/// kept on purpose: releasing it would let another dispatch start beside the
/// writer. Every caller that cannot confirm a stop goes through here, so the
/// refusal reads the same whether it came from this process or a restart.
fn park_unconfirmed(
    ctx: &ParkCtx,
    feature_id: &str,
    detail: &str,
    now: u64,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    park_feature(
        ctx,
        feature_id,
        ParkReason::Unknown,
        &format!("runtime termination unconfirmed, claim held: {}", detail),
        now,
        on_event,
    )
}

/// How often a feature parked for an unconfirmed runtime is probed again,
/// used on the startup path where no `ContinuousConfig` is in scope.
const STARTUP_UNCONFIRMED_PROBE: std::time::Duration = std::time::Duration::from_secs(60);

/// `park_feature` with the retry policy chosen by the caller — for a
/// `VendorExhausted` park, whose retry time is the breaker's own
/// next-eligible time rather than a reason-shaped backoff.
fn park_feature_with_policy(
    ctx: &ParkCtx,
    feature_id: &str,
    reason: ParkReason,
    detail: &str,
    now: u64,
    policy: RetryPolicy,
    on_event: &mut impl FnMut(&ContinuousEvent),
) -> u64 {
    let feature = ctx.db.features.get(feature_id);
    let fingerprint = refusal_fingerprint(feature, reason, detail);
    let exec_id = ctx
        .execs
        .get(feature_id)
        .ok()
        .flatten()
        .map(|r| r.exec_id)
        .filter(|e| !e.is_empty());
    match ctx.parking.park(
        feature_id,
        exec_id,
        reason,
        fingerprint.clone(),
        now,
        policy,
        Some(detail.to_string()),
    ) {
        Ok(record) => {
            ctx.written.borrow_mut().insert(feature_id.to_string());
            let retry_after = record.retry_after();
            on_event(&ContinuousEvent::Parked {
                id: feature_id.to_string(),
                reason,
                fingerprint,
                retry_after_secs: retry_after.saturating_sub(now),
            });
            retry_after
        }
        Err(e) => {
            eprintln!("[run] could not park {}: {}", feature_id, e);
            now.saturating_add(ctx.probe_secs.max(1))
        }
    }
}

/// Whether `feature_id`'s parked record (if any) admits it at `now`, given
/// the fingerprint its current inputs produce. `Ok(None)` means not parked.
fn parking_trigger(
    db: &Database,
    parking: &ParkingStore,
    feature_id: &str,
    now: u64,
) -> Option<(ParkedRecord, Option<ResumeTrigger>)> {
    let record = parking.get(feature_id).ok().flatten()?;
    let detail = record.evidence.clone().unwrap_or_default();
    let current = refusal_fingerprint(db.features.get(feature_id), record.reason, &detail);
    let trigger = record.resume_trigger(now, &current);
    Some((record, trigger))
}

/// Whether this run's own parking, backoff, cooldown and needs-operator
/// bookkeeping admits `id` for selection. That bookkeeping is local to this
/// process, so the plan's selectors cannot know about it.
fn candidate_admitted(
    db: &Database,
    id: &str,
    now: u64,
    needs_operator: &HashMap<String, String>,
    retry_state: &HashMap<String, RetryState>,
    execs: &ExecutionStore,
    parking: &ParkingStore,
) -> bool {
    // `workctl-parking`: a parked feature is admitted only by its own
    // resumption trigger (changed inputs, elapsed backoff, or the slow
    // probe) — never by this process having merely forgotten about it.
    // A feature that is needs-operator but somehow *not* parked (the
    // parking write failed) stays excluded for this run, as before.
    match parking_trigger(db, parking, id, now) {
        Some((_, None)) => return false,
        Some((_, Some(_))) => {}
        None if needs_operator.contains_key(id) => return false,
        None => {}
    }
    let past_backoff = match retry_state.get(id) {
        Some(state) => now >= state.retry_after,
        None => true,
    };
    // Criterion 5's durable cooldown: an abandoned attempt with real
    // progress on file is released (so `forge_core` itself considers it
    // free) but stays out of *this loop's own* selection until its
    // cooldown elapses — the durable analogue of `retry_state` above,
    // and the reason it is checked the same way, as one more exclusion
    // on top of what `ready_ordered` already offered.
    let record = execs.get(id).ok().flatten();
    let past_cooldown = record
        .as_ref()
        .and_then(|r| r.cooldown_until)
        .is_none_or(|until| now >= until);
    // `workctl-claim-execution-map`: a feature whose recorded runtime is
    // verifiably alive in some other process is that process's — never
    // offered here, whatever the claim's owner string says.
    let live_elsewhere = record
        .as_ref()
        .and_then(|r| r.runtime.as_ref())
        .is_some_and(|rt| rt.is_live_elsewhere());
    past_backoff && past_cooldown && !live_elsewhere
}

