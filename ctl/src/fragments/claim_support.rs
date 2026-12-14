// Caller identity and claim helpers. Included by `src/lib.rs`, which stays under the navigation
// ceiling in tests/source_layout.rs. Moved out unchanged.

/// The identity a command acts under, given whatever `run` resolved.
///
/// `run` resolves one for every real invocation — `caller_identity`, whose
/// `id` it hands on as `Some(..)` to `execute_command` and `run_shell` alike —
/// so nothing that reaches a terminal arrives here with `None`. The `None` arm
/// is for the unit tests below, which call `execute_command` directly; it is
/// here so that they cannot each answer "no identity" differently from the way
/// the binary does.
///
/// What an absent identity resolves to is this process's own generated name and
/// never a shared literal, which is §7's point: the old `unidentified` fallback
/// made every anonymous caller one caller, so a second session was handed the
/// feature the first had claimed and the lease check was defeated without
/// anybody having done anything wrong. A per-process name cannot collide with
/// another process's.
pub fn caller_of(agent: Option<&str>) -> &str {
    match agent {
        Some(id) => id,
        None => forge_core::node::process_generated_name(),
    }
}

/// Record `caller` as holding `feature_id`, refreshing the lease. Advances
/// status to `in-progress` only if the feature hasn't started yet —
/// reclaiming an already-`coded`-or-further feature to resume it must not
/// regress it back to square one.
/// Returns the claim it displaced, when that was somebody else's — so the
/// caller can say so. An agent that silently inherits an expired claim has no
/// way to know it is resuming part-finished work rather than starting clean,
/// and `claim_feature` deliberately does not reset the status it finds, so
/// that half-done state is exactly what it gets.
pub fn claim_feature(
    db: &mut Database,
    feature_id: &str,
    caller: &str,
    now: u64,
) -> Option<ClaimState> {
    let mut displaced = None;
    if let Some(f) = db.get_feature_mut(feature_id) {
        let prior = claim_state(f, now);
        if prior.holder().is_some_and(|by| by != caller) {
            displaced = Some(prior);
        }
        f.stamp_claim(caller, now, None);
        if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
            f.status = FeatureStatus::InProgress;
        }
    }
    displaced
}

/// What `select-next --claim`, `select-batch --claim` and `claim` print on
/// taking a feature, including the takeover note when one is owed.
pub fn print_claim_taken(id: &str, caller: &str, displaced: Option<ClaimState>) {
    println!("Claimed {} for {}", id, caller);
    match displaced {
        Some(ClaimState::Expired { by, secs_ago }) => println!(
            "  Took over an expired claim from {} (lease ran out {} ago) \u{2014} this work may be part-finished; read its branch and status before starting.",
            by,
            human_duration(secs_ago)
        ),
        Some(ClaimState::Released { by }) => {
            println!("  Reclaimed from {}, whose claim was already released.", by)
        }
        _ => {}
    }
}

/// What both refusals say about the claim standing in the caller's way: who
/// holds it, and whether waiting for it is realistic.
///
/// One function rather than a copy in each arm, for the reason `claim_line`
/// was extracted for — two copies of the same sentence are two sentences that
/// will eventually disagree about the same feature. The lease left is read off
/// the state rather than defaulted, so there is no arm in which this prints a
/// duration it has not actually computed: `0s left` and `4h left` call for
/// opposite decisions from the operator reading them.
/// True when an agent id's name half is a generated nonce rather than
/// something a person or config chose — the `anon-` prefix
/// `node::caller_identity` mints for a caller that named itself nothing.
/// Checked on the name half only, via `rsplit` on the separator, so it reads
/// both the keyed form (`<node-id>/anon-…`) and the no-key form (`anon-…`)
/// the same way; grepped from `node::GENERATED_NAME_PREFIX` rather than
/// spelled out here a second time.
fn is_generated_name(id: &str) -> bool {
    id.rsplit(forge_core::node::AGENT_ID_SEPARATOR)
        .next()
        .is_some_and(|name| name.starts_with(forge_core::node::GENERATED_NAME_PREFIX))
}

fn print_live_claim(id: &str, state: &ClaimState) {
    if let (ClaimState::Held { by, secs_held }, Some(left)) = (state, state.secs_remaining()) {
        println!(
            "{} is claimed by {} ({} ago) \u{2014} {} of the lease still to run.",
            id,
            by,
            human_duration(*secs_held),
            human_duration(left)
        );
    }
}
