//! An ordered vendor/model policy and the failover driver that walks it.
//!
//! A policy is what `--vendor` (and a flow's own `vendor:` field) now names:
//! an ordered list of vendor entries, each with capability requirements it
//! can serve, a cost ceiling and a retry budget. The spec is one string so it
//! fits the existing CLI/flow surface instead of a second config file:
//!
//! ```text
//! claude,opencode
//! claude@sonnet:caps=json+code;max-usd=2.5;retries=2,opencode:retries=1
//! ```
//!
//! Entry grammar: `<vendor-id>[@<model>][:<opt>=<val>[;<opt>=<val>...]]`,
//! entries separated by `,`. Options: `caps` (`+`-separated capability
//! labels; empty means "serves anything"), `max-usd` (cumulative ceiling for
//! that vendor), `retries` (attempts on that vendor before failing over).
//! Policy-wide knobs ride on a leading `!` entry: `!failover-after=2;
//! backoff=5;open=120`.
//!
//! The driver ([`run_failover`]) is generic over a [`VendorCaller`] and a set
//! of [`FailoverHooks`], so the tests here drive it with fake vendors and a
//! fake clock, and `workctl` drives it with the real `invoke` plus its durable
//! stores. Exactly-once lives in the hooks: before every call the driver
//! hands the hooks an [`InvocationRecord`] to persist, and before anything is
//! called at all it asks whether a completed record for this exact request
//! already exists — a timeout after a completed action recovers that record
//! instead of running the action again.

use crate::breaker::{digest, BreakerPolicy, CircuitBreaker, FailureClass};
use std::time::Duration;

/// One vendor in the ordered policy.
#[derive(Debug, Clone, PartialEq)]
pub struct VendorEntry {
    pub vendor_id: String,
    /// Model label, recorded for provenance. The registered vendor's own
    /// args decide what actually runs; this names the choice in records.
    pub model: Option<String>,
    /// Capability labels this entry serves. Empty means unconstrained.
    pub capabilities: Vec<String>,
    /// Cumulative USD this vendor may spend under this policy.
    pub max_usd: Option<f64>,
    /// Attempts on this vendor before failing over.
    pub retry_budget: u32,
}

impl VendorEntry {
    pub fn new(vendor_id: &str) -> Self {
        VendorEntry {
            vendor_id: vendor_id.to_string(),
            model: None,
            capabilities: Vec::new(),
            max_usd: None,
            retry_budget: DEFAULT_RETRY_BUDGET,
        }
    }

    /// Whether this entry can serve a request needing `required`.
    pub fn supports(&self, required: &[String]) -> bool {
        self.capabilities.is_empty()
            || required
                .iter()
                .all(|r| self.capabilities.iter().any(|c| c == r))
    }
}

/// Attempts per vendor when the spec names none.
pub const DEFAULT_RETRY_BUDGET: u32 = 2;

/// The ordered policy plus its breaker settings.
#[derive(Debug, Clone, PartialEq)]
pub struct VendorPolicy {
    pub entries: Vec<VendorEntry>,
    pub breaker: BreakerPolicy,
}

impl VendorPolicy {
    /// A policy of one unconstrained vendor — what every existing single
    /// `--vendor <id>` call site means.
    pub fn single(vendor_id: &str) -> Self {
        VendorPolicy {
            entries: vec![VendorEntry::new(vendor_id)],
            breaker: BreakerPolicy::default(),
        }
    }

    /// Parse the spec grammar in the module doc.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut entries = Vec::new();
        let mut breaker = BreakerPolicy::default();
        for raw in spec.split(',') {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            if let Some(knobs) = raw.strip_prefix('!') {
                for (key, value) in parse_options(knobs)? {
                    match key.as_str() {
                        "failover-after" => {
                            breaker.failover_after = parse_u64(&key, &value)? as u32
                        }
                        "backoff" => breaker.backoff_base_secs = parse_u64(&key, &value)?,
                        "backoff-cap" => breaker.backoff_cap_secs = parse_u64(&key, &value)?,
                        "open" => breaker.open_secs = parse_u64(&key, &value)?,
                        "open-cap" => breaker.open_cap_secs = parse_u64(&key, &value)?,
                        other => return Err(format!("unknown policy knob {other:?} in {raw:?}")),
                    }
                }
                continue;
            }
            let (head, opts) = match raw.split_once(':') {
                Some((h, o)) => (h, Some(o)),
                None => (raw, None),
            };
            let (id, model) = match head.split_once('@') {
                Some((i, m)) => (
                    i.trim(),
                    Some(m.trim().to_string()).filter(|m| !m.is_empty()),
                ),
                None => (head.trim(), None),
            };
            if id.is_empty() {
                return Err(format!("vendor policy entry {raw:?} has no vendor id"));
            }
            let mut entry = VendorEntry::new(id);
            entry.model = model;
            if let Some(opts) = opts {
                for (key, value) in parse_options(opts)? {
                    match key.as_str() {
                        "caps" => {
                            entry.capabilities = value
                                .split('+')
                                .map(|c| c.trim().to_string())
                                .filter(|c| !c.is_empty())
                                .collect()
                        }
                        "max-usd" => {
                            let usd: f64 = value.parse().map_err(|_| {
                                format!("max-usd={value:?} is not a number in {raw:?}")
                            })?;
                            if usd.is_nan() || usd < 0.0 {
                                return Err(format!("max-usd must be >= 0 in {raw:?}"));
                            }
                            entry.max_usd = Some(usd);
                        }
                        "retries" => entry.retry_budget = (parse_u64(&key, &value)? as u32).max(1),
                        other => return Err(format!("unknown vendor option {other:?} in {raw:?}")),
                    }
                }
            }
            entries.push(entry);
        }
        if entries.is_empty() {
            return Err("vendor policy names no vendor".to_string());
        }
        Ok(VendorPolicy { entries, breaker })
    }

    pub fn vendor_ids(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.vendor_id.as_str()).collect()
    }

    /// The first vendor, for messages that still say "the vendor".
    pub fn primary(&self) -> &str {
        &self.entries[0].vendor_id
    }
}

fn parse_options(text: &str) -> Result<Vec<(String, String)>, String> {
    text.split(';')
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .map(|o| {
            o.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .ok_or_else(|| format!("option {o:?} is not key=value"))
        })
        .collect()
}

fn parse_u64(key: &str, value: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| format!("{key}={value:?} is not a whole number"))
}

/// What one request to the driver is for, and the inputs its exactly-once
/// key is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverRequest {
    /// The flow execution this call belongs to.
    pub exec_id: String,
    /// The step and its ordinal in the execution (a flow can revisit a step
    /// id; the ordinal tells the visits apart).
    pub step_id: String,
    pub step_number: u32,
    /// What the vendor is asked. Digested, never stored whole.
    pub prompt: String,
    /// Capability labels the step needs (`json` for an `expect: json` step).
    pub required_capabilities: Vec<String>,
}

impl FailoverRequest {
    pub fn input_digest(&self) -> String {
        digest(&[&self.prompt])
    }

    /// The durable key a completed invocation is recovered by.
    pub fn key(&self) -> String {
        digest(&[
            &self.exec_id,
            &self.step_id,
            &self.step_number.to_string(),
            &self.input_digest(),
        ])
    }
}

/// Where one invocation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationStatus {
    /// Persisted before the call; the process may die while it is here.
    Started,
    Completed,
    Failed(FailureClass),
}

/// One completed external action attributed to an invocation: a CI run, a
/// push, a forgectl mutation, a `run:` step's command. `completed` ones are
/// never re-run by a recovery; an uncompleted one needs reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideEffectRef {
    pub kind: String,
    pub reference: String,
    pub completed: bool,
}

/// The record persisted before each model invocation and updated after it.
#[derive(Debug, Clone, PartialEq)]
pub struct InvocationRecord {
    /// The exactly-once key, from [`FailoverRequest::key`].
    pub key: String,
    /// Unique per attempt: `<key>-<attempt>`.
    pub invocation_id: String,
    pub exec_id: String,
    pub step_id: String,
    pub step_number: u32,
    pub vendor_id: String,
    pub model: Option<String>,
    /// Attempt ordinal across the whole policy walk for this key.
    pub attempt: u32,
    pub input_digest: String,
    pub status: InvocationStatus,
    /// The reply once known. Recovered instead of re-asked.
    pub output: Option<String>,
    pub cost_usd: f64,
    pub tokens: u64,
    pub side_effects: Vec<SideEffectRef>,
    /// Failure detail, for the operator.
    pub detail: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

impl InvocationRecord {
    fn started(request: &FailoverRequest, entry: &VendorEntry, attempt: u32, now: u64) -> Self {
        let key = request.key();
        InvocationRecord {
            invocation_id: format!("{key}-{attempt}"),
            key,
            exec_id: request.exec_id.clone(),
            step_id: request.step_id.clone(),
            step_number: request.step_number,
            vendor_id: entry.vendor_id.clone(),
            model: entry.model.clone(),
            attempt,
            input_digest: request.input_digest(),
            status: InvocationStatus::Started,
            output: None,
            cost_usd: 0.0,
            tokens: 0,
            side_effects: Vec::new(),
            detail: None,
            started_at: now,
            finished_at: None,
        }
    }
}

/// What a vendor call produced, as the driver sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum CallResult {
    Reply {
        reply: String,
        cost_usd: f64,
        tokens: u64,
    },
    Fault {
        class: FailureClass,
        detail: String,
    },
}

/// The one thing the driver cannot do itself: ask a vendor.
pub trait VendorCaller {
    fn call(&mut self, entry: &VendorEntry, attempt: u32, request: &FailoverRequest) -> CallResult;
}

/// Clock, sleep and durability, supplied by the embedding.
pub trait FailoverHooks {
    fn now(&self) -> u64;
    fn sleep(&mut self, duration: Duration);
    /// Persist (insert or replace by `invocation_id`) before and after each
    /// call. An error here is an engineering failure: nothing may be invoked
    /// that cannot be recorded first.
    fn persist_invocation(&mut self, record: &InvocationRecord) -> Result<(), String>;
    /// Persist the breaker after it changed. Best-effort.
    fn persist_breaker(&mut self, _breaker: &CircuitBreaker) {}
    /// A completed record for `key`, if one survived from an earlier attempt
    /// (a timeout, a restart). Recovered in place of a new call.
    fn recover_completed(&mut self, _key: &str) -> Option<InvocationRecord> {
        None
    }
}

/// How one request ended.
#[derive(Debug, Clone, PartialEq)]
pub enum FailoverOutcome {
    /// A reply, from the recorded invocation. `recovered` says it came from a
    /// persisted record rather than a fresh call.
    Replied {
        record: InvocationRecord,
        recovered: bool,
    },
    /// Every eligible vendor is open, spent, or incompatible. Park until
    /// `next_eligible_at` (epoch seconds), if any vendor will reopen at all.
    Exhausted {
        next_eligible_at: Option<u64>,
        detail: String,
    },
    /// Not a vendor problem; nothing to fail over to.
    Engineering {
        record: Option<InvocationRecord>,
        detail: String,
    },
}

/// Walk `policy` for `request`. See the module doc for the contract.
pub fn run_failover(
    policy: &VendorPolicy,
    breaker: &mut CircuitBreaker,
    caller: &mut dyn VendorCaller,
    hooks: &mut dyn FailoverHooks,
    request: &FailoverRequest,
) -> FailoverOutcome {
    let key = request.key();
    if let Some(record) = hooks.recover_completed(&key) {
        if record.status == InvocationStatus::Completed && record.output.is_some() {
            return FailoverOutcome::Replied {
                record,
                recovered: true,
            };
        }
    }

    let mut attempt: u32 = 0;
    let mut skipped: Vec<String> = Vec::new();
    for entry in &policy.entries {
        let id = entry.vendor_id.as_str();
        if !entry.supports(&request.required_capabilities) {
            skipped.push(format!(
                "{id}: lacks {}",
                request
                    .required_capabilities
                    .iter()
                    .filter(|r| !entry.capabilities.contains(r))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("+")
            ));
            continue;
        }
        let now = hooks.now();
        if breaker.is_open(id, now) {
            let state = breaker.state(id);
            skipped.push(format!(
                "{id}: breaker open for {}s ({})",
                state.open_until.saturating_sub(now),
                state.last_failure.map(|f| f.as_str()).unwrap_or("unknown")
            ));
            continue;
        }
        if let Some(ceiling) = entry.max_usd {
            if breaker.spent_usd(id) >= ceiling {
                breaker.open_until_cap(id, FailureClass::CostExhausted, now, &policy.breaker);
                hooks.persist_breaker(breaker);
                skipped.push(format!("{id}: cost ceiling {ceiling} reached"));
                continue;
            }
        }

        let mut on_vendor: u32 = 0;
        loop {
            on_vendor += 1;
            attempt += 1;
            let now = hooks.now();
            let mut record = InvocationRecord::started(request, entry, attempt, now);
            if let Err(e) = hooks.persist_invocation(&record) {
                return FailoverOutcome::Engineering {
                    record: None,
                    detail: format!(
                        "could not persist invocation {} before calling {id}: {e}",
                        record.invocation_id
                    ),
                };
            }
            match caller.call(entry, on_vendor, request) {
                CallResult::Reply {
                    reply,
                    cost_usd,
                    tokens,
                } => {
                    record.status = InvocationStatus::Completed;
                    record.output = Some(reply);
                    record.cost_usd = cost_usd;
                    record.tokens = tokens;
                    record.finished_at = Some(hooks.now());
                    breaker.record_success(id, cost_usd);
                    hooks.persist_breaker(breaker);
                    if let Err(e) = hooks.persist_invocation(&record) {
                        return FailoverOutcome::Engineering {
                            record: Some(record),
                            detail: format!("reply from {id} could not be recorded: {e}"),
                        };
                    }
                    return FailoverOutcome::Replied {
                        record,
                        recovered: false,
                    };
                }
                CallResult::Fault { class, detail } => {
                    record.status = InvocationStatus::Failed(class);
                    record.detail = Some(detail.clone());
                    record.finished_at = Some(hooks.now());
                    let _ = hooks.persist_invocation(&record);
                    if class == FailureClass::Engineering {
                        return FailoverOutcome::Engineering {
                            record: Some(record),
                            detail: format!("{id}: {detail}"),
                        };
                    }
                    if class.fails_over_immediately() {
                        breaker.open_until_cap(id, class, hooks.now(), &policy.breaker);
                        hooks.persist_breaker(breaker);
                        skipped.push(format!("{id}: {} ({detail})", class.as_str()));
                        break;
                    }
                    if class.is_transient() {
                        let opened =
                            breaker.record_failure(id, class, hooks.now(), &policy.breaker);
                        hooks.persist_breaker(breaker);
                        if opened || on_vendor >= entry.retry_budget {
                            skipped.push(format!(
                                "{id}: {} after {on_vendor} attempt(s) ({detail})",
                                class.as_str()
                            ));
                            break;
                        }
                        hooks.sleep(breaker.backoff_delay(id, &policy.breaker));
                        continue;
                    }
                    // Invalid response: the vendor is up, so no breaker
                    // penalty — a bounded prompt retry, then move on.
                    if on_vendor >= entry.retry_budget {
                        skipped.push(format!(
                            "{id}: invalid response after {on_vendor} attempt(s) ({detail})"
                        ));
                        break;
                    }
                }
            }
        }
    }

    let now = hooks.now();
    let ids = policy.vendor_ids();
    FailoverOutcome::Exhausted {
        next_eligible_at: breaker.next_eligible_at(&ids, now),
        detail: format!(
            "every vendor in the policy is exhausted: {}",
            skipped.join("; ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    // --- Parsing ---

    #[test]
    fn a_bare_id_is_a_single_unconstrained_entry() {
        let p = VendorPolicy::parse("claude").unwrap();
        assert_eq!(p, VendorPolicy::single("claude"));
        assert_eq!(p.primary(), "claude");
    }

    #[test]
    fn the_full_grammar_parses_in_order() {
        let p = VendorPolicy::parse("!failover-after=2;backoff=5, claude@sonnet:caps=json+code;max-usd=2.5;retries=3 ,opencode:retries=1").unwrap();
        assert_eq!(p.breaker.failover_after, 2);
        assert_eq!(p.breaker.backoff_base_secs, 5);
        assert_eq!(p.vendor_ids(), vec!["claude", "opencode"]);
        let c = &p.entries[0];
        assert_eq!(c.model.as_deref(), Some("sonnet"));
        assert_eq!(c.capabilities, vec!["json", "code"]);
        assert_eq!(c.max_usd, Some(2.5));
        assert_eq!(c.retry_budget, 3);
        assert_eq!(p.entries[1].retry_budget, 1);
        assert!(p.entries[1].capabilities.is_empty());
    }

    #[test]
    fn bad_specs_are_rejected_with_the_offending_entry() {
        assert!(VendorPolicy::parse("").unwrap_err().contains("no vendor"));
        assert!(VendorPolicy::parse("@sonnet")
            .unwrap_err()
            .contains("no vendor id"));
        assert!(VendorPolicy::parse("claude:bogus=1")
            .unwrap_err()
            .contains("bogus"));
        assert!(VendorPolicy::parse("claude:max-usd=lots")
            .unwrap_err()
            .contains("max-usd"));
        assert!(VendorPolicy::parse("!nope=1").unwrap_err().contains("nope"));
    }

    #[test]
    fn capability_requirements_gate_entries() {
        let e = VendorPolicy::parse("v:caps=json")
            .unwrap()
            .entries
            .remove(0);
        assert!(e.supports(&[]));
        assert!(e.supports(&["json".to_string()]));
        assert!(!e.supports(&["code".to_string()]));
        assert!(VendorEntry::new("v").supports(&["anything".to_string()]));
    }

    // --- Fakes ---

    /// A scripted vendor: pops the next result for its id, repeats the last
    /// one once the script runs out.
    #[derive(Default)]
    struct FakeVendors {
        scripts: HashMap<String, Vec<CallResult>>,
        calls: Vec<(String, u32)>,
    }

    impl FakeVendors {
        fn script(mut self, id: &str, results: Vec<CallResult>) -> Self {
            self.scripts.insert(id.to_string(), results);
            self
        }
        fn calls_to(&self, id: &str) -> usize {
            self.calls.iter().filter(|(v, _)| v == id).count()
        }
    }

    fn reply(text: &str) -> CallResult {
        CallResult::Reply {
            reply: text.to_string(),
            cost_usd: 0.01,
            tokens: 10,
        }
    }

    fn fault(class: FailureClass, detail: &str) -> CallResult {
        CallResult::Fault {
            class,
            detail: detail.to_string(),
        }
    }

    impl VendorCaller for FakeVendors {
        fn call(
            &mut self,
            entry: &VendorEntry,
            attempt: u32,
            _request: &FailoverRequest,
        ) -> CallResult {
            self.calls.push((entry.vendor_id.clone(), attempt));
            let script = self.scripts.entry(entry.vendor_id.clone()).or_default();
            if script.len() > 1 {
                script.remove(0)
            } else {
                script
                    .first()
                    .cloned()
                    .unwrap_or_else(|| fault(FailureClass::Transport, "unscripted"))
            }
        }
    }

    /// In-memory hooks with a fake clock that sleeps by advancing it.
    #[derive(Default)]
    struct MemHooks {
        now: u64,
        slept: Vec<Duration>,
        records: Rc<RefCell<HashMap<String, InvocationRecord>>>,
        breaker_saves: u32,
        fail_persist: bool,
    }

    impl FailoverHooks for MemHooks {
        fn now(&self) -> u64 {
            self.now
        }
        fn sleep(&mut self, duration: Duration) {
            self.slept.push(duration);
            self.now += duration.as_secs();
        }
        fn persist_invocation(&mut self, record: &InvocationRecord) -> Result<(), String> {
            if self.fail_persist {
                return Err("disk full".to_string());
            }
            self.records
                .borrow_mut()
                .insert(record.invocation_id.clone(), record.clone());
            Ok(())
        }
        fn persist_breaker(&mut self, _breaker: &CircuitBreaker) {
            self.breaker_saves += 1;
        }
        fn recover_completed(&mut self, key: &str) -> Option<InvocationRecord> {
            self.records
                .borrow()
                .values()
                .find(|r| r.key == key && r.status == InvocationStatus::Completed)
                .cloned()
        }
    }

    fn request() -> FailoverRequest {
        FailoverRequest {
            exec_id: "exec-1".to_string(),
            step_id: "plan".to_string(),
            step_number: 1,
            prompt: "do the thing".to_string(),
            required_capabilities: Vec::new(),
        }
    }

    fn policy(spec: &str) -> VendorPolicy {
        VendorPolicy::parse(spec).unwrap()
    }

    // --- Failover order and failure classes ---

    #[test]
    fn a_healthy_primary_answers_and_is_recorded_completed() {
        let mut vendors = FakeVendors::default().script("a", vec![reply("ok")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("a,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        let FailoverOutcome::Replied { record, recovered } = out else {
            panic!("{out:?}");
        };
        assert!(!recovered);
        assert_eq!(record.vendor_id, "a");
        assert_eq!(record.output.as_deref(), Some("ok"));
        assert_eq!(record.attempt, 1);
        assert_eq!(record.status, InvocationStatus::Completed);
        assert_eq!(vendors.calls_to("b"), 0);
        // Persisted once as Started, once as Completed, under one id.
        let records = hooks.records.borrow();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[&record.invocation_id].input_digest,
            request().input_digest()
        );
    }

    #[test]
    fn rate_limits_back_off_with_bounded_jitter_then_fail_over_in_policy_order() {
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::RateLimit, "429")])
            .script("b", vec![reply("from b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let p = policy("!failover-after=3;backoff=4;backoff-cap=16,a:retries=5,b");
        let out = run_failover(&p, &mut breaker, &mut vendors, &mut hooks, &request());
        let FailoverOutcome::Replied { record, .. } = out else {
            panic!("{out:?}");
        };
        assert_eq!(record.vendor_id, "b");
        // Three transient failures open the breaker; two sleeps in between.
        assert_eq!(vendors.calls_to("a"), 3);
        assert_eq!(hooks.slept.len(), 2);
        for (i, d) in hooks.slept.iter().enumerate() {
            let nominal = 4u64 << i;
            assert!(
                d.as_secs() >= nominal / 2 && d.as_secs() <= nominal,
                "{d:?}"
            );
        }
        assert!(breaker.is_open("a", hooks.now));
        assert!(!breaker.is_open("b", hooks.now));
        assert_eq!(record.attempt, 4, "attempts count across the whole walk");
    }

    #[test]
    fn an_outage_exhausts_the_retry_budget_before_the_threshold_and_still_fails_over() {
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::Outage, "503")])
            .script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("!failover-after=10,a:retries=2,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b")
        );
        assert_eq!(vendors.calls_to("a"), 2);
        assert!(
            !breaker.is_open("a", hooks.now),
            "budget ran out before the breaker threshold"
        );
    }

    #[test]
    fn a_malformed_response_is_retried_on_the_same_vendor_without_a_breaker_penalty() {
        let mut vendors = FakeVendors::default().script(
            "a",
            vec![
                fault(FailureClass::InvalidResponse, "not json"),
                reply("{\"ok\":true}"),
            ],
        );
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("a:retries=2,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "a" && record.attempt == 2)
        );
        assert!(hooks.slept.is_empty(), "no backoff for a vendor that is up");
        assert_eq!(breaker.state("a").consecutive_failures, 0);
        assert_eq!(vendors.calls_to("b"), 0);
    }

    #[test]
    fn persistent_malformed_responses_fail_over_after_the_bounded_prompt_retry() {
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::InvalidResponse, "garbage")])
            .script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("a:retries=2,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b")
        );
        assert_eq!(vendors.calls_to("a"), 2);
    }

    #[test]
    fn model_incompatible_and_cost_exhausted_fail_over_at_once() {
        for class in [FailureClass::Incompatible, FailureClass::CostExhausted] {
            let mut vendors = FakeVendors::default()
                .script("a", vec![fault(class, "nope")])
                .script("b", vec![reply("b")]);
            let mut hooks = MemHooks::default();
            let mut breaker = CircuitBreaker::default();
            let out = run_failover(
                &policy("a:retries=5,b"),
                &mut breaker,
                &mut vendors,
                &mut hooks,
                &request(),
            );
            assert!(
                matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b"),
                "{class:?}"
            );
            assert_eq!(vendors.calls_to("a"), 1, "{class:?}");
            assert!(breaker.is_open("a", hooks.now), "{class:?}");
        }
    }

    #[test]
    fn a_vendor_lacking_a_required_capability_is_skipped_without_a_call() {
        let mut vendors = FakeVendors::default().script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let mut req = request();
        req.required_capabilities = vec!["json".to_string()];
        let out = run_failover(
            &policy("a:caps=text,b:caps=json+text"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &req,
        );
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b")
        );
        assert_eq!(vendors.calls_to("a"), 0);
    }

    #[test]
    fn a_vendor_past_its_cost_ceiling_is_skipped_and_opened() {
        let mut vendors = FakeVendors::default()
            .script("a", vec![reply("a")])
            .script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        breaker.record_success("a", 3.0);
        let out = run_failover(
            &policy("a:max-usd=2,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b")
        );
        assert_eq!(vendors.calls_to("a"), 0);
        assert_eq!(
            breaker.state("a").last_failure,
            Some(FailureClass::CostExhausted)
        );
    }

    #[test]
    fn an_engineering_failure_never_fails_over() {
        let mut vendors = FakeVendors::default()
            .script(
                "a",
                vec![fault(FailureClass::Engineering, "failed to spawn")],
            )
            .script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("a,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        let FailoverOutcome::Engineering { record, detail } = out else {
            panic!("{out:?}");
        };
        assert!(detail.contains("failed to spawn"));
        assert_eq!(
            record.unwrap().status,
            InvocationStatus::Failed(FailureClass::Engineering)
        );
        assert_eq!(vendors.calls_to("b"), 0);
        assert!(!breaker.is_open("a", hooks.now), "not the vendor's fault");
    }

    #[test]
    fn an_unrecordable_invocation_is_never_made() {
        let mut vendors = FakeVendors::default().script("a", vec![reply("a")]);
        let mut hooks = MemHooks {
            fail_persist: true,
            ..MemHooks::default()
        };
        let mut breaker = CircuitBreaker::default();
        let out = run_failover(
            &policy("a"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        assert!(matches!(out, FailoverOutcome::Engineering { .. }));
        assert_eq!(vendors.calls_to("a"), 0);
    }

    // --- Breaker isolation and exhaustion ---

    #[test]
    fn a_down_vendor_does_not_stall_a_feature_that_can_use_another() {
        // Feature 1 finds a down and opens it.
        let p = policy("!failover-after=1,a,b");
        let mut breaker = CircuitBreaker::default();
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::Transport, "reset")])
            .script("b", vec![reply("b")]);
        let mut hooks = MemHooks::default();
        let out = run_failover(&p, &mut breaker, &mut vendors, &mut hooks, &request());
        assert!(matches!(out, FailoverOutcome::Replied { .. }));
        assert!(breaker.is_open("a", hooks.now));

        // Feature 2, same shared breaker: a is never even called.
        let mut req2 = request();
        req2.exec_id = "exec-2".to_string();
        let mut vendors2 = FakeVendors::default().script("b", vec![reply("b again")]);
        let out = run_failover(&p, &mut breaker, &mut vendors2, &mut hooks, &req2);
        assert!(
            matches!(out, FailoverOutcome::Replied { ref record, .. } if record.vendor_id == "b")
        );
        assert_eq!(vendors2.calls_to("a"), 0);
        assert!(hooks.slept.is_empty());
    }

    #[test]
    fn exhaustion_reports_the_next_eligible_retry_time() {
        let p = policy("!failover-after=1;open=100;open-cap=100,a,b");
        let mut breaker = CircuitBreaker::default();
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::Outage, "503")])
            .script("b", vec![fault(FailureClass::RateLimit, "429")]);
        let mut hooks = MemHooks {
            now: 1_000,
            ..MemHooks::default()
        };
        let out = run_failover(&p, &mut breaker, &mut vendors, &mut hooks, &request());
        let FailoverOutcome::Exhausted {
            next_eligible_at,
            detail,
        } = out
        else {
            panic!("{out:?}");
        };
        let next = next_eligible_at.expect("both vendors reopen");
        assert!(next > 1_000 && next <= 1_100, "{next}");
        assert!(detail.contains("a:") && detail.contains("b:"), "{detail}");
        // Every attempt left a failed record behind for the operator.
        let records = hooks.records.borrow();
        assert_eq!(records.len(), 2);
        assert!(records
            .values()
            .all(|r| matches!(r.status, InvocationStatus::Failed(_))));
    }

    #[test]
    fn exhaustion_with_nothing_eligible_ever_has_no_retry_time() {
        let mut vendors = FakeVendors::default();
        let mut hooks = MemHooks::default();
        let mut breaker = CircuitBreaker::default();
        let mut req = request();
        req.required_capabilities = vec!["vision".to_string()];
        let out = run_failover(
            &policy("a:caps=json"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &req,
        );
        assert!(
            matches!(
                out,
                FailoverOutcome::Exhausted {
                    next_eligible_at: None,
                    ..
                }
            ),
            "{out:?}"
        );
    }

    // --- Exactly-once ---

    #[test]
    fn a_completed_record_is_recovered_instead_of_calling_any_vendor() {
        let shared = Rc::new(RefCell::new(HashMap::new()));
        let mut hooks = MemHooks {
            records: Rc::clone(&shared),
            ..MemHooks::default()
        };
        let mut breaker = CircuitBreaker::default();
        let mut vendors = FakeVendors::default().script("a", vec![reply("first answer")]);
        let first = run_failover(
            &policy("a"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        let FailoverOutcome::Replied {
            record: first_record,
            ..
        } = first
        else {
            panic!()
        };
        // Attach a side effect to the completed record, as workctl does for
        // a step whose action ran (a CI run, a push).
        let mut with_effect = first_record.clone();
        with_effect.side_effects.push(SideEffectRef {
            kind: "push".to_string(),
            reference: "refs/heads/f@abc".to_string(),
            completed: true,
        });
        hooks.persist_invocation(&with_effect).unwrap();

        // The controller "restarts": fresh breaker, fresh vendors, same store.
        let mut hooks2 = MemHooks {
            records: Rc::clone(&shared),
            ..MemHooks::default()
        };
        let mut breaker2 = CircuitBreaker::default();
        let mut vendors2 = FakeVendors::default().script("a", vec![reply("SECOND answer")]);
        let again = run_failover(
            &policy("a"),
            &mut breaker2,
            &mut vendors2,
            &mut hooks2,
            &request(),
        );
        let FailoverOutcome::Replied { record, recovered } = again else {
            panic!("{again:?}");
        };
        assert!(recovered);
        assert_eq!(record.output.as_deref(), Some("first answer"));
        assert_eq!(record.side_effects, with_effect.side_effects);
        assert_eq!(vendors2.calls_to("a"), 0, "the action was not replayed");
    }

    #[test]
    fn a_timed_out_attempt_is_not_recovered_and_the_next_vendor_continues() {
        let shared = Rc::new(RefCell::new(HashMap::new()));
        let mut hooks = MemHooks {
            records: Rc::clone(&shared),
            ..MemHooks::default()
        };
        let mut breaker = CircuitBreaker::default();
        let mut vendors = FakeVendors::default()
            .script("a", vec![fault(FailureClass::Timeout, "killed at 30s")])
            .script("b", vec![reply("b")]);
        let out = run_failover(
            &policy("!failover-after=1,a,b"),
            &mut breaker,
            &mut vendors,
            &mut hooks,
            &request(),
        );
        let FailoverOutcome::Replied { record, recovered } = out else {
            panic!("{out:?}")
        };
        assert!(!recovered);
        assert_eq!(record.vendor_id, "b");
        let records = shared.borrow();
        let timed_out = records.values().find(|r| r.vendor_id == "a").unwrap();
        assert_eq!(
            timed_out.status,
            InvocationStatus::Failed(FailureClass::Timeout)
        );
        assert!(timed_out.output.is_none());
    }

    #[test]
    fn the_key_changes_with_the_prompt_and_the_step_ordinal() {
        let base = request();
        let mut other_prompt = base.clone();
        other_prompt.prompt = "something else".to_string();
        let mut other_visit = base.clone();
        other_visit.step_number = 2;
        assert_ne!(base.key(), other_prompt.key());
        assert_ne!(base.key(), other_visit.key());
        assert_eq!(base.key(), request().key());
    }
}
