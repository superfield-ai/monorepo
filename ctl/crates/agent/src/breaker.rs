//! Failure classes and a provider-scoped circuit breaker for vendor calls.
//!
//! One unavailable vendor must not stall every feature. The breaker here is
//! keyed by vendor id (the provider, in this codebase's model: a registered
//! vendor is one CLI against one account), so a feature whose policy lists a
//! second vendor keeps moving while the first one is open. The breaker is
//! pure state — no clock, no sleeping, no I/O — so `workctl` can persist it
//! beside its other sidecar stores and the tests can drive it with a fake
//! clock.
//!
//! Three kinds of failure are deliberately kept apart, because they want
//! three different responses:
//!
//! - **transient** (transport, rate limit, outage, timeout): back off with
//!   bounded jitter, and fail over to the next eligible vendor once the
//!   configured threshold of consecutive failures opens the breaker;
//! - **invalid model response** (not the JSON the step asked for, an empty
//!   reply): retry the prompt on the same vendor a bounded number of times,
//!   then fail over — the vendor is up, the model just answered badly;
//! - **engineering failure** (the binary is missing, the working directory
//!   does not exist, the sandbox wrapper is broken): not a vendor problem at
//!   all, so no failover — another vendor would hit the identical wall and
//!   the only fix is a human's.

use std::collections::HashMap;
use std::time::Duration;

/// Why one vendor call did not yield a usable reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// Connection reset, DNS, TLS, a 5xx with no body — the provider could
    /// not be reached or did not answer.
    Transport,
    /// The provider answered with a rate limit (429, "too many requests",
    /// "overloaded").
    RateLimit,
    /// The provider says it is down (503, "service unavailable", "outage").
    Outage,
    /// The call exceeded its deadline and was killed. Treated as transient
    /// for failover, and specially for exactly-once: whatever the model did
    /// before the kill may or may not have happened.
    Timeout,
    /// The vendor ran and exited cleanly but what came back is not a reply
    /// the step can use.
    InvalidResponse,
    /// This vendor/model cannot serve the request at all (unknown model,
    /// unsupported capability). Fail over at once; retrying is pointless.
    Incompatible,
    /// The account or the policy's cost ceiling is spent. Fail over at once.
    CostExhausted,
    /// Not the vendor's fault: a missing binary, a broken sandbox, a missing
    /// working directory. No retry, no failover.
    Engineering,
}

impl FailureClass {
    /// Stable short name, for records and messages.
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::Transport => "transport",
            FailureClass::RateLimit => "rate-limit",
            FailureClass::Outage => "outage",
            FailureClass::Timeout => "timeout",
            FailureClass::InvalidResponse => "invalid-response",
            FailureClass::Incompatible => "incompatible",
            FailureClass::CostExhausted => "cost-exhausted",
            FailureClass::Engineering => "engineering",
        }
    }

    /// Parse the name `as_str` produces (records are read back by later
    /// builds, so the mapping is spelled out rather than derived).
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "transport" => FailureClass::Transport,
            "rate-limit" => FailureClass::RateLimit,
            "outage" => FailureClass::Outage,
            "timeout" => FailureClass::Timeout,
            "invalid-response" => FailureClass::InvalidResponse,
            "incompatible" => FailureClass::Incompatible,
            "cost-exhausted" => FailureClass::CostExhausted,
            "engineering" => FailureClass::Engineering,
            _ => return None,
        })
    }

    /// Transport-shaped: back off, count toward the breaker, fail over past
    /// the threshold.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            FailureClass::Transport
                | FailureClass::RateLimit
                | FailureClass::Outage
                | FailureClass::Timeout
        )
    }

    /// Fail over to the next vendor without retrying this one.
    pub fn fails_over_immediately(self) -> bool {
        matches!(
            self,
            FailureClass::Incompatible | FailureClass::CostExhausted
        )
    }
}

/// Phrase [`crate::invoke`] puts at the front of a failure detail when the
/// vendor's own reply proves its request never left the machine — claude's
/// `-p --output-format json` envelope reporting `duration_api_ms` 0.
///
/// The classifier reads text, so this is how the one fact no wording carries
/// reaches it. Both sides share the constant so they cannot drift, and
/// `vendor_error_detail_says_the_api_was_never_reached` in `lib.rs` holds the
/// seam together.
pub const API_NEVER_REACHED: &str = "the API was never reached";

/// Map the text of an `Err` from [`crate::invoke`] (or a vendor's in-band
/// error) to a failure class. Text-shaped on purpose: every agent CLI reports
/// its failures as prose on stderr or in a JSON `result`, and the words
/// below are the ones those CLIs actually use. Anything unrecognized is
/// `Transport`: the vendor exited non-zero for a reason this harness cannot
/// name, which is the case failover exists for — a second vendor may well
/// not share it, and the breaker bounds how long the first is retried.
///
/// The caller is expected to pass the vendor's *own* error message, not its
/// whole JSON envelope: [`crate::vendor_error_reply`] narrows a reply to its
/// `result`/`error`/`api_error_status` before this is asked to name it.
pub fn classify_error(message: &str) -> FailureClass {
    let lower = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    // HTTP status codes are matched as whole tokens, never as bare
    // substrings. On 22 October 2026 the `402f` inside the claude session id
    // `2883555c-4a9f-402f-…` read as a 402, which classified a sandbox with
    // no egress as cost-exhausted, opened the claude breaker for an hour and
    // parked twelve features. Any three-digit run in an id, a version, a
    // duration or a token count is the same trap.
    let has_status = |codes: &[&str]| codes.iter().any(|c| contains_token(&lower, c));
    if has(&[
        "failed to spawn",
        "working directory does not exist",
        "no such file or directory",
        "permission denied",
        "{cmd}",
        "failed to open vendor",
        "failed to write prompt",
        "failed to poll vendor",
        "cannot stop sandbox container",
        "cannot verify sandbox container",
        "may still be running after its client exited",
    ]) {
        return FailureClass::Engineering;
    }
    // The vendor answered and its own envelope says nothing ever left the
    // machine. Whatever words it used, such a reply carries no fact about
    // the account or the provider, so it must not be read as one.
    if lower.contains(&API_NEVER_REACHED.to_ascii_lowercase()) {
        return FailureClass::Transport;
    }
    if has(&[
        "credit balance",
        "insufficient credits",
        "insufficient_quota",
        "billing",
        "budget exhausted",
        "cost ceiling",
        "payment required",
    ]) || has_status(&["402"])
    {
        return FailureClass::CostExhausted;
    }
    if has(&[
        "not a valid model",
        "unknown model",
        "model not found",
        "unsupported model",
        "does not support",
        "no such model",
        "not_found_error",
        "incompatible",
    ]) || (lower.contains("model") && lower.contains("not found"))
    {
        return FailureClass::Incompatible;
    }
    if has(&[
        "rate limit",
        "rate-limit",
        "rate_limit",
        "too many requests",
        "overloaded",
    ]) || has_status(&["429"])
    {
        return FailureClass::RateLimit;
    }
    if has(&[
        "service unavailable",
        "outage",
        "temporarily unavailable",
        "bad gateway",
    ]) || has_status(&["503", "502", "504"])
    {
        return FailureClass::Outage;
    }
    if has(&[
        "not valid json",
        "has no field",
        "empty reply",
        "malformed",
        "could not parse the reply",
    ]) {
        return FailureClass::InvalidResponse;
    }
    if has(&["timed out", "timeout", "deadline"]) {
        return FailureClass::Timeout;
    }
    FailureClass::Transport
}

/// Whether `haystack` contains `token` standing on its own.
///
/// A three-digit status code is only a status code when nothing runs into
/// it. `402` inside the session id `2883555c-4a9f-402f-9b1f-…`, inside
/// `claude-402`, inside `4029`, or inside the number `0.402` is not one; the
/// `402` in `API Error: 402 {…}`, `(402)` or `status=402` is. So the
/// character on each side must be neither alphanumeric nor one of the id
/// joiners `-` and `_`, and a `.` separates only when it is not sitting
/// between digits — `returned 503.` ends a sentence, `1.5031` is one number.
///
/// `token` is expected to be ASCII (the callers pass digit strings), which is
/// what lets the scan step one byte past a match.
fn contains_token(haystack: &str, token: &str) -> bool {
    debug_assert!(token.is_ascii() && !token.is_empty());
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(token) {
        let start = from + offset;
        let end = start + token.len();
        if separates_before(haystack, start) && separates_after(haystack, end) {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Whether the text before byte `start` lets a token start there.
fn separates_before(text: &str, start: usize) -> bool {
    let mut back = text[..start].chars().rev();
    match back.next() {
        None => true,
        Some('.') => !back.next().is_some_and(|c| c.is_ascii_digit()),
        Some(c) => !c.is_alphanumeric() && c != '-' && c != '_',
    }
}

/// Whether the text from byte `end` lets a token end there.
fn separates_after(text: &str, end: usize) -> bool {
    let mut ahead = text[end..].chars();
    match ahead.next() {
        None => true,
        Some('.') => !ahead.next().is_some_and(|c| c.is_ascii_digit()),
        Some(c) => !c.is_alphanumeric() && c != '-' && c != '_',
    }
}

/// How the breaker opens and recovers. One per policy, shared by every
/// vendor in it; the *state* is per vendor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BreakerPolicy {
    /// Consecutive transient failures that open a vendor's breaker and move
    /// the attempt to the next vendor.
    pub failover_after: u32,
    /// First backoff between transient retries on one vendor, in seconds.
    pub backoff_base_secs: u64,
    /// Ceiling on that backoff.
    pub backoff_cap_secs: u64,
    /// How long an opened breaker stays open before the vendor is eligible
    /// again. Scales with how many times in a row it has opened, capped at
    /// `open_cap_secs`.
    pub open_secs: u64,
    pub open_cap_secs: u64,
}

impl Default for BreakerPolicy {
    fn default() -> Self {
        BreakerPolicy {
            failover_after: 3,
            backoff_base_secs: 2,
            backoff_cap_secs: 60,
            open_secs: 300,
            open_cap_secs: 3_600,
        }
    }
}

/// One vendor's breaker state. Plain data so it can be persisted as-is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BreakerState {
    /// Transient failures since the last success.
    pub consecutive_failures: u32,
    /// How many times in a row the breaker opened without a success in
    /// between; drives the open duration.
    pub consecutive_opens: u32,
    /// Epoch seconds until which this vendor is not eligible. `0` = closed.
    pub open_until: u64,
    /// Cumulative spend attributed to this vendor, for the policy's cost
    /// ceiling. In USD, as the vendors report it.
    pub spent_usd: f64,
    /// Last failure class seen, for operators and the parked record.
    pub last_failure: Option<FailureClass>,
}

/// The provider-scoped breaker: one [`BreakerState`] per vendor id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CircuitBreaker {
    pub states: HashMap<String, BreakerState>,
}

impl CircuitBreaker {
    pub fn state(&self, vendor_id: &str) -> BreakerState {
        self.states.get(vendor_id).cloned().unwrap_or_default()
    }

    /// Whether `vendor_id` is open (ineligible) at `now`.
    pub fn is_open(&self, vendor_id: &str, now: u64) -> bool {
        self.states
            .get(vendor_id)
            .is_some_and(|s| s.open_until > now)
    }

    pub fn spent_usd(&self, vendor_id: &str) -> f64 {
        self.states
            .get(vendor_id)
            .map(|s| s.spent_usd)
            .unwrap_or(0.0)
    }

    /// A reply came back: the vendor is healthy, close the breaker and add
    /// the spend.
    pub fn record_success(&mut self, vendor_id: &str, cost_usd: f64) {
        let state = self.states.entry(vendor_id.to_string()).or_default();
        state.consecutive_failures = 0;
        state.consecutive_opens = 0;
        state.open_until = 0;
        state.last_failure = None;
        state.spent_usd += cost_usd.max(0.0);
    }

    /// A transient failure. Returns `true` when this one opened the breaker,
    /// which is the caller's cue to fail over.
    pub fn record_failure(
        &mut self,
        vendor_id: &str,
        class: FailureClass,
        now: u64,
        policy: &BreakerPolicy,
    ) -> bool {
        let state = self.states.entry(vendor_id.to_string()).or_default();
        state.last_failure = Some(class);
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if state.consecutive_failures < policy.failover_after.max(1) {
            return false;
        }
        state.consecutive_failures = 0;
        state.consecutive_opens = state.consecutive_opens.saturating_add(1);
        let shift = state.consecutive_opens.saturating_sub(1).min(63);
        let open_for = policy
            .open_secs
            .max(1)
            .saturating_mul(1u64 << shift)
            .min(policy.open_cap_secs.max(policy.open_secs.max(1)));
        let jitter = jitter_within(vendor_id, state.consecutive_opens, open_for / 4);
        state.open_until = now.saturating_add(open_for.saturating_sub(jitter));
        true
    }

    /// Open the breaker outright, for a class that makes further calls
    /// pointless until something outside this process changes (cost
    /// exhausted, incompatible). Opens for the policy's cap so the vendor is
    /// still probed again eventually — nothing here means "never".
    pub fn open_until_cap(
        &mut self,
        vendor_id: &str,
        class: FailureClass,
        now: u64,
        policy: &BreakerPolicy,
    ) {
        let state = self.states.entry(vendor_id.to_string()).or_default();
        state.last_failure = Some(class);
        state.consecutive_failures = 0;
        state.consecutive_opens = state.consecutive_opens.saturating_add(1);
        state.open_until = now.saturating_add(policy.open_cap_secs.max(policy.open_secs.max(1)));
    }

    /// Delay before the next transient retry on `vendor_id`: exponential in
    /// the consecutive-failure count, capped, with deterministic jitter in
    /// `[delay/2, delay]`. Jitter is hashed from the vendor and attempt rather
    /// than drawn from a RNG so a persisted breaker behaves the same from
    /// every process and every test — its job is to de-synchronize many
    /// callers from one another, which a per-key hash does.
    pub fn backoff_delay(&self, vendor_id: &str, policy: &BreakerPolicy) -> Duration {
        let failures = self.state(vendor_id).consecutive_failures.max(1);
        let shift = failures.saturating_sub(1).min(63);
        let full = policy
            .backoff_base_secs
            .saturating_mul(1u64 << shift)
            .min(policy.backoff_cap_secs.max(policy.backoff_base_secs));
        let jitter = jitter_within(vendor_id, failures, full / 2);
        Duration::from_secs(full.saturating_sub(jitter))
    }

    /// The earliest time any of `vendor_ids` becomes eligible again, or
    /// `None` when at least one is eligible right now.
    pub fn next_eligible_at(&self, vendor_ids: &[&str], now: u64) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        for id in vendor_ids {
            if !self.is_open(id, now) {
                return None;
            }
            let until = self.state(id).open_until;
            earliest = Some(earliest.map_or(until, |e| e.min(until)));
        }
        earliest
    }
}

/// Deterministic jitter in `[0, span]` from a vendor id and a counter.
fn jitter_within(vendor_id: &str, counter: u32, span: u64) -> u64 {
    if span == 0 {
        return 0;
    }
    fnv1a(&[vendor_id, &counter.to_string()]) % (span + 1)
}

/// FNV-1a over length-prefixed parts, as hex. The same construction
/// `workctl`'s parking store uses, for the same reason: it is stable across
/// Rust versions, which `DefaultHasher` explicitly is not, and these digests
/// are written to disk and read back by later builds.
pub fn digest(parts: &[&str]) -> String {
    format!("{:016x}", fnv1a(parts))
}

fn fnv1a(parts: &[&str]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for part in parts {
        feed(&(part.len() as u64).to_le_bytes());
        feed(part.as_bytes());
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_classes_round_trip_their_names() {
        for class in [
            FailureClass::Transport,
            FailureClass::RateLimit,
            FailureClass::Outage,
            FailureClass::Timeout,
            FailureClass::InvalidResponse,
            FailureClass::Incompatible,
            FailureClass::CostExhausted,
            FailureClass::Engineering,
        ] {
            assert_eq!(FailureClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(FailureClass::parse("nope"), None);
    }

    #[test]
    fn error_text_classifies_by_cause() {
        assert_eq!(
            classify_error("failed to spawn claude: No such file"),
            FailureClass::Engineering
        );
        assert_eq!(
            classify_error("working directory does not exist: /x"),
            FailureClass::Engineering
        );
        assert_eq!(
            classify_error("cannot stop sandbox container workctl-agent-1: daemon unavailable"),
            FailureClass::Engineering
        );
        assert_eq!(
            classify_error("vendor claude exited with 1: 429 Too Many Requests"),
            FailureClass::RateLimit
        );
        assert_eq!(
            classify_error("API overloaded, try later"),
            FailureClass::RateLimit
        );
        assert_eq!(
            classify_error("503 Service Unavailable"),
            FailureClass::Outage
        );
        assert_eq!(
            classify_error("vendor output was not valid JSON: eof"),
            FailureClass::InvalidResponse
        );
        assert_eq!(
            classify_error("vendor JSON has no field \"result\""),
            FailureClass::InvalidResponse
        );
        assert_eq!(
            classify_error("Credit balance too low"),
            FailureClass::CostExhausted
        );
        assert_eq!(
            classify_error("model claude-9 not found"),
            FailureClass::Incompatible
        );
        assert_eq!(
            classify_error("vendor timed out after 30s"),
            FailureClass::Timeout
        );
        assert_eq!(
            classify_error("connection reset by peer"),
            FailureClass::Transport
        );
    }

    /// The 22 October 2026 defect, in one assertion per shape: a status code
    /// is only a status code when it stands alone. Restore bare-substring
    /// matching and every negative case here flips.
    #[test]
    fn status_codes_are_matched_only_as_whole_tokens() {
        // Negatives: ids, versions, durations, counts, and the exact session
        // id from the incident.
        for text in [
            "session 2883555c-4a9f-402f-9b1f-5029e4c3b503 ended",
            "resumed session a9f-429-9b1f",
            "claude-402 is not a model",
            "4029 input tokens",
            "cost was 0.402 usd",
            "duration 1.5031 seconds",
            "ran for 4290ms",
            "x503y",
        ] {
            assert_eq!(
                classify_error(text),
                FailureClass::Transport,
                "{text:?} carries no status code"
            );
        }
        // Positives: the same digits, standing on their own.
        assert_eq!(
            classify_error("API Error: 402 {\"type\":\"error\"}"),
            FailureClass::CostExhausted
        );
        assert_eq!(classify_error("got (429) back"), FailureClass::RateLimit);
        assert_eq!(
            classify_error("the gateway returned 503."),
            FailureClass::Outage
        );
        assert_eq!(classify_error("status=504"), FailureClass::Outage);
    }

    /// A reply whose own envelope says nothing left the machine is transport,
    /// whatever else its text says — there is no account fact in it.
    #[test]
    fn a_reply_that_never_reached_the_api_is_transport() {
        let detail = format!(
            "vendor claude exited with 1: {API_NEVER_REACHED} (duration_api_ms 0): \
             API Error: 429 rate limit"
        );
        assert_eq!(classify_error(&detail), FailureClass::Transport);
        assert_eq!(
            classify_error(&format!("{API_NEVER_REACHED}: credit balance too low")),
            FailureClass::Transport
        );
    }

    #[test]
    fn engineering_outranks_everything_else_in_one_message() {
        // A broken sandbox that also mentions a 429 in its stderr is still
        // ours to fix, not the vendor's.
        assert_eq!(
            classify_error("failed to spawn bwrap (last error: 429)"),
            FailureClass::Engineering
        );
    }

    #[test]
    fn breaker_opens_after_the_configured_threshold_and_isolates_the_vendor() {
        let policy = BreakerPolicy {
            failover_after: 2,
            ..BreakerPolicy::default()
        };
        let mut b = CircuitBreaker::default();
        assert!(!b.record_failure("a", FailureClass::Transport, 100, &policy));
        assert!(!b.is_open("a", 100));
        assert!(b.record_failure("a", FailureClass::Transport, 101, &policy));
        assert!(b.is_open("a", 101));
        assert!(!b.is_open("b", 101), "the breaker is scoped to vendor a");
        assert!(b.state("a").open_until > 101);
        assert!(!b.is_open("a", b.state("a").open_until));
    }

    #[test]
    fn success_closes_the_breaker_and_counts_spend() {
        let policy = BreakerPolicy::default();
        let mut b = CircuitBreaker::default();
        for _ in 0..3 {
            b.record_failure("a", FailureClass::Outage, 10, &policy);
        }
        assert!(b.is_open("a", 10));
        b.record_success("a", 0.25);
        assert!(!b.is_open("a", 10));
        assert_eq!(b.state("a").consecutive_failures, 0);
        assert!((b.spent_usd("a") - 0.25).abs() < 1e-9);
    }

    #[test]
    fn repeated_opens_grow_the_open_window_up_to_the_cap() {
        let policy = BreakerPolicy {
            failover_after: 1,
            open_secs: 10,
            open_cap_secs: 25,
            ..BreakerPolicy::default()
        };
        let mut b = CircuitBreaker::default();
        b.record_failure("a", FailureClass::Transport, 0, &policy);
        let first = b.state("a").open_until;
        b.record_failure("a", FailureClass::Transport, 0, &policy);
        let second = b.state("a").open_until;
        b.record_failure("a", FailureClass::Transport, 0, &policy);
        let third = b.state("a").open_until;
        // Each is within [window - window/4, window] of its nominal window.
        assert!((8..=10).contains(&first), "{first}");
        assert!((15..=20).contains(&second), "{second}");
        assert!((19..=25).contains(&third), "{third}");
    }

    #[test]
    fn backoff_is_bounded_jittered_and_deterministic() {
        let policy = BreakerPolicy {
            failover_after: 10,
            backoff_base_secs: 4,
            backoff_cap_secs: 16,
            ..BreakerPolicy::default()
        };
        let mut b = CircuitBreaker::default();
        let mut last = 0;
        for n in 1..=6u32 {
            b.record_failure("a", FailureClass::Transport, 0, &policy);
            let delay = b.backoff_delay("a", &policy).as_secs();
            let nominal = (4u64 << (n - 1)).min(16);
            assert!(
                delay >= nominal / 2 && delay <= nominal,
                "attempt {n}: {delay} vs {nominal}"
            );
            assert_eq!(
                delay,
                b.backoff_delay("a", &policy).as_secs(),
                "same inputs, same jitter"
            );
            last = delay;
        }
        assert!(last <= 16);
    }

    #[test]
    fn next_eligible_is_none_while_any_vendor_is_closed_and_earliest_otherwise() {
        let policy = BreakerPolicy {
            failover_after: 1,
            open_secs: 100,
            open_cap_secs: 100,
            ..BreakerPolicy::default()
        };
        let mut b = CircuitBreaker::default();
        b.record_failure("a", FailureClass::Transport, 0, &policy);
        assert_eq!(b.next_eligible_at(&["a", "b"], 1), None);
        b.record_failure("b", FailureClass::Transport, 50, &policy);
        let next = b.next_eligible_at(&["a", "b"], 51).expect("both open");
        assert_eq!(next, b.state("a").open_until.min(b.state("b").open_until));
        assert!(next <= 100);
    }

    #[test]
    fn open_until_cap_keeps_a_spent_vendor_out_but_not_forever() {
        let policy = BreakerPolicy {
            open_secs: 10,
            open_cap_secs: 40,
            ..BreakerPolicy::default()
        };
        let mut b = CircuitBreaker::default();
        b.open_until_cap("a", FailureClass::CostExhausted, 5, &policy);
        assert!(b.is_open("a", 44));
        assert!(!b.is_open("a", 45));
        assert_eq!(b.state("a").last_failure, Some(FailureClass::CostExhausted));
    }

    #[test]
    fn digest_is_length_prefixed() {
        assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
        assert_eq!(digest(&["x"]), digest(&["x"]));
    }
}
