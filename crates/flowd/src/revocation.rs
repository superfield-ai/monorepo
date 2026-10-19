//! `revoke-everywhere`, authority side: what one node does when told to
//! revoke, and what it refuses afterwards.
//!
//! The coordinator (`forge_core::revocation`) sends an [`Order`]. This node's
//! [`Authority`] then, in this order:
//!
//! 1. denies new use of the subject, persisted before anything else so a
//!    crash afterwards still leaves the subject denied;
//! 2. revokes the sessions that hold it ([`Effects::revoke_sessions`]);
//! 3. cancels the runs that use it ([`Effects::cancel_runs`]);
//! 4. persists the applied generation and returns an [`Ack`] carrying it.
//!
//! If step 2 or 3 fails the authority returns an error and does not advance
//! its applied generation, so the coordinator records the node as failed,
//! never acknowledged. Replays are idempotent and an older order never lowers
//! the applied generation.
//!
//! Enforcement is [`Authority::check_delivery`]: a denied subject is refused,
//! and a subject with a freshness lease ([`Authority::grant_lease`], for
//! higher-risk secrets) is refused once the lease has expired. A state file
//! that exists but cannot be read refuses everything: damage is never read as
//! "nothing revoked". No file at all means nothing was ever revoked, so a node
//! that never received an order behaves exactly as before.
//!
//! [`Effects`] is a trait so tests use fakes. [`ProdEffects`] is the
//! production impl: sessions come from the durable store's subject bindings
//! and runs from the [`LiveRuns`] registry that `resolve_run_step` fills at
//! spawn and clears at exit. [`handle_request`] is what the opt-in
//! authenticated listener (`forge_core::revocation_net`) serves.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use forge_core::revocation::{Ack, DeliverError, Order, Transport};
use forge_core::revocation_net::{Reply, Request};
use serde::{Deserialize, Serialize};

/// File name of the state, inside flowd's `log_root`.
pub const STATE_FILE: &str = "revocation-state.json";

/// Side effects of a revocation on live state.
pub trait Effects {
    /// Revoke every session that holds `subject`; returns how many.
    fn revoke_sessions(&self, kind: &str, subject: &str) -> Result<u32, String>;
    /// Cancel every run affected by `subject`; returns how many.
    fn cancel_runs(&self, kind: &str, subject: &str) -> Result<u32, String>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    applied_generation: u64,
    /// `kind/subject` pairs denied for new use.
    #[serde(default)]
    denied: Vec<String>,
    /// `kind/subject` to the unix second its freshness lease expires.
    #[serde(default)]
    leases: BTreeMap<String, u64>,
}

fn key(kind: &str, subject: &str) -> String {
    format!("{kind}/{subject}")
}

/// This node's revocation authority, backed by one state file.
pub struct Authority<E: Effects> {
    path: PathBuf,
    effects: E,
    /// Serializes state-file read-modify-write across listener threads.
    lock: Mutex<()>,
}

impl<E: Effects> Authority<E> {
    pub fn new(path: impl Into<PathBuf>, effects: E) -> Self {
        Authority {
            path: path.into(),
            effects,
            lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Result<State, String> {
        load(&self.path)
    }

    fn save(&self, s: &State) -> Result<(), String> {
        let tmp = self.path.with_extension("tmp");
        let text = serde_json::to_string(s).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Apply `order`. `Ok` only when new use is denied, sessions are revoked,
    /// runs are cancelled and the generation is persisted.
    pub fn apply(&self, order: &Order) -> Result<Ack, String> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = self.load()?;
        let k = key(&order.kind, &order.subject);
        if !s.denied.contains(&k) {
            s.denied.push(k.clone());
        }
        s.leases.remove(&k);
        self.save(&s)?;
        let sessions = self
            .effects
            .revoke_sessions(&order.kind, &order.subject)
            .map_err(|e| format!("revoking sessions failed: {e}"))?;
        let runs = self
            .effects
            .cancel_runs(&order.kind, &order.subject)
            .map_err(|e| format!("cancelling runs failed: {e}"))?;
        s.applied_generation = s.applied_generation.max(order.generation);
        self.save(&s)?;
        Ok(Ack {
            applied_generation: s.applied_generation,
            denied_new_use: true,
            sessions_revoked: sessions,
            runs_cancelled: runs,
        })
    }

    /// Give a higher-risk secret a freshness lease ending at `expires_at`.
    /// Refused for a denied subject.
    pub fn grant_lease(&self, kind: &str, subject: &str, expires_at: u64) -> Result<(), String> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = self.load()?;
        let k = key(kind, subject);
        if s.denied.contains(&k) {
            return Err(format!("{k} is revoked; a lease cannot be granted"));
        }
        s.leases.insert(k, expires_at);
        self.save(&s)
    }

    /// A freshness check-in: move an existing lease out to `expires_at`
    /// (never earlier). A subject with no lease is left without one: a
    /// check-in never creates a lease. Refused for a denied subject.
    pub fn renew_lease(&self, kind: &str, subject: &str, expires_at: u64) -> Result<(), String> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = self.load()?;
        let k = key(kind, subject);
        if s.denied.contains(&k) {
            return Err(format!("{k} is revoked; a lease cannot be renewed"));
        }
        match s.leases.get_mut(&k) {
            Some(exp) => {
                *exp = (*exp).max(expires_at);
                self.save(&s)
            }
            None => Ok(()),
        }
    }

    /// May `subject` be delivered at `now`?
    pub fn check_delivery(&self, kind: &str, subject: &str, now: u64) -> Result<(), String> {
        check_delivery(&self.path, kind, subject, now)
    }
}

fn load(path: &Path) -> Result<State, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t)
            .map_err(|e| format!("revocation state {} is unreadable: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!(
            "revocation state {} is unreadable: {e}",
            path.display()
        )),
    }
}

/// The delivery check against a state file, for callers that hold no
/// [`Authority`] (the run path). Fails closed on a damaged file.
pub fn check_delivery(path: &Path, kind: &str, subject: &str, now: u64) -> Result<(), String> {
    let s = load(path)?;
    let k = key(kind, subject);
    if s.denied.contains(&k) {
        return Err(format!("{kind} '{subject}' has been revoked on this node"));
    }
    if let Some(exp) = s.leases.get(&k) {
        if now >= *exp {
            return Err(format!(
                "freshness lease for {kind} '{subject}' expired; delivery refused until it is renewed"
            ));
        }
    }
    Ok(())
}

/// An [`Authority`] is a coordinator transport to one node.
impl<E: Effects> Transport for Authority<E> {
    fn deliver(&self, _node: &str, order: &Order) -> Result<Ack, DeliverError> {
        self.apply(order).map_err(DeliverError::Failed)
    }
}

/// One run that is live in this flowd and the secrets it was given.
struct LiveRun {
    secrets: Vec<String>,
    cancelled: Arc<AtomicBool>,
    /// `forgectl-ci-cancel-command`: the submitting uid and project, which
    /// alone may cancel the run. `None` for a run registered without one.
    owner: Option<(u32, String)>,
    /// Who cancelled the run, when an operator did; written to its ledger
    /// line as `stopped_by`.
    stopped_by: Arc<Mutex<Option<String>>>,
}

/// One live run [`LiveRuns::matching`] found for a cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRunOwner {
    pub run_id: String,
    pub owner: Option<(u32, String)>,
}

/// The live runs, keyed by run id. `resolve_run_step` registers a run
/// before it checks or reads any secret and the [`RunGuard`] clears it on
/// every exit path, so a revocation that lands at any point either sees the
/// run here or the run sees the denial.
#[derive(Default)]
pub struct LiveRuns {
    runs: Mutex<BTreeMap<String, LiveRun>>,
}

/// Clears its run from the registry when dropped.
pub struct RunGuard {
    registry: Arc<LiveRuns>,
    run_id: String,
    cancelled: Arc<AtomicBool>,
    stopped_by: Arc<Mutex<Option<String>>>,
}

impl RunGuard {
    /// Has a revocation cancelled this run? Checked right before spawn.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Who cancelled this run through `cancel_run`, if anyone did.
    pub fn stopped_by(&self) -> Option<String> {
        self.stopped_by
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut runs = self.registry.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.remove(&self.run_id);
    }
}

impl LiveRuns {
    pub fn register(self: &Arc<Self>, run_id: &str, secrets: &[String]) -> RunGuard {
        self.register_owned(run_id, secrets, None)
    }

    /// [`Self::register`], recording the uid and project that alone may
    /// cancel the run (`forgectl-ci-cancel-command`).
    pub fn register_owned(
        self: &Arc<Self>,
        run_id: &str,
        secrets: &[String],
        owner: Option<(u32, String)>,
    ) -> RunGuard {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped_by = Arc::new(Mutex::new(None));
        self.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(
            run_id.to_string(),
            LiveRun {
                secrets: secrets.to_vec(),
                cancelled: cancelled.clone(),
                owner,
                stopped_by: stopped_by.clone(),
            },
        );
        RunGuard {
            registry: self.clone(),
            run_id: run_id.to_string(),
            cancelled,
            stopped_by,
        }
    }

    /// Live runs named by `handle`: the run whose id is exactly `handle`,
    /// or, when `handle` is all digits, every run that client process
    /// submitted (`<pid>-<n>-<step>`).
    pub fn matching(&self, handle: &str) -> Vec<LiveRunOwner> {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.iter()
            .filter(|(id, _)| run_id_matches(id, handle))
            .map(|(id, r)| LiveRunOwner {
                run_id: id.clone(),
                owner: r.owner.clone(),
            })
            .collect()
    }

    /// Mark `run_id` cancelled by an operator: the run's own thread stops
    /// its container and records `reason` as `stopped_by`. False when the
    /// run is no longer live.
    pub fn cancel_by_operator(&self, run_id: &str, reason: &str) -> bool {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(r) = runs.get(run_id) else {
            return false;
        };
        *r.stopped_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.to_string());
        r.cancelled.store(true, Ordering::SeqCst);
        true
    }

    /// Has `run_id` been cancelled (by an operator or a revocation)? A run
    /// that is not live reads false.
    pub fn is_run_cancelled(&self, run_id: &str) -> bool {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .is_some_and(|r| r.cancelled.load(Ordering::SeqCst))
    }

    /// Run ids currently registered.
    pub fn ids(&self) -> Vec<String> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// Run ids whose request secrets include `secret`.
    pub fn using_secret(&self, secret: &str) -> Vec<String> {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.iter()
            .filter(|(_, r)| r.secrets.iter().any(|s| s == secret))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn mark_cancelled(&self, run_id: &str) {
        if let Some(r) = self
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
        {
            r.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

/// Does run id `id` answer to `handle`? Exactly, or as one step of the
/// client process `handle` names when `handle` is all digits.
pub fn run_id_matches(id: &str, handle: &str) -> bool {
    if handle.is_empty() {
        return false;
    }
    id == handle
        || (handle.bytes().all(|b| b.is_ascii_digit())
            && id
                .strip_prefix(handle)
                .is_some_and(|rest| rest.starts_with('-')))
}

/// The registry flowd's run path fills.
pub fn live_runs() -> &'static Arc<LiveRuns> {
    static RUNS: std::sync::OnceLock<Arc<LiveRuns>> = std::sync::OnceLock::new();
    RUNS.get_or_init(|| Arc::new(LiveRuns::default()))
}

/// How a run's containers are stopped; returns how many were stopped.
pub type Stopper = Box<dyn Fn(&str) -> Result<u32, String> + Send + Sync>;

/// Stop the containers labeled for `run_id` in this flowd instance.
pub fn stop_run_containers(run_id: &str) -> Result<u32, String> {
    let run = format!("{}={run_id}", crate::reconcile::RUN_LABEL_KEY);
    let ids = crate::spawn::containers_with_labels(&[&run, &crate::reconcile::instance_label()])?;
    for id in &ids {
        crate::spawn::remove_container(id)?;
    }
    Ok(ids.len() as u32)
}

/// Production [`Effects`]: durable-store sessions and the live-run registry.
pub struct ProdEffects {
    sessions: Option<Arc<forge_flowd_proto_grpc::DurableStore>>,
    runs: Arc<LiveRuns>,
    stopper: Stopper,
}

impl ProdEffects {
    pub fn new(sessions: Option<Arc<forge_flowd_proto_grpc::DurableStore>>) -> Self {
        ProdEffects {
            sessions,
            runs: live_runs().clone(),
            stopper: Box::new(stop_run_containers),
        }
    }

    /// Swap the registry and container stopper (tests).
    pub fn with_runs(mut self, runs: Arc<LiveRuns>, stopper: Stopper) -> Self {
        self.runs = runs;
        self.stopper = stopper;
        self
    }
}

impl Effects for ProdEffects {
    /// Revokes, through the durable store's revoke path, every live session
    /// bound to `kind/subject`. With no durable store or no binding there is
    /// nothing enumerated, which is `Ok(0)` and nothing else.
    fn revoke_sessions(&self, kind: &str, subject: &str) -> Result<u32, String> {
        let Some(store) = &self.sessions else {
            return Ok(0);
        };
        let k = key(kind, subject);
        let mut total = 0u32;
        // Re-listed each pass: revoking a parent revokes its bound children.
        while let Some(id) = store.sessions_bound_to(&k).into_iter().next() {
            let (_, _, n) = store
                .revoke_session_as_authority(&id, false)
                .map_err(|e| format!("session {id}: {}", e.message()))?;
            total += n;
        }
        Ok(total)
    }

    /// Cancels exactly the live runs whose secrets include `subject` (kind
    /// `secret`); a run for another secret is untouched.
    fn cancel_runs(&self, kind: &str, subject: &str) -> Result<u32, String> {
        if kind != forge_core::revocation::KIND_SECRET {
            return Ok(0);
        }
        let ids = self.runs.using_secret(subject);
        for id in &ids {
            self.runs.mark_cancelled(id);
            (self.stopper)(id).map_err(|e| format!("run {id}: {e}"))?;
        }
        Ok(ids.len() as u32)
    }
}

/// What the authenticated listener does with one request. `now` is the
/// node's clock, injected so lease tests need no sleeping.
pub fn handle_request<E: Effects>(a: &Authority<E>, req: Request, now: u64) -> Reply {
    let refused = |reason: String| Reply::Refused { reason };
    match req {
        Request::Revoke { order } => match a.apply(&order) {
            Ok(ack) => Reply::Ack { ack },
            Err(e) => refused(e),
        },
        Request::Lease {
            kind,
            subject,
            secs,
        } => match a.grant_lease(&kind, &subject, now.saturating_add(secs)) {
            Ok(()) => Reply::Done,
            Err(e) => refused(e),
        },
        Request::Checkin {
            kind,
            subject,
            secs,
        } => match a.renew_lease(&kind, &subject, now.saturating_add(secs)) {
            Ok(()) => Reply::Done,
            Err(e) => refused(e),
        },
    }
}

#[cfg(test)]
#[path = "revocation_tests.rs"]
mod revocation_tests;
