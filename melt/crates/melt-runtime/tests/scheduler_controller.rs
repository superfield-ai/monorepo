//! Tests for `melt-runtime::scheduler_controller` (feature `melt-scheduler`).
//!
//! Evidence class: ADVISORY. The controller authority is the real `fastenv::reservations::Reservations`
//! (durable lease, fenced epochs, atomic reservations, ancestry budget, restart expiry). The queue API and the
//! container launcher are in-process fixtures (`Cluster`). No real container, no real Postgres queue and no
//! protected profile ran here. The real-container run the feature's test plan names is not covered.

use fastenv::backend::{DeploymentId, Generation, IncarnationId, Scope};
use fastenv::journal::Clock;
use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
use fastenv::reservations::{
    DurableRecord, Liveness, Replica, ReplicaState, ReservationError, Reservations, Settings,
};
use melt_runtime::provider_migration::Observed;
use melt_runtime::scheduler::TriggerIntent;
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
    /// Answer a drain as `melt-queue`'s registry does: only a registered, running worker drains, and only a
    /// draining one finishes.
    registry_rules: bool,
    /// How many of the next `begin_drain` calls the queue API does not answer.
    begin_unanswered: u32,
    /// Run once while the next `start` or `stop` blocks the pass.
    during_start: Option<Hook>,
    during_stop: Option<Hook>,
}

type Hook = Box<dyn FnOnce() + Send>;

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
        let hook = self.g().during_start.take();
        if let Some(h) = hook {
            h();
        }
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
        let hook = self.g().during_stop.take();
        if let Some(h) = hook {
            h();
        }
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
        if g.begin_unanswered > 0 {
            g.begin_unanswered -= 1;
            return Err(QueueRefusal::Unavailable("no answer".into()));
        }
        if g.registry_rules
            && !g.workers.as_ref().is_some_and(|ws| {
                ws.iter()
                    .any(|w| w.worker_id == worker && w.state != WorkerReg::Stopped)
            })
        {
            return Err(QueueRefusal::NotAccepting);
        }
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
        if g.registry_rules
            && !g.workers.as_ref().is_some_and(|ws| {
                ws.iter()
                    .any(|w| w.worker_id == worker && w.state == WorkerReg::Draining)
            })
        {
            return Err(QueueRefusal::NotAccepting);
        }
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

// ---- pure decision and backoff --------------------------------------------------------------------

#[test]
fn decision_is_bounded_by_room_and_never_reads_unknown_as_empty() {
    // pending 10, no supply, room 3: bounded by room.
    assert_eq!(replicas_to_start(0, 1, Some(10), 0, 0, 3), 3);
    // Slots divide demand.
    assert_eq!(replicas_to_start(0, 4, Some(10), 0, 0, 9), 3);
    // Supply, including slow starts, is subtracted.
    assert_eq!(replicas_to_start(0, 1, Some(5), 5, 5, 9), 0);
    // An unobserved queue justifies min and nothing more.
    assert_eq!(replicas_to_start(2, 1, None, 0, 0, 9), 2);
    assert_eq!(replicas_to_start(0, 1, None, 0, 0, 9), 0);
    // Min is capped by room as well.
    assert_eq!(replicas_to_start(5, 1, Some(0), 0, 0, 2), 2);
}

#[test]
fn backoff_doubles_from_one_second_to_a_five_minute_cap_with_bounded_jitter() {
    let mut prev = 0;
    for n in 1..=12u32 {
        let d = backoff_ms(n, 7);
        let base = (1_000u64 << (n - 1).min(20)).min(300_000);
        assert!(
            d >= base.min(300_000) && d <= (base + base / 4).min(300_000),
            "n={n} d={d}"
        );
        assert!(
            d >= prev || d == 300_000 || prev >= 300_000 - 1,
            "monotone enough"
        );
        prev = d;
    }
    assert_eq!(backoff_ms(0, 7), 0);
    assert!(backoff_ms(40, 7) <= 300_000);
}

#[test]
fn configuration_is_validated_and_triggers_other_than_the_queue_are_refused() {
    let env = Env::new();
    let ok = env.cfg(0, 2);
    assert!(ok.validate().is_ok());
    // The three budgets are separate, named fields.
    assert!(ok.budgets.launch_ms < ok.budgets.ready_ms);
    let mut bad = env.cfg(3, 2);
    assert!(bad.validate().unwrap_err().contains("exceeds max"));
    bad = env.cfg(0, 0);
    assert!(bad.validate().is_err());
    bad = env.cfg(0, 2);
    bad.budgets.queue_to_work_ms = 0;
    assert!(bad.validate().unwrap_err().contains("queue_to_work_budget"));
    bad = env.cfg(0, 2);
    bad.budgets.ready_ms = 10;
    assert!(bad.validate().is_err());

    assert!(TriggerConfig::Queue.check().is_ok());
    let sched = TriggerConfig::Event(TriggerIntent::Schedule {
        timezone: "UTC".into(),
        missed_runs: melt_runtime::scheduler::MissedRuns::Skip,
        source_id: "s".into(),
    });
    assert_eq!(sched.check().unwrap_err().trigger, "schedule");
    let auth = env.authority(2);
    let cfg = env.cfg(0, 2);
    let ctl = env.client(&auth, 1, &cfg);
    let refused = Scheduler::new(
        cfg,
        &sched,
        ctl,
        env.cl.clone(),
        env.cl.clone(),
        Arc::clone(&env.clock) as Arc<dyn Clock>,
        &env.dir.join("s"),
    );
    assert!(refused.err().unwrap().contains("unsupported trigger"));
}

// ---- scale from zero ------------------------------------------------------------------------------

#[test]
fn min_zero_starts_nothing_until_work_arrives_then_scales_and_becomes_ready() {
    let env = Env::new();
    let auth = env.authority(4);
    let mut s = env.sched(&auth, 1, env.cfg(0, 4), "a");
    env.cl.set_pending(0);
    let r = s.tick();
    assert!(r.started.is_empty() && r.epoch == Some(1), "{r:?}");
    assert_eq!(env.cl.live(), 0);

    env.cl.set_pending(3);
    env.clock.advance(600);
    let r = s.tick();
    assert_eq!(r.started.len(), 3, "{r:?}");
    assert_eq!(replicas(&auth).len(), 3);
    assert!(replicas(&auth)
        .iter()
        .all(|x| x.state == ReplicaState::Starting && x.incarnation.is_some()));

    // The workers register and report accepting: they become ready and are counted usable.
    register_all(&env, &auth);
    env.clock.advance(300);
    let r = s.tick();
    assert_eq!(r.ready.len(), 3, "{r:?}");
    assert_eq!(r.budgets.ready_ms.len(), 3);
    assert!(replicas(&auth)
        .iter()
        .all(|x| x.state == ReplicaState::Running));
    assert!(r.started.is_empty(), "no double start: {r:?}");
}

#[test]
fn queue_flood_never_exceeds_max_across_many_ticks() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.set_pending(100_000);
    for _ in 0..6 {
        env.clock.advance(400);
        let _ = s.tick();
        assert!(replicas(&auth).len() <= 2);
        assert!(env.cl.live() <= 2);
    }
    assert_eq!(replicas(&auth).len(), 2);
}

#[test]
fn unobserved_queue_is_unknown_not_empty() {
    let env = Env::new();
    let auth = env.authority(4);
    let mut s = env.sched(&auth, 1, env.cfg(1, 4), "a");
    // The queue cannot be read: min (1) is honoured, nothing more, and the observation is explicit.
    let r = s.tick();
    assert_eq!(r.started.len(), 1, "{r:?}");
    assert!(
        r.observations
            .iter()
            .any(|o| o.contains("queue depth not observed")),
        "{r:?}"
    );

    let env2 = Env::new();
    let auth2 = env2.authority(4);
    let mut s2 = env2.sched(&auth2, 1, env2.cfg(0, 4), "a");
    let r = s2.tick();
    assert!(r.started.is_empty() && !r.observations.is_empty(), "{r:?}");
}

#[test]
fn lost_notifications_recover_within_the_independent_poll_bound() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.set_pending(0);
    s.tick();
    // Work arrives and no wake is ever delivered.
    env.cl.set_pending(1);
    assert!(
        !s.due(),
        "no tick is due before the interval and without a wake"
    );
    let deadline = s.poll_deadline_ms();
    env.clock.advance(500);
    assert!(s.due());
    assert!(env.clock.now_ms() <= deadline + 1);
    let r = s.tick();
    assert_eq!(r.started.len(), 1, "polling alone found the work: {r:?}");
}

// ---- slow starts, failures and backoff ------------------------------------------------------------

#[test]
fn a_slow_start_is_not_started_twice_and_times_out_into_persisted_backoff_a_wake_cannot_bypass() {
    let env = Env::new();
    let auth = env.authority(3);
    let mut s = env.sched(&auth, 1, env.cfg(0, 3), "a");
    env.cl.set_pending(1);
    assert_eq!(s.tick().started.len(), 1);
    // Still starting: the pending task is covered by the start in flight.
    env.clock.advance(600);
    let r = s.tick();
    assert!(r.started.is_empty(), "{r:?}");
    assert_eq!(replicas(&auth).len(), 1);
    // Beyond the ready budget: stop the exact incarnation, release, count a failure.
    env.clock.advance(2_500);
    let inc = replicas(&auth)[0].incarnation.clone().unwrap();
    let r = s.tick();
    assert_eq!(r.failed.len(), 1, "{r:?}");
    assert!(r.budgets.ready_exceeded);
    assert_eq!(env.cl.g().stopped, vec![inc.to_string()]);
    assert!(
        replicas(&auth).is_empty(),
        "released after reconciled cleanup"
    );
    assert_eq!(s.restart_state().failures, 1);
    // Work is still pending, but the backoff holds and a wake cannot bypass it.
    s.wake();
    assert!(s.due());
    let r = s.tick();
    assert!(
        r.started.is_empty() && r.backed_off_until_ms.is_some(),
        "{r:?}"
    );
    env.clock.advance(1_300);
    let r = s.tick();
    assert_eq!(r.started.len(), 1, "{r:?}");
}

#[test]
fn worker_crashes_back_off_exponentially_mark_degraded_at_three_and_survive_a_scheduler_restart() {
    let env = Env::new();
    let auth = env.authority(2);
    let cfg = env.cfg(0, 2);
    let mut s = env.sched(&auth, 1, cfg.clone(), "a");
    env.cl.set_pending(1);
    let mut gaps = vec![];
    for i in 0..3 {
        env.clock.advance(400_000);
        let r = s.tick();
        assert_eq!(r.started.len(), 1, "round {i}: {r:?}");
        register_all(&env, &auth);
        env.clock.advance(300);
        s.tick();
        assert_eq!(s.restart_state().failures, i);
        let inc = replicas(&auth)[0].incarnation.clone().unwrap();
        env.cl.kill(inc.as_str());
        let r = s.tick();
        assert_eq!(r.failed.len(), 1, "crash counts: {r:?}");
        assert!(replicas(&auth).is_empty());
        gaps.push(s.restart_state().next_allowed_ms - env.clock.now_ms());
    }
    assert!(gaps[0] >= 1_000 && gaps[0] <= 1_250, "{gaps:?}");
    assert!(gaps[1] >= 2_000 && gaps[1] <= 2_500, "{gaps:?}");
    assert!(gaps[2] >= 4_000 && gaps[2] <= 5_000, "{gaps:?}");
    assert!(s.restart_state().degraded);

    // Scheduler restart: the persisted backoff is still in force.
    drop(s);
    let mut s2 = env.sched(&auth, 1, cfg, "a");
    assert_eq!(s2.restart_state().failures, 3);
    assert!(s2.restart_state().degraded);
    let r = s2.tick();
    assert!(
        r.started.is_empty() && r.backed_off_until_ms.is_some() && r.degraded,
        "{r:?}"
    );
}

#[test]
fn stable_readiness_resets_the_failure_count_and_an_intentional_drain_is_not_a_crash() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.set_pending(1);
    s.tick();
    // Fail once by timing out.
    env.clock.advance(3_000);
    s.tick();
    assert_eq!(s.restart_state().failures, 1);
    env.clock.advance(2_000);
    s.tick();
    register_all(&env, &auth);
    env.clock.advance(300);
    s.tick();
    env.cl.g().idle = Some(vec![]);
    // Ready but not yet stable.
    assert_eq!(s.restart_state().failures, 1);
    env.clock.advance(5_000);
    s.tick();
    env.clock.advance(6_000);
    register_all(&env, &auth);
    s.tick();
    assert_eq!(s.restart_state().failures, 0, "stable long enough");
    assert!(!s.restart_state().degraded);
}

#[test]
fn a_failed_launch_releases_the_reservation_and_an_unknown_one_holds_capacity() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.set_pending(1);
    env.cl.g().launch_fails = true;
    let r = s.tick();
    assert!(r.started.is_empty() && r.failed.len() == 1, "{r:?}");
    assert!(
        replicas(&auth).is_empty(),
        "a refused start frees its reservation"
    );

    let env2 = Env::new();
    let auth2 = env2.authority(2);
    let mut s2 = env2.sched(&auth2, 1, env2.cfg(0, 2), "a");
    env2.cl.set_pending(1);
    env2.cl.g().launch_unknown = true;
    env2.cl.g().lookup_unknown = true;
    let r = s2.tick();
    assert!(
        r.observations.iter().any(|o| o.contains("unknown outcome")),
        "{r:?}"
    );
    assert_eq!(replicas(&auth2).len(), 1, "capacity held, not freed");
    env2.clock.advance(5_000);
    let r = s2.tick();
    assert_eq!(replicas(&auth2).len(), 1, "unknown is never free: {r:?}");
    assert!(r.released.is_empty());
}

#[test]
fn restart_state_that_cannot_be_written_adds_no_capacity() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.set_pending(2);
    s.store_mut().set_write_failure(true);
    let r = s.tick();
    assert!(r.started.is_empty(), "{r:?}");
    assert!(r.observations.iter().any(|o| o.contains("not persisted")));
}

// ---- idle drain -----------------------------------------------------------------------------------

fn running_pair(
    env: &Env,
    auth: &Arc<Reservations>,
    s: &mut Scheduler<FastenvController, Cl, Cl>,
) -> Vec<Replica> {
    env.cl.set_pending(2);
    s.tick();
    register_all(env, auth);
    env.clock.advance(300);
    s.tick();
    env.cl.set_pending(0);
    replicas(auth)
}

#[test]
fn idle_drain_waits_for_claims_then_stops_exactly_one_incarnation_and_never_below_min() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let reps = running_pair(&env, &auth, &mut s);
    assert!(reps.iter().all(|r| r.state == ReplicaState::Running));
    let (w1, w2) = (reps[0].clone(), reps[1].clone());

    // A silent or unobserved worker is unknown, never idle: nothing is drained.
    env.cl.g().idle = None;
    let r = s.tick();
    assert!(r.draining.is_empty(), "{r:?}");
    assert!(r
        .observations
        .iter()
        .any(|o| o.contains("idle workers not observed")));

    // w1 is idle in authenticated activity, but a claim races the drain request.
    env.cl.g().idle = Some(vec![w1.id.clone()]);
    env.cl.g().claims.insert(w1.id.clone(), vec!["c1".into()]);
    env.clock.advance(300);
    let r = s.tick();
    assert_eq!(r.draining, vec![w1.id.clone()], "{r:?}");
    assert_eq!(env.cl.g().drained, vec![w1.id.clone()]);
    // Still holds capacity, and nothing was stopped under the claim.
    env.clock.advance(300);
    let r = s.tick();
    assert!(r.stopped.is_empty(), "{r:?}");
    assert_eq!(replicas(&auth).len(), 2);
    assert!(replicas(&auth)
        .iter()
        .any(|x| x.id == w1.id && x.state == ReplicaState::Draining));

    // The claim finishes: the exact incarnation is stopped, capacity released, no crash counted.
    env.cl.g().claims.clear();
    env.clock.advance(300);
    let r = s.tick();
    assert_eq!(r.stopped, vec![w1.id.clone()], "{r:?}");
    assert_eq!(
        env.cl.g().stopped,
        vec![w1.incarnation.clone().unwrap().to_string()]
    );
    assert_eq!(replicas(&auth).len(), 1);
    assert_eq!(
        s.restart_state().failures,
        0,
        "intentional scale-down is not a crash"
    );
    assert!(
        env.cl
            .g()
            .incs
            .get(w2.incarnation.as_ref().unwrap().as_str())
            .unwrap()
            .1,
        "w2 untouched"
    );

    // min = 1 forbids draining the last worker even though it is idle.
    let env2 = Env::new();
    let auth2 = env2.authority(2);
    let mut s2 = env2.sched(&auth2, 1, env2.cfg(1, 2), "a");
    env2.cl.set_pending(1);
    s2.tick();
    register_all(&env2, &auth2);
    env2.clock.advance(300);
    s2.tick();
    env2.cl.set_pending(0);
    let only = replicas(&auth2)[0].id.clone();
    env2.cl.g().idle = Some(vec![only]);
    env2.clock.advance(300);
    let r = s2.tick();
    assert!(r.draining.is_empty(), "{r:?}");
}

#[test]
fn an_expired_drain_grace_forces_the_drain_and_reports_the_abandoned_claims() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let reps = running_pair(&env, &auth, &mut s);
    let w1 = reps[0].clone();
    env.cl.g().idle = Some(vec![w1.id.clone()]);
    env.cl.g().claims.insert(w1.id.clone(), vec!["c9".into()]);
    env.clock.advance(300);
    assert_eq!(s.tick().draining.len(), 1);
    env.clock.advance(4_500);
    let r = s.tick();
    assert_eq!(
        r.forced,
        vec![(w1.id.clone(), vec!["c9".to_owned()])],
        "{r:?}"
    );
    assert_eq!(r.stopped, vec![w1.id.clone()]);
}

#[test]
fn a_retiring_pass_waits_the_drain_grace_for_a_live_claim_then_stops_every_replica_and_starts_none()
{
    let env = Env::new();
    let auth = env.authority(2);
    // A floor of two: retiring ends the replicas whatever `min` and the queue ask for.
    let mut s = env.sched(&auth, 1, env.cfg(2, 2), "a");
    s.tick();
    register_all(&env, &auth);
    env.clock.advance(300);
    s.tick();
    let reps = replicas(&auth);
    assert_eq!(reps.len(), 2);
    let busy = reps[0].clone();
    env.cl.g().claims.insert(busy.id.clone(), vec!["c1".into()]);
    env.clock.advance(300);
    let first = s.retire_tick();
    assert_eq!(first.draining.len(), 2, "{first:?}");
    assert_eq!(first.stopped.len(), 1, "only the idle one: {first:?}");
    env.clock.advance(300);
    let second = s.retire_tick();
    assert!(
        second.stopped.is_empty() && second.started.is_empty(),
        "{second:?}"
    );
    assert_eq!(replicas(&auth).len(), 1, "the claim holds its replica");
    env.clock.advance(4_500);
    let last = s.retire_tick();
    assert_eq!(
        last.forced,
        vec![(busy.id.clone(), vec!["c1".to_owned()])],
        "{last:?}"
    );
    assert!(last.started.is_empty(), "{last:?}");
    assert!(replicas(&auth).is_empty());
    assert!(s.held_replicas().unwrap().is_empty());
}

/// No replica is held and no process runs.
fn assert_all_ended(env: &Env, auth: &Reservations) {
    assert!(replicas(auth).is_empty(), "{:?}", replicas(auth));
    assert!(
        env.cl.g().incs.values().all(|(_, alive)| !alive),
        "{:?}",
        env.cl.g().incs
    );
}

#[test]
fn a_retiring_pass_stops_a_replica_that_never_registered() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.g().registry_rules = true;
    env.cl.set_pending(2);
    s.tick();
    assert_eq!(replicas(&auth).len(), 2);
    // Both are younger than the ready budget and neither has registered.
    env.clock.advance(300);
    for _ in 0..3 {
        s.retire_tick();
        env.clock.advance(300);
    }
    assert_all_ended(&env, &auth);
}

#[test]
fn a_retiring_pass_asks_again_after_the_queue_did_not_answer_a_drain() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    env.cl.g().registry_rules = true;
    running_pair(&env, &auth, &mut s);
    env.cl.g().begin_unanswered = 2;
    env.clock.advance(300);
    let first = s.retire_tick();
    assert!(first.stopped.is_empty(), "{first:?}");
    assert_eq!(replicas(&auth).len(), 2);
    env.clock.advance(300);
    s.retire_tick();
    assert_all_ended(&env, &auth);
}

#[test]
fn a_retiring_pass_stops_every_replica_after_the_grace_when_the_queue_never_answers() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    running_pair(&env, &auth, &mut s);
    env.cl.g().begin_unanswered = u32::MAX;
    env.clock.advance(300);
    assert!(s.retire_tick().stopped.is_empty());
    env.clock.advance(4_500);
    s.retire_tick();
    assert_all_ended(&env, &auth);
}

#[test]
fn a_stale_worker_report_is_unknown_and_is_never_drained() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let reps = running_pair(&env, &auth, &mut s);
    {
        let mut g = env.cl.g();
        for w in g.workers.as_mut().unwrap() {
            w.report_age_ms = Some(60_000);
        }
        g.idle = Some(vec![]);
    }
    env.clock.advance(300);
    let r = s.tick();
    assert!(r.draining.is_empty() && r.stopped.is_empty());
    assert!(r.observations.iter().any(|o| o.contains("stale")), "{r:?}");
    assert_eq!(replicas(&auth).len(), reps.len());
}

// ---- restart and overlapping controllers ----------------------------------------------------------

#[test]
fn a_restarted_scheduler_adopts_the_snapshot_and_does_not_start_twice() {
    let env = Env::new();
    let auth = env.authority(4);
    let mut s = env.sched(&auth, 1, env.cfg(0, 4), "a");
    env.cl.set_pending(2);
    assert_eq!(s.tick().started.len(), 2);
    drop(s);
    drop(auth);
    // The service restarts: every lease expires, every reservation is preserved.
    let auth = env.authority(4);
    let mut s = env.sched(&auth, 2, env.cfg(0, 4), "b");
    let r = s.tick();
    assert_eq!(r.epoch, Some(2), "{r:?}");
    assert!(
        r.started.is_empty(),
        "preserved starts count as capacity: {r:?}"
    );
    assert_eq!(replicas(&auth).len(), 2);
    assert_eq!(env.cl.live(), 2);
}

#[test]
fn overlapping_controllers_one_acts_and_the_predecessor_is_fenced() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut a = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let mut b = env.sched(&auth, 2, env.cfg(0, 2), "b");
    env.cl.set_pending(10);
    assert_eq!(a.tick().started.len(), 2);
    let r = b.tick();
    assert!(r.standby && r.started.is_empty(), "{r:?}");
    // A stops renewing past its lease; B takes epoch 2.
    env.clock.advance(1_200);
    let rb = b.tick();
    assert_eq!(rb.epoch, Some(2), "{rb:?}");
    // A resumes: its renewal is refused and it mutates nothing.
    let before = env.cl.live();
    let ra = a.tick();
    assert!(
        ra.fenced && ra.started.is_empty() && ra.released.is_empty(),
        "{ra:?}"
    );
    assert_eq!(env.cl.live(), before);
    assert!(replicas(&auth).len() <= 2);
}

// ---- a pass longer than the lease -----------------------------------------------------------------

fn shop() -> DeploymentId {
    DeploymentId::parse("shop").unwrap()
}

/// Let `ms` of controller time pass in 100 ms steps while the caller stays blocked. After each step it waits until
/// the heartbeat has renewed: a second controller asks, is refused, and sees a lease renewed at most 300 ms of
/// controller time ago. The real-time deadline only bounds a missing heartbeat, and fails loudly.
fn blocked_under_a_renewed_lease(env: &Env, auth: &Arc<Reservations>, ms: u64) -> Hook {
    let clock = Arc::clone(&env.clock);
    let auth = Arc::clone(auth);
    let rival = env.client(&auth, 2, &env.cfg(0, 1)).who;
    Box::new(move || {
        for _ in 0..ms / 100 {
            clock.advance(100);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                match auth.acquire_controller(&rival) {
                    Err(ReservationError::ControllerHeld { expires_ms, .. })
                        if expires_ms >= clock.now_ms() + 700 =>
                    {
                        break
                    }
                    Err(ReservationError::ControllerHeld { .. }) => {}
                    other => panic!("the lease was not held through the pass: {other:?}"),
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the lease was not renewed while the pass was blocked"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    })
}

#[test]
fn a_start_longer_than_the_lease_keeps_the_epoch_and_is_reported_started() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    env.cl.set_pending(1);
    env.cl.g().during_start = Some(blocked_under_a_renewed_lease(&env, &auth, 3_000));
    let r = s.tick();
    assert_eq!(r.started.len(), 1, "{r:?}");
    assert!(!r.fenced && r.lapsed.is_none(), "{r:?}");
    assert_eq!(replicas(&auth)[0].state, ReplicaState::Starting);
    env.clock.advance(100);
    let r = s.tick();
    assert_eq!(r.epoch, Some(1), "{r:?}");
    assert!(!r.fenced && r.lapsed.is_none(), "{r:?}");
}

#[test]
fn a_stop_longer_than_the_lease_keeps_the_epoch_and_releases_in_the_same_pass() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    env.cl.set_pending(1);
    s.tick();
    register_all(&env, &auth);
    env.clock.advance(500);
    assert_eq!(s.tick().ready.len(), 1);
    env.cl.set_pending(0);
    env.cl.g().idle = Some(vec![replicas(&auth)[0].id.clone()]);
    env.clock.advance(500);
    assert_eq!(s.tick().draining.len(), 1);
    env.cl.g().during_stop = Some(blocked_under_a_renewed_lease(&env, &auth, 3_000));
    env.clock.advance(500);
    let r = s.tick();
    assert_eq!((r.stopped.len(), r.released.len()), (1, 1), "{r:?}");
    assert!(!r.fenced && r.lapsed.is_none(), "{r:?}");
    assert_eq!(auth.held_epoch(P, &shop()), Some(1));
}

#[test]
fn work_between_ticks_longer_than_the_lease_keeps_the_epoch() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    assert_eq!(s.tick().epoch, Some(1));
    let block = blocked_under_a_renewed_lease(&env, &auth, 3_000);
    s.keeping_lease(|_| block());
    let r = s.tick();
    assert_eq!(r.epoch, Some(1), "{r:?}");
    assert!(!r.fenced && r.lapsed.is_none(), "{r:?}");
}

/// Defeat run: renewal only at the start of a pass, as before. The slow start lapses the lease, the launched
/// replica is never reported started, and a new epoch has to adopt it.
#[test]
fn without_the_heartbeat_a_start_longer_than_the_lease_lapses_it_and_is_never_reported_started() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    s.set_defeat(Defeat::NoHeartbeat);
    env.cl.set_pending(1);
    env.cl.g().launch_cost_ms = 3_000;
    let r = s.tick();
    assert!(r.started.is_empty(), "{r:?}");
    assert!(
        r.lapsed
            .as_deref()
            .is_some_and(|w| w.contains("LeaseExpired")),
        "{r:?}"
    );
    assert!(!r.fenced, "no other controller exists: {r:?}");
    assert_eq!(replicas(&auth)[0].state, ReplicaState::Prepared);
    // The next pass takes the lease back and adopts what was launched, without a second start.
    env.clock.advance(100);
    let r = s.tick();
    assert_eq!(r.epoch, Some(2), "{r:?}");
    assert!(r.started.is_empty() && !r.fenced, "{r:?}");
    assert_eq!(replicas(&auth)[0].state, ReplicaState::Starting);
    assert_eq!(env.cl.live(), 1);
}

#[test]
fn a_lapsed_lease_with_no_successor_is_taken_back_and_is_not_a_fence() {
    let env = Env::new();
    let auth = env.authority(1);
    let mut s = env.sched(&auth, 1, env.cfg(0, 1), "a");
    assert_eq!(s.tick().epoch, Some(1));
    env.clock.advance(1_200);
    env.cl.set_pending(1);
    let r = s.tick();
    assert!(r.lapsed.is_some() && !r.fenced && !r.standby, "{r:?}");
    assert_eq!((r.epoch, r.started.len()), (Some(2), 1), "{r:?}");
}

#[test]
fn a_second_controller_that_takes_the_lease_mid_pass_fences_the_first() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut a = env.sched(&auth, 1, env.cfg(0, 2), "a");
    let rival = env.client(&auth, 2, &env.cfg(0, 2)).who;
    env.cl.set_pending(10);
    let (during, clock) = (Arc::clone(&auth), Arc::clone(&env.clock));
    env.cl.g().during_start = Some(Box::new(move || {
        // The authority ends the first lease and a second controller takes the next epoch.
        during.expire_controller(P, &shop()).unwrap();
        assert_eq!(during.acquire_controller(&rival).unwrap().epoch.get(), 2);
        // The first one's renewal period passes. Its heartbeat must not take the lease back.
        clock.advance(400);
    }));
    let r = a.tick();
    assert!(r.fenced && r.lapsed.is_none(), "{r:?}");
    assert!(r.started.is_empty(), "{r:?}");
    assert_eq!(replicas(&auth).len(), 1, "nothing more was reserved: {r:?}");
    env.clock.advance(100);
    let r = a.tick();
    assert!(r.standby && r.started.is_empty(), "{r:?}");
    assert_eq!(auth.held_epoch(P, &shop()), Some(2));
}

// ---- budgets --------------------------------------------------------------------------------------

#[test]
fn launch_ready_and_queue_to_work_budgets_are_reported_separately() {
    let env = Env::new();
    let auth = env.authority(2);
    let mut cfg = env.cfg(0, 2);
    cfg.budgets = Budgets {
        launch_ms: 100,
        ready_ms: 2_000,
        queue_to_work_ms: 50,
    };
    let mut s = env.sched(&auth, 1, cfg, "a");
    env.cl.set_pending(1);
    env.cl.g().launch_cost_ms = 150;
    let r = s.tick();
    assert_eq!(r.budgets.launch_ms, vec![150]);
    assert!(r.budgets.launch_exceeded);
    assert!(!r.budgets.ready_exceeded, "readiness is its own budget");
    // The oldest pending task is older than the queue-to-work budget.
    env.cl.g().pending = Some(QueueView {
        pending: 1,
        oldest_pending_age_ms: Some(80),
    });
    env.clock.advance(500);
    let r = s.tick();
    assert!(r.budgets.queue_to_work_exceeded);
    assert_eq!(r.budgets.oldest_pending_ms, Some(80));
}

// ---- defeat runs ----------------------------------------------------------------------------------

#[cfg(debug_assertions)]
mod defeat {
    use super::*;
    use fastenv::reservations::Defeat as AuthDefeat;

    /// Defeat 1: capacity counts only running replicas, in the scheduler and in the authority. Slow
    /// starts look like free capacity and a ceiling of two is exceeded. Undefeated, it holds.
    #[test]
    fn counting_only_running_replicas_exceeds_max_and_the_real_counting_holds_it() {
        for defeated in [false, true] {
            let env = Env::new();
            let auth = env.authority(2);
            let mut s = env.sched(&auth, 1, env.cfg(0, 2), "a");
            if defeated {
                auth.set_defeat(AuthDefeat::CountRunningOnly);
                s.set_defeat(Defeat::CountRunningOnly);
            }
            env.cl.set_pending(10);
            // The workers never become ready: these are slow starts.
            for _ in 0..4 {
                env.clock.advance(300);
                let _ = s.tick();
            }
            if defeated {
                assert!(
                    env.cl.live() > 2,
                    "defeated: duplicate capacity, live {}",
                    env.cl.live()
                );
            } else {
                assert!(env.cl.live() <= 2, "live {}", env.cl.live());
                assert_eq!(replicas(&auth).len(), 2);
            }
        }
    }

    /// Defeat 2: remove controller fencing (no renewal in the scheduler, no epoch check in the
    /// authority). A resumed predecessor frees the successor's unlaunched reservations and takes the
    /// slots again, so the successor's launches add to the predecessor's. Undefeated, the predecessor
    /// is fenced and no extra capacity exists.
    #[test]
    fn removing_controller_fencing_exceeds_max_and_the_real_fence_holds_it() {
        for defeated in [false, true] {
            let env = Env::new();
            let auth = env.authority(2);
            let cfg = env.cfg(0, 2);
            let mut a = env.sched(&auth, 1, cfg.clone(), "a");
            if defeated {
                auth.set_defeat(AuthDefeat::NoEpochFence);
                a.set_defeat(Defeat::NoFence);
            }
            // A acquires epoch 1 with nothing to do.
            env.cl.set_pending(0);
            assert_eq!(a.tick().epoch, Some(1));
            // The lease expires. The successor takes epoch 2 and reserves both slots, launching later.
            env.clock.advance(1_200);
            let b = env.client(&auth, 2, &cfg);
            let epoch_b = b.acquire().unwrap();
            assert_eq!(epoch_b, 2);
            let b1 = b.reserve(epoch_b, &uuid(0xb1), 2).unwrap();
            let b2 = b.reserve(epoch_b, &uuid(0xb2), 2).unwrap();
            env.cl.set_pending(10);
            // The resumed predecessor sees both reservations.
            env.clock.advance(300);
            let _ = a.tick();
            env.clock.advance(600);
            let _ = a.tick();
            // Now the successor launches what it reserved.
            let _ = (env.cl.spawn_for(&b1.id), env.cl.spawn_for(&b2.id));
            if defeated {
                assert!(
                    env.cl.live() > 2,
                    "defeated: duplicate capacity, live {}",
                    env.cl.live()
                );
            } else {
                assert_eq!(env.cl.live(), 2, "the predecessor was fenced");
                assert_eq!(replicas(&auth).len(), 2);
            }
        }
    }
}
