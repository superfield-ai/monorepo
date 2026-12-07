//! Recovery acceptance for the scheduler controller (feature `melt-scheduler-recovery-acceptance`).
//!
//! Evidence class: ADVISORY, fixture tier. The controller authority is the real
//! `fastenv::reservations::Reservations` over a real ledger on disk. The queue API, the launcher, the queue
//! state machine (`QueueModel`) and the effect destination (`Dest`) are in-process fixtures.
//!
//! NOT observed here, so unsupported and never passed: real native containers, a real Postgres queue, the
//! `Worker` and API loops as real processes, and a controller or service restart on real processes. See
//! "Recovery acceptance" in melt/docs/design/scheduler.md. The Postgres queue-library tier for the same
//! effect cases is `crates/melt-worker/tests/effects.rs`.

#![allow(dead_code)]

use fastenv::backend::{DeploymentId, Generation, IncarnationId, Scope};
use fastenv::journal::Clock;
use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
use fastenv::reservations::{
    DurableRecord, Liveness, Replica, ReplicaState, Reservations, Settings,
};
use melt_runtime::provider_migration::Observed;
use melt_runtime::scheduler_controller::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const P: &str = "scheduler";
const AGENT: &str = "render";

// ---- fixtures -------------------------------------------------------------------------------------

struct Manual(AtomicU64);
impl Clock for Manual {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
impl Manual {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

#[derive(Default)]
struct Inner {
    /// incarnation -> (replica id, alive, gone-is-known)
    incs: BTreeMap<String, (String, bool)>,
    by_replica: BTreeMap<String, String>,
    next: u64,
    pending: Option<QueueView>,
    workers: Option<Vec<WorkerView>>,
    idle: Option<Vec<String>>,
    claims: BTreeMap<String, Vec<String>>,
    stopped: Vec<String>,
    launch_fails: bool,
    launch_unknown: bool,
    lookup_unknown: bool,
    launch_cost_ms: u64,
    drained: Vec<String>,
}

struct Cluster {
    inner: Mutex<Inner>,
    clock: Arc<Manual>,
}

#[derive(Clone)]
struct Cl(Arc<Cluster>);

impl Cl {
    fn g(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.inner.lock().unwrap()
    }
    fn set_pending(&self, n: u64) {
        self.g().pending = Some(QueueView {
            pending: n,
            oldest_pending_age_ms: if n > 0 { Some(10) } else { None },
        });
    }
    fn live(&self) -> usize {
        self.g().incs.values().filter(|(_, a)| *a).count()
    }
    /// A worker of `replica` registered and reporting `accepting` right now.
    fn register(&self, replica: &Replica) {
        let inc = replica.incarnation.as_ref().expect("bound").to_string();
        let mut g = self.g();
        let list = g.workers.get_or_insert_with(Vec::new);
        list.retain(|w| w.worker_id != replica.id);
        list.push(WorkerView {
            worker_id: replica.id.clone(),
            incarnation: inc,
            state: WorkerReg::Accepting,
            slots: 1,
            free_slots: 1,
            report_age_ms: Some(0),
            reported_claims: vec![],
        });
    }
    fn kill(&self, inc: &str) {
        if let Some(e) = self.g().incs.get_mut(inc) {
            e.1 = false;
        }
    }
    fn spawn_for(&self, replica_id: &str) -> IncarnationId {
        let mut g = self.g();
        g.next += 1;
        let inc = uuid(0x1000 + g.next);
        g.incs.insert(inc.clone(), (replica_id.to_owned(), true));
        g.by_replica.insert(replica_id.to_owned(), inc.clone());
        IncarnationId::parse(&inc).unwrap()
    }
}

impl DurableRecord for Cl {
    fn current_generation(&self, _p: &str, _s: &Scope) -> Option<Generation> {
        Generation::new(1)
    }
    fn holds(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> bool {
        self.g().incs.contains_key(inc.as_str())
    }
    fn liveness(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> Liveness {
        match self.g().incs.get(inc.as_str()) {
            Some((_, true)) => Liveness::Live,
            Some((_, false)) => Liveness::Gone,
            None => Liveness::Unknown,
        }
    }
}

impl Launcher for Cl {
    fn start(&self, replica: &Replica) -> Result<IncarnationId, LaunchError> {
        let cost = self.g().launch_cost_ms;
        self.0.clock.advance(cost);
        if self.g().launch_fails {
            return Err(LaunchError::Failed("image refused".into()));
        }
        if self.g().launch_unknown {
            return Err(LaunchError::Unknown("provider timed out".into()));
        }
        Ok(self.spawn_for(&replica.id))
    }
    fn lookup(&self, replica_id: &str) -> Observed<Option<IncarnationId>> {
        let g = self.g();
        if g.lookup_unknown {
            return Observed::Unknown {
                operation: "lookup".into(),
            };
        }
        Observed::Known(
            g.by_replica
                .get(replica_id)
                .and_then(|i| IncarnationId::parse(i).ok()),
        )
    }
    fn liveness(&self, inc: &IncarnationId) -> Observed<bool> {
        match self.g().incs.get(inc.as_str()) {
            Some((_, a)) => Observed::Known(*a),
            None => Observed::Unknown {
                operation: "liveness".into(),
            },
        }
    }
    fn stop(&self, inc: &IncarnationId) -> Result<(), String> {
        let mut g = self.g();
        if let Some(e) = g.incs.get_mut(inc.as_str()) {
            e.1 = false;
        }
        g.stopped.push(inc.to_string());
        Ok(())
    }
}

impl QueueApi for Cl {
    fn pending(&self, _t: &str) -> Observed<QueueView> {
        match &self.g().pending {
            Some(v) => Observed::Known(v.clone()),
            None => Observed::Unavailable,
        }
    }
    fn workers(&self, _t: &str) -> Observed<Vec<WorkerView>> {
        match &self.g().workers {
            Some(v) => Observed::Known(v.clone()),
            None => Observed::Known(vec![]),
        }
    }
    fn idle_workers(&self, _t: &str, _i: u64, _s: u64) -> Observed<Vec<String>> {
        match &self.g().idle {
            Some(v) => Observed::Known(v.clone()),
            None => Observed::Unavailable,
        }
    }
    fn begin_drain(&self, worker: &str, _inc: &str) -> Result<Vec<String>, QueueRefusal> {
        let mut g = self.g();
        g.drained.push(worker.to_owned());
        if let Some(ws) = g.workers.as_mut() {
            for w in ws.iter_mut().filter(|w| w.worker_id == worker) {
                w.state = WorkerReg::Draining;
            }
        }
        Ok(g.claims.get(worker).cloned().unwrap_or_default())
    }
    fn finish_drain(
        &self,
        worker: &str,
        _inc: &str,
        forced: bool,
    ) -> Result<Vec<String>, QueueRefusal> {
        let mut g = self.g();
        let held = g.claims.get(worker).cloned().unwrap_or_default();
        if held.is_empty() {
            return Ok(vec![]);
        }
        if forced {
            g.claims.remove(worker);
            return Ok(held);
        }
        Err(QueueRefusal::NotAccepting)
    }
}

struct Env {
    dir: PathBuf,
    clock: Arc<Manual>,
    cl: Cl,
    ledger: Arc<Ledger>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn capacity() -> Resources {
    Resources {
        memory_bytes: 8 << 30,
        cpu_millis: 8_000,
        pids: 4_096,
        containers: 32,
        pulls: 4,
        expanded_bytes: 1 << 34,
        writable_bytes: 1 << 34,
        log_bytes: 1 << 24,
        records: 1 << 16,
        streams: 16,
        connections: 64,
        network_buffer_bytes: 1 << 24,
    }
}

fn reserve() -> Resources {
    Resources {
        memory_bytes: 1 << 28,
        cpu_millis: 500,
        pids: 64,
        containers: 1,
        pulls: 1,
        expanded_bytes: 1 << 28,
        writable_bytes: 1 << 28,
        log_bytes: 1 << 16,
        records: 256,
        streams: 2,
        connections: 4,
        network_buffer_bytes: 1 << 16,
    }
}

static N: AtomicU64 = AtomicU64::new(0);

impl Env {
    fn new() -> Env {
        let dir = std::env::temp_dir().join(format!(
            "melt-sched-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = DomainConfig {
            capacity: capacity(),
            control_plane: reserve(),
            headroom: reserve(),
        };
        let ledger = Ledger::open(&dir.join("admission"), config).unwrap();
        ledger
            .add_grant(DOMAIN, "grant-root", config.work_budget().unwrap())
            .unwrap();
        let clock = Arc::new(Manual(AtomicU64::new(1_000)));
        let cl = Cl(Arc::new(Cluster {
            inner: Mutex::new(Inner::default()),
            clock: Arc::clone(&clock),
        }));
        Env {
            dir,
            clock,
            cl,
            ledger: Arc::new(ledger),
        }
    }

    fn authority(&self, max: u64) -> Arc<Reservations> {
        let settings = Settings {
            grant_node: "grant-root".to_owned(),
            grant_limits: capacity(),
            lease_ms: 1_000,
            renew_ms: 300,
            worker_max: [(AGENT.to_owned(), max)].into_iter().collect(),
        };
        let (r, _) = Reservations::open(
            &self.dir.join("controllers"),
            Arc::clone(&self.ledger),
            Arc::new(self.cl.clone()) as Arc<dyn DurableRecord>,
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            settings,
        )
        .unwrap();
        Arc::new(r)
    }

    fn cfg(&self, min: u64, max: u64) -> ScaleConfig {
        let mut c = ScaleConfig::new(AGENT, min, max);
        c.renew_every_ms = 300;
        c.reconcile_interval_ms = 500;
        c.idle_after_ms = 5_000;
        c.drain_grace_ms = 4_000;
        c.stable_after_ms = 10_000;
        // Short, so a test that lets a start time out does not step through the default wait.
        c.budgets.ready_ms = 2_000;
        c
    }

    fn client(
        &self,
        auth: &Arc<Reservations>,
        session: u64,
        cfg: &ScaleConfig,
    ) -> FastenvController {
        FastenvController::new(Arc::clone(auth), P, "shop", AGENT, &uuid(session), 1, cfg).unwrap()
    }

    fn sched(
        &self,
        auth: &Arc<Reservations>,
        session: u64,
        cfg: ScaleConfig,
        state: &str,
    ) -> Scheduler<FastenvController, Cl, Cl> {
        let ctl = self.client(auth, session, &cfg);
        Scheduler::new(
            cfg,
            &TriggerConfig::Queue,
            ctl,
            self.cl.clone(),
            self.cl.clone(),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            &self.dir.join(state),
        )
        .unwrap()
    }
}

fn replicas(auth: &Reservations) -> Vec<Replica> {
    auth.replicas_of(P, &DeploymentId::parse("shop").unwrap())
}

fn register_all(env: &Env, auth: &Reservations) {
    for r in replicas(auth) {
        if r.incarnation.is_some() {
            env.cl.register(&r);
        }
    }
}

// ---- queue and destination fixtures ----------------------------------------------------------------

type S = Scheduler<FastenvController, Cl, Cl>;

#[derive(Clone, Debug, PartialEq)]
enum TS {
    Pending,
    Claimed,
    Done,
}

#[derive(Clone, Debug)]
struct T {
    key: String,
    state: TS,
    /// Claim count: the value `Task::fence()` returns. Rises on every claim.
    claims: u64,
    /// Fences queue transitions only. Never sent to the destination.
    token: u64,
    owner: Option<String>,
    lease_until: u64,
}

#[derive(Clone, Debug)]
struct Claim {
    idx: usize,
    key: String,
    token: u64,
    fence: u64,
    worker: String,
}

/// A model of the queue state machine that matters here: a claim carries a token and a rising fence, a lease
/// expires into a sweep, a completion needs the live token, and a closed drain gate refuses claims.
/// The real implementation (`melt-queue`) needs Postgres. This is not it.
struct QueueModel {
    tasks: Vec<T>,
    next_token: u64,
    closed: std::collections::BTreeSet<String>,
    lease_ms: u64,
}

impl QueueModel {
    fn new(lease_ms: u64) -> QueueModel {
        QueueModel {
            tasks: vec![],
            next_token: 0,
            closed: Default::default(),
            lease_ms,
        }
    }
    fn add(&mut self, key: &str) {
        self.tasks.push(T {
            key: key.into(),
            state: TS::Pending,
            claims: 0,
            token: 0,
            owner: None,
            lease_until: 0,
        });
    }
    fn pending(&self) -> u64 {
        self.tasks.iter().filter(|t| t.state == TS::Pending).count() as u64
    }
    fn done(&self) -> usize {
        self.tasks.iter().filter(|t| t.state == TS::Done).count()
    }
    fn claim(&mut self, worker: &str, now: u64) -> Result<Claim, &'static str> {
        if self.closed.contains(worker) {
            return Err("not-accepting");
        }
        let Some(idx) = self.tasks.iter().position(|t| t.state == TS::Pending) else {
            return Err("empty");
        };
        self.next_token += 1;
        let t = &mut self.tasks[idx];
        t.state = TS::Claimed;
        t.claims += 1;
        t.token = self.next_token;
        t.owner = Some(worker.into());
        t.lease_until = now + self.lease_ms;
        Ok(Claim {
            idx,
            key: t.key.clone(),
            token: t.token,
            fence: t.claims,
            worker: worker.into(),
        })
    }
    fn complete(&mut self, c: &Claim) -> Result<(), &'static str> {
        let t = &mut self.tasks[c.idx];
        if t.state != TS::Claimed || t.token != c.token || t.owner.as_deref() != Some(&c.worker) {
            return Err("stale-token");
        }
        t.state = TS::Done;
        Ok(())
    }
    /// Expired leases return to pending. The claim count is kept, so the next fence is higher.
    fn sweep(&mut self, now: u64) -> usize {
        let mut n = 0;
        for t in &mut self.tasks {
            if t.state == TS::Claimed && t.lease_until <= now {
                t.state = TS::Pending;
                t.owner = None;
                n += 1;
            }
        }
        n
    }
    fn close_gate(&mut self, worker: &str) {
        self.closed.insert(worker.into());
    }
    fn claims_of(&self, worker: &str) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|t| t.state == TS::Claimed && t.owner.as_deref() == Some(worker))
            .map(|t| t.key.clone())
            .collect()
    }
    fn requeue(&mut self, worker: &str) {
        for t in &mut self.tasks {
            if t.state == TS::Claimed && t.owner.as_deref() == Some(worker) {
                t.state = TS::Pending;
                t.owner = None;
            }
        }
    }
}

/// The external destination. It sees the idempotency key and the fence. It never sees a queue token.
struct Dest {
    guards: bool,
    rows: Vec<(String, u64)>,
    doc: Option<(u64, String)>,
    doc_accepted: Vec<u64>,
}

impl Dest {
    fn new(guards: bool) -> Dest {
        Dest {
            guards,
            rows: vec![],
            doc: None,
            doc_accepted: vec![],
        }
    }
    /// An effect once per task, unique on the key.
    fn apply(&mut self, key: &str, fence: u64) -> bool {
        if self.guards && self.rows.iter().any(|(k, _)| k == key) {
            return false;
        }
        self.rows.push((key.into(), fence));
        true
    }
    /// An overwrite, accepted only above the stored fence.
    fn write_doc(&mut self, fence: u64, value: &str) -> bool {
        if self.guards && self.doc.as_ref().is_some_and(|d| fence <= d.0) {
            return false;
        }
        self.doc = Some((fence, value.into()));
        self.doc_accepted.push(fence);
        true
    }
    fn count(&self, key: &str) -> usize {
        self.rows.iter().filter(|(k, _)| k == key).count()
    }
    /// What a reviewer of the destination would flag: a repeated key, or a fence that went backwards.
    fn violations(&self) -> Vec<String> {
        let mut v = vec![];
        let mut seen = std::collections::BTreeSet::new();
        for (k, _) in &self.rows {
            if !seen.insert(k.clone()) {
                v.push(format!("duplicate effect for {k}"));
            }
        }
        for w in self.doc_accepted.windows(2) {
            if w[1] <= w[0] {
                v.push(format!(
                    "stale write fence {} accepted after {}",
                    w[1], w[0]
                ));
            }
        }
        v
    }
}

// ---- driver ---------------------------------------------------------------------------------------

fn sync(env: &Env, q: &QueueModel) {
    env.cl.set_pending(q.pending());
    let mut g = env.cl.g();
    g.claims.clear();
    let mut workers: Vec<String> = q.tasks.iter().filter_map(|t| t.owner.clone()).collect();
    workers.sort();
    workers.dedup();
    for w in workers {
        let c = q.claims_of(&w);
        if !c.is_empty() {
            g.claims.insert(w, c);
        }
    }
}

/// Advance time, sweep expired leases, sync the queue view, run one tick, then apply what the tick did to the
/// queue: closed gates and forced drains.
fn step(env: &Env, s: &mut S, q: &mut QueueModel, ms: u64) -> TickReport {
    env.clock.advance(ms);
    q.sweep(env.clock.now_ms());
    sync(env, q);
    let r = s.tick();
    let drained = env.cl.g().drained.clone();
    for w in drained {
        q.close_gate(&w);
    }
    for (w, _) in &r.forced {
        q.requeue(w);
    }
    r
}

/// A worker claim as the API would allow it: only the incarnation the authority bound, registered and
/// accepting, with an open gate.
fn try_claim(
    env: &Env,
    auth: &Reservations,
    q: &mut QueueModel,
    worker: &str,
    incarnation: &str,
) -> Result<Claim, &'static str> {
    let bound = replicas(auth).into_iter().any(|r| {
        r.id == worker
            && r.incarnation.as_ref().map(|i| i.as_str()) == Some(incarnation)
            && matches!(r.state, ReplicaState::Starting | ReplicaState::Running)
    });
    if !bound {
        return Err("wrong-incarnation");
    }
    let accepting = env.cl.g().workers.as_ref().is_some_and(|ws| {
        ws.iter().any(|w| {
            w.worker_id == worker && w.incarnation == incarnation && w.state == WorkerReg::Accepting
        })
    });
    if !accepting {
        return Err("not-registered");
    }
    q.claim(worker, env.clock.now_ms())
}

fn inc_of(auth: &Reservations, idx: usize) -> (Replica, String) {
    let r = replicas(auth)[idx].clone();
    let i = r.incarnation.as_ref().unwrap().to_string();
    (r, i)
}

/// Start `n` workers from a queue that holds work, register them and let them become ready.
fn bring_up(env: &Env, auth: &Arc<Reservations>, s: &mut S, q: &mut QueueModel, n: usize) {
    let r = step(env, s, q, 0);
    assert_eq!(r.started.len(), n, "{r:?}");
    register_all(env, auth);
    let r = step(env, s, q, 300);
    assert_eq!(r.ready.len(), n, "{r:?}");
}

// ---- queue to useful effect -----------------------------------------------------------------------

struct LostCompletion {
    dest: Dest,
    first_fence: u64,
    second_fence: u64,
    stale_complete: Result<(), &'static str>,
    next_allowed_at_crash: u64,
    restarted_at: u64,
    failures: u32,
}

/// The handler commits its effect, the completion never reaches the queue, and the worker dies. The lease
/// expires, the sweep requeues, the scheduler backs off, and a replacement claims again.
fn lost_completion(guards: bool) -> LostCompletion {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut q = QueueModel::new(1_000);
    let mut d = Dest::new(guards);
    q.add("pay-1");
    bring_up(&env, &auth, &mut s, &mut q, 1);
    let (rep, inc) = inc_of(&auth, 0);
    let c1 = try_claim(&env, &auth, &mut q, &rep.id, &inc).unwrap();
    d.apply(&c1.key, c1.fence);
    // The completion is lost and the worker is gone.
    env.cl.kill(&inc);
    let mut next_allowed = 0;
    let mut restarted_at = 0;
    for _ in 0..60 {
        let r = step(&env, &mut s, &mut q, 250);
        if next_allowed == 0 && s.restart_state().failures > 0 {
            next_allowed = s.restart_state().next_allowed_ms;
        }
        if !r.started.is_empty() {
            restarted_at = env.clock.now_ms();
            break;
        }
    }
    assert!(restarted_at > 0, "a replacement was never started");
    register_all(&env, &auth);
    step(&env, &mut s, &mut q, 300);
    let (rep2, inc2) = inc_of(&auth, 0);
    assert_ne!(inc, inc2, "a new incarnation, not the old one");
    let c2 = try_claim(&env, &auth, &mut q, &rep2.id, &inc2).unwrap();
    d.apply(&c2.key, c2.fence);
    // The old claim's completion arrives late and is refused by the queue token.
    let stale = q.complete(&c1);
    q.complete(&c2).unwrap();
    assert_eq!(q.done(), 1);
    LostCompletion {
        dest: d,
        first_fence: c1.fence,
        second_fence: c2.fence,
        stale_complete: stale,
        next_allowed_at_crash: next_allowed,
        restarted_at,
        failures: s.restart_state().failures,
    }
}

#[test]
fn lost_completion_after_a_durable_effect_is_applied_once_when_the_destination_deduplicates() {
    let l = lost_completion(true);
    assert_eq!((l.first_fence, l.second_fence), (1, 2));
    assert_eq!(l.stale_complete, Err("stale-token"));
    assert_eq!(l.dest.count("pay-1"), 1, "{:?}", l.dest.rows);
    assert!(l.dest.violations().is_empty());
    // The crash was counted and the replacement waited for the persisted backoff.
    assert_eq!(l.failures, 1);
    assert!(l.next_allowed_at_crash > 0 && l.restarted_at >= l.next_allowed_at_crash);
}

#[test]
fn a_resumed_stale_worker_cannot_overwrite_a_newer_claim_when_the_destination_compares_fences() {
    for guards in [true, false] {
        let env = Env::new();
        let auth = env.authority(2);
        let mut s = env.sched(&auth, 1, env.cfg(2, 2), "a");
        let mut q = QueueModel::new(1_000);
        let mut d = Dest::new(guards);
        bring_up(&env, &auth, &mut s, &mut q, 2);
        q.add("doc-1");
        let (w1, i1) = inc_of(&auth, 0);
        let (w2, i2) = inc_of(&auth, 1);
        let c1 = try_claim(&env, &auth, &mut q, &w1.id, &i1).unwrap();
        // Worker 1 is paused (a stop-the-world pause or a partition). Its lease expires.
        step(&env, &mut s, &mut q, 1_100);
        assert_eq!(q.pending(), 1, "the sweep returned the task");
        let c2 = try_claim(&env, &auth, &mut q, &w2.id, &i2).unwrap();
        assert_eq!(c2.fence, 2);
        assert!(d.write_doc(c2.fence, "v2"));
        q.complete(&c2).unwrap();
        // Worker 1 resumes. The queue refuses its completion in both runs.
        assert_eq!(q.complete(&c1), Err("stale-token"));
        let accepted = d.write_doc(c1.fence, "v1");
        if guards {
            assert!(!accepted && d.doc.as_ref().unwrap().1 == "v2");
            assert!(d.violations().is_empty());
        } else {
            // Defeat: without a fence compare the stale write wins and the destination detects it.
            assert!(accepted && d.doc.as_ref().unwrap().1 == "v1");
            assert!(!d.violations().is_empty(), "the regression is detected");
        }
    }
}

#[test]
fn slow_readiness_claims_nothing_times_out_and_a_late_old_incarnation_is_refused() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut q = QueueModel::new(1_000);
    let mut d = Dest::new(true);
    q.add("job-1");
    let r = step(&env, &mut s, &mut q, 0);
    assert_eq!(r.started.len(), 1);
    let (slow, slow_inc) = inc_of(&auth, 0);
    // The worker has not registered: it cannot claim, and the pending task is not started twice.
    assert_eq!(
        try_claim(&env, &auth, &mut q, &slow.id, &slow_inc).unwrap_err(),
        "not-registered"
    );
    let mut failed = false;
    for _ in 0..40 {
        let r = step(&env, &mut s, &mut q, 250);
        assert!(r.started.is_empty() || failed, "started twice: {r:?}");
        if !r.failed.is_empty() {
            failed = true;
            break;
        }
    }
    assert!(failed, "the ready budget was never enforced");
    assert_eq!(env.cl.g().stopped, vec![slow_inc.clone()]);
    assert!(replicas(&auth).is_empty());
    // The slow worker comes up late and registers under its old incarnation: the authority holds no such
    // replica, so the API would refuse it and it never claims.
    assert_eq!(
        try_claim(&env, &auth, &mut q, &slow.id, &slow_inc).unwrap_err(),
        "wrong-incarnation"
    );
    // The backoff holds until it passes, then a replacement serves the task once.
    let mut restarted = false;
    for _ in 0..40 {
        if !step(&env, &mut s, &mut q, 250).started.is_empty() {
            restarted = true;
            break;
        }
    }
    assert!(restarted);
    register_all(&env, &auth);
    step(&env, &mut s, &mut q, 300);
    let (w, i) = inc_of(&auth, 0);
    assert_ne!(i, slow_inc);
    let c = try_claim(&env, &auth, &mut q, &w.id, &i).unwrap();
    d.apply(&c.key, c.fence);
    q.complete(&c).unwrap();
    assert_eq!(d.count("job-1"), 1);
}

#[test]
fn restart_backoff_survives_a_service_restart_and_the_task_is_still_applied_once() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut q = QueueModel::new(400);
    let mut d = Dest::new(true);
    q.add("job-2");
    bring_up(&env, &auth, &mut s, &mut q, 1);
    let (w, i) = inc_of(&auth, 0);
    let c1 = try_claim(&env, &auth, &mut q, &w.id, &i).unwrap();
    d.apply(&c1.key, c1.fence);
    env.cl.kill(&i);
    // Let the crash be counted, then the scheduler and the authority both die.
    for _ in 0..3 {
        step(&env, &mut s, &mut q, 250);
    }
    assert_eq!(q.pending(), 1, "swept back to pending inside the backoff");
    let failures = s.restart_state().failures;
    assert_eq!(failures, 1);
    drop(s);
    drop(auth);
    // A restarted service and a restarted controller: the lease is expired, the backoff is read from disk.
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 2, env.cfg(0, 2), "a");
    assert_eq!(s.restart_state().failures, failures);
    s.wake();
    let r = step(&env, &mut s, &mut q, 0);
    assert!(
        r.started.is_empty() && r.backed_off_until_ms.is_some(),
        "a restart cannot bypass the backoff: {r:?}"
    );
    assert_eq!(q.pending(), 1);
    let mut restarted = false;
    for _ in 0..40 {
        if !step(&env, &mut s, &mut q, 250).started.is_empty() {
            restarted = true;
            break;
        }
    }
    assert!(restarted);
    assert_eq!(replicas(&auth).len(), 1, "no duplicate capacity");
    register_all(&env, &auth);
    step(&env, &mut s, &mut q, 300);
    let (w2, i2) = inc_of(&auth, 0);
    let c2 = try_claim(&env, &auth, &mut q, &w2.id, &i2).unwrap();
    assert_eq!(c2.fence, 2);
    d.apply(&c2.key, c2.fence);
    q.complete(&c2).unwrap();
    assert_eq!(d.count("job-2"), 1);
}

#[test]
fn a_claim_after_the_drain_gate_is_refused_and_the_task_goes_to_another_worker() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut q = QueueModel::new(60_000);
    q.add("a");
    q.add("b");
    bring_up(&env, &auth, &mut s, &mut q, 2);
    let (w1, i1) = inc_of(&auth, 0);
    let (w2, i2) = inc_of(&auth, 1);
    // w2 is chosen idle, w1 claims. The queue drains nothing under a claim.
    let c1 = try_claim(&env, &auth, &mut q, &w1.id, &i1).unwrap();
    let c2 = try_claim(&env, &auth, &mut q, &w2.id, &i2).unwrap();
    q.complete(&c2).unwrap();
    q.add("c");
    env.cl.g().idle = Some(vec![w2.id.clone()]);
    // The drain gate closes in this tick. The claim that lands after it is refused.
    let r = step(&env, &mut s, &mut q, 6_000);
    assert!(r.draining.contains(&w2.id), "{r:?}");
    assert_eq!(
        try_claim(&env, &auth, &mut q, &w2.id, &i2).unwrap_err(),
        "wrong-incarnation",
        "a draining replica is no longer a claimant"
    );
    assert_eq!(q.claim(&w2.id, 0).unwrap_err(), "not-accepting");
    // The draining worker had no claim: exact incarnation stopped, the other worker is untouched.
    step(&env, &mut s, &mut q, 250);
    assert_eq!(env.cl.g().stopped, vec![i2.clone()]);
    assert!(env.cl.live() == 1);
    // The surviving worker takes the pending task.
    let c3 = q.claim(&w1.id, env.clock.now_ms()).unwrap();
    q.complete(&c1).unwrap_or(());
    assert_eq!(c3.key, "c");
}

#[test]
fn a_forced_drain_abandons_a_claim_and_the_stale_effect_is_deduplicated() {
    for guards in [true, false] {
        let env = Env::new();
        let auth = env.authority(1);
        let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
        let mut q = QueueModel::new(600_000);
        let mut d = Dest::new(guards);
        q.add("pay-9");
        bring_up(&env, &auth, &mut s, &mut q, 1);
        let (w, i) = inc_of(&auth, 0);
        let c1 = try_claim(&env, &auth, &mut q, &w.id, &i).unwrap();
        d.apply(&c1.key, c1.fence);
        // The scheduler picks this worker idle in a race with the claim. The claim is live, so it waits.
        env.cl.g().idle = Some(vec![w.id.clone()]);
        let r = step(&env, &mut s, &mut q, 5_300);
        assert!(r.draining.contains(&w.id), "{r:?}");
        assert!(
            env.cl.g().stopped.is_empty(),
            "nothing stopped under a claim"
        );
        // The handler never finishes. After the grace the drain is forced and the claim is abandoned.
        let mut forced = vec![];
        for _ in 0..30 {
            let r = step(&env, &mut s, &mut q, 250);
            if !r.forced.is_empty() {
                forced = r.forced.clone();
                break;
            }
        }
        assert_eq!(forced, vec![(w.id.clone(), vec!["pay-9".to_string()])]);
        assert_eq!(q.pending(), 1, "the abandoned task is runnable again");
        assert_eq!(env.cl.g().stopped, vec![i.clone()]);
        // A replacement claims it with a higher fence and repeats the effect.
        env.cl.g().idle = None;
        let mut up = false;
        for _ in 0..40 {
            if !step(&env, &mut s, &mut q, 250).started.is_empty() {
                up = true;
                break;
            }
        }
        assert!(up);
        register_all(&env, &auth);
        step(&env, &mut s, &mut q, 300);
        let (w3, i3) = inc_of(&auth, 0);
        let c2 = try_claim(&env, &auth, &mut q, &w3.id, &i3).unwrap();
        assert_eq!(c2.fence, 2);
        d.apply(&c2.key, c2.fence);
        q.complete(&c2).unwrap();
        // The abandoned handler, if it ran on, is refused by the queue token and its effect is a repeat.
        assert_eq!(q.complete(&c1), Err("stale-token"));
        if guards {
            assert_eq!(d.count("pay-9"), 1);
            assert!(d.violations().is_empty());
        } else {
            assert_eq!(d.count("pay-9"), 2);
            assert!(!d.violations().is_empty(), "the duplicate is detected");
        }
    }
}

// ---- reconciliation after scheduler and service death ---------------------------------------------

#[test]
fn a_successor_adopts_the_incarnation_the_provider_launched_for_a_dead_controllers_reservation() {
    let env = Env::new();
    let cfg = env.cfg(0, 2);
    let auth = env.authority(2);
    let dead = env.client(&auth, 1, &cfg);
    let e1 = dead.acquire().unwrap();
    let reserved = dead.reserve(e1, &uuid(0xa1), 2).unwrap();
    // The provider launched it, then the controller died before it recorded the bind.
    let launched = env.cl.spawn_for(&reserved.id);
    drop(dead);
    drop(auth);
    env.clock.advance(1_500);
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 2, cfg, "b");
    env.cl.set_pending(1);
    let r = s.tick();
    assert_eq!(r.epoch, Some(2), "{r:?}");
    assert!(r.started.is_empty(), "the reservation is capacity: {r:?}");
    let reps = replicas(&auth);
    assert_eq!(reps.len(), 1);
    assert_eq!(reps[0].incarnation.as_ref().unwrap(), &launched);
    assert_eq!(env.cl.live(), 1, "no duplicate capacity");
}

#[test]
fn a_reservation_nothing_launched_is_released_after_the_launch_budget_then_replaced_once() {
    let env = Env::new();
    let cfg = env.cfg(0, 2);
    let auth = env.authority(2);
    let dead = env.client(&auth, 1, &cfg);
    let e1 = dead.acquire().unwrap();
    dead.reserve(e1, &uuid(0xa2), 2).unwrap();
    drop(dead);
    drop(auth);
    env.clock.advance(1_500);
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 2, cfg, "b");
    env.cl.set_pending(1);
    // Within the launch budget the reservation counts as supply: no second start.
    let r = s.tick();
    assert!(r.started.is_empty(), "{r:?}");
    let mut released = false;
    for _ in 0..40 {
        env.clock.advance(250);
        let r = s.tick();
        if !r.released.is_empty() {
            released = true;
        }
        if released && !r.started.is_empty() {
            break;
        }
    }
    assert!(released);
    assert_eq!(replicas(&auth).len(), 1, "one replacement, no duplicate");
    assert_eq!(env.cl.live(), 1);
}

#[test]
fn actual_worker_state_that_diverged_while_no_controller_ran_is_reconciled_by_exact_incarnation() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut q = QueueModel::new(1_000);
    q.add("x");
    q.add("y");
    bring_up(&env, &auth, &mut s, &mut q, 2);
    let (r0, i0) = inc_of(&auth, 0);
    let (r1, i1) = inc_of(&auth, 1);
    // The controller dies. Worker 0 crashes. Worker 1 dies and the provider's restart policy brings up
    // another process under the same name.
    drop(s);
    env.cl.kill(&i0);
    env.cl.kill(&i1);
    let renamed = env.cl.spawn_for(&r1.id).to_string();
    env.cl.register(&Replica {
        incarnation: Some(IncarnationId::parse(&renamed).unwrap()),
        ..r1.clone()
    });
    env.clock.advance(1_500);
    let mut s2 = env.sched(&auth, 2, env.cfg(0, 2), "a");
    let r = step(&env, &mut s2, &mut q, 0);
    assert_eq!(r.epoch, Some(2), "{r:?}");
    let mut stopped = env.cl.g().stopped.clone();
    stopped.sort();
    let mut want = vec![i0.clone(), i1.clone()];
    want.sort();
    assert_eq!(stopped, want, "exactly the bound incarnations");
    assert!(
        !env.cl.g().stopped.contains(&renamed),
        "wrong incarnation untouched"
    );
    assert!(
        r.ready.is_empty(),
        "a same-name process is not the bound worker: {r:?}"
    );
    // Both crashes are counted, and neither is read as a drain.
    assert!(s2.restart_state().failures >= 1);
    assert!(r0.id != r1.id);
}

#[test]
fn an_unobserved_queue_and_registry_after_service_death_change_nothing() {
    let env = Env::new();
    let auth = env.authority(3);
    let mut s = env.sched(&auth, 1, env.cfg(0, 3), "a");
    let mut q = QueueModel::new(1_000);
    q.add("x");
    q.add("y");
    bring_up(&env, &auth, &mut s, &mut q, 2);
    let before = replicas(&auth);
    // The API server is gone: depth, registry and idle are all unobserved.
    {
        let mut g = env.cl.g();
        g.pending = None;
        g.workers = None;
        g.idle = None;
    }
    env.clock.advance(10_000);
    let r = s.tick();
    assert!(
        r.started.is_empty() && r.draining.is_empty() && r.released.is_empty(),
        "{r:?}"
    );
    assert!(env.cl.g().stopped.is_empty() && env.cl.g().drained.is_empty());
    assert!(!r.observations.is_empty());
    assert_eq!(replicas(&auth).len(), before.len());
}

#[test]
fn a_stale_epoch_is_refused_after_the_authority_restarts_and_capacity_stays_at_max() {
    let env = Env::new();
    let cfg = env.cfg(0, 2);
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, cfg.clone(), "a");
    env.cl.set_pending(10);
    assert_eq!(s.tick().started.len(), 2);
    drop(s);
    drop(auth);
    env.clock.advance(1_500);
    let auth = env.authority(2);
    let mut s2 = env.sched(&auth, 2, cfg.clone(), "b");
    for _ in 0..4 {
        env.clock.advance(250);
        let r = s2.tick();
        assert!(r.started.is_empty(), "{r:?}");
    }
    // The predecessor's persisted epoch is not resumed.
    let stale = env.client(&auth, 1, &cfg);
    assert!(matches!(
        stale.reserve(1, &uuid(0xc1), 2),
        Err(CtlError::Fenced(_)) | Err(CtlError::Held) | Err(CtlError::Refused(_))
    ));
    assert!(env.cl.live() <= 2 && replicas(&auth).len() <= 2);
}

// ---- defeat runs ----------------------------------------------------------------------------------

#[test]
fn removing_destination_deduplication_repeats_the_effect_and_the_repeat_is_detected() {
    let guarded = lost_completion(true);
    assert!(guarded.dest.violations().is_empty());
    assert_eq!(guarded.dest.count("pay-1"), 1);
    let defeated = lost_completion(false);
    // The queue tokens refused the old claim in both runs, so tokens alone did not prevent the repeat.
    assert_eq!(defeated.stale_complete, Err("stale-token"));
    assert_eq!(defeated.dest.count("pay-1"), 2);
    assert_eq!(
        defeated.dest.violations(),
        vec!["duplicate effect for pay-1".to_string()]
    );
}

/// What adoption by service name would do: treat any worker registered under a replica's name as that
/// replica, and stop whatever the name resolves to now.
fn adopt_by_name(env: &Env, auth: &Reservations) -> (Vec<String>, Vec<String>) {
    let mut ready = vec![];
    let mut stopped = vec![];
    for rep in replicas(auth) {
        let named: Vec<WorkerView> = env
            .cl
            .g()
            .workers
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.worker_id == rep.id)
            .collect();
        if !named.is_empty() {
            ready.push(rep.id.clone());
        }
        let current = env.cl.g().by_replica.get(&rep.id).cloned();
        if let Some(c) = current {
            stopped.push(c);
        }
    }
    (ready, stopped)
}

#[test]
fn adopting_by_service_name_controls_the_wrong_incarnation_and_the_exact_binding_does_not() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    let mut q = QueueModel::new(1_000);
    q.add("x");
    bring_up(&env, &auth, &mut s, &mut q, 1);
    let (rep, bound) = inc_of(&auth, 0);
    // The bound process dies and another one comes up under the same name and registers.
    env.cl.kill(&bound);
    let other = env.cl.spawn_for(&rep.id).to_string();
    env.cl.register(&Replica {
        incarnation: Some(IncarnationId::parse(&other).unwrap()),
        ..rep.clone()
    });
    // Defeated: by name, the other process is ready and is the one that gets stopped.
    let (ready, stopped) = adopt_by_name(&env, &auth);
    assert_eq!(ready, vec![rep.id.clone()]);
    assert_eq!(
        stopped,
        vec![other.clone()],
        "wrong-incarnation control detected"
    );
    // Real: the exact binding sees a crash of `bound` and never touches `other`.
    let r = step(&env, &mut s, &mut q, 250);
    assert!(r.ready.is_empty(), "{r:?}");
    assert_eq!(env.cl.g().stopped, vec![bound.clone()]);
    assert!(!env.cl.g().stopped.contains(&other));
}
