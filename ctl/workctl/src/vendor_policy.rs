//! workctl's side of vendor failover: the durable invocation and breaker
//! stores, the real vendor caller, and the one function every flow-step
//! path calls instead of `forge_agent::invoke` directly.
//!
//! The policy walk itself — order, failure classes, backoff, breaker — is
//! `forge_agent::policy::run_failover`, pure and tested with fakes. This
//! module supplies what it cannot: a clock, a real `invoke`, and two sidecar
//! stores beside the plan store, written with the same lock/temp-file
//! primitives `execution_store.rs` and `parking_store.rs` share:
//!
//! - `<db-path>.invocation-store.json`: one [`StoredInvocation`] per attempt,
//!   persisted *before* the vendor is called. A completed record for a step's
//!   exactly-once key is recovered on the next visit — after a timeout, after
//!   a controller restart — instead of asking again, and a `run:` step whose
//!   commands already ran is recorded here with its outcome as a completed
//!   side effect so it is never run a second time.
//! - `<db-path>.vendor-breaker.json`: the provider-scoped breaker. Shared by
//!   every feature and every process on this plan store, which is what makes
//!   "vendor A is down" something feature 2 learns from feature 1 rather than
//!   rediscovers.
//!
//! forgectl never sees any of this: it is model-unaware by design and the
//! stores are workctl's own sidecars.

use crate::execution_store::{acquire_lock, read_records, write_records};
use forge_agent::breaker::{classify_error, BreakerState, CircuitBreaker, FailureClass};
use forge_agent::policy::{
    run_failover, CallResult, FailoverHooks, FailoverOutcome, FailoverRequest, InvocationRecord, InvocationStatus,
    SideEffectRef, VendorCaller, VendorEntry, VendorPolicy,
};
use forge_core::{Database, FlowExpect, FlowStep, RegisteredVendor};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The vendor id a recorded `run:` step carries: no model was involved.
pub const RUN_STEP_VENDOR: &str = "run-step";

/// Serialized twin of [`InvocationRecord`]. Kept separate so the on-disk
/// shape is owned here, where the store is, and `forge-agent` stays free of
/// serde.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredInvocation {
    pub key: String,
    pub invocation_id: String,
    pub exec_id: String,
    pub step_id: String,
    pub step_number: u32,
    pub vendor_id: String,
    #[serde(default)]
    pub model: Option<String>,
    pub attempt: u32,
    pub input_digest: String,
    /// `started`, `completed`, or a failure class name.
    pub status: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub side_effects: Vec<StoredSideEffect>,
    #[serde(default)]
    pub detail: Option<String>,
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSideEffect {
    pub kind: String,
    pub reference: String,
    pub completed: bool,
}

impl StoredInvocation {
    pub fn from_record(r: &InvocationRecord) -> Self {
        StoredInvocation {
            key: r.key.clone(),
            invocation_id: r.invocation_id.clone(),
            exec_id: r.exec_id.clone(),
            step_id: r.step_id.clone(),
            step_number: r.step_number,
            vendor_id: r.vendor_id.clone(),
            model: r.model.clone(),
            attempt: r.attempt,
            input_digest: r.input_digest.clone(),
            status: match r.status {
                InvocationStatus::Started => "started".to_string(),
                InvocationStatus::Completed => "completed".to_string(),
                InvocationStatus::Failed(class) => class.as_str().to_string(),
            },
            output: r.output.clone(),
            cost_usd: r.cost_usd,
            tokens: r.tokens,
            side_effects: r
                .side_effects
                .iter()
                .map(|s| StoredSideEffect {
                    kind: s.kind.clone(),
                    reference: s.reference.clone(),
                    completed: s.completed,
                })
                .collect(),
            detail: r.detail.clone(),
            started_at: r.started_at,
            finished_at: r.finished_at,
        }
    }

    pub fn to_record(&self) -> InvocationRecord {
        InvocationRecord {
            key: self.key.clone(),
            invocation_id: self.invocation_id.clone(),
            exec_id: self.exec_id.clone(),
            step_id: self.step_id.clone(),
            step_number: self.step_number,
            vendor_id: self.vendor_id.clone(),
            model: self.model.clone(),
            attempt: self.attempt,
            input_digest: self.input_digest.clone(),
            status: match self.status.as_str() {
                "started" => InvocationStatus::Started,
                "completed" => InvocationStatus::Completed,
                other => InvocationStatus::Failed(FailureClass::parse(other).unwrap_or(FailureClass::Transport)),
            },
            output: self.output.clone(),
            cost_usd: self.cost_usd,
            tokens: self.tokens,
            side_effects: self
                .side_effects
                .iter()
                .map(|s| SideEffectRef {
                    kind: s.kind.clone(),
                    reference: s.reference.clone(),
                    completed: s.completed,
                })
                .collect(),
            detail: self.detail.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }

    pub fn is_completed(&self) -> bool {
        self.status == "completed" && self.output.is_some()
    }
}

/// Handle to the invocation store for one plan store path.
pub struct InvocationStore {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl InvocationStore {
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".invocation-store.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".invocation-store.lock");
        InvocationStore {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    /// Insert or replace by invocation id.
    pub fn put(&self, record: &StoredInvocation) -> Result<(), String> {
        self.with_locked(|records| {
            records.insert(record.invocation_id.clone(), record.clone());
        })
    }

    /// The completed record for an exactly-once key, if any attempt finished.
    pub fn completed_for_key(&self, key: &str) -> Result<Option<StoredInvocation>, String> {
        self.with_locked(|records| {
            records
                .values()
                .filter(|r| r.key == key && r.is_completed())
                .max_by_key(|r| r.attempt)
                .cloned()
        })
    }

    /// The record of an attempt that began and has not finished, if any.
    pub fn started_for_key(&self, key: &str) -> Result<Option<StoredInvocation>, String> {
        self.with_locked(|records| {
            records
                .values()
                .filter(|r| r.key == key && r.status == "started")
                .max_by_key(|r| r.attempt)
                .cloned()
        })
    }

    /// Every attempt recorded for one execution, oldest first. Read by the
    /// tests and by operators; the driver itself only needs `completed_for_key`.
    #[allow(dead_code)]
    pub fn for_exec(&self, exec_id: &str) -> Result<Vec<StoredInvocation>, String> {
        self.with_locked(|records| {
            let mut out: Vec<StoredInvocation> = records.values().filter(|r| r.exec_id == exec_id).cloned().collect();
            out.sort_by_key(|r| (r.step_number, r.attempt));
            out
        })
    }

    /// Attach a side effect to an existing record — a push, a CI run, a
    /// forgectl mutation that an invocation caused and that must not be
    /// repeated when the invocation is recovered.
    #[allow(dead_code)]
    pub fn attach_side_effect(&self, invocation_id: &str, effect: StoredSideEffect) -> Result<bool, String> {
        self.with_locked(|records| match records.get_mut(invocation_id) {
            Some(r) => {
                r.side_effects.push(effect);
                true
            }
            None => false,
        })
    }

    fn with_locked<T>(&self, f: impl FnOnce(&mut HashMap<String, StoredInvocation>) -> T) -> Result<T, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records = read_records(&self.data_path)?;
        let result = f(&mut records);
        write_records(&self.data_path, &records)?;
        Ok(result)
    }
}

/// Serialized twin of [`BreakerState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredBreaker {
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub consecutive_opens: u32,
    #[serde(default)]
    pub open_until: u64,
    #[serde(default)]
    pub spent_usd: f64,
    #[serde(default)]
    pub last_failure: Option<String>,
}

/// Handle to the provider-scoped breaker store for one plan store path.
pub struct BreakerStore {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl BreakerStore {
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".vendor-breaker.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".vendor-breaker.lock");
        BreakerStore {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    pub fn load(&self) -> Result<CircuitBreaker, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let records: HashMap<String, StoredBreaker> = read_records(&self.data_path)?;
        Ok(CircuitBreaker {
            states: records
                .into_iter()
                .map(|(id, s)| {
                    (
                        id,
                        BreakerState {
                            consecutive_failures: s.consecutive_failures,
                            consecutive_opens: s.consecutive_opens,
                            open_until: s.open_until,
                            spent_usd: s.spent_usd,
                            last_failure: s.last_failure.as_deref().and_then(FailureClass::parse),
                        },
                    )
                })
                .collect(),
        })
    }

    /// Replace the stored breaker with `breaker`. Whole-map on purpose: the
    /// driver mutates one vendor at a time and saves at once, and the lock
    /// serializes concurrent savers, so last-writer-wins is per update, not
    /// per process lifetime.
    pub fn save(&self, breaker: &CircuitBreaker) -> Result<(), String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let records: HashMap<String, StoredBreaker> = breaker
            .states
            .iter()
            .map(|(id, s)| {
                (
                    id.clone(),
                    StoredBreaker {
                        consecutive_failures: s.consecutive_failures,
                        consecutive_opens: s.consecutive_opens,
                        open_until: s.open_until,
                        spent_usd: s.spent_usd,
                        last_failure: s.last_failure.map(|f| f.as_str().to_string()),
                    },
                )
            })
            .collect();
        write_records(&self.data_path, &records)
    }

    /// Merge one vendor's state into the stored map under the lock, so two
    /// processes updating different vendors do not erase each other.
    #[allow(dead_code)]
    pub fn merge_vendor(&self, vendor_id: &str, breaker: &CircuitBreaker) -> Result<(), String> {
        let mut stored = self.load()?;
        stored.states.insert(vendor_id.to_string(), breaker.state(vendor_id));
        self.save(&stored)
    }

    /// Where the records live: the file `workctl vendor breaker show` prints
    /// and the one an unreadable-store error names.
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// Drop `vendor_id`'s breaker state entirely — `workctl vendor breaker
    /// reset`. Returns the state it removed, or `None` when that vendor had
    /// none recorded.
    ///
    /// The whole entry rather than `open_until` alone: a vendor the policy
    /// skipped for a cost ceiling is not open, so clearing only the open
    /// time would answer "closed" to an operator and still refuse to call
    /// the vendor. A reset means "as if this vendor had never been called",
    /// which is the one state an operator can reason about.
    ///
    /// Read and written under one lock, unlike `merge_vendor`'s
    /// `load`-then-`save`: the operator's reset runs while the loop is
    /// recording failures against the same file, and a reset that lost the
    /// race would read as applied and leave the breaker open — which is the
    /// hand-editing failure this command exists to replace.
    pub fn reset(&self, vendor_id: &str) -> Result<Option<StoredBreaker>, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records: HashMap<String, StoredBreaker> = read_records(&self.data_path)?;
        let removed = records.remove(vendor_id);
        if removed.is_some() {
            write_records(&self.data_path, &records)?;
        }
        Ok(removed)
    }
}

/// One vendor's breaker as an operator reads it: the stored counters plus
/// the one fact only a clock can answer — whether it is open *now*.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakerView {
    pub vendor_id: String,
    pub open: bool,
    /// Epoch seconds the breaker closes at; `0` when it was never opened.
    pub open_until: u64,
    pub consecutive_failures: u32,
    pub consecutive_opens: u32,
    pub spent_usd: f64,
    pub last_failure: Option<String>,
}

/// Every vendor the breaker store knows about at `now`, by vendor id.
/// Sorted so two runs of `show` read the same.
pub fn breaker_views(breaker: &CircuitBreaker, now: u64) -> Vec<BreakerView> {
    let mut views: Vec<BreakerView> = breaker
        .states
        .iter()
        .map(|(id, s)| BreakerView {
            vendor_id: id.clone(),
            open: s.open_until > now,
            open_until: s.open_until,
            consecutive_failures: s.consecutive_failures,
            consecutive_opens: s.consecutive_opens,
            spent_usd: s.spent_usd,
            last_failure: s.last_failure.map(|f| f.as_str().to_string()),
        })
        .collect();
    views.sort_by(|a, b| a.vendor_id.cmp(&b.vendor_id));
    views
}

/// A vendor with nothing recorded: closed, never failed, nothing spent.
/// `show <id>` prints this rather than refusing, because "this vendor has
/// never failed" is the answer to the question that was asked.
pub fn closed_view(vendor_id: &str) -> BreakerView {
    BreakerView {
        vendor_id: vendor_id.to_string(),
        open: false,
        open_until: 0,
        consecutive_failures: 0,
        consecutive_opens: 0,
        spent_usd: 0.0,
        last_failure: None,
    }
}

/// `workctl vendor breaker show`'s report. Every number an operator needed
/// to read out of the sidecar JSON by hand on 22 October 2026, including the
/// store's own path so the next question ("where does this live?") is
/// already answered.
pub fn render_breakers(views: &[BreakerView], now: u64, data_path: &Path) -> String {
    let mut out = format!("Vendor breakers ({})\n", data_path.display());
    if views.is_empty() {
        out.push_str("\n  nothing recorded: no vendor has failed or spent anything on this plan.\n");
        return out;
    }
    out.push_str("\nVENDOR                STATE   REOPENS IN  FAILURES  OPENS  SPENT USD  LAST FAILURE\n");
    for v in views {
        let state = if v.open { "open" } else { "closed" };
        let reopens = if v.open {
            format!("{}s", v.open_until.saturating_sub(now))
        } else {
            "-".to_string()
        };
        out.push_str(&format!(
            "{:<21} {:<7} {:<11} {:<9} {:<6} {:<10.4} {}\n",
            v.vendor_id,
            state,
            reopens,
            v.consecutive_failures,
            v.consecutive_opens,
            v.spent_usd,
            v.last_failure.as_deref().unwrap_or("-"),
        ));
    }
    out.push_str("\nClose one now with:  workctl vendor breaker reset <vendor>\n");
    out
}

/// A policy whose vendor ids were all checked against the plan store.
#[derive(Debug, Clone)]
pub struct ResolvedPolicy {
    pub policy: VendorPolicy,
    pub vendors: HashMap<String, RegisteredVendor>,
    /// The sandbox each vendor of the policy runs under. `None` means the
    /// caller's own `InvokeOptions::sandbox` applies to every vendor.
    pub sandboxes: Option<VendorSandboxes>,
}

/// One sandbox wrapper per vendor a policy names, keyed by vendor id; `None`
/// for a vendor that runs unconfined. Built per feature, because each wrapper
/// mounts that feature's worktree and that vendor's own login, so failover to
/// a second vendor must not reuse the first vendor's argv.
pub type VendorSandboxes = HashMap<String, Option<Vec<String>>>;

/// Appended to a vendor id to key that vendor's *read-only* wrapper in a
/// [`VendorSandboxes`], beside its ordinary one. A `#` is not valid in a
/// registered vendor id, so no vendor can be named to collide with it.
pub const READ_ONLY_SANDBOX_SUFFIX: &str = "#read-only";

/// The sandbox `vendor_id` runs under, from a map built for its policy. An
/// unmapped vendor is refused by name: running it under another vendor's
/// wrapper would hand it that vendor's login.
pub fn sandbox_of(sandboxes: Option<&VendorSandboxes>, vendor_id: &str) -> Result<Option<Vec<String>>, String> {
    match sandboxes {
        None => Ok(None),
        Some(map) => map.get(vendor_id).cloned().ok_or_else(|| {
            format!(
                "vendor {vendor_id} has no sandbox prepared for this run. Name it with --vendor or in the flow's vendor: field, then run again."
            )
        }),
    }
}

/// Whether any vendor in a map runs under a wrapper.
pub fn any_sandboxed(sandboxes: Option<&VendorSandboxes>) -> bool {
    sandboxes.is_some_and(|map| map.values().any(Option::is_some))
}

/// The vendor policy a run of `flow_id` walks: the flow's own `vendor:` field
/// when it names one, else the command line's. The flow engine applies the
/// same rule to each step, so the sandboxes built up front cover it.
pub fn effective_spec(db: &Database, flow_id: &str, cli_spec: &str) -> String {
    db.flow_get(flow_id)
        .and_then(|flow| flow.vendor.clone())
        .unwrap_or_else(|| cli_spec.to_string())
}

impl ResolvedPolicy {
    /// This policy with its per-vendor sandboxes attached.
    pub fn with_sandboxes(mut self, sandboxes: Option<VendorSandboxes>) -> Self {
        self.sandboxes = sandboxes;
        self
    }
}

/// Parse `spec` and check every vendor it names is registered. The error is
/// the message the CLI prints.
pub fn resolve_policy(db: &Database, spec: &str) -> Result<ResolvedPolicy, String> {
    if spec.trim().is_empty() {
        return Err("vendor not found: no vendor given. Run `workctl vendor list`.".to_string());
    }
    let policy = VendorPolicy::parse(spec).map_err(|e| format!("invalid vendor policy {spec:?}: {e}"))?;
    let mut vendors = HashMap::new();
    for entry in &policy.entries {
        match db.vendor_get(&entry.vendor_id) {
            Some(v) => {
                vendors.insert(entry.vendor_id.clone(), v.clone());
            }
            None => return Err(format!("vendor not found: {}. Run `workctl vendor list`.", entry.vendor_id)),
        }
    }
    Ok(ResolvedPolicy { policy, vendors, sandboxes: None })
}

/// Capability labels a step needs from a vendor entry.
pub fn required_capabilities(step: &FlowStep) -> Vec<String> {
    match step.expect {
        FlowExpect::Json => vec!["json".to_string()],
        FlowExpect::Text => Vec::new(),
    }
}

/// The real caller: `forge_agent::invoke` plus failure classification and
/// the post-run sandbox import.
pub struct RealCaller<'a> {
    pub vendors: &'a HashMap<String, RegisteredVendor>,
    /// Per-vendor sandboxes; when set, each call runs under its own vendor's
    /// wrapper and `opts.sandbox` is not consulted.
    pub sandboxes: Option<&'a VendorSandboxes>,
    pub opts: &'a forge_agent::InvokeOptions,
    /// Wall-clock of the last successful call, for the existing log lines.
    pub last_duration: Duration,
    /// The session the last successful call named, if its envelope carried one.
    pub last_session: Option<ReplySession>,
    /// Fetch the sandbox's work out of its scratch store after each call.
    /// The batch loop passes `false` and imports serially itself, because
    /// the import writes packs into one shared repository.
    pub import_after: bool,
}

impl VendorCaller for RealCaller<'_> {
    fn call(&mut self, entry: &VendorEntry, _attempt: u32, request: &FailoverRequest) -> CallResult {
        let Some(vendor) = self.vendors.get(&entry.vendor_id) else {
            return CallResult::Fault {
                class: FailureClass::Engineering,
                detail: format!("vendor {} is not registered", entry.vendor_id),
            };
        };
        // The vendor that runs gets its own sandbox, so a failover hop never
        // carries the first vendor's login into the second vendor's wrapper.
        let sandbox = match self.sandboxes {
            None => self.opts.sandbox.clone(),
            Some(_) => match sandbox_of(self.sandboxes, &entry.vendor_id) {
                Ok(sandbox) => sandbox,
                Err(detail) => return CallResult::Fault { class: FailureClass::Engineering, detail },
            },
        };
        let opts = forge_agent::InvokeOptions {
            sandbox,
            ..self.opts.clone()
        };
        let run = forge_agent::invoke(vendor, &request.prompt, &opts);
        // Even on a vendor error or a timeout: the container may still have
        // committed before it died, and those objects only exist in its own
        // scratch store until they are fetched out of it.
        let imported = if self.import_after {
            crate::import_after_sandboxed_run(&opts)
        } else {
            Ok(())
        };
        let run = match run {
            Ok(run) => run,
            Err(e) => {
                return CallResult::Fault {
                    class: classify_error(&e),
                    detail: e,
                }
            }
        };
        if run.timed_out {
            return CallResult::Fault {
                class: FailureClass::Timeout,
                detail: format!("vendor {} timed out after {}s and was killed", entry.vendor_id, self.opts.timeout.as_secs()),
            };
        }
        if let Err(e) = imported {
            return CallResult::Fault {
                class: FailureClass::Engineering,
                detail: format!("the sandbox's work did not come back: {e}. Nothing after this step would have seen it."),
            };
        }
        if run.reply.trim().is_empty() {
            return CallResult::Fault {
                class: FailureClass::InvalidResponse,
                detail: "empty reply".to_string(),
            };
        }
        self.last_duration = run.duration;
        self.last_session = run.session_id.map(|session_id| ReplySession {
            vendor_id: entry.vendor_id.clone(),
            session_id,
        });
        CallResult::Reply {
            reply: run.reply,
            cost_usd: run.cost_usd.unwrap_or(0.0),
            tokens: run.tokens_used.unwrap_or(0),
        }
    }
}

/// Clock, sleep and the two sidecar stores.
pub struct DurableHooks {
    pub invocations: InvocationStore,
    pub breakers: BreakerStore,
    /// Caps every backoff sleep so a unit-of-work timeout is not spent
    /// sleeping. Zero means sleep as the policy says.
    pub max_sleep: Duration,
}

impl DurableHooks {
    pub fn at(db_path: &Path) -> Self {
        DurableHooks {
            invocations: InvocationStore::at(db_path),
            breakers: BreakerStore::at(db_path),
            max_sleep: Duration::ZERO,
        }
    }
}

impl FailoverHooks for DurableHooks {
    fn now(&self) -> u64 {
        crate::now_secs()
    }

    fn sleep(&mut self, duration: Duration) {
        let d = if self.max_sleep.is_zero() {
            duration
        } else {
            duration.min(self.max_sleep)
        };
        std::thread::sleep(d);
    }

    fn persist_invocation(&mut self, record: &InvocationRecord) -> Result<(), String> {
        self.invocations.put(&StoredInvocation::from_record(record))
    }

    fn persist_breaker(&mut self, breaker: &CircuitBreaker) {
        if let Err(e) = self.breakers.save(breaker) {
            eprintln!("[vendor] could not persist the breaker: {e}");
        }
    }

    fn recover_completed(&mut self, key: &str) -> Option<InvocationRecord> {
        self.invocations.completed_for_key(key).ok().flatten().map(|s| s.to_record())
    }
}

/// What a flow-step path gets back from [`invoke_step`]. The continuous
/// loop reads the retry time back off the breaker store rather than this
/// value, so `next_eligible_at` is for callers that hold the result.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum StepCall {
    /// A usable reply. `duration` is zero for a recovered one, and `session`
    /// is `None` for it too: a recovered reply has no live session to resume.
    Reply {
        reply: String,
        cost_usd: f64,
        tokens: u64,
        vendor_id: String,
        recovered: bool,
        duration: Duration,
        session: Option<ReplySession>,
    },
    /// Every vendor is out. `message` is operator-facing and names the
    /// exhaustion so `classify_refusal` parks it as `VendorExhausted`.
    Exhausted {
        next_eligible_at: Option<u64>,
        message: String,
    },
    /// Not a vendor problem.
    Engineering { message: String },
}

/// The vendor session that produced a reply, so one more turn can continue it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplySession {
    pub vendor_id: String,
    pub session_id: String,
}

/// The reply of one follow-up turn, and what that turn cost.
#[derive(Debug, Clone, PartialEq)]
pub struct FollowUp {
    pub reply: String,
    pub cost_usd: f64,
    pub tokens: u64,
}

/// Send `prompt` as one more turn in the session that produced an earlier
/// reply, under the same vendor and sandbox that ran it.
///
/// This does not walk the failover policy: the follow-up asks the vendor that
/// already answered, and a failure here is for the caller to report.
pub fn follow_up_reply(
    resolved: &ResolvedPolicy,
    opts: &forge_agent::InvokeOptions,
    session: &ReplySession,
    prompt: &str,
) -> Result<FollowUp, String> {
    let vendor = resolved
        .vendors
        .get(&session.vendor_id)
        .ok_or_else(|| format!("vendor {} is not registered", session.vendor_id))?;
    let sandbox = match resolved.sandboxes.as_ref() {
        None => opts.sandbox.clone(),
        Some(_) => sandbox_of(resolved.sandboxes.as_ref(), &session.vendor_id)?,
    };
    let opts = forge_agent::InvokeOptions { sandbox, ..opts.clone() };
    let run = forge_agent::invoke_resumed(vendor, &session.session_id, prompt, &opts)?;
    if run.timed_out {
        return Err(format!("vendor {} timed out on the follow-up turn", session.vendor_id));
    }
    crate::import_after_sandboxed_run(&opts)?;
    if run.reply.trim().is_empty() {
        return Err("the follow-up turn returned an empty reply".to_string());
    }
    Ok(FollowUp {
        reply: run.reply,
        cost_usd: run.cost_usd.unwrap_or(0.0),
        tokens: run.tokens_used.unwrap_or(0),
    })
}

/// The one follow-up an `expect: json` step gets when its reply holds no JSON
/// object. It asks for the verdict alone, so the turn stays cheap.
pub const JSON_VERDICT_REASK: &str = "Your reply held no JSON object. Reply now with only the JSON verdict object for the step you just finished, and nothing else.";

/// Whether the step `exec_id` is waiting on runs an `expect: json` step.
pub fn awaiting_json(db: &Database, exec_id: &str) -> bool {
    db.flow_executions
        .get(exec_id)
        .and_then(|e| db.flow_get(&e.flow_id).and_then(|f| f.steps.iter().find(|s| s.id == e.state.current_step)))
        .is_some_and(|s| matches!(s.expect, FlowExpect::Json))
}

/// Give an `expect: json` reply that holds no JSON object one short turn in
/// the session that wrote it, and use that turn's reply in its place.
///
/// Every caller of [`invoke_step`] passes its call through here, so the reask
/// is the same wherever the step runs. A call that is not a reply, or a reply
/// that is not missing its object, passes through unchanged. When the
/// follow-up fails, the first reply stands and the round stays unclean.
pub fn json_verdict_reask(
    resolved: &ResolvedPolicy,
    opts: &forge_agent::InvokeOptions,
    expect_json: bool,
    call: StepCall,
) -> StepCall {
    let StepCall::Reply { mut reply, mut cost_usd, mut tokens, vendor_id, recovered, duration, session } = call else {
        return call;
    };
    if expect_json && forge_flow::json_reply::holds_no_json_object(&reply) {
        match session.as_ref().map(|s| follow_up_reply(resolved, opts, s, JSON_VERDICT_REASK)) {
            Some(Ok(follow_up)) => {
                println!("the reply held no JSON object, so {vendor_id} was asked once more for the verdict in the same session");
                reply = follow_up.reply;
                cost_usd += follow_up.cost_usd;
                tokens += follow_up.tokens;
            }
            Some(Err(e)) => println!("the verdict follow-up failed, keeping the first reply: {e}"),
            None => println!("the reply held no JSON object and names no session to ask again"),
        }
    }
    StepCall::Reply { reply, cost_usd, tokens, vendor_id, recovered, duration, session }
}

/// Walk `resolved`'s policy for one prompt step. This is the only place a
/// flow-step path spawns a vendor; `flow_engine`, the feature-bound loop and
/// the batch loop all route through here.
pub fn invoke_step(
    db_path: &Path,
    resolved: &ResolvedPolicy,
    opts: &forge_agent::InvokeOptions,
    request: &FailoverRequest,
) -> StepCall {
    invoke_step_opts(db_path, resolved, opts, request, true)
}

/// [`invoke_step`] with the post-call sandbox import switchable; see
/// [`RealCaller::import_after`].
pub fn invoke_step_opts(
    db_path: &Path,
    resolved: &ResolvedPolicy,
    opts: &forge_agent::InvokeOptions,
    request: &FailoverRequest,
    import_after: bool,
) -> StepCall {
    let mut hooks = DurableHooks::at(db_path);
    let mut breaker = match hooks.breakers.load() {
        Ok(b) => b,
        Err(e) => {
            return StepCall::Engineering {
                message: format!("could not read the vendor breaker: {e}"),
            }
        }
    };
    let mut caller = RealCaller {
        vendors: &resolved.vendors,
        sandboxes: resolved.sandboxes.as_ref(),
        opts,
        last_duration: Duration::ZERO,
        last_session: None,
        import_after,
    };
    match run_failover(&resolved.policy, &mut breaker, &mut caller, &mut hooks, request) {
        FailoverOutcome::Replied { record, recovered } => StepCall::Reply {
            reply: record.output.unwrap_or_default(),
            cost_usd: record.cost_usd,
            tokens: record.tokens,
            vendor_id: record.vendor_id,
            recovered,
            duration: caller.last_duration,
            session: if recovered { None } else { caller.last_session.take() },
        },
        FailoverOutcome::Exhausted { next_eligible_at, detail } => StepCall::Exhausted {
            next_eligible_at,
            message: exhausted_message(&detail, next_eligible_at, hooks.now()),
        },
        FailoverOutcome::Engineering { detail, .. } => StepCall::Engineering { message: detail },
    }
}

/// The operator-facing line for an exhausted policy. Carries the words
/// `classify_refusal` keys on, and the retry time when there is one.
pub fn exhausted_message(detail: &str, next_eligible_at: Option<u64>, now: u64) -> String {
    match next_eligible_at {
        Some(at) => format!(
            "vendor exhausted: {detail}. Next eligible retry in {}s (at {at}).",
            at.saturating_sub(now)
        ),
        None => format!("vendor exhausted: {detail}. No vendor in the policy can serve this step."),
    }
}

/// The exactly-once key for a `run:` step at `step_number` of `exec_id`:
/// the step's commands are its input.
pub fn run_step_request(exec_id: &str, step: &FlowStep, step_number: u32) -> FailoverRequest {
    FailoverRequest {
        exec_id: exec_id.to_string(),
        step_id: step.id.clone(),
        step_number,
        prompt: step.run.join("\n"),
        required_capabilities: Vec::new(),
    }
}

/// A recorded outcome for a `run:` step that already ran, if any.
pub fn recover_run_step(db_path: &Path, request: &FailoverRequest) -> Option<String> {
    InvocationStore::at(db_path)
        .completed_for_key(&request.key())
        .ok()
        .flatten()
        .and_then(|r| r.output)
}

/// Start a `wait:` step's clock, or find it already started: the unix second
/// the wait began. Written as a `started` record under the id that
/// [`record_run_step`] later completes, so a restarted workctl resumes the
/// original deadline instead of granting a new one.
pub fn begin_wait(db_path: &Path, request: &FailoverRequest, now: u64) -> Result<u64, String> {
    let key = request.key();
    let store = InvocationStore::at(db_path);
    if let Some(begun) = store.started_for_key(&key)? {
        return Ok(begun.started_at);
    }
    store.put(&StoredInvocation {
        invocation_id: format!("{key}-run"),
        key,
        exec_id: request.exec_id.clone(),
        step_id: request.step_id.clone(),
        step_number: request.step_number,
        vendor_id: RUN_STEP_VENDOR.to_string(),
        model: None,
        attempt: 1,
        input_digest: request.input_digest(),
        status: "started".to_string(),
        output: None,
        cost_usd: 0.0,
        tokens: 0,
        side_effects: Vec::new(),
        detail: Some("wait".to_string()),
        started_at: now,
        finished_at: None,
    })?;
    Ok(now)
}

/// Record that a `run:` step's commands ran and what they produced, as a
/// completed side effect, *before* the flow advances on it. If the advance
/// or its save is lost, the next visit recovers this instead of re-running.
pub fn record_run_step(db_path: &Path, request: &FailoverRequest, outcome: &str, now: u64) -> Result<(), String> {
    let key = request.key();
    InvocationStore::at(db_path).put(&StoredInvocation {
        invocation_id: format!("{key}-run"),
        key,
        exec_id: request.exec_id.clone(),
        step_id: request.step_id.clone(),
        step_number: request.step_number,
        vendor_id: RUN_STEP_VENDOR.to_string(),
        model: None,
        attempt: 1,
        input_digest: request.input_digest(),
        status: "completed".to_string(),
        output: Some(outcome.to_string()),
        cost_usd: 0.0,
        tokens: 0,
        side_effects: vec![StoredSideEffect {
            kind: "run-step".to_string(),
            reference: outcome.to_string(),
            completed: true,
        }],
        detail: None,
        started_at: now,
        finished_at: Some(now),
    })
}

/// When every vendor in `spec`'s policy is open at `now`: the earliest time
/// one reopens. `None` when at least one is eligible (or the spec/breaker
/// cannot be read — then nothing here should park anything).
pub fn policy_exhausted_until(db_path: &Path, spec: &str, now: u64) -> Option<u64> {
    let policy = VendorPolicy::parse(spec).ok()?;
    let breaker = BreakerStore::at(db_path).load().ok()?;
    breaker.next_eligible_at(&policy.vendor_ids(), now)
}

#[cfg(test)]
mod tests {
    include!("tests/vendor_policy.rs");
}
