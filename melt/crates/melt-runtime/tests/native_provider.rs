//! The native deployment client (`melt_runtime::native`) against a stateful in-process provider double and
//! against `LocalProvider`, the transitional adapter. No test here starts a container.
//!
//! What these runs are. The double (`Fake`) models generations, incarnations, exact-incarnation stops, an
//! exclusive-writer volume and health. It is advisory component evidence of the client's logic: it proves
//! nothing about fastenv's server, containment, or any profile. The real version 1 server needs a helper daemon
//! and a cgroup fixture that only `crates/fastenv/tests` can build, and the real server serves no `replace`
//! (service-seam.md, "The version 1 lifecycle server, as implemented"). So the changed-spec paths below are
//! client logic against a double, and against the real server the same preflight refuses `replace` by name
//! (`a_provider_without_replace_refuses_a_changed_spec_before_any_stop`).
//!
//! Defeat runs: `defeat_run_without_preflight_*` and `defeat_run_stale_stop_target_*` turn the guard off and
//! show the same scenario then partially deploys or stops the wrong incarnation.

mod support;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::backend::*;
use fastenv::journal::{Clock, SystemClock};
use fastenv::relay::{self, Class, Declarations, Declared, Setup, SystemResolver, Target};
use melt_runtime::native::{
    select, Action, Defeat, DeployError, Deployer, Desired, DesiredJob, DesiredService, Intent,
    Options, Phase, ProviderKind, RollbackClaim, RunStep, Selection, State,
};
use melt_runtime::{LocalProvider, Runtime, RuntimeConfig};
use serde_json::{json, Value};
use support::TempDir;

const DEPLOYMENT: &str = "shop";

// ---------------------------------------------------------------------------------------------------------------
// The double
// ---------------------------------------------------------------------------------------------------------------

struct Inc {
    id: IncarnationId,
    gen: u64,
    lifecycle: Lifecycle,
    health: HealthState,
    exclusive: bool,
    exit: Option<ExitView>,
}

#[derive(Default)]
struct Svc {
    gens: Vec<ServiceSpec>,
    incs: Vec<Inc>,
}

#[derive(Default)]
struct Inner {
    svcs: BTreeMap<String, Svc>,
    ops: HashMap<(String, String), (String, Operation)>,
    log: Vec<String>,
    next: u64,
    wrong_stops: u32,
    unknown_on: Option<&'static str>,
    /// Operations the double refuses by name before any effect, until cleared.
    refuse_ops: Vec<&'static str>,
    /// When set, a `create` is refused `scope: already-exists` before any effect, as fastenv's journal does.
    scope_exists: bool,
    /// The double's clock, in milliseconds since the Unix epoch. It moves only when a test moves it.
    now_ms: u64,
    /// When each session sent its first request, as fastenv's journal records `SessionOpen`.
    opened: HashMap<String, u64>,
    /// Every submit and operation query in order: `submit <session> <op>:<service> <request>`,
    /// `query <session> <request>`, and `refused-expired <session> <op>:<service> <request>`.
    calls: Vec<String>,
}

/// Where the double's clock starts: a fixed time, so a test moves it by an exact amount.
const T0_MS: u64 = 1_765_000_000_000;

struct Fake {
    inner: Mutex<Inner>,
    ops: Vec<String>,
    /// The typical app profile's provider: the relay network model with its declared ingress and health
    /// endpoints, both native profiles, and incarnation delivery.
    typical: bool,
    /// The operator's relay table of a provider that carries a relay. The double refuses a `create` or
    /// `replace` by fastenv's own check over it, as `fastenv serve` does.
    relay: Option<Declarations>,
}

fn uuid(n: u64) -> String {
    format!("11111111-0000-4000-8000-{n:012x}")
}

impl Fake {
    fn new(with_replace: bool) -> Fake {
        let mut ops: Vec<String> = ["create", "prepare", "activate", "stop", "remove"]
            .map(String::from)
            .to_vec();
        if with_replace {
            ops.push("replace".into());
        }
        Fake {
            inner: Mutex::new(Inner {
                now_ms: T0_MS,
                ..Inner::default()
            }),
            ops,
            typical: false,
            relay: None,
        }
    }

    fn typical() -> Fake {
        Fake {
            typical: true,
            ..Fake::new(true)
        }
    }

    fn caps(&self) -> Capabilities {
        let mut c = Capabilities {
            provider: "test-double".into(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            tiers: vec!["grant".into()],
            profiles: vec!["native-service".into()],
            credential_modes: vec!["none".into()],
            operations: self.ops.clone(),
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
            incarnation_env: false,
            incarnation_root_pid: false,
            launch_env: false,
            map_user: false,
            makes_mount_points: false,
        };
        if self.typical {
            c.profiles.push("native-worker".into());
            c.egress_endpoints.push("postgres".into());
            c.network_admission = NetworkAdmission::Relay;
            c.ingress_endpoints = vec!["api".into()];
            c.health_endpoints = vec![
                fastenv::relay::HealthEndpoint {
                    name: "api-health".into(),
                    port: 8080,
                    paths: vec!["/healthz".into()],
                },
                fastenv::relay::HealthEndpoint {
                    name: "pg-health".into(),
                    port: 6543,
                    paths: vec!["/".into()],
                },
            ];
            c.incarnation_env = true;
        }
        if let Some(table) = &self.relay {
            c.network_admission = NetworkAdmission::Relay;
            c.egress_endpoints = table.egress_names();
            c.ingress_endpoints = table.ingress_names();
            c.health_endpoints = table.health();
            c.job_endpoints = table.job_endpoints();
        }
        c
    }

    fn with_relay(table: Declarations) -> Fake {
        Fake {
            relay: Some(table),
            ..Fake::new(true)
        }
    }

    fn mutations(&self) -> usize {
        self.inner.lock().unwrap().log.len()
    }

    fn log(&self) -> Vec<String> {
        self.inner.lock().unwrap().log.clone()
    }

    fn wrong_stops(&self) -> u32 {
        self.inner.lock().unwrap().wrong_stops
    }

    fn running(&self, service: &str) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        g.svcs
            .get(service)
            .map(|s| {
                s.incs
                    .iter()
                    .filter(|i| i.lifecycle == Lifecycle::Running)
                    .map(|i| i.id.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn stop_outside(&self, service: &str) {
        let mut g = self.inner.lock().unwrap();
        for i in g.svcs.get_mut(service).unwrap().incs.iter_mut() {
            if i.lifecycle == Lifecycle::Running {
                i.lifecycle = Lifecycle::Exited;
            }
        }
    }

    fn sicken(&self, service: &str) {
        let mut g = self.inner.lock().unwrap();
        for i in g.svcs.get_mut(service).unwrap().incs.iter_mut() {
            if i.lifecycle == Lifecycle::Running {
                i.health = HealthState::Unhealthy;
            }
        }
    }

    fn refuse(&self, op: &'static str) {
        self.inner.lock().unwrap().refuse_ops.push(op);
    }

    fn refuse_create_scope_exists(&self) {
        self.inner.lock().unwrap().scope_exists = true;
    }

    fn allow(&self, op: &'static str) {
        self.inner.lock().unwrap().refuse_ops.retain(|o| *o != op);
    }

    fn fail_next(&self, op: &'static str) {
        self.inner.lock().unwrap().unknown_on = Some(op);
    }

    fn now(&self) -> u64 {
        self.inner.lock().unwrap().now_ms
    }

    fn advance(&self, by: Duration) {
        self.inner.lock().unwrap().now_ms += by.as_millis() as u64;
    }

    fn calls(&self) -> Vec<String> {
        self.inner.lock().unwrap().calls.clone()
    }
}

impl Inner {
    /// fastenv's rule (`Journal::expired`): a session older than its retry window is refused.
    fn expired(&self, session: &str) -> bool {
        self.opened.get(session).is_some_and(|o| {
            self.now_ms.saturating_sub(*o) > SESSION_RETRY_WINDOW.as_millis() as u64
        })
    }
}

fn session_expired_refusal() -> BackendError {
    BackendError::Refused(Refusal::new("session", "session-expired", None))
}

fn failed(req: &Envelope, why: &str) -> Operation {
    Operation {
        request: req.request.clone(),
        digest: req.body_digest(),
        state: OperationState::Failed { reason: why.into() },
    }
}

impl Backend for Fake {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(self.caps())
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        self.caps().admit(env)?;
        if let (Some(table), Mutation::Create { spec } | Mutation::Replace { spec }) =
            (&self.relay, &env.body)
        {
            let granted: Vec<String> = spec
                .network
                .egress
                .iter()
                .chain(&spec.network.ingress)
                .cloned()
                .collect();
            table.admit_grant(&granted, None)?;
        }
        let mut g = self.inner.lock().unwrap();
        if g.refuse_ops.contains(&env.body.op()) {
            return Err(BackendError::Refused(Refusal::new(
                "op",
                "the double refuses this operation",
                Some(env.body.op()),
            )));
        }
        if g.scope_exists && env.body.op() == "create" {
            return Err(BackendError::Refused(Refusal::new(
                "scope",
                "already-exists",
                None,
            )));
        }
        let session = env.session.to_string();
        let call = format!(
            "{session} {}:{} {}",
            env.body.op(),
            env.scope.service_id,
            env.request
        );
        if g.expired(&session) {
            g.calls.push(format!("refused-expired {call}"));
            return Err(session_expired_refusal());
        }
        let now = g.now_ms;
        g.opened.entry(session.clone()).or_insert(now);
        g.calls.push(format!("submit {call}"));
        let key = (session, env.request.to_string());
        let digest = env.body_digest();
        if let Some((d, op)) = g.ops.get(&key) {
            if *d != digest {
                return Err(BackendError::Refused(Refusal::new(
                    "request",
                    "the request id was used with another body",
                    None,
                )));
            }
            return Ok(op.clone());
        }
        let name = env.scope.service_id.to_string();
        g.log.push(format!("{}:{name}", env.body.op()));
        let ok = |result: Value| Operation {
            request: env.request.clone(),
            digest: digest.clone(),
            state: OperationState::Succeeded { result },
        };
        let op = if g.unknown_on == Some(env.body.op()) {
            g.unknown_on = None;
            Operation {
                request: env.request.clone(),
                digest: digest.clone(),
                state: OperationState::Unknown {
                    reason: "the double lost the reply".into(),
                },
            }
        } else {
            match &env.body {
                Mutation::Create { spec } => {
                    if g.svcs.contains_key(&name) {
                        failed(env, "already-exists")
                    } else {
                        g.svcs.insert(
                            name.clone(),
                            Svc {
                                gens: vec![spec.clone()],
                                incs: vec![],
                            },
                        );
                        ok(json!({"generation": 1}))
                    }
                }
                Mutation::Replace { spec } => match g.svcs.get_mut(&name) {
                    Some(s)
                        if Some(s.gens.len() as u64)
                            == env.expected_generation.map(|x| x.get()) =>
                    {
                        s.gens.push(spec.clone());
                        ok(json!({"generation": s.gens.len()}))
                    }
                    _ => failed(env, "generation-conflict"),
                },
                Mutation::Prepare => {
                    let n = g.next + 1;
                    let Some(s) = g.svcs.get_mut(&name) else {
                        return Ok(failed(env, "no such service"));
                    };
                    let gen = s.gens.len() as u64;
                    if env.expected_generation.map(|x| x.get()) != Some(gen) {
                        return Ok(failed(env, "generation-conflict"));
                    }
                    let spec = &s.gens[gen as usize - 1];
                    // A writable volume has one writer. An ingress endpoint holds a fixed host port.
                    let exclusive = spec.volumes.iter().any(|v| !v.read_only)
                        || !spec.network.ingress.is_empty();
                    if exclusive
                        && s.incs
                            .iter()
                            .any(|i| i.exclusive && i.lifecycle == Lifecycle::Running)
                    {
                        return Ok(failed(env, "volume-writer-live"));
                    }
                    let id = IncarnationId::parse(&uuid(n)).unwrap();
                    s.incs.push(Inc {
                        id: id.clone(),
                        gen,
                        lifecycle: Lifecycle::Prepared,
                        health: HealthState::Unobserved,
                        exclusive,
                        exit: None,
                    });
                    g.next = n;
                    ok(json!({"incarnation": id.to_string()}))
                }
                Mutation::Activate => {
                    let want = env.incarnation.clone().unwrap();
                    let Some(s) = g.svcs.get_mut(&name) else {
                        return Ok(failed(env, "no such service"));
                    };
                    let bad =
                        |s: &Svc, gen: u64| s.gens[gen as usize - 1].image.digest.contains("bbbb");
                    let Some(pos) = s.incs.iter().position(|i| i.id == want) else {
                        return Ok(failed(env, "no such incarnation"));
                    };
                    if s.incs[pos].lifecycle != Lifecycle::Prepared {
                        return Ok(failed(env, "not prepared"));
                    }
                    let unhealthy = bad(s, s.incs[pos].gen);
                    // A job command (`/app seed ..`) runs to its exit at once: `fail` exits 3, `hang` never
                    // exits, anything else exits 0.
                    let cmd = s.gens[s.incs[pos].gen as usize - 1].command.clone();
                    if cmd.iter().any(|a| a == "seed") {
                        if cmd.iter().any(|a| a == "hang") {
                            s.incs[pos].lifecycle = Lifecycle::Running;
                        } else {
                            s.incs[pos].lifecycle = Lifecycle::Exited;
                            s.incs[pos].exit =
                                Some(ExitView::Code(if cmd.iter().any(|a| a == "fail") {
                                    3
                                } else {
                                    0
                                }));
                        }
                    } else {
                        s.incs[pos].lifecycle = Lifecycle::Running;
                        s.incs[pos].health = if unhealthy {
                            HealthState::Unhealthy
                        } else {
                            HealthState::Healthy
                        };
                    }
                    ok(json!({"incarnation": want.to_string()}))
                }
                Mutation::Stop { .. } => {
                    let want = env.incarnation.clone().unwrap();
                    let known = g
                        .svcs
                        .get(&name)
                        .is_some_and(|s| s.incs.iter().any(|i| i.id == want));
                    if !known {
                        g.wrong_stops += 1;
                        failed(env, "wrong-incarnation: not an incarnation of this service")
                    } else {
                        let s = g.svcs.get_mut(&name).unwrap();
                        let i = s.incs.iter_mut().find(|i| i.id == want).unwrap();
                        if i.lifecycle == Lifecycle::Running {
                            i.lifecycle = Lifecycle::Exited;
                            ok(json!({"incarnation": want.to_string()}))
                        } else {
                            failed(env, "not running")
                        }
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
                            ok(json!({"incarnation": want.to_string()}))
                        }
                        _ => failed(env, "cannot remove"),
                    }
                }
                other => failed(env, &format!("double does not run {}", other.op())),
            }
        };
        g.ops.insert(key, (digest, op.clone()));
        Ok(op)
    }

    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        let mut g = self.inner.lock().unwrap();
        g.calls.push(format!("query {session} {request}"));
        if g.expired(session.as_str()) {
            return Err(session_expired_refusal());
        }
        // fastenv answers a request id for any session of the same principal (`Journal::operation`).
        g.ops
            .iter()
            .find(|((_, r), _)| r == request.as_str())
            .map(|(_, (_, op))| op.clone())
            .ok_or_else(|| BackendError::Refused(Refusal::new("request", "no record", None)))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let g = self.inner.lock().unwrap();
        let mut services = Vec::new();
        if let Some(s) = g.svcs.get(scope.service_id.as_str()) {
            let pick = s
                .incs
                .iter()
                .rev()
                .find(|i| i.lifecycle == Lifecycle::Running)
                .or_else(|| s.incs.last());
            services.push(match pick {
                Some(i) => ServiceView {
                    root_pid: None,
                    scope: scope.clone(),
                    generation: Generation::new(i.gen),
                    incarnation: Some(i.id.clone()),
                    lifecycle: i.lifecycle,
                    health: i.health,
                    exit: i.exit,
                    note: None,
                    disk: None,
                },
                None => ServiceView {
                    root_pid: None,
                    scope: scope.clone(),
                    generation: Generation::new(s.gens.len() as u64),
                    incarnation: None,
                    lifecycle: Lifecycle::Created,
                    health: HealthState::Unobserved,
                    exit: None,
                    note: None,
                    disk: None,
                },
            });
        }
        Ok(Snapshot {
            revision: 0,
            cursor: Cursor(0),
            services,
        })
    }

    fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "events",
            "none",
            Some("events"),
        )))
    }

    fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "logs",
            "none",
            Some("logs"),
        )))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------------------------

fn wire_spec(digest_char: char, volume: bool) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/app".into(),
            digest: format!("sha256:{}", digest_char.to_string().repeat(64)),
        },
        command: vec!["/app".into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "native-service".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: if volume {
            vec![VolumeMount {
                name: "data".into(),
                path: "/data".into(),
                read_only: false,
                before_service: None,
            }]
        } else {
            vec![]
        },
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

fn svc(name: &str, spec: ServiceSpec) -> DesiredService {
    DesiredService {
        name: name.into(),
        spec,
        rollback: RollbackClaim::Code,
    }
}

fn desired(services: Vec<DesiredService>) -> Desired {
    Desired {
        release: "r1".into(),
        provider: ProviderKind::Fastenv,
        tier: "grant".into(),
        deployment: DeploymentId::parse(DEPLOYMENT).unwrap(),
        services,
        jobs: vec![],
        order: vec![],
    }
}

fn opts() -> Options {
    Options {
        health_deadline: Duration::from_secs(2),
        poll: Duration::from_millis(5),
        stop_grace_secs: 1,
        ..Options::default()
    }
}

fn state_path(dir: &TempDir) -> PathBuf {
    State::path_for(dir.path(), &DeploymentId::parse(DEPLOYMENT).unwrap())
}

fn deployer<'a>(b: &'a dyn Backend, dir: &TempDir, o: Options) -> Deployer<'a> {
    Deployer::new(b, state_path(dir), o)
}

fn refused_fields(e: &DeployError) -> Vec<String> {
    match e {
        DeployError::Refused(rs) => rs.iter().map(|r| r.field.clone()).collect(),
        other => panic!("expected a refusal, got {other}"),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn selection_is_explicit_and_the_legacy_default_stays() {
    assert_eq!(select(None, None).unwrap(), Selection::Legacy);
    assert!(matches!(
        select(Some("fastenv"), Some("grant")).unwrap(),
        Selection::Native { .. }
    ));
    let e = select(Some("fastenv"), Some("trusted")).unwrap_err();
    assert_eq!(e.missing_capability.as_deref(), Some("tier:trusted"));
    assert_eq!(select(Some("fastenv"), None).unwrap_err().field, "tier");
    assert_eq!(select(None, Some("grant")).unwrap_err().field, "tier");
    assert_eq!(
        select(Some(concat!("dock", "er")), Some("grant"))
            .unwrap_err()
            .field,
        "provider"
    );
    assert_eq!(select(Some("podman"), None).unwrap_err().field, "provider");
}

// ---------------------------------------------------------------------------------------------------------------
// Deploy, adopt
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn a_new_deploy_runs_records_desired_and_observed_and_a_second_run_adopts() {
    let dir = TempDir::new("native-deploy");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert_eq!(r.changed, vec!["web"]);
    let running = f.running("web");
    assert_eq!(running.len(), 1);

    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    let rec = &st.services["web"];
    assert_eq!(rec.desired.generation, 1);
    assert_eq!(rec.incarnation.as_deref(), Some(running[0].as_str()));
    assert_eq!(rec.phase, Phase::Running);
    assert!(rec.intent.is_none());

    // The record is what the next run reads: a second run changes nothing.
    let before = f.mutations();
    let r2 = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert_eq!(r2.adopted, vec!["web"]);
    assert_eq!(f.mutations(), before, "adopting sends no mutation");
}

/// A record marked stale by a restart refused after a restore plans a new incarnation of a service that runs
/// healthy with an unchanged digest. The same record without the mark still plans an adopt. The new incarnation
/// clears the mark once it passes its gate (feature `melt-deploy-restarts-services-after-database-restore`).
#[test]
fn a_stale_record_plans_a_new_incarnation_and_a_record_without_it_adopts() {
    let dir = TempDir::new("native-stale");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    let plan = deployer(&f, &dir, opts()).plan(&want, Some(&st)).unwrap();
    assert_eq!(plan[0].action, Action::Adopt, "without the mark");

    let mut stale = st.clone();
    stale.services.get_mut("web").unwrap().stale = Some("app-20261210T181010Z".into());
    stale.save().unwrap();
    let plan = deployer(&f, &dir, opts())
        .plan(&want, Some(&stale))
        .unwrap();
    assert_eq!(plan[0].action, Action::NewIncarnation, "with the mark");

    let old = f.running("web");
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert!(r.adopted.is_empty(), "{:?}", r.lines);
    assert!(
        r.lines
            .iter()
            .any(|l| l.contains("stale") && l.contains("app-20261210T181010Z")),
        "{:?}",
        r.lines
    );
    let now = f.running("web");
    assert_eq!(now.len(), 1);
    assert_ne!(now, old, "a new incarnation runs");
    let back = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(back.services["web"].stale, None, "the mark is cleared");
    let plan = deployer(&f, &dir, opts()).plan(&want, Some(&back)).unwrap();
    assert_eq!(plan[0].action, Action::Adopt);
}

#[test]
fn a_service_the_provider_has_and_the_record_lacks_is_drift_not_adoption() {
    let dir = TempDir::new("native-drift-unknown");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    std::fs::remove_file(state_path(&dir)).unwrap();
    let before = f.mutations();
    let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
    assert!(matches!(e, DeployError::Drift(_)), "{e}");
    assert_eq!(f.mutations(), before);
}

// ---------------------------------------------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------------------------------------------

fn two_services_second_unsupported() -> Desired {
    let mut bad = wire_spec('a', false);
    bad.profile = "native-nested".into();
    desired(vec![svc("a", wire_spec('a', false)), svc("b", bad)])
}

#[test]
fn preflight_refuses_the_whole_spec_before_any_side_effect() {
    let dir = TempDir::new("native-preflight");
    let f = Fake::new(true);
    let e = deployer(&f, &dir, opts())
        .reconcile(&two_services_second_unsupported())
        .unwrap_err();
    assert_eq!(refused_fields(&e), vec!["services.b.profile"]);
    if let DeployError::Refused(rs) = &e {
        assert_eq!(
            rs[0].missing_capability.as_deref(),
            Some("profile:native-nested")
        );
    }
    assert_eq!(
        f.mutations(),
        0,
        "the first, valid service was not even created"
    );
    assert!(!state_path(&dir).exists());
}

#[test]
fn preflight_refuses_unsupported_credential_egress_and_trusted_tier_by_name() {
    let dir = TempDir::new("native-preflight-fields");
    let f = Fake::new(true);
    let mut s = wire_spec('a', false);
    s.credentials.mode = "ccsd-proxy".into();
    let mut t = wire_spec('a', false);
    t.network.egress = vec!["collector".into()];
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("a", s), svc("b", t)]))
        .unwrap_err();
    let fields = refused_fields(&e);
    assert!(
        fields.contains(&"services.a.credentials.mode".to_string()),
        "{fields:?}"
    );
    assert!(
        fields.contains(&"services.b.network.egress".to_string()),
        "{fields:?}"
    );
    assert_eq!(f.mutations(), 0);

    let mut d = desired(vec![svc("a", wire_spec('a', false))]);
    d.tier = "trusted".into();
    let e = deployer(&f, &dir, opts()).reconcile(&d).unwrap_err();
    assert_eq!(refused_fields(&e), vec!["tier"]);
    assert_eq!(f.mutations(), 0);
}

#[test]
fn a_data_rollback_claim_is_refused() {
    let dir = TempDir::new("native-data-rollback");
    let f = Fake::new(true);
    let mut s = svc("a", wire_spec('a', true));
    s.rollback = RollbackClaim::Data;
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![s]))
        .unwrap_err();
    assert_eq!(refused_fields(&e), vec!["services.a.rollback"]);
    assert_eq!(f.mutations(), 0);
}

#[test]
fn provider_and_tier_drift_against_the_record_are_refused() {
    let dir = TempDir::new("native-provider-drift");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    // A record made on another tier, as another provider's earlier run would leave.
    let text = std::fs::read_to_string(state_path(&dir)).unwrap();
    std::fs::write(
        state_path(&dir),
        text.replace("\"tier\": \"grant\"", "\"tier\": \"other\""),
    )
    .unwrap();
    let before = f.mutations();
    let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
    assert!(refused_fields(&e).contains(&"tier".to_string()));
    assert_eq!(f.mutations(), before);
}

#[test]
fn a_provider_without_replace_refuses_a_changed_spec_before_any_stop() {
    let dir = TempDir::new("native-no-replace");
    let f = Fake::new(false);
    let v1 = desired(vec![svc("web", wire_spec('a', false))]);
    deployer(&f, &dir, opts()).reconcile(&v1).unwrap();
    let before = f.log();
    let v2 = desired(vec![svc("web", wire_spec('c', false))]);
    let e = deployer(&f, &dir, opts()).reconcile(&v2).unwrap_err();
    assert_eq!(refused_fields(&e), vec!["services.web.op"]);
    if let DeployError::Refused(rs) = &e {
        assert_eq!(rs[0].missing_capability.as_deref(), Some("op:replace"));
    }
    assert_eq!(f.log(), before, "the old process was not stopped");
    assert_eq!(f.running("web").len(), 1);
}

#[test]
fn the_transitional_local_provider_is_refused_by_name_and_nothing_changes() {
    let dir = TempDir::new("native-local");
    let rt = Runtime::open(RuntimeConfig {
        root: dir.path().join("root"),
        cgroup_root: PathBuf::from("melt-native-provider"),
    })
    .expect("a runtime opens as an ordinary user");
    let local = LocalProvider::new(Arc::new(rt), DeploymentId::parse(DEPLOYMENT).unwrap());
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    let e = Deployer::new(&local, dir.path().join("native.json"), opts())
        .reconcile(&want)
        .unwrap_err();
    // LocalProvider proves no tier, no profile, and no create: its capabilities refuse create first.
    assert_eq!(refused_fields(&e)[0], "services.web.op");
    assert!(!dir.path().join("native.json").exists());
}

// ---------------------------------------------------------------------------------------------------------------
// Replacement, health gates, rollback, volumes
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn an_unhealthy_service_is_replaced_by_stopping_the_exact_observed_incarnation() {
    let dir = TempDir::new("native-unhealthy");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    let old = f.running("web");
    f.sicken("web");
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert_eq!(r.changed, vec!["web"]);
    let now = f.running("web");
    assert_eq!(now.len(), 1);
    assert_ne!(now, old, "a fresh incarnation");
    assert_eq!(f.wrong_stops(), 0);
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(
        st.services["web"].incarnation.as_deref(),
        Some(now[0].as_str())
    );
    assert_eq!(
        st.services["web"].desired.generation, 1,
        "the same spec keeps its generation"
    );
}

#[test]
fn a_changed_spec_rolls_out_behind_a_gate_and_stops_the_old_incarnation_after() {
    let dir = TempDir::new("native-replace");
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    let old = f.running("web");
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('c', false))]))
        .unwrap();
    let now = f.running("web");
    assert_eq!(now.len(), 1);
    assert_ne!(now, old);
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(st.services["web"].desired.generation, 2);
    assert!(st.services["web"].rollback_incarnation.is_none());
    // Order: the new process was active before the old one was stopped.
    let log = f.log();
    let act = log.iter().rposition(|l| l.starts_with("activate")).unwrap();
    let stop = log.iter().rposition(|l| l.starts_with("stop")).unwrap();
    assert!(act < stop, "{log:?}");
}

#[test]
fn a_failed_gate_rolls_the_code_back_and_the_old_process_keeps_running() {
    let dir = TempDir::new("native-rollback");
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    let old = f.running("web");
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('b', false))]))
        .unwrap_err();
    let DeployError::Failed {
        rolled_back, lines, ..
    } = &e
    else {
        panic!("expected a failed rollout, got {e}")
    };
    assert_eq!(rolled_back, &vec!["web".to_string()]);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("volume data was not rolled back")),
        "{lines:?}"
    );
    assert_eq!(f.running("web"), old, "the old incarnation never stopped");
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    let rec = &st.services["web"];
    assert_eq!(
        rec.desired.spec,
        wire_spec('a', false),
        "the record holds the previous spec again"
    );
    assert_eq!(rec.incarnation.as_deref(), Some(old[0].as_str()));
    assert_eq!(f.wrong_stops(), 0);
}

#[test]
fn an_exclusive_volume_hands_off_with_the_old_writer_stopped_first() {
    let dir = TempDir::new("native-volume");
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("db", wire_spec('a', true))]))
        .unwrap();
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("db", wire_spec('c', true))]))
        .unwrap();
    // The double refuses a second writer ("volume-writer-live"), so success proves the order.
    let log = f.log();
    let stop = log.iter().rposition(|l| l.starts_with("stop")).unwrap();
    let replace = log.iter().position(|l| l.starts_with("replace")).unwrap();
    assert!(
        stop < replace,
        "the old writer stops before the replacement: {log:?}"
    );
    assert_eq!(f.running("db").len(), 1);
}

fn ingress_spec(digest_char: char) -> ServiceSpec {
    let mut s = wire_spec(digest_char, false);
    s.network.ingress = vec!["api".into()];
    s
}

#[test]
fn a_changed_spec_after_the_service_was_stopped_sends_no_stop_and_deploys() {
    for ingress in [false, true] {
        let dir = TempDir::new("native-replace-after-stop");
        let f = Fake::typical();
        let spec = |c| {
            if ingress {
                ingress_spec(c)
            } else {
                wire_spec(c, false)
            }
        };
        deployer(&f, &dir, opts())
            .reconcile(&desired(vec![svc("web", spec('a'))]))
            .unwrap();
        f.stop_outside("web");
        let before = f.log().len();
        deployer(&f, &dir, opts())
            .reconcile(&desired(vec![svc("web", spec('c'))]))
            .unwrap();
        let sent = f.log()[before..].to_vec();
        assert!(
            !sent.iter().any(|l| l.starts_with("stop")),
            "ingress={ingress}: an exited incarnation is never stopped: {sent:?}"
        );
        assert_eq!(f.running("web").len(), 1, "ingress={ingress}");
        assert_eq!(f.wrong_stops(), 0);
    }
}

#[test]
fn a_changed_spec_of_a_fixed_ingress_service_stops_the_old_one_before_the_new_one_prepares() {
    let dir = TempDir::new("native-replace-ingress");
    let f = Fake::typical();
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", ingress_spec('a'))]))
        .unwrap();
    let before = f.log().len();
    // The double refuses a second incarnation that holds the ingress port ("volume-writer-live"), so
    // success proves the order.
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", ingress_spec('c'))]))
        .unwrap();
    let sent = f.log()[before..].to_vec();
    let stop = position(&sent, "stop:web");
    let prepare = position(&sent, "prepare:web");
    assert!(stop < prepare, "{sent:?}");
    assert_eq!(f.running("web").len(), 1);
    assert_eq!(f.wrong_stops(), 0);
}

#[test]
fn a_failed_exclusive_handoff_restores_the_old_spec_and_states_that_data_was_not_rolled_back() {
    let dir = TempDir::new("native-volume-rollback");
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("db", wire_spec('a', true))]))
        .unwrap();
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("db", wire_spec('b', true))]))
        .unwrap_err();
    let DeployError::Failed {
        lines, rolled_back, ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!(rolled_back, &vec!["db".to_string()]);
    assert!(
        lines.iter().any(|l| l.contains("outage begins")),
        "{lines:?}"
    );
    assert!(lines
        .iter()
        .any(|l| l.contains("volume data was not rolled back")));
    assert_eq!(f.running("db").len(), 1, "the previous spec runs again");
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(st.services["db"].desired.spec, wire_spec('a', true));
    assert!(st.services["db"]
        .note
        .as_deref()
        .unwrap()
        .contains("data is as the failed run left it"));
}

/// A deploy of `b` over a recorded `a` on an exclusive volume, with `replace` refused after the old writer stopped.
fn refused_exclusive_replace(
    name: &str,
    refuse_restart: bool,
) -> (
    Fake,
    TempDir,
    Result<melt_runtime::native::Report, DeployError>,
) {
    let dir = TempDir::new(name);
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("db", wire_spec('a', true))]))
        .unwrap();
    f.refuse("replace");
    if refuse_restart {
        f.refuse("prepare");
    }
    let r = deployer(&f, &dir, opts()).reconcile(&desired(vec![svc("db", wire_spec('c', true))]));
    (f, dir, r)
}

#[test]
fn a_refused_replace_after_the_old_writer_stopped_starts_the_previous_spec_again() {
    let (f, dir, r) = refused_exclusive_replace("native-refused-replace", false);
    let e = r.unwrap_err();
    let DeployError::Failed { lines, .. } = &e else {
        panic!("{e}")
    };
    assert!(
        lines.iter().any(|l| l.contains("outage begins")),
        "{lines:?}"
    );
    assert_eq!(
        f.running("db").len(),
        1,
        "the previous spec runs again: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l == "db: rolled back to the previous spec"),
        "{lines:?}"
    );
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(st.services["db"].desired.spec, wire_spec('a', true));
    assert_ne!(st.services["db"].phase, Phase::Outage);
}

#[test]
fn a_refused_replace_whose_restart_is_also_refused_reports_the_service_stopped() {
    let (f, dir, r) = refused_exclusive_replace("native-refused-restart", true);
    let e = r.unwrap_err();
    let DeployError::Failed {
        lines, rolled_back, ..
    } = &e
    else {
        panic!("{e}")
    };
    assert!(rolled_back.is_empty(), "{rolled_back:?}");
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("rolled back to the previous spec")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("db: stopped") && l.contains("the double refuses")),
        "{lines:?}"
    );
    assert!(f.running("db").is_empty());
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(st.services["db"].phase, Phase::Outage);
}

#[test]
fn a_refused_replace_without_an_exclusive_volume_leaves_the_old_one_running_and_starts_nothing() {
    let dir = TempDir::new("native-refused-shared");
    let f = Fake::new(true);
    deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    let before = f.running("web");
    let prepares = |f: &Fake| f.log().iter().filter(|l| l.starts_with("prepare")).count();
    let n = prepares(&f);
    f.refuse("replace");
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('c', false))]))
        .unwrap_err();
    assert!(matches!(e, DeployError::Failed { .. }), "{e}");
    assert_eq!(f.running("web"), before, "the old incarnation still runs");
    assert_eq!(prepares(&f), n, "no second start");
    f.allow("replace");
}

#[test]
fn a_later_service_failing_rolls_back_the_new_earlier_service_too() {
    let dir = TempDir::new("native-multi");
    let f = Fake::new(true);
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![
            svc("a", wire_spec('a', false)),
            svc("b", wire_spec('b', false)),
        ]))
        .unwrap_err();
    assert!(matches!(e, DeployError::Failed { .. }), "{e}");
    assert!(
        f.running("a").is_empty(),
        "the service new in this release was stopped"
    );
    assert!(f.running("b").is_empty());
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert!(st.services.is_empty(), "nothing is recorded as running");
}

/// Feature `fastenv-rollback-leaves-no-orphaned-scope`: a `create` fastenv refuses `scope: already-exists` is
/// reported as that refusal, with nothing changed, and never as a failed health gate.
#[test]
fn a_scope_already_exists_refusal_is_reported_as_that_refusal() {
    let dir = TempDir::new("native-scope-exists");
    let f = Fake::new(true);
    f.refuse_create_scope_exists();
    let e = deployer(&f, &dir, opts())
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap_err();
    // A refusal inside a run is named as the refusal, in the error and the log. The run unwinds what it did.
    let text = e.to_string();
    assert!(text.contains("refused"), "{text}");
    assert!(text.contains("scope: already-exists"), "{text}");
    assert!(!text.contains("health"), "{text}");
}

#[test]
fn an_unknown_outcome_is_never_retried_and_blocks_the_next_run() {
    let dir = TempDir::new("native-unknown");
    let f = Fake::new(true);
    let want = desired(vec![svc("web", wire_spec('a', false))]);
    f.fail_next("activate");
    let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
    assert!(matches!(e, DeployError::Unknown(_)), "{e}");
    let sent = f.log().iter().filter(|l| l.starts_with("activate")).count();
    assert_eq!(sent, 1, "no automatic retry");
    // The intent is on disk. The next run resolves it, finds it unknown, and changes nothing.
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert!(st.services["web"].intent.is_some());
    let before = f.mutations();
    let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
    assert!(matches!(e, DeployError::Unknown(_)), "{e}");
    assert_eq!(f.mutations(), before);
}

// ---------------------------------------------------------------------------------------------------------------
// The record's fastenv session (feature melt-native-deploy-renews-its-fastenv-session)
// ---------------------------------------------------------------------------------------------------------------
//
// fastenv refuses a session `SESSION_RETRY_WINDOW` (24 hours) after it opened. The double keeps that rule on its own
// clock, and each deployer here reads the same clock, so a test moves time for both at once.

/// Just past fastenv's retry window.
fn past_the_window() -> Duration {
    SESSION_RETRY_WINDOW + Duration::from_secs(1)
}

/// The calls after `mark` that carry a session: submits, queries and expired refusals.
fn session_calls(f: &Fake, mark: usize) -> Vec<String> {
    f.calls()[mark..].to_vec()
}

fn renewal_lines(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|l| l.starts_with("fastenv session "))
        .collect()
}

/// The request id of the last submit of `op_service` (such as `activate:web`).
fn last_request(f: &Fake, op_service: &str) -> String {
    f.calls()
        .iter()
        .rev()
        .filter(|c| c.starts_with("submit "))
        .find_map(|c| {
            let parts: Vec<&str> = c.split(' ').collect();
            (parts[2] == op_service).then(|| parts[3].to_owned())
        })
        .unwrap_or_else(|| panic!("no submit of {op_service} in {:?}", f.calls()))
}

#[test]
fn a_deploy_past_the_retry_window_opens_a_new_session() {
    let dir = TempDir::new("native-session-renew");
    let f = Fake::new(true);
    let clock = || f.now();
    deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    let first = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(
        first.session_opened_ms,
        Some(T0_MS),
        "a new record saves when its session opened"
    );

    f.advance(past_the_window());
    let mark = f.calls().len();
    let r = deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('d', false))]))
        .unwrap();
    let second = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_ne!(
        second.session, first.session,
        "the record holds a new session"
    );
    assert_eq!(second.session_opened_ms, Some(f.now()));
    let after = session_calls(&f, mark);
    assert!(!after.is_empty());
    for c in &after {
        let session = c.split(' ').nth(1).unwrap();
        assert!(
            c.starts_with("submit ") || c.starts_with("query "),
            "nothing was refused: {after:?}"
        );
        assert_eq!(
            session, second.session,
            "every envelope after the move carries the new session: {after:?}"
        );
    }
    let renewed = renewal_lines(&r.lines);
    assert_eq!(
        renewed.len(),
        1,
        "the report names the renewal in one line: {:?}",
        r.lines
    );
    assert!(renewed[0].contains(&first.session) && renewed[0].contains(&second.session));
    assert_eq!(f.running("web").len(), 1);
}

#[test]
fn an_intent_left_under_an_expired_session_is_resolved_before_the_new_session_is_used() {
    let dir = TempDir::new("native-session-intent");
    let f = Fake::new(true);
    let clock = || f.now();
    deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    // A run that crashed after its activate reached the provider leaves the intent on disk.
    let request = last_request(&f, "activate:web");
    let mut st = State::load(&state_path(&dir)).unwrap().unwrap();
    let old = st.session.clone();
    st.services.get_mut("web").unwrap().intent = Some(Intent {
        step: "activate".into(),
        request: request.clone(),
    });
    st.save().unwrap();

    f.advance(past_the_window());
    let mark = f.calls().len();
    let r = deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('d', false))]))
        .unwrap();
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_ne!(st.session, old);
    assert!(st.services["web"].intent.is_none(), "the intent is cleared");
    let after = session_calls(&f, mark);
    let looked_up = after
        .iter()
        .position(|c| c.starts_with("query ") && c.ends_with(&format!(" {request}")))
        .unwrap_or_else(|| panic!("the intent was not looked up by its request id: {after:?}"));
    let first_new = after
        .iter()
        .position(|c| c.starts_with(&format!("submit {} ", st.session)))
        .unwrap_or_else(|| panic!("nothing was sent under the new session: {after:?}"));
    assert!(
        looked_up < first_new,
        "the intent is resolved before the new session is used: {after:?}"
    );
    assert!(
        r.lines
            .contains(&"web: settled the earlier activate step".to_string()),
        "{:?}",
        r.lines
    );
}

#[test]
fn a_stop_past_the_retry_window_opens_a_new_session() {
    let dir = TempDir::new("native-session-stop");
    let f = Fake::new(true);
    let clock = || f.now();
    deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    let old = State::load(&state_path(&dir)).unwrap().unwrap().session;

    f.advance(past_the_window());
    let mark = f.calls().len();
    let stopped = deployer(&f, &dir, opts())
        .with_clock(&clock)
        .stop_service(&DeploymentId::parse(DEPLOYMENT).unwrap(), "grant", "web")
        .unwrap();
    assert_eq!(stopped.len(), 1);
    assert!(f.running("web").is_empty(), "the service is stopped");
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_ne!(st.session, old, "the record holds a new session");
    assert_eq!(st.session_opened_ms, Some(f.now()));
    assert_eq!(st.services["web"].phase, Phase::Stopped);
    let after = session_calls(&f, mark);
    assert!(
        after
            .iter()
            .all(|c| c.starts_with(&format!("submit {} ", st.session))
                || c.starts_with(&format!("query {} ", st.session))),
        "{after:?}"
    );
}

#[test]
fn a_record_without_an_opened_time_loads_and_renews_on_session_expired() {
    let dir = TempDir::new("native-session-old-record");
    let f = Fake::new(true);
    let clock = || f.now();
    deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
        .unwrap();
    // The record as melt wrote it before the field: no opened time at all.
    let path = state_path(&dir);
    let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(v
        .as_object_mut()
        .unwrap()
        .remove("session_opened_ms")
        .is_some());
    std::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let st = State::load(&path).unwrap().unwrap();
    assert_eq!(
        st.session_opened_ms, None,
        "a record without the field loads"
    );
    let old = st.session.clone();

    f.advance(past_the_window());
    let mark = f.calls().len();
    let r = deployer(&f, &dir, opts())
        .with_clock(&clock)
        .reconcile(&desired(vec![svc("web", wire_spec('d', false))]))
        .unwrap();
    let st = State::load(&path).unwrap().unwrap();
    assert_ne!(st.session, old);
    assert_eq!(st.session_opened_ms, Some(f.now()));
    let after = session_calls(&f, mark);
    let refused: Vec<usize> = after
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("refused-expired "))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(refused.len(), 1, "one refusal, one renewal: {after:?}");
    let parts: Vec<&str> = after[refused[0]].split(' ').collect();
    assert_eq!(parts[1], old);
    let resent: Vec<&str> = after[refused[0] + 1].split(' ').collect();
    assert_eq!(resent[0], "submit", "{after:?}");
    assert_eq!(resent[1], st.session, "the resend carries the new session");
    assert_eq!(resent[2], parts[2], "the same step is sent once more");
    assert_ne!(resent[3], parts[3], "under a new request id");
    assert_eq!(
        after
            .iter()
            .filter(|c| c.ends_with(&format!(" {}", parts[3])))
            .count(),
        1,
        "the refused request id is never sent again: {after:?}"
    );
    assert_eq!(renewal_lines(&r.lines).len(), 1, "{:?}", r.lines);
}

// ---------------------------------------------------------------------------------------------------------------
// Defeat runs
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn defeat_run_without_preflight_the_partial_deployment_happens() {
    // With the preflight on, nothing is created (see the preflight test). With it removed, the first service
    // is created and started and the second is refused after: an unsafe partial deployment.
    let dir = TempDir::new("native-defeat-preflight");
    let f = Fake::new(true);
    let o = Options {
        defeat: Defeat::SkipPreflight,
        ..opts()
    };
    let e = deployer(&f, &dir, o)
        .reconcile(&two_services_second_unsupported())
        .unwrap_err();
    assert!(
        f.mutations() > 0 && !f.log().is_empty(),
        "the defeat run must send mutations before refusing: {e}"
    );
    assert!(
        f.log().iter().any(|l| l == "create:a"),
        "service a was created: {:?}",
        f.log()
    );
    // And the same scenario with the guard on sends none.
    let g = Fake::new(true);
    let dir2 = TempDir::new("native-defeat-preflight-on");
    assert!(deployer(&g, &dir2, opts())
        .reconcile(&two_services_second_unsupported())
        .is_err());
    assert_eq!(g.mutations(), 0);
}

#[test]
fn defeat_run_stale_stop_target_is_detected_as_a_wrong_incarnation_stop() {
    let run = |defeat: Defeat| {
        let dir = TempDir::new("native-defeat-stale");
        let f = Fake::new(true);
        let want = desired(vec![svc("web", wire_spec('a', false))]);
        deployer(&f, &dir, opts()).reconcile(&want).unwrap();
        f.sicken("web");
        let o = Options { defeat, ..opts() };
        let r = deployer(&f, &dir, o).reconcile(&want);
        (f.wrong_stops(), r.is_ok(), f.running("web").len())
    };
    let (wrong, ok, _) = run(Defeat::None);
    assert_eq!(
        (wrong, ok),
        (0, true),
        "the real client stops the observed incarnation"
    );
    let (wrong, ok, running) = run(Defeat::StaleStopTarget);
    assert!(
        wrong > 0,
        "the stale stop reached the provider and was detected"
    );
    assert!(!ok, "the replacement did not complete");
    assert_eq!(
        running, 1,
        "and the unhealthy original was not the one reported stopped"
    );
}

#[test]
fn defeat_run_without_renewal_the_second_deploy_fails_session_expired() {
    let run = |defeat: Defeat| {
        let dir = TempDir::new("native-defeat-session");
        let f = Fake::new(true);
        let clock = || f.now();
        let o = Options { defeat, ..opts() };
        deployer(&f, &dir, o.clone())
            .with_clock(&clock)
            .reconcile(&desired(vec![svc("web", wire_spec('a', false))]))
            .unwrap();
        f.advance(past_the_window());
        deployer(&f, &dir, o)
            .with_clock(&clock)
            .reconcile(&desired(vec![svc("web", wire_spec('d', false))]))
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    assert_eq!(
        run(Defeat::None),
        Ok(()),
        "the real client renews the session"
    );
    let e = run(Defeat::KeepExpiredSession).unwrap_err();
    assert!(e.contains("session-expired"), "{e}");
}

// ---------------------------------------------------------------------------------------------------------------
// The typical app profile (feature melt-native-provider-typical-app-profile)
// ---------------------------------------------------------------------------------------------------------------
//
// The same profile as `melt-cli/tests/fixtures/native/typical-app.yaml`, built by hand because this crate does not
// link melt-cli: Postgres with a durable volume, a seed job after it, the api after the seed job, secrets as files.
// The worker is the scheduler's (`scheduler_launcher.rs`,
// `the_incarnation_reaches_the_worker_only_where_the_provider_delivers_it`).

const SECRET: &str = "s3cret-bytes-never-in-the-record";

fn secret(path: &str) -> FileMount {
    FileMount {
        path: path.into(),
        content: SECRET.into(),
        mode: Some(0o400),
    }
}

fn typical_desired(seed_args: &[&str]) -> Desired {
    let mut pg = wire_spec('c', true);
    pg.command = vec!["/usr/local/bin/postgres".into()];
    pg.volumes[0].name = "pgdata".into();
    pg.readiness = Some(ReadinessProbe::Tcp {
        deadline_secs: None,
        port: 6543,
    });
    pg.files = vec![secret("/secrets/db_admin_password")];
    let mut seed = wire_spec('a', false);
    seed.command = ["/app", "seed"]
        .iter()
        .chain(seed_args)
        .map(|s| s.to_string())
        .collect();
    seed.network.egress = vec!["postgres".into()];
    seed.limits.wall_clock_secs = Some(1);
    seed.files = vec![secret("/secrets/db_admin_password")];
    let mut api = wire_spec('a', false);
    api.command = vec!["/app".into(), "serve".into()];
    api.network.egress = vec!["postgres".into()];
    api.network.ingress = vec!["api".into()];
    api.readiness = Some(ReadinessProbe::Http {
        deadline_secs: None,
        port: 8080,
        path: "/healthz".into(),
    });
    api.files = vec![secret("/secrets/db_password")];
    let mut d = desired(vec![svc("postgres", pg), svc("api", api)]);
    d.jobs = vec![DesiredJob {
        name: "seed".into(),
        spec: seed,
        timeout: Duration::from_millis(300),
    }];
    d.order = vec![
        RunStep::Service("postgres".into()),
        RunStep::Job("seed".into()),
        RunStep::Service("api".into()),
    ];
    d
}

fn position(log: &[String], entry: &str) -> usize {
    log.iter()
        .position(|l| l == entry)
        .unwrap_or_else(|| panic!("{entry} not in {log:?}"))
}

#[test]
fn the_typical_profile_runs_the_seed_job_to_completion_before_the_api_is_ready() {
    let f = Fake::typical();
    let dir = TempDir::new("typical");
    let want = typical_desired(&[]);
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    let log = f.log();
    // Postgres is healthy, then the seed job runs to its exit, and only then is the api created.
    assert!(position(&log, "activate:postgres") < position(&log, "activate:seed"));
    assert!(position(&log, "activate:seed") < position(&log, "create:api"));
    let line = |want: &str| {
        r.lines
            .iter()
            .position(|l| l == want)
            .unwrap_or_else(|| panic!("{want} not in {:?}", r.lines))
    };
    assert!(line("postgres: healthy") < line("job seed: ran to exit 0"));
    assert!(line("job seed: ran to exit 0") < line("api: healthy"));
    assert_eq!(f.running("postgres").len(), 1);
    assert_eq!(f.running("api").len(), 1);
    assert!(f.running("seed").is_empty(), "the job exited");

    // The record names the secret files by digest only. Loading it restores their bytes.
    let text = std::fs::read_to_string(state_path(&dir)).unwrap();
    assert!(
        !text.contains(SECRET),
        "a secret reached the record: {text}"
    );
    let st = State::load(&state_path(&dir)).unwrap().unwrap();
    assert_eq!(st.services["api"].desired.spec.files[0].content, SECRET);
    assert_eq!(
        st.services["api"].desired.digest,
        melt_runtime::native::spec_digest(&want.services[1].spec)
    );

    // The same release again adopts everything and runs no job.
    let before = f.mutations();
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert_eq!(f.mutations(), before, "{:?}", f.log());
    assert!(r
        .lines
        .contains(&"job seed: not run, no service changed".to_string()));
}

#[test]
fn a_failing_seed_job_fails_the_deploy_by_name_and_the_api_never_starts() {
    let f = Fake::typical();
    let dir = TempDir::new("typical-fail");
    let e = deployer(&f, &dir, opts())
        .reconcile(&typical_desired(&["fail"]))
        .unwrap_err();
    match &e {
        DeployError::Failed { reason, .. } => {
            assert_eq!(reason, "job seed: exited with code 3", "{e}")
        }
        other => panic!("expected a failed deploy, got {other}"),
    }
    let log = f.log();
    assert!(!log.iter().any(|l| l.ends_with(":api")), "{log:?}");
    // Postgres was new in this release, so it is rolled back.
    assert!(f.running("postgres").is_empty(), "{log:?}");

    // A job that does not exit in time is stopped by its exact incarnation and named.
    let f = Fake::typical();
    let dir = TempDir::new("typical-hang");
    let e = deployer(&f, &dir, opts())
        .reconcile(&typical_desired(&["hang"]))
        .unwrap_err();
    assert!(
        e.to_string().contains("job seed: did not exit within"),
        "{e}"
    );
    assert_eq!(f.wrong_stops(), 0);
    assert!(f.running("seed").is_empty());
}

#[test]
fn the_typical_profile_adopts_and_replaces_an_unhealthy_api_running_the_job_again() {
    let f = Fake::typical();
    let dir = TempDir::new("typical-repair");
    let want = typical_desired(&[]);
    deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    let old = f.running("api");
    f.sicken("api");
    let r = deployer(&f, &dir, opts()).reconcile(&want).unwrap();
    assert!(r.adopted.contains(&"postgres".to_string()));
    assert!(r.changed.contains(&"api".to_string()));
    assert!(r.lines.contains(&"job seed: ran to exit 0".to_string()));
    let now = f.running("api");
    assert_eq!(now.len(), 1);
    assert_ne!(now, old, "a new incarnation replaced the unhealthy one");
    assert_eq!(f.wrong_stops(), 0);
}

#[test]
fn every_unsupported_field_of_the_typical_profile_is_refused_at_once_with_no_mutation() {
    let f = Fake::typical();
    let dir = TempDir::new("typical-refuse");
    let mut want = typical_desired(&[]);
    want.jobs[0].spec.credentials.mode = "ccsd-proxy".into();
    want.services[1].spec.network.ingress = vec!["admin".into()];
    let mut plain = Fake::new(true);
    plain.typical = false;
    let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
    let fields = refused_fields(&e);
    for want in ["jobs.seed.credentials.mode", "services.api.network.ingress"] {
        assert!(fields.iter().any(|x| x == want), "{want}: {fields:?}");
    }
    assert_eq!(f.mutations(), 0, "a refusal changes nothing: {:?}", f.log());
    assert!(!state_path(&dir).exists());
    // A provider that does not deliver the incarnation refuses the request for it by name.
    let e = deployer(&plain, &dir, opts())
        .reconcile(&desired(vec![svc("api", {
            let mut s = wire_spec('a', false);
            s.incarnation_env = Some("MELT_INCARNATION_ID".into());
            s
        })]))
        .unwrap_err();
    match &e {
        DeployError::Refused(rs) => assert!(rs
            .iter()
            .any(|r| r.missing_capability.as_deref() == Some("incarnation-env"))),
        other => panic!("{other}"),
    }
    assert_eq!(plain.mutations(), 0);
}

// ---------------------------------------------------------------------------------------------------------------
// fastenv's per-grant relay check at preflight (feature melt-deploy-preflight-checks-relay-grant)
// ---------------------------------------------------------------------------------------------------------------

mod native_relay_grant {
    use super::*;

    /// Egress `a` listens on job port 8091 and ingress `b` reaches job port 8091. Two jobs may hold one each.
    /// One job may not hold both.
    fn crossing_table() -> Declarations {
        let endpoint = |name: &str, class: Class, listen: u16, to: Target| Declared {
            name: name.into(),
            class,
            protocol: "tcp".into(),
            listen_port: Some(listen),
            to,
            slots: 1,
            max_buffer_bytes: 65536,
            max_connections: None,
            health_paths: vec![],
        };
        Declarations::load(vec![
            endpoint(
                "a",
                Class::Database,
                8091,
                Target::Addr {
                    addr: [127, 0, 0, 1].into(),
                    port: 18091,
                },
            ),
            endpoint("b", Class::Ingress, 8091, Target::JobPort { port: 8091 }),
        ])
        .expect("a table two jobs may share")
    }

    fn crossed(digest_char: char, volume: bool) -> ServiceSpec {
        let mut s = wire_spec(digest_char, volume);
        s.network.egress = vec!["a".into()];
        s.network.ingress = vec!["b".into()];
        s
    }

    /// Deploy `db` with an exclusive volume, then change it to a spec whose grant crosses job-side ports.
    fn change_to_a_crossed_grant(defeat: Defeat) -> (DeployError, Vec<String>, usize) {
        let dir = TempDir::new("native-relay-grant");
        let f = Fake::with_relay(crossing_table());
        deployer(&f, &dir, opts())
            .reconcile(&desired(vec![svc("db", wire_spec('a', true))]))
            .unwrap();
        let before = f.log().len();
        let e = deployer(&f, &dir, Options { defeat, ..opts() })
            .reconcile(&desired(vec![svc("db", crossed('c', true))]))
            .unwrap_err();
        (e, f.log().split_off(before), f.running("db").len())
    }

    #[test]
    fn a_grant_fastenv_would_refuse_fails_preflight_and_nothing_stops() {
        let (e, sent, running) = change_to_a_crossed_grant(Defeat::None);
        let DeployError::Refused(rs) = &e else {
            panic!("{e}")
        };
        assert_eq!(rs.len(), 1, "{e}");
        assert_eq!(rs[0].field, "services.db.network.relay");
        assert_eq!(relay::reason_of(&rs[0]), Some(relay::HOST_UNSUPPORTED));
        assert!(rs[0].reason.contains("8091"), "{e}");
        assert!(sent.is_empty(), "preflight sends nothing: {sent:?}");
        assert_eq!(running, 1, "the old writer still runs");
    }

    #[test]
    fn a_job_whose_grant_fastenv_would_refuse_fails_preflight_too() {
        let dir = TempDir::new("native-relay-grant-job");
        let f = Fake::with_relay(crossing_table());
        let mut want = desired(vec![svc("db", wire_spec('a', true))]);
        want.jobs = vec![DesiredJob {
            name: "seed".into(),
            spec: crossed('a', false),
            timeout: Duration::from_secs(2),
        }];
        want.order = vec![RunStep::Service("db".into()), RunStep::Job("seed".into())];
        let e = deployer(&f, &dir, opts()).reconcile(&want).unwrap_err();
        assert_eq!(refused_fields(&e), vec!["jobs.seed.network.relay"]);
        assert_eq!(f.mutations(), 0);
    }

    #[test]
    fn defeat_run_without_the_relay_grant_check_a_service_stops_before_the_refusal() {
        let (e, sent, running) = change_to_a_crossed_grant(Defeat::SkipRelayGrantCheck);
        assert!(
            sent.first().is_some_and(|l| l == "stop:db"),
            "the writer was stopped first: {sent:?}, {e}"
        );
        assert!(e.to_string().contains(relay::HOST_UNSUPPORTED), "{e}");
        assert_eq!(running, 1, "the unwind starts the previous spec again");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn preflight_and_fastenv_setup_ask_the_same_check() {
        let table = Arc::new(crossing_table());
        let ask = || {
            let dir = TempDir::new("native-relay-shared");
            let f = Fake::with_relay(crossing_table());
            let preflight = deployer(&f, &dir, opts())
                .preflight(&desired(vec![svc("web", crossed('a', false))]), None)
                .is_ok();
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let setup = Setup {
                incarnation: "inc-shared".into(),
                declarations: Arc::clone(&table),
                granted: vec!["a".into(), "b".into()],
                health: None,
                expires_unix_ms: clock.now_ms() + 60_000,
                clock,
                resolver: Arc::new(SystemResolver),
                ledger: None,
                defeat: relay::Defeat::None,
            }
            .open()
            .is_ok();
            (preflight, setup)
        };
        assert_eq!(ask(), (false, false), "both refuse the crossed grant");
        relay::defeat_grant_check_on_this_thread(true);
        let defeated = ask();
        relay::defeat_grant_check_on_this_thread(false);
        assert_eq!(defeated, (true, true), "one verdict decides both");
    }
}
