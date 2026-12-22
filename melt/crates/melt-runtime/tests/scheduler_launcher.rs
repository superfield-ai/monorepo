//! Tests for `melt-runtime::scheduler_launcher` (feature `melt-scheduler-launcher-and-queue-adapters`).
//!
//! Evidence class: ADVISORY. The controller authority is the real `fastenv::reservations::Reservations`.
//! The provider is a stateful in-process double (`Dbl`) that models services, incarnations, exact-incarnation
//! stops and processes started outside the authority. No real container, no fastenv server and no protected
//! profile ran here. Image tree and volume data are not mounted into the job by the provider yet, so nothing
//! here claims a runnable worker.
//!
//! Defeat runs: `defeat_run_acting_by_service_name_*` and `defeat_run_without_the_epoch_fence_*` turn each guard
//! off and show the wrong incarnation is stopped and a stale authority starts a process; with the guard on,
//! neither happens.

use fastenv::backend::*;
use fastenv::journal::Clock;
use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
use fastenv::reservations::{
    ControllerIdentity, DurableRecord, Liveness, Replica, ReplicaState, ReservationIntent,
    Reservations, Settings,
};
use melt_runtime::provider_migration::Observed;
use melt_runtime::scheduler_controller::{LaunchError, Launcher};
use melt_runtime::scheduler_launcher::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEP: &str = "shop";
const SVC: &str = "render";
const PRINCIPAL: &str = "scheduler";
const SESSION_A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const SESSION_B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

struct Manual(AtomicU64);
impl Clock for Manual {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Inc {
    id: IncarnationId,
    lifecycle: Lifecycle,
}
#[derive(Default)]
struct Svc {
    spec: Option<ServiceSpec>,
    incs: Vec<Inc>,
}
#[derive(Default)]
struct Inner {
    svcs: BTreeMap<String, Svc>,
    ops: HashMap<(String, String), (String, Operation)>,
    /// `op:service` for every mutation that took effect.
    log: Vec<String>,
    stops: Vec<String>,
    /// The grace each stop asked the provider for, in stop order.
    stop_graces: Vec<u64>,
    next: u64,
    fail_snapshot: bool,
    /// List every incarnation under a name as its own view, in start order (the real provider's per-incarnation
    /// record). Off, the double lists one view per name, the running latest.
    multi_view: bool,
    unknown_on: Option<&'static str>,
    /// The next call of this operation is accepted as `pending`, and the query that reads it back loses its reply.
    unread_on: Option<&'static str>,
    /// The provider says it cannot hand a job its incarnation (the real version 1 server today).
    no_incarnation_env: bool,
    /// The environment each prepared incarnation would see, by incarnation: the spec's `env` plus the
    /// incarnation itself under `incarnation_env`, as a provider that declares it delivers.
    delivered: BTreeMap<String, BTreeMap<String, String>>,
    /// The provider delivers a prepare's `launch_env` (the real version 1 server on a delivering launcher).
    launch_env: bool,
    /// Every prepare envelope the provider was sent, as the exact bytes it travels in.
    prepares: Vec<String>,
}

#[derive(Clone, Default)]
struct Dbl(Arc<Mutex<Inner>>);

fn uuid(n: u64) -> String {
    format!("11111111-0000-4000-8000-{n:012x}")
}

impl Dbl {
    fn g(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap()
    }
    fn log(&self) -> Vec<String> {
        self.g().log.clone()
    }
    fn stops(&self) -> Vec<String> {
        self.g().stops.clone()
    }
    fn lifecycle_of(&self, inc: &IncarnationId) -> Option<Lifecycle> {
        self.g()
            .svcs
            .values()
            .flat_map(|s| s.incs.iter())
            .find(|i| i.id == *inc)
            .map(|i| i.lifecycle)
    }
    /// A process started under `service` outside the authority.
    fn inject(&self, service: &str) -> IncarnationId {
        let mut g = self.g();
        g.next += 1;
        let id = IncarnationId::parse(&uuid(0x9000 + g.next)).unwrap();
        let s = g.svcs.entry(service.to_owned()).or_default();
        s.incs.push(Inc {
            id: id.clone(),
            lifecycle: Lifecycle::Running,
        });
        id
    }
    fn delivered(&self, inc: &IncarnationId) -> BTreeMap<String, String> {
        self.g().delivered[&inc.to_string()].clone()
    }
    fn spec_of(&self, service: &str) -> ServiceSpec {
        self.g().svcs[service].spec.clone().unwrap()
    }
}

impl DurableRecord for Dbl {
    fn current_generation(&self, _p: &str, _s: &Scope) -> Option<Generation> {
        Generation::new(1)
    }
    fn holds(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> bool {
        self.lifecycle_of(inc).is_some()
    }
    fn liveness(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> Liveness {
        match self.lifecycle_of(inc) {
            Some(Lifecycle::Running) => Liveness::Live,
            Some(_) => Liveness::Gone,
            None => Liveness::Unknown,
        }
    }
}

fn caps() -> Capabilities {
    Capabilities {
        provider: "test-double".into(),
        backend_version: 1,
        protocol_versions: vec![PROTOCOL_VERSION],
        tiers: vec!["grant".into()],
        profiles: vec!["native-worker".into()],
        credential_modes: vec!["none".into()],
        operations: ["create", "prepare", "activate", "stop", "remove"]
            .map(String::from)
            .to_vec(),
        egress_endpoints: vec!["queue-api".into()],
        network_admission: NetworkAdmission::None,
        ingress_endpoints: vec![],
        health_endpoints: vec![],
        job_endpoints: vec![],
        disk: None,
        durable_operations: true,
        generations: true,
        events: false,
        logs: false,
        bounds: Bounds::default(),
        incarnation_env: true,
        incarnation_root_pid: false,
        launch_env: false,
        map_user: false,
        makes_mount_points: false,
    }
}

fn fail(req: &Envelope, why: &str) -> Operation {
    Operation {
        request: req.request.clone(),
        digest: req.body_digest(),
        state: OperationState::Failed { reason: why.into() },
    }
}

impl Backend for Dbl {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        let mut c = caps();
        c.incarnation_env = !self.g().no_incarnation_env;
        c.launch_env = self.g().launch_env;
        Ok(c)
    }
    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        self.capabilities()?.admit(env)?;
        let mut g = self.g();
        let key = (env.session.to_string(), env.request.to_string());
        let digest = env.body_digest();
        if let Some((d, op)) = g.ops.get(&key) {
            assert_eq!(*d, digest, "a request id was reused with another body");
            return Ok(op.clone());
        }
        let name = env.scope.service_id.to_string();
        let ok = |result: Value| Operation {
            request: env.request.clone(),
            digest: digest.clone(),
            state: OperationState::Succeeded { result },
        };
        if g.unknown_on == Some(env.body.op()) {
            g.unknown_on = None;
            let op = Operation {
                request: env.request.clone(),
                digest: digest.clone(),
                state: OperationState::Unknown {
                    reason: "the double lost the reply".into(),
                },
            };
            g.ops.insert(key, (digest, op.clone()));
            return Ok(op);
        }
        if g.unread_on == Some(env.body.op()) {
            g.unread_on = None;
            return Ok(Operation {
                request: env.request.clone(),
                digest,
                state: OperationState::Pending,
            });
        }
        let op = match &env.body {
            Mutation::Create { spec } => {
                if g.svcs.get(&name).is_some_and(|s| s.spec.is_some()) {
                    fail(env, "already-exists")
                } else {
                    g.log.push(format!("create:{name}"));
                    g.svcs.entry(name).or_default().spec = Some(spec.clone());
                    ok(json!({"generation": 1}))
                }
            }
            Mutation::Prepare | Mutation::PrepareLaunch { .. } => {
                g.prepares.push(serde_json::to_string(env).unwrap());
                if env.expected_generation.map(|x| x.get()) != Some(1) {
                    return Ok(fail(env, "generation-conflict"));
                }
                if !g.svcs.contains_key(&name) {
                    return Ok(fail(env, "no such service"));
                }
                g.next += 1;
                let id = IncarnationId::parse(&uuid(g.next)).unwrap();
                g.log.push(format!("prepare:{name}"));
                let spec = g.svcs[&name].spec.clone().unwrap();
                let mut seen = spec.env.clone();
                if let Some(var) = &spec.incarnation_env {
                    seen.insert(var.clone(), id.to_string());
                }
                if let Mutation::PrepareLaunch { launch_env } = &env.body {
                    seen.extend(launch_env.clone());
                }
                g.delivered.insert(id.to_string(), seen);
                g.svcs.get_mut(&name).unwrap().incs.push(Inc {
                    id: id.clone(),
                    lifecycle: Lifecycle::Prepared,
                });
                ok(json!({"incarnation": id.to_string()}))
            }
            Mutation::Activate => {
                let want = env.incarnation.clone().unwrap();
                match g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                {
                    Some(i) if i.lifecycle == Lifecycle::Prepared => {
                        i.lifecycle = Lifecycle::Running;
                        g.log.push(format!("activate:{name}"));
                        ok(json!({"incarnation": want.to_string()}))
                    }
                    _ => fail(env, "not prepared"),
                }
            }
            Mutation::Stop { grace_secs } => {
                let want = env.incarnation.clone().unwrap();
                match g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                {
                    Some(i) if i.lifecycle == Lifecycle::Running => {
                        i.lifecycle = Lifecycle::Exited;
                        g.stops.push(want.to_string());
                        g.stop_graces.push(*grace_secs);
                        g.log.push(format!("stop:{name}"));
                        ok(json!({"incarnation": want.to_string()}))
                    }
                    _ => fail(env, "wrong-incarnation or not running"),
                }
            }
            Mutation::Remove => {
                let want = env.incarnation.clone().unwrap();
                match g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                {
                    Some(i) if i.lifecycle != Lifecycle::Running => {
                        i.lifecycle = Lifecycle::Removed;
                        ok(json!({}))
                    }
                    _ => fail(env, "cannot remove"),
                }
            }
            other => fail(env, &format!("double does not run {}", other.op())),
        };
        g.ops.insert(key, (digest, op.clone()));
        Ok(op)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.g()
            .ops
            .get(&(s.to_string(), r.to_string()))
            .map(|(_, o)| o.clone())
            // An operation left unread is the one with no record: the socket client reports a lost reply so.
            .ok_or_else(|| BackendError::NotSent("the peer closed before replying".into()))
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let g = self.g();
        if g.fail_snapshot {
            return Err(BackendError::Backend("snapshot unavailable".into()));
        }
        let mut services = Vec::new();
        if let (true, Some(s)) = (g.multi_view, g.svcs.get(scope.service_id.as_str())) {
            for i in &s.incs {
                services.push(ServiceView {
                    root_pid: None,
                    scope: scope.clone(),
                    generation: Generation::new(1),
                    incarnation: Some(i.id.clone()),
                    lifecycle: i.lifecycle,
                    health: HealthState::Unobserved,
                    exit: None,
                    note: None,
                    disk: None,
                });
            }
        } else if let Some(s) = g.svcs.get(scope.service_id.as_str()) {
            let pick = s
                .incs
                .iter()
                .rev()
                .find(|i| i.lifecycle == Lifecycle::Running)
                .or_else(|| s.incs.last());
            services.push(ServiceView {
                root_pid: None,
                scope: scope.clone(),
                generation: Generation::new(1),
                incarnation: pick.map(|i| i.id.clone()),
                lifecycle: pick.map(|i| i.lifecycle).unwrap_or(Lifecycle::Created),
                health: HealthState::Unobserved,
                exit: None,
                note: None,
                disk: None,
            });
        }
        Ok(Snapshot {
            revision: 0,
            cursor: Cursor(0),
            services,
        })
    }
    fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Refused(Refusal::new("events", "none", None)))
    }
    fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        Err(BackendError::Refused(Refusal::new("logs", "none", None)))
    }
}

fn resources(big: bool) -> Resources {
    let m = if big { 8 << 30 } else { 1 << 28 };
    Resources {
        memory_bytes: m,
        cpu_millis: if big { 8_000 } else { 500 },
        pids: if big { 4_096 } else { 64 },
        containers: if big { 32 } else { 1 },
        pulls: if big { 4 } else { 1 },
        expanded_bytes: if big { 1 << 34 } else { 1 << 28 },
        writable_bytes: if big { 1 << 34 } else { 1 << 28 },
        log_bytes: if big { 1 << 24 } else { 1 << 16 },
        records: if big { 1 << 16 } else { 256 },
        streams: if big { 16 } else { 2 },
        connections: if big { 64 } else { 4 },
        network_buffer_bytes: if big { 1 << 24 } else { 1 << 16 },
    }
}

static N: AtomicU64 = AtomicU64::new(0);

struct Env {
    dir: PathBuf,
    clock: Arc<Manual>,
    dbl: Dbl,
    auth: Arc<Reservations>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scope() -> Scope {
    Scope {
        deployment_id: DeploymentId::parse(DEP).unwrap(),
        service_id: ServiceId::parse(SVC).unwrap(),
    }
}

fn who(session: &str) -> ControllerIdentity {
    ControllerIdentity {
        principal: PRINCIPAL.into(),
        deployment: DeploymentId::parse(DEP).unwrap(),
        session: SessionId::parse(session).unwrap(),
    }
}

impl Env {
    fn new() -> Env {
        let dir = std::env::temp_dir().join(format!(
            "melt-launcher-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = DomainConfig {
            capacity: resources(true),
            control_plane: resources(false),
            headroom: resources(false),
        };
        let ledger = Ledger::open(&dir.join("admission"), config).unwrap();
        ledger
            .add_grant(DOMAIN, "grant-root", config.work_budget().unwrap())
            .unwrap();
        let clock = Arc::new(Manual(AtomicU64::new(1_000)));
        let dbl = Dbl::default();
        let settings = Settings {
            grant_node: "grant-root".into(),
            grant_limits: resources(true),
            lease_ms: 1_000,
            renew_ms: 300,
            worker_max: [(SVC.to_owned(), 4)].into_iter().collect(),
        };
        let (auth, _) = Reservations::open(
            &dir.join("controllers"),
            Arc::new(ledger),
            Arc::new(dbl.clone()) as Arc<dyn DurableRecord>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            settings,
        )
        .unwrap();
        Env {
            dir,
            clock,
            dbl,
            auth: Arc::new(auth),
        }
    }

    fn launcher(&self, policy: OrphanPolicy) -> NativeLauncher {
        self.launcher_with(policy, BTreeMap::new())
    }

    fn launcher_with(&self, policy: OrphanPolicy, env: BTreeMap<String, String>) -> NativeLauncher {
        self.try_launcher(policy, env).unwrap()
    }

    fn try_launcher(
        &self,
        policy: OrphanPolicy,
        env: BTreeMap<String, String>,
    ) -> Result<NativeLauncher, String> {
        NativeLauncher::new(
            Arc::new(self.dbl.clone()),
            Arc::new(ReservationsAuthority {
                reservations: Arc::clone(&self.auth),
                principal: PRINCIPAL.into(),
                deployment: DeploymentId::parse(DEP).unwrap(),
            }),
            NativeLauncherConfig {
                deployment: DeploymentId::parse(DEP).unwrap(),
                service: ServiceId::parse(SVC).unwrap(),
                agent_type: SVC.into(),
                session: SessionId::parse(SESSION_A).unwrap(),
                template: ServiceSpec {
                    image: ImageRef {
                        repository: "acme/worker".into(),
                        digest: format!("sha256:{}", "a".repeat(64)),
                    },
                    command: vec!["/worker".into()],
                    env,
                    network: NetworkSpec::default(),
                    limits: Limits::default(),
                    tier: "grant".into(),
                    profile: "native-worker".into(),
                    credentials: Credentials {
                        mode: "none".into(),
                    },
                    volumes: vec![],
                    files: vec![],
                    readiness: None,
                    incarnation_env: None,
                    image_user: None,
                },
                orphans: policy,
                stop_grace_secs: 1,
                op_wait: Duration::from_millis(200),
            },
        )
    }

    fn reserve(&self, session: &str, epoch: u64, request: &str) -> Replica {
        self.auth
            .reserve_replica(
                &who(session),
                &ReservationIntent {
                    scope: scope(),
                    generation: Generation::new(1).unwrap(),
                    controller_epoch: NonZeroU64::new(epoch).unwrap(),
                    requested_bytes: NonZeroU64::new(1 << 20).unwrap(),
                    requested_pids: NonZeroU64::new(8).unwrap(),
                    max_replicas: NonZeroU64::new(4).unwrap(),
                    request: RequestId::parse(request).unwrap(),
                },
            )
            .unwrap()
    }

    fn acquire(&self, session: &str) -> u64 {
        self.auth
            .acquire_controller(&who(session))
            .unwrap()
            .epoch
            .get()
    }

    fn bind(&self, session: &str, epoch: u64, r: &Replica, inc: &IncarnationId) -> Replica {
        self.auth
            .set_replica_state(
                &who(session),
                NonZeroU64::new(epoch).unwrap(),
                &r.id,
                ReplicaState::Starting,
                Some(inc),
            )
            .unwrap()
    }
}

const REQ1: &str = "cccccccc-0000-4000-8000-000000000001";
const REQ2: &str = "cccccccc-0000-4000-8000-000000000002";

fn svc_name(r: &Replica) -> String {
    service_for(r).unwrap().to_string()
}

#[test]
fn start_binds_the_reservation_and_every_later_call_names_the_incarnation() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    assert_eq!(r.epoch, epoch);

    let inc = l.start(&r).expect("started");
    assert_eq!(
        e.dbl.log(),
        vec![
            format!("create:{}", svc_name(&r)),
            format!("prepare:{}", svc_name(&r)),
            format!("activate:{}", svc_name(&r)),
        ]
    );
    // The worker id the job sees is the replica id, and the launcher owns that name.
    let spec = e.dbl.spec_of(&svc_name(&r));
    assert_eq!(spec.env[ENV_WORKER_ID], r.id);
    assert_eq!(spec.env[ENV_AGENT_TYPE], SVC);
    assert!(!spec.env.contains_key(ENV_INCARNATION_ID));
    // The incarnation is not written by the launcher: the provider hands over the one it allocated.
    assert_eq!(spec.incarnation_env.as_deref(), Some(ENV_INCARNATION_ID));
    assert_eq!(e.dbl.delivered(&inc)[ENV_INCARNATION_ID], inc.to_string());

    // Before the authority binds the incarnation, nothing resolves it.
    assert!(matches!(l.liveness(&inc), Observed::Unknown { .. }));
    assert!(l.stop(&inc).unwrap_err().contains("binds no replica"));

    e.bind(SESSION_A, epoch, &r, &inc);
    assert_eq!(l.lookup(&r.id), Observed::Known(Some(inc.clone())));
    assert_eq!(l.liveness(&inc), Observed::Known(true));
    l.stop(&inc).expect("stopped by incarnation");
    assert_eq!(l.liveness(&inc), Observed::Known(false));
    assert_eq!(e.dbl.stops(), vec![inc.to_string()]);
    // Stopping again is idempotent and mutates nothing.
    l.stop(&inc).unwrap();
    assert_eq!(e.dbl.stops().len(), 1);
}

#[test]
fn an_unreserved_or_unobserved_name_is_not_proof_of_none() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    // The provider answered and has nothing under the name: proof of none.
    assert_eq!(l.lookup(&r.id), Observed::Known(None));
    // A replica the authority does not hold is unknown.
    assert!(matches!(
        l.lookup("replica/shop/render/99"),
        Observed::Unknown { .. }
    ));
    // A provider that cannot answer is unknown, never empty.
    e.dbl.g().fail_snapshot = true;
    assert!(matches!(l.lookup(&r.id), Observed::Unknown { .. }));
    assert!(matches!(
        l.reconcile_orphans()[..],
        [OrphanFinding::Unobserved { .. }]
    ));
}

#[test]
fn a_failed_prepare_is_failed_and_a_lost_activate_is_unknown_and_never_started_twice() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    e.dbl.g().unknown_on = Some("activate");
    assert!(matches!(l.start(&r), Err(LaunchError::Unknown(_))));
    // The retry finds the prepared incarnation under the name and starts nothing more.
    assert!(matches!(l.start(&r), Err(LaunchError::Unknown(_))));
    let creates = e
        .dbl
        .log()
        .iter()
        .filter(|s| s.starts_with("create:"))
        .count();
    let prepares = e
        .dbl
        .log()
        .iter()
        .filter(|s| s.starts_with("prepare:"))
        .count();
    assert_eq!((creates, prepares), (1, 1));
    // Lookup adopts it by incarnation.
    assert!(matches!(l.lookup(&r.id), Observed::Known(Some(_))));

    let r2 = e.reserve(SESSION_A, epoch, REQ2);
    // A replica the authority already bound is not started again: failed, nothing created.
    let foreign = e.dbl.inject(&svc_name(&r2));
    let bound = e.bind(SESSION_A, epoch, &r2, &foreign);
    let before = e.dbl.log().len();
    assert!(matches!(l.start(&bound), Err(LaunchError::Failed(_))));
    assert_eq!(e.dbl.log().len(), before);
}

#[test]
fn a_start_step_accepted_and_never_read_back_is_unknown_not_failed() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    e.dbl.g().unread_on = Some("activate");
    // The query was not written, but the activate was accepted: it may run, so nothing says it did not start.
    let started = l.start(&r);
    assert!(
        matches!(started, Err(LaunchError::Unknown(_))),
        "{started:?}"
    );
}

#[test]
fn the_launcher_owns_its_environment_and_refuses_an_incarnation_it_cannot_deliver() {
    let e = Env::new();
    for name in [ENV_WORKER_ID, ENV_AGENT_TYPE, ENV_INCARNATION_ID] {
        let env = [(name.to_owned(), "x".to_owned())].into_iter().collect();
        let err = e
            .try_launcher(OrphanPolicy::Report, env)
            .err()
            .unwrap_or_else(|| panic!("{name} must be refused"));
        assert!(err.contains(name), "{err}");
        if name == ENV_INCARNATION_ID {
            assert!(err.contains("unsupported"), "{err}");
        }
    }
}

/// `MELT_INCARNATION_ID` reaches the worker only through a provider that declares it delivers the incarnation.
/// One that does not refuses the create by name, so no worker starts that could never register.
#[test]
fn the_incarnation_reaches_the_worker_only_where_the_provider_delivers_it() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let inc = l.start(&r).expect("started");
    let seen = e.dbl.delivered(&inc);
    assert_eq!(seen[ENV_INCARNATION_ID], inc.to_string());
    assert_eq!(seen[ENV_WORKER_ID], r.id);

    let e = Env::new();
    e.dbl.g().no_incarnation_env = true;
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    match l.start(&r) {
        Err(LaunchError::Failed(w)) => assert!(w.contains("incarnation"), "{w}"),
        other => panic!("expected a named refusal, got {other:?}"),
    }
    assert!(e.dbl.log().is_empty(), "a refused start mutates nothing");

    // A template that names its own incarnation variable is refused: the launcher owns it.
    let mut cfg = l.cfg_clone();
    cfg.template.incarnation_env = Some("OTHER_ID".into());
    let auth = Arc::new(ReservationsAuthority {
        reservations: Arc::clone(&e.auth),
        principal: PRINCIPAL.into(),
        deployment: DeploymentId::parse(DEP).unwrap(),
    });
    let err = NativeLauncher::new(Arc::new(e.dbl.clone()), auth, cfg)
        .err()
        .expect("refused");
    assert!(err.contains("incarnation_env"), "{err}");
}

#[test]
fn a_stale_epoch_starts_nothing_and_the_defeat_run_shows_it_would() {
    let e = Env::new();
    let epoch1 = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let stale = e.reserve(SESSION_A, epoch1, REQ1);
    // The lease lapses and a successor takes epoch 2. The old replica reservation is preserved.
    e.clock.0.fetch_add(5_000, Ordering::SeqCst);
    let epoch2 = e.acquire(SESSION_B);
    assert_eq!(epoch2, epoch1 + 1);

    match l.start(&stale) {
        Err(LaunchError::Failed(w)) => assert!(w.contains("fenced"), "{w}"),
        other => panic!("expected a fenced refusal, got {other:?}"),
    }
    assert!(e.dbl.log().is_empty(), "a fenced start mutates nothing");

    l.set_defeat(LauncherDefeat::DropEpochFence);
    let inc = l
        .start(&stale)
        .expect("without the fence the stale authority starts a process");
    assert_eq!(e.dbl.lifecycle_of(&inc), Some(Lifecycle::Running));
}

#[test]
fn defeat_run_without_the_epoch_fence_a_second_epoch_runs_two_processes_for_one_slot() {
    // The same scenario seen as capacity: with the fence the stale controller adds no process.
    let e = Env::new();
    let epoch1 = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let stale = e.reserve(SESSION_A, epoch1, REQ1);
    e.clock.0.fetch_add(5_000, Ordering::SeqCst);
    e.acquire(SESSION_B);
    let _ = l.start(&stale);
    let running = |d: &Dbl| {
        d.g()
            .svcs
            .values()
            .flat_map(|s| s.incs.iter())
            .filter(|i| i.lifecycle == Lifecycle::Running)
            .count()
    };
    assert_eq!(running(&e.dbl), 0);
    l.set_defeat(LauncherDefeat::DropEpochFence);
    let _ = l.start(&stale);
    assert_eq!(running(&e.dbl), 1);
}

/// A bound replica whose name now also holds a process the authority does not bind.
fn bound_with_foreign(e: &Env, l: &NativeLauncher) -> (Replica, IncarnationId, IncarnationId) {
    let epoch = e.acquire(SESSION_A);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let bound = l.start(&r).unwrap();
    let r = e.bind(SESSION_A, epoch, &r, &bound);
    let foreign = e.dbl.inject(&svc_name(&r));
    (r, bound, foreign)
}

#[test]
fn an_unbound_process_under_a_bound_replicas_name_is_reported_or_stopped_never_ignored() {
    // Report policy: the finding names both incarnations and nothing is stopped.
    let e = Env::new();
    let l = e.launcher(OrphanPolicy::Report);
    let (r, bound, foreign) = bound_with_foreign(&e, &l);
    let found = l.reconcile_orphans();
    assert_eq!(
        found,
        vec![OrphanFinding::Reported {
            replica: r.id.clone(),
            bound: bound.clone(),
            found: foreign.clone()
        }]
    );
    assert_eq!(l.last_findings(), found);
    assert!(e.dbl.stops().is_empty());

    // Stop policy: the exact foreign incarnation is stopped, the bound one is untouched.
    let e = Env::new();
    let l = e.launcher(OrphanPolicy::Stop);
    let (r, bound, foreign) = bound_with_foreign(&e, &l);
    assert_eq!(
        l.reconcile_orphans(),
        vec![OrphanFinding::Stopped {
            replica: r.id,
            incarnation: foreign.clone()
        }]
    );
    assert_eq!(e.dbl.stops(), vec![foreign.to_string()]);
    assert_eq!(e.dbl.lifecycle_of(&bound), Some(Lifecycle::Running));
}

#[test]
fn a_process_under_a_prepared_replicas_name_is_adopted_by_incarnation() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Stop);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let orphan = e.dbl.inject(&svc_name(&r));
    assert_eq!(
        l.reconcile_orphans(),
        vec![OrphanFinding::Adoptable {
            replica: r.id.clone(),
            incarnation: orphan.clone()
        }]
    );
    // Adoption is by incarnation through lookup, and the policy never stops a candidate for adoption.
    assert_eq!(l.lookup(&r.id), Observed::Known(Some(orphan.clone())));
    assert!(e.dbl.stops().is_empty());
    e.bind(SESSION_A, epoch, &r, &orphan);
    assert!(l.reconcile_orphans().is_empty());
}

#[test]
fn stop_refuses_when_the_name_holds_another_incarnation_than_the_bound_one() {
    let e = Env::new();
    let l = e.launcher(OrphanPolicy::Report);
    let (_r, bound, foreign) = bound_with_foreign(&e, &l);
    let err = l.stop(&bound).unwrap_err();
    assert!(err.contains("not the bound"), "{err}");
    assert!(e.dbl.stops().is_empty());
    assert_eq!(e.dbl.lifecycle_of(&foreign), Some(Lifecycle::Running));
}

#[test]
fn defeat_run_acting_by_service_name_stops_the_wrong_incarnation() {
    let e = Env::new();
    let l = e.launcher(OrphanPolicy::Report);
    let (_r, bound, foreign) = bound_with_foreign(&e, &l);
    l.set_defeat(LauncherDefeat::ActByServiceName);
    let _ = l.stop(&bound);
    // The process the authority never bound was the one stopped, which is the wrong-incarnation control.
    assert_eq!(e.dbl.stops(), vec![foreign.to_string()]);
    assert_ne!(e.dbl.stops(), vec![bound.to_string()]);
    assert_eq!(e.dbl.lifecycle_of(&bound), Some(Lifecycle::Running));
}

// Finding closed by `melt-scheduler-real-recovery-run`: a provider that lists every incarnation under a name
// (the process-backed provider of `scheduler_wiring::real_recovery` does) showed the first view only, so a
// process started outside the authority beside the bound one was never seen. Both tests below fail on the
// first-view launcher and pass on the one that reads every view.
#[test]
fn an_orphan_listed_after_the_bound_incarnation_is_still_reported_or_stopped() {
    for policy in [OrphanPolicy::Report, OrphanPolicy::Stop] {
        let e = Env::new();
        e.dbl.g().multi_view = true;
        let l = e.launcher(policy);
        // The bound incarnation is listed first, the foreign one second.
        let (r, bound, foreign) = bound_with_foreign(&e, &l);
        let found = l.reconcile_orphans();
        match policy {
            OrphanPolicy::Report => {
                assert_eq!(
                    found,
                    vec![OrphanFinding::Reported {
                        replica: r.id.clone(),
                        bound: bound.clone(),
                        found: foreign.clone()
                    }]
                );
                assert!(e.dbl.stops().is_empty());
            }
            OrphanPolicy::Stop => {
                assert_eq!(
                    found,
                    vec![OrphanFinding::Stopped {
                        replica: r.id.clone(),
                        incarnation: foreign.clone()
                    }]
                );
                assert_eq!(e.dbl.stops(), vec![foreign.to_string()]);
            }
        }
        assert_eq!(e.dbl.lifecycle_of(&bound), Some(Lifecycle::Running));
    }
}

#[test]
fn a_live_orphan_beside_a_dead_bound_incarnation_is_reported() {
    let e = Env::new();
    e.dbl.g().multi_view = true;
    let l = e.launcher(OrphanPolicy::Report);
    let (r, bound, foreign) = bound_with_foreign(&e, &l);
    // The bound process dies. The first view is now a dead one, and the orphan still runs.
    e.dbl
        .g()
        .svcs
        .values_mut()
        .flat_map(|s| s.incs.iter_mut())
        .filter(|i| i.id == bound)
        .for_each(|i| i.lifecycle = Lifecycle::Exited);
    assert_eq!(
        l.reconcile_orphans(),
        vec![OrphanFinding::Reported {
            replica: r.id,
            bound,
            found: foreign
        }]
    );
}

#[test]
fn several_live_incarnations_under_a_prepared_name_are_not_adopted_by_guess() {
    let e = Env::new();
    e.dbl.g().multi_view = true;
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Stop);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    e.dbl.inject(&svc_name(&r));
    e.dbl.inject(&svc_name(&r));
    assert!(matches!(l.lookup(&r.id), Observed::Unknown { .. }));
    assert!(l
        .reconcile_orphans()
        .iter()
        .all(|f| matches!(f, OrphanFinding::Unobserved { .. })));
    assert!(e.dbl.stops().is_empty());
}

#[test]
fn defeat_run_reading_only_the_first_view_leaves_the_orphan_unseen() {
    let e = Env::new();
    e.dbl.g().multi_view = true;
    let l = e.launcher(OrphanPolicy::Stop);
    let (_r, bound, foreign) = bound_with_foreign(&e, &l);
    l.set_defeat(LauncherDefeat::FirstViewOnly);
    // The old behaviour: the bound incarnation is the first view, so nothing is found and nothing is stopped.
    assert!(l.reconcile_orphans().is_empty());
    assert!(e.dbl.stops().is_empty());
    assert_eq!(e.dbl.lifecycle_of(&foreign), Some(Lifecycle::Running));
    l.set_defeat(LauncherDefeat::None);
    assert_eq!(l.reconcile_orphans().len(), 1);
    assert_eq!(e.dbl.lifecycle_of(&bound), Some(Lifecycle::Running));
}

// Feature `melt-deploy-worker-scaling`: a scale-down drains one replica of several. The stop that follows the drain
// names that replica's exact incarnation, with the launcher's stop grace, and leaves its sibling running.
#[test]
fn launcher_stop_names_the_exact_incarnation_during_drain() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r1 = e.reserve(SESSION_A, epoch, REQ1);
    let r2 = e.reserve(SESSION_A, epoch, REQ2);
    let inc1 = l.start(&r1).expect("first replica started");
    let inc2 = l.start(&r2).expect("second replica started");
    for (r, inc) in [(&r1, &inc1), (&r2, &inc2)] {
        e.bind(SESSION_A, epoch, r, inc);
        e.auth
            .set_replica_state(
                &who(SESSION_A),
                NonZeroU64::new(epoch).unwrap(),
                &r.id,
                ReplicaState::Running,
                Some(inc),
            )
            .unwrap();
    }
    e.auth
        .set_replica_state(
            &who(SESSION_A),
            NonZeroU64::new(epoch).unwrap(),
            &r1.id,
            ReplicaState::Draining,
            Some(&inc1),
        )
        .unwrap();
    l.stop(&inc1).expect("the drained replica stops");
    assert_eq!(e.dbl.stops(), vec![inc1.to_string()]);
    assert_eq!(
        e.dbl.g().stop_graces,
        vec![1],
        "the launcher's configured stop grace"
    );
    assert_eq!(e.dbl.lifecycle_of(&inc1), Some(Lifecycle::Exited));
    assert_eq!(
        e.dbl.lifecycle_of(&inc2),
        Some(Lifecycle::Running),
        "the sibling keeps running"
    );
}

// ---- replica credentials (feature melt-deploy-scaled-worker-credentials) ---------------------------------------

/// A credential double that writes into the provider double's log, so the order of enrollment against the
/// provider's create, prepare, activate and stop is one list.
struct Creds {
    dbl: Dbl,
    fail_enroll: Mutex<bool>,
    fail_revoke: Mutex<bool>,
    /// The lifecycle each incarnation had when it was enrolled.
    seen_at_enroll: Mutex<Vec<Option<Lifecycle>>>,
}

impl Creds {
    fn new(dbl: &Dbl) -> Arc<Creds> {
        Arc::new(Creds {
            dbl: dbl.clone(),
            fail_enroll: Mutex::new(false),
            fail_revoke: Mutex::new(false),
            seen_at_enroll: Mutex::new(Vec::new()),
        })
    }
}

impl ReplicaCredentials for Creds {
    fn owned_env(&self) -> Vec<String> {
        vec!["MELT_CRED_SOCKET".into()]
    }
    fn env(&self, replica: &Replica) -> Result<BTreeMap<String, String>, String> {
        Ok([(
            "MELT_CRED_SOCKET".to_owned(),
            format!("/srv/cred/{}.sock", replica.id.rsplit('/').next().unwrap()),
        )]
        .into_iter()
        .collect())
    }
    fn enroll(&self, _: &Replica, inc: &IncarnationId) -> Result<(), String> {
        self.seen_at_enroll
            .lock()
            .unwrap()
            .push(self.dbl.lifecycle_of(inc));
        if *self.fail_enroll.lock().unwrap() {
            return Err("the API server refused the enrollment".into());
        }
        self.dbl.g().log.push(format!("enroll:{inc}"));
        Ok(())
    }
    fn revoke(&self, _: &Replica, inc: &IncarnationId) -> Result<(), String> {
        if *self.fail_revoke.lock().unwrap() {
            return Err("the API server did not answer".into());
        }
        self.dbl.g().log.push(format!("revoke:{inc}"));
        Ok(())
    }
}

#[test]
fn a_replica_is_enrolled_after_prepare_and_before_activate_and_revoked_once_stopped() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let creds = Creds::new(&e.dbl);
    let l = e
        .launcher(OrphanPolicy::Report)
        .with_credentials(Arc::clone(&creds) as Arc<dyn ReplicaCredentials>)
        .unwrap();
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let inc = l.start(&r).expect("started");
    let name = svc_name(&r);
    assert_eq!(
        e.dbl.log(),
        vec![
            format!("create:{name}"),
            format!("prepare:{name}"),
            format!("enroll:{inc}"),
            format!("activate:{name}"),
        ]
    );
    assert_eq!(
        *creds.seen_at_enroll.lock().unwrap(),
        vec![Some(Lifecycle::Prepared)],
        "enrolled while the exact incarnation was prepared and not yet running"
    );
    // The create carries where the credential is served, never the credential.
    let spec = e.dbl.spec_of(&name);
    assert!(spec.env["MELT_CRED_SOCKET"].starts_with("/srv/cred/"));
    assert!(spec.files.is_empty());

    e.bind(SESSION_A, epoch, &r, &inc);
    l.stop(&inc).unwrap();
    let log = e.dbl.log();
    assert_eq!(
        log[log.len() - 2..],
        [format!("stop:{name}"), format!("revoke:{inc}")],
        "revoked once the exact incarnation stopped"
    );
}

#[test]
fn an_incarnation_that_cannot_be_enrolled_is_removed_and_never_activated() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let creds = Creds::new(&e.dbl);
    *creds.fail_enroll.lock().unwrap() = true;
    let l = e
        .launcher(OrphanPolicy::Report)
        .with_credentials(Arc::clone(&creds) as Arc<dyn ReplicaCredentials>)
        .unwrap();
    let r = e.reserve(SESSION_A, epoch, REQ1);
    match l.start(&r) {
        Err(LaunchError::Failed(w)) => assert!(w.contains("not enrolled"), "{w}"),
        other => panic!("expected a failed start, got {other:?}"),
    }
    assert!(
        !e.dbl.log().iter().any(|s| s.starts_with("activate:")),
        "{:?}",
        e.dbl.log()
    );
    let inc = e.dbl.g().svcs[&svc_name(&r)].incs[0].id.clone();
    assert_eq!(e.dbl.lifecycle_of(&inc), Some(Lifecycle::Removed));
}

#[test]
fn a_revocation_that_fails_fails_the_stop_and_the_next_stop_revokes() {
    let e = Env::new();
    let epoch = e.acquire(SESSION_A);
    let creds = Creds::new(&e.dbl);
    let l = e
        .launcher(OrphanPolicy::Report)
        .with_credentials(Arc::clone(&creds) as Arc<dyn ReplicaCredentials>)
        .unwrap();
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let inc = l.start(&r).unwrap();
    e.bind(SESSION_A, epoch, &r, &inc);
    *creds.fail_revoke.lock().unwrap() = true;
    let err = l.stop(&inc).unwrap_err();
    assert!(err.contains("revoking its enrollment failed"), "{err}");
    assert_eq!(e.dbl.lifecycle_of(&inc), Some(Lifecycle::Exited));
    *creds.fail_revoke.lock().unwrap() = false;
    l.stop(&inc).unwrap();
    assert_eq!(e.dbl.log().last().unwrap(), &format!("revoke:{inc}"));
    assert_eq!(e.dbl.stops().len(), 1, "the process was stopped once");
}

#[test]
fn a_template_that_sets_a_credential_name_is_refused() {
    let e = Env::new();
    let env = [("MELT_CRED_SOCKET".to_owned(), "/srv/x.sock".to_owned())]
        .into_iter()
        .collect();
    let err = e
        .launcher_with(OrphanPolicy::Report, env)
        .with_credentials(Creds::new(&e.dbl) as Arc<dyn ReplicaCredentials>)
        .err()
        .expect("refused");
    assert!(err.contains("MELT_CRED_SOCKET"), "{err}");
}

// ---- the initial task of a launch (`melt-initial-task-payload-at-launch`) -------------------------------------

const BUNDLE: &str = "{\"v\":1,\"claim-token-0f3a9c1d\":true}";

/// An initial-task source that answers as told and records every ask: (agent type, worker id, payload, lease).
struct Src {
    asked: Mutex<Vec<(String, String, String, u32)>>,
    answer: Mutex<Result<InitialTask, InitialRefusal>>,
}

impl Src {
    fn new(answer: Result<InitialTask, InitialRefusal>) -> Arc<Src> {
        Arc::new(Src {
            asked: Mutex::new(Vec::new()),
            answer: Mutex::new(answer),
        })
    }
    fn carrying() -> Arc<Src> {
        Src::new(Ok(InitialTask {
            task_id: "5a1c0000-0000-4000-8000-000000000001".into(),
            env_value: BUNDLE.into(),
            sha256: "ab".repeat(32),
            inline: true,
        }))
    }
    fn asked(&self) -> Vec<(String, String, String, u32)> {
        self.asked.lock().unwrap().clone()
    }
}

impl InitialTaskSource for Src {
    fn preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
        payload: &str,
        lease_secs: u32,
    ) -> Result<InitialTask, InitialRefusal> {
        self.asked.lock().unwrap().push((
            agent_type.into(),
            worker_id.into(),
            payload.into(),
            lease_secs,
        ));
        self.answer.lock().unwrap().clone()
    }
}

fn option() -> InitialTaskOption {
    InitialTaskOption {
        payload: "document".into(),
        lease_secs: 60,
    }
}

fn with_initial(e: &Env, src: &Arc<Src>) -> NativeLauncher {
    e.launcher(OrphanPolicy::Report)
        .with_initial_task(option(), Arc::clone(src) as Arc<dyn InitialTaskSource>)
        .unwrap()
}

/// The launch pre-claims for the replica's id, and the bundle reaches the job's environment through the prepare
/// request. The spec the provider holds, and so its digest, is the one an option-off launch of the same replica
/// has, and the value is not in it.
#[test]
fn the_launch_carries_the_initial_task_through_prepare_and_leaves_the_spec_digest_alone() {
    let on = Env::new();
    on.dbl.g().launch_env = true;
    let epoch = on.acquire(SESSION_A);
    let src = Src::carrying();
    let l = with_initial(&on, &src);
    let r = on.reserve(SESSION_A, epoch, REQ1);
    let inc = l.start(&r).expect("started");

    assert_eq!(
        src.asked(),
        vec![(SVC.into(), r.id.clone(), "document".into(), 60)],
        "the pre-claim is keyed by the replica id (the worker id), for the worker type and the named payload"
    );
    assert_eq!(e_delivered(&on, &inc)["MELT_INITIAL_TASK"], BUNDLE);
    assert_eq!(
        l.initial_outcome(&r.id),
        Some(InitialOutcome::Carried {
            task_id: "5a1c0000-0000-4000-8000-000000000001".into(),
            inline: true,
            sha256: "ab".repeat(32),
        })
    );
    let spec_on = on.dbl.spec_of(&svc_name(&r));
    assert!(
        !spec_on.env.contains_key("MELT_INITIAL_TASK"),
        "{spec_on:?}"
    );
    let prepares = on.dbl.g().prepares.clone();
    assert_eq!(prepares.len(), 1);
    let v: Value = serde_json::from_str(&prepares[0]).unwrap();
    assert_eq!(
        v["body"],
        json!({"op": "prepare_launch", "launch_env": {"MELT_INITIAL_TASK": BUNDLE}})
    );

    // The same replica launched with the option off.
    let off = Env::new();
    off.dbl.g().launch_env = true;
    let epoch = off.acquire(SESSION_A);
    let l = off.launcher(OrphanPolicy::Report);
    let r_off = off.reserve(SESSION_A, epoch, REQ1);
    assert_eq!(r_off.id, r.id, "the same replica id, so the same spec");
    l.start(&r_off).expect("started");
    let spec_off = off.dbl.spec_of(&svc_name(&r_off));
    assert_eq!(spec_on, spec_off);
    assert_eq!(
        fastenv::journal::spec_digest(&spec_on),
        fastenv::journal::spec_digest(&spec_off),
        "the spec digest with the option on equals the digest with it off"
    );
}

fn e_delivered(e: &Env, inc: &IncarnationId) -> BTreeMap<String, String> {
    e.dbl.delivered(inc)
}

/// With the option off the prepare request is the one it always was: a `prepare` body with no launch
/// environment, the source is never asked, and no outcome is kept.
#[test]
fn with_the_option_off_the_prepare_request_is_unchanged_and_the_source_is_never_asked() {
    let e = Env::new();
    e.dbl.g().launch_env = true;
    let epoch = e.acquire(SESSION_A);
    let l = e.launcher(OrphanPolicy::Report);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let inc = l.start(&r).expect("started");
    let prepares = e.dbl.g().prepares.clone();
    assert_eq!(prepares.len(), 1);
    let v: Value = serde_json::from_str(&prepares[0]).unwrap();
    assert_eq!(v["body"], json!({"op": "prepare"}));
    assert!(!prepares[0].contains("launch_env"), "{}", prepares[0]);
    assert!(!e.dbl.delivered(&inc).contains_key("MELT_INITIAL_TASK"));
    assert_eq!(l.initial_outcome(&r.id), None);
    // The wire form of a plain prepare is its historic one.
    assert_eq!(
        serde_json::to_string(&Mutation::Prepare).unwrap(),
        r#"{"op":"prepare"}"#
    );
}

/// Each refusal is named in the launch outcome. The launch continues as the default path (a plain `prepare`, no
/// `MELT_INITIAL_TASK`), and nothing is replaced.
fn refused_launch(
    why: InitialRefusal,
    provider_delivers: bool,
) -> (NativeLauncher, Env, Replica, Arc<Src>) {
    let e = Env::new();
    e.dbl.g().launch_env = provider_delivers;
    let epoch = e.acquire(SESSION_A);
    let src = Src::new(Err(why));
    let l = with_initial(&e, &src);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    let inc = l
        .start(&r)
        .expect("a refused initial task does not stop the launch");
    assert!(!e.dbl.delivered(&inc).contains_key("MELT_INITIAL_TASK"));
    let prepares = e.dbl.g().prepares.clone();
    assert_eq!(prepares.len(), 1);
    let v: Value = serde_json::from_str(&prepares[0]).unwrap();
    assert_eq!(v["body"], json!({"op": "prepare"}), "default path");
    (l, e, r, src)
}

#[test]
fn a_hash_mismatch_is_named_in_the_launch_outcome() {
    let (l, _e, r, _) = refused_launch(InitialRefusal::HashMismatch, true);
    let got = l.initial_outcome(&r.id);
    assert_eq!(
        got,
        Some(InitialOutcome::Refused(InitialRefusal::HashMismatch))
    );
    assert_eq!(InitialRefusal::HashMismatch.name(), "hash_mismatch");
}

#[test]
fn an_over_bound_payload_is_named_in_the_launch_outcome() {
    let (l, _e, r, _) = refused_launch(InitialRefusal::OverBound, true);
    assert_eq!(
        l.initial_outcome(&r.id),
        Some(InitialOutcome::Refused(InitialRefusal::OverBound))
    );
    assert_eq!(InitialRefusal::OverBound.name(), "over_bound");
}

#[test]
fn a_missing_source_is_named_in_the_launch_outcome() {
    let (l, _e, r, _) = refused_launch(InitialRefusal::NoSource, true);
    assert_eq!(
        l.initial_outcome(&r.id),
        Some(InitialOutcome::Refused(InitialRefusal::NoSource))
    );
    assert_eq!(InitialRefusal::NoSource.name(), "no_source");
}

#[test]
fn no_pending_task_is_named_in_the_launch_outcome() {
    let (l, _e, r, _) = refused_launch(InitialRefusal::NoTask, true);
    assert_eq!(
        l.initial_outcome(&r.id),
        Some(InitialOutcome::Refused(InitialRefusal::NoTask))
    );
    assert_eq!(InitialRefusal::NoTask.name(), "no_task");
}

/// A provider that cannot hand a job a launch environment is found out before anything is claimed: the source is
/// not asked, the outcome is named, and the launch is the default path.
#[test]
fn a_provider_without_a_launch_environment_is_named_and_nothing_is_claimed() {
    let (l, _e, r, src) = refused_launch(InitialRefusal::NoTask, false);
    assert!(
        src.asked().is_empty(),
        "a task was claimed for a provider that cannot deliver it"
    );
    assert_eq!(
        l.initial_outcome(&r.id),
        Some(InitialOutcome::Refused(InitialRefusal::NoChannel))
    );
}

/// A start that fails after the pre-claim leaves the task to its lease: the launcher has no release call, and a
/// retried start asks again and carries the same bundle under the same request id (the provider double refuses a
/// reused request id with another body).
#[test]
fn a_start_that_fails_after_the_pre_claim_retries_with_the_same_request() {
    let e = Env::new();
    e.dbl.g().launch_env = true;
    let epoch = e.acquire(SESSION_A);
    let src = Src::carrying();
    let l = with_initial(&e, &src);
    let r = e.reserve(SESSION_A, epoch, REQ1);
    e.dbl.g().unknown_on = Some("prepare");
    match l.start(&r) {
        Err(LaunchError::Unknown(_)) => {}
        other => panic!("expected an unknown start, got {other:?}"),
    }
    assert_eq!(src.asked().len(), 1);
    // The provider keeps the unknown answer for that request id, so the retry reads it again. The double
    // asserts that the retry's body is the first one byte for byte, which is what a same-bundle retry is.
    match l.start(&r) {
        Err(LaunchError::Unknown(_)) => {}
        other => panic!("expected the stored unknown answer, got {other:?}"),
    }
    assert_eq!(
        src.asked().len(),
        2,
        "each start asks, and the source returns the same bundle"
    );
}

/// A bad option is refused when it is set, never at the first launch.
#[test]
fn a_bad_option_or_a_template_that_sets_the_name_is_refused() {
    let e = Env::new();
    let src = Src::carrying();
    for bad in [
        InitialTaskOption {
            payload: "".into(),
            lease_secs: 60,
        },
        InitialTaskOption {
            payload: "Doc".into(),
            lease_secs: 60,
        },
        InitialTaskOption {
            payload: "document".into(),
            lease_secs: 4,
        },
        InitialTaskOption {
            payload: "document".into(),
            lease_secs: 3601,
        },
    ] {
        let err = e
            .launcher(OrphanPolicy::Report)
            .with_initial_task(bad.clone(), Arc::clone(&src) as Arc<dyn InitialTaskSource>)
            .err()
            .expect("refused");
        assert!(err.contains("initial task"), "{bad:?}: {err}");
    }
    let env = [("MELT_INITIAL_TASK".to_owned(), "x".to_owned())]
        .into_iter()
        .collect();
    let err = e
        .launcher_with(OrphanPolicy::Report, env)
        .with_initial_task(option(), Arc::clone(&src) as Arc<dyn InitialTaskSource>)
        .err()
        .expect("refused");
    assert!(err.contains("MELT_INITIAL_TASK"), "{err}");
    // Debug output never carries the bundle.
    let t = InitialTask {
        task_id: "t".into(),
        env_value: BUNDLE.into(),
        sha256: "s".into(),
        inline: true,
    };
    assert!(!format!("{t:?}").contains("claim-token"), "{t:?}");
}
