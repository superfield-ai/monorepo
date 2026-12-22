//! A stateful native-provider fixture for bounded jobs, and a unix-socket server that speaks fastenv's version 1
//! lines over it. Test support, like `testpg`: no production path uses it.
//!
//! Evidence class: ADVISORY (fixture). It models create, prepare, activate, exact-incarnation stop, a log stream,
//! and the refusals the native server gives (an unproven profile, mode or endpoint, and a volume the launcher
//! does not mount). No process starts, no cgroup exists and no image is read. Nothing here is the fastenv
//! server, and nothing run against it is protected evidence.
//!
//! A job's program is its command. `["/task", "exit", "<n>"]` exits with code `n` as soon as it is activated.
//! Any other command keeps running until the control handle finishes it, a stop reaches it, or the control
//! handle expires its deadline (the provider's wall-clock kill, signal 9).
//!
//! Volumes (after `set_volume_root`): a volume `v` is the directory `<root>/v`, and a spec naming a volume whose
//! directory does not exist is refused as an unknown volume, as the server refuses one the operator did not
//! register. The job programs `["/task","verify-source",<rel>]` (reads `<rel>` under the read-only volume, exit 7
//! if missing), `["/task","write",<rel>,<text>]` and `["/task","link",<rel>,<target>]` (write a file or a symlink
//! under the writable volume) model a job that reads its source and writes its output.
//!
//! Scopes, as the server's journal keeps them: a removed incarnation leaves its scope and generation, so a second
//! `create` of the name is refused `already-exists`, and a `replace` of the current generation starts it again.
//!
//! Credentials: a spec with a credential mode activates per `set_receipts`. `Issue` models an enrolled issuer
//! (the activation consumes a receipt, `["/task","use-credential"]` exits 0 at once), `Withhold` models the
//! version 1 wire (no receipt can arrive: `activation-receipt-required`, the job stays prepared), and `Lie`
//! activates with no receipt and says so (`receipt_consumed: false`).

use fastenv::backend::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// What the fixture does about an activation receipt for a credentialed job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Receipts {
    /// No receipt can arrive. The activation is refused and the job stays prepared (the version 1 wire).
    #[default]
    Withhold,
    /// An enrolled issuer presents a receipt, which the activation consumes.
    Issue,
    /// The activation succeeds with no receipt and reports `receipt_consumed: false`.
    Lie,
}

struct Inc {
    id: IncarnationId,
    lifecycle: Lifecycle,
    exit: Option<ExitView>,
    log: String,
    health: HealthState,
}

#[derive(Default)]
struct Svc {
    spec: Option<ServiceSpec>,
    incs: Vec<Inc>,
    /// The scope's current generation: 1 at `create`, one more at each `replace`.
    generation: u64,
}

struct Inner {
    svcs: BTreeMap<String, Svc>,
    ops: HashMap<String, (String, Operation)>,
    /// `op:service` for every mutation that took effect, in order.
    log: Vec<String>,
    next: u64,
    unknown_on: Option<String>,
    refuse_volumes: bool,
    /// Whether the provider lists and runs `replace`. Off by default, so a plan that needs it is refused.
    replace: bool,
    ignore_stop: bool,
    profiles: Vec<String>,
    modes: Vec<String>,
    egress: Vec<String>,
    /// Ingress endpoints and health endpoints the fixture declares. Empty means the fixture exposes no ingress
    /// and serves no readiness probe, as before.
    ingress: Vec<String>,
    health_endpoints: Vec<fastenv::relay::HealthEndpoint>,
    job_endpoints: Vec<fastenv::relay::JobEndpoint>,
    volume_root: Option<std::path::PathBuf>,
    receipts: Receipts,
    image_registry: Option<String>,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            svcs: BTreeMap::new(),
            ops: HashMap::new(),
            log: Vec::new(),
            next: 0,
            unknown_on: None,
            refuse_volumes: false,
            replace: false,
            ignore_stop: false,
            profiles: vec!["native-worker".into(), "native-service".into()],
            modes: vec!["none".into()],
            egress: vec!["queue-api".into()],
            ingress: Vec::new(),
            health_endpoints: Vec::new(),
            job_endpoints: Vec::new(),
            volume_root: None,
            receipts: Receipts::Withhold,
            image_registry: None,
        }
    }
}

/// The provider fixture. Cloning shares the state.
#[derive(Clone, Default)]
pub struct FixtureProvider(Arc<Mutex<Inner>>);

impl FixtureProvider {
    pub fn new() -> FixtureProvider {
        FixtureProvider::default()
    }

    fn g(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Every mutation that took effect, as `op:service`.
    pub fn effects(&self) -> Vec<String> {
        self.g().log.clone()
    }

    /// The services whose latest incarnation is not exited.
    pub fn live(&self) -> Vec<String> {
        self.g()
            .svcs
            .iter()
            .filter(|(_, s)| {
                s.incs
                    .last()
                    .is_some_and(|i| !matches!(i.lifecycle, Lifecycle::Exited | Lifecycle::Removed))
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The service spec the provider received, as JSON.
    pub fn spec_json(&self, service: &str) -> Option<Value> {
        self.g()
            .svcs
            .get(service)
            .and_then(|s| s.spec.as_ref())
            .and_then(|s| serde_json::to_value(s).ok())
    }

    pub fn services(&self) -> Vec<String> {
        // A removed incarnation leaves its scope, as on the server, but no service.
        self.g()
            .svcs
            .iter()
            .filter(|(_, s)| {
                s.incs
                    .last()
                    .is_none_or(|i| i.lifecycle != Lifecycle::Removed)
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// End the service's latest incarnation as the job itself would.
    pub fn finish(&self, service: &str, code: i32) {
        self.end(service, ExitView::Code(code));
    }

    /// The provider's wall-clock kill: signal 9.
    pub fn expire_deadline(&self, service: &str) {
        self.end(service, ExitView::Signal(9));
    }

    fn end(&self, service: &str, exit: ExitView) {
        let mut g = self.g();
        if let Some(i) = g.svcs.get_mut(service).and_then(|s| s.incs.last_mut()) {
            i.lifecycle = Lifecycle::Exited;
            i.exit = Some(exit);
        }
    }

    /// A lying provider: a stop is acknowledged and the child keeps running.
    pub fn ignore_stop(&self, on: bool) {
        self.g().ignore_stop = on;
    }

    /// List and run `replace`, as the real version 1 server does: a job that ran before starts again under its name.
    pub fn offer_replace(&self, on: bool) {
        self.g().replace = on;
    }

    /// Refuse a spec with a volume the way the native server does while the launcher mounts none.
    pub fn refuse_volumes(&self, on: bool) {
        self.g().refuse_volumes = on;
    }

    /// Serve volumes from `<root>/<name>`. A spec naming a volume with no such directory is refused.
    pub fn set_volume_root(&self, root: &Path) {
        self.g().volume_root = Some(root.to_path_buf());
    }

    /// Pull images only from the registry `host` (`name[:port]`), as a server with `images.node_registry` does:
    /// `prepare` of an image on any other host fails `not-found`.
    pub fn set_image_registry(&self, host: &str) {
        self.g().image_registry = Some(host.to_string());
    }

    pub fn set_receipts(&self, r: Receipts) {
        self.g().receipts = r;
    }

    pub fn set_profiles(&self, profiles: &[&str]) {
        self.g().profiles = profiles.iter().map(|s| s.to_string()).collect();
    }

    pub fn set_credential_modes(&self, modes: &[&str]) {
        self.g().modes = modes.iter().map(|s| s.to_string()).collect();
    }

    /// Declare the egress endpoints the fixture admits (default `queue-api`).
    pub fn set_egress(&self, endpoints: &[&str]) {
        self.g().egress = endpoints.iter().map(|s| s.to_string()).collect();
    }

    /// Declare ingress endpoints and readiness endpoints (`name`, `port`, scoped paths), as the relay model does.
    /// Until this is called the fixture exposes no ingress and serves no probe.
    pub fn set_relay(&self, ingress: &[&str], health: &[(&str, u16, &[&str])]) {
        let mut g = self.g();
        g.ingress = ingress.iter().map(|s| s.to_string()).collect();
        g.health_endpoints = health
            .iter()
            .map(|(name, port, paths)| fastenv::relay::HealthEndpoint {
                name: name.to_string(),
                port: *port,
                paths: paths.iter().map(|p| p.to_string()).collect(),
            })
            .collect();
    }

    /// Declare egress endpoints (`name`, job listen port) with what the capability report says each takes
    /// inside a job. Until this is called the fixture reports no job port.
    pub fn set_egress_listeners(&self, egress: &[(&str, u16)]) {
        let mut g = self.g();
        g.egress = egress.iter().map(|(name, _)| name.to_string()).collect();
        g.job_endpoints = egress
            .iter()
            .map(|(name, port)| fastenv::relay::JobEndpoint {
                name: name.to_string(),
                role: fastenv::relay::JobRole::Listener,
                port: *port,
            })
            .collect();
    }

    /// Set the health the provider reports for the service's latest incarnation.
    pub fn set_health(&self, service: &str, health: crate::native_app::AppHealth) {
        use crate::native_app::AppHealth;
        let health = match health {
            AppHealth::Starting => HealthState::Starting,
            AppHealth::Healthy => HealthState::Healthy,
            AppHealth::Unhealthy => HealthState::Unhealthy,
            AppHealth::Unobserved => HealthState::Unobserved,
        };
        if let Some(i) = self
            .g()
            .svcs
            .get_mut(service)
            .and_then(|s| s.incs.last_mut())
        {
            i.health = health;
        }
    }

    /// The services whose latest incarnation is not exited and that mount the writable volume `name`.
    pub fn volume_users(&self, name: &str) -> Vec<String> {
        let g = self.g();
        users_of(&g, name, None)
    }

    /// The next `op` is answered `unknown` and recorded: the reply was lost.
    pub fn lose_reply_on(&self, op: &str) {
        self.g().unknown_on = Some(op.to_string());
    }
}

fn users_of(g: &Inner, volume: &str, except: Option<&str>) -> Vec<String> {
    g.svcs
        .iter()
        .filter(|(n, s)| {
            Some(n.as_str()) != except
                && s.incs
                    .last()
                    .is_some_and(|i| !matches!(i.lifecycle, Lifecycle::Exited | Lifecycle::Removed))
                && s.spec
                    .as_ref()
                    .is_some_and(|sp| sp.volumes.iter().any(|v| !v.read_only && v.name == volume))
        })
        .map(|(n, _)| n.clone())
        .collect()
}

fn caps_of(g: &Inner) -> Capabilities {
    Capabilities {
        provider: "melt-job-fixture".into(),
        backend_version: 1,
        protocol_versions: vec![PROTOCOL_VERSION],
        tiers: vec!["grant".into()],
        profiles: g.profiles.clone(),
        credential_modes: g.modes.clone(),
        operations: ["create", "replace", "prepare", "activate", "stop", "remove"]
            .into_iter()
            .filter(|op| *op != "replace" || g.replace)
            .map(String::from)
            .collect(),
        egress_endpoints: g.egress.clone(),
        network_admission: if g.ingress.is_empty() && g.health_endpoints.is_empty() {
            NetworkAdmission::None
        } else {
            NetworkAdmission::Relay
        },
        ingress_endpoints: g.ingress.clone(),
        health_endpoints: g.health_endpoints.clone(),
        job_endpoints: g.job_endpoints.clone(),
        // Like the real version 1 server, which always declares a hard or an observed disk bound
        // (`fastenv::wire_server`), so a spec's `limits.disk_bytes` is admitted.
        disk: Some(fastenv::backend::DiskBound::Observed),
        durable_operations: true,
        generations: true,
        events: false,
        logs: true,
        bounds: Bounds::default(),
        incarnation_env: false,
        incarnation_root_pid: false,
        launch_env: false,
        map_user: true,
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

impl Backend for FixtureProvider {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(caps_of(&self.g()))
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        let mut g = self.g();
        caps_of(&g).admit(env)?;
        let key = env.request.to_string();
        let digest = env.body_digest();
        if let Some((d, op)) = g.ops.get(&key) {
            if *d != digest {
                return Err(BackendError::Refused(Refusal::new(
                    "request",
                    "changed-body",
                    None,
                )));
            }
            return Ok(op.clone());
        }
        let name = env.scope.service_id.to_string();
        let ok = |result: Value| Operation {
            request: env.request.clone(),
            digest: digest.clone(),
            state: OperationState::Succeeded { result },
        };
        if g.unknown_on.as_deref() == Some(env.body.op()) {
            g.unknown_on = None;
            let op = Operation {
                request: env.request.clone(),
                digest: digest.clone(),
                state: OperationState::Unknown {
                    reason: "the fixture lost the reply".into(),
                },
            };
            g.ops.insert(key, (digest, op.clone()));
            return Ok(op);
        }
        let op = match &env.body {
            Mutation::Create { spec } => {
                if g.refuse_volumes && !spec.volumes.is_empty() {
                    return Err(BackendError::Refused(Refusal::new(
                        "launcher",
                        "the launcher mounts no job root or volume and the job has a volume",
                        Some("job-root-and-volume-mounts"),
                    )));
                }
                if let Some(root) = &g.volume_root {
                    if let Some(v) = spec.volumes.iter().find(|v| !root.join(&v.name).is_dir()) {
                        return Err(BackendError::Refused(Refusal::new(
                            "volumes",
                            &format!("volume {:?} is not registered", v.name),
                            None,
                        )));
                    }
                }
                if g.svcs.get(&name).is_some_and(|s| s.spec.is_some()) {
                    fail(env, "already-exists")
                } else {
                    g.log.push(format!("create:{name}"));
                    let svc = g.svcs.entry(name).or_default();
                    svc.spec = Some(spec.clone());
                    svc.generation = 1;
                    ok(json!({"generation": 1}))
                }
            }
            // As the server's journal: a replace names the scope's current generation, and its incarnation ended.
            Mutation::Replace { spec } => match g.svcs.get_mut(&name) {
                Some(svc) if svc.spec.is_some() => {
                    let live = svc.incs.iter().any(|i| {
                        !matches!(
                            i.lifecycle,
                            Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                        )
                    });
                    if env.expected_generation.map(Generation::get) != Some(svc.generation) {
                        fail(env, "stale-generation")
                    } else if live {
                        fail(env, "incarnation-live")
                    } else {
                        svc.spec = Some(spec.clone());
                        svc.generation += 1;
                        let made = svc.generation;
                        g.log.push(format!("replace:{name}"));
                        ok(json!({"generation": made}))
                    }
                }
                _ => fail(env, "unknown-scope"),
            },
            Mutation::Prepare => {
                if !g.svcs.contains_key(&name) {
                    return Ok(fail(env, "unknown-scope"));
                }
                if let Some(host) = &g.image_registry {
                    let image = g.svcs[&name].spec.as_ref().map(|s| &s.image);
                    if image.is_some_and(|i| !i.repository.starts_with(&format!("{host}/"))) {
                        return Ok(fail(env, "not-found"));
                    }
                }
                g.next += 1;
                let id = IncarnationId::parse(&format!("11111111-0000-4000-8000-{:012x}", g.next))
                    .map_err(|e| BackendError::Backend(e.to_string()))?;
                g.log.push(format!("prepare:{name}"));
                g.svcs.get_mut(&name).unwrap().incs.push(Inc {
                    id: id.clone(),
                    lifecycle: Lifecycle::Prepared,
                    exit: None,
                    log: String::new(),
                    health: HealthState::Unobserved,
                });
                let made = g.svcs[&name].generation;
                ok(json!({"incarnation": id.to_string(), "generation": made}))
            }
            Mutation::Activate => {
                let want = env.incarnation.clone().unwrap();
                let svc = g.svcs.get_mut(&name);
                let spec = svc.as_ref().and_then(|s| s.spec.clone());
                let program = spec.as_ref().map(|s| s.command.clone()).unwrap_or_default();
                // A writable volume has one writer at a time: a second live service is refused.
                let busy = spec.as_ref().is_some_and(|sp| {
                    sp.volumes
                        .iter()
                        .any(|v| !v.read_only && !users_of(&g, &v.name, Some(&name)).is_empty())
                });
                if busy {
                    return Ok(fail(env, "volume-in-use"));
                }
                let health = match &spec {
                    Some(_) if program.iter().any(|a| a == "unhealthy") => HealthState::Unhealthy,
                    // Never becomes healthy until the control handle says so (`set_health`).
                    Some(_) if program.iter().any(|a| a == "starting") => HealthState::Starting,
                    Some(sp) if sp.readiness.is_some() => HealthState::Healthy,
                    _ => HealthState::Unobserved,
                };
                let credentialed = spec
                    .as_ref()
                    .is_some_and(|sp| sp.credentials.mode != "none");
                let receipts = g.receipts;
                if credentialed && receipts == Receipts::Withhold {
                    // The version 1 wire has no message that carries a receipt: the job stays prepared.
                    return Ok(fail(env, "activation-receipt-required"));
                }
                let consumed = credentialed && receipts == Receipts::Issue;
                let root = g.volume_root.clone();
                let svc = g.svcs.get_mut(&name);
                match svc.and_then(|s| s.incs.iter_mut().find(|i| i.id == want)) {
                    Some(i) if i.lifecycle == Lifecycle::Prepared => {
                        i.health = health;
                        let sp = spec.as_ref();
                        let vol = |ro: bool| {
                            sp.and_then(|sp| sp.volumes.iter().find(|v| v.read_only == ro))
                                .and_then(|v| root.as_ref().map(|r| r.join(&v.name)))
                        };
                        let arg = |n: usize| program.get(n).cloned().unwrap_or_default();
                        let done = |i: &mut Inc, code: i32, log: String| {
                            i.lifecycle = Lifecycle::Exited;
                            i.exit = Some(ExitView::Code(code));
                            i.log = log;
                        };
                        match program.get(1).map(String::as_str) {
                            Some("exit") => {
                                let code = arg(2).parse::<i32>().unwrap_or(0);
                                done(i, code, format!("task {name} exit {code}\n"));
                            }
                            Some("verify-source") => {
                                let read = vol(true)
                                    .and_then(|d| std::fs::read_to_string(d.join(arg(2))).ok());
                                match read {
                                    Some(text) => done(
                                        i,
                                        0,
                                        format!("task {name} source {}: {}\n", arg(2), text.trim()),
                                    ),
                                    None => done(
                                        i,
                                        7,
                                        format!("task {name} source {} missing\n", arg(2)),
                                    ),
                                }
                            }
                            Some("write") => {
                                let target = vol(false).map(|d| d.join(arg(2)));
                                let wrote = target.is_some_and(|t| {
                                    t.parent()
                                        .is_none_or(|p| std::fs::create_dir_all(p).is_ok())
                                        && std::fs::write(t, arg(3)).is_ok()
                                });
                                done(
                                    i,
                                    if wrote { 0 } else { 8 },
                                    format!("task {name} wrote {}\n", arg(2)),
                                );
                            }
                            Some("link") => {
                                let target = vol(false).map(|d| d.join(arg(2)));
                                let wrote = target
                                    .is_some_and(|t| std::os::unix::fs::symlink(arg(3), t).is_ok());
                                done(
                                    i,
                                    if wrote { 0 } else { 8 },
                                    format!("task {name} linked {}\n", arg(2)),
                                );
                            }
                            Some("use-credential") => {
                                if consumed {
                                    done(i, 0, format!("task {name} used its credential\n"));
                                } else {
                                    done(i, 13, format!("task {name} had no credential\n"));
                                }
                            }
                            _ => {
                                i.lifecycle = Lifecycle::Running;
                                i.log = format!("task {name} running\n");
                            }
                        }
                        g.log.push(format!("activate:{name}"));
                        let mut result = json!({"incarnation": want.to_string()});
                        if credentialed {
                            result["receipt_consumed"] = json!(consumed);
                        }
                        ok(result)
                    }
                    _ => fail(env, "not prepared"),
                }
            }
            Mutation::Stop { .. } => {
                let want = env.incarnation.clone().unwrap();
                let ignore = g.ignore_stop;
                match g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                {
                    Some(i) if matches!(i.lifecycle, Lifecycle::Running | Lifecycle::Prepared) => {
                        if !ignore {
                            i.lifecycle = Lifecycle::Exited;
                            i.exit = Some(ExitView::Signal(15));
                        }
                        g.log.push(format!("stop:{name}"));
                        ok(json!({"incarnation": want.to_string()}))
                    }
                    _ => fail(env, "wrong-incarnation or not running"),
                }
            }
            Mutation::Remove => {
                let want = env.incarnation.clone().unwrap();
                let ended = g
                    .svcs
                    .get(&name)
                    .and_then(|s| s.incs.iter().find(|i| i.id == want))
                    .is_some_and(|i| matches!(i.lifecycle, Lifecycle::Exited | Lifecycle::Failed));
                if ended {
                    // As the server's journal: the incarnation is removed, and the scope and its generation stay,
                    // so a second `create` of the name is refused `already-exists`.
                    let svc = g.svcs.get_mut(&name).expect("found above");
                    if let Some(i) = svc.incs.iter_mut().find(|i| i.id == want) {
                        i.lifecycle = Lifecycle::Removed;
                    }
                    g.log.push(format!("remove:{name}"));
                    ok(json!({"incarnation": want.to_string()}))
                } else {
                    fail(env, "wrong-incarnation or not ended")
                }
            }
            other => fail(env, &format!("the fixture does not run {}", other.op())),
        };
        g.ops.insert(key, (digest, op.clone()));
        Ok(op)
    }

    fn operation(&self, _: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.g()
            .ops
            .get(&r.to_string())
            .map(|(_, o)| o.clone())
            .ok_or_else(|| BackendError::Refused(Refusal::new("request", "no record", None)))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let g = self.g();
        let mut services = Vec::new();
        // As the server's journal: a scope that was created and never prepared is `Created` with no incarnation.
        if let Some(svc) = g
            .svcs
            .get(scope.service_id.as_str())
            .filter(|s| s.spec.is_some() || !s.incs.is_empty())
        {
            let i = svc.incs.last();
            services.push(ServiceView {
                root_pid: None,
                scope: scope.clone(),
                generation: Generation::new(svc.generation),
                incarnation: i.map(|i| i.id.clone()),
                lifecycle: i.map_or(Lifecycle::Created, |i| i.lifecycle),
                health: i.map_or(HealthState::Unobserved, |i| i.health),
                exit: i.and_then(|i| i.exit),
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
        Err(BackendError::Refused(Refusal::new(
            "events",
            "the fixture serves no event stream",
            Some("events"),
        )))
    }

    fn logs(&self, inc: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        let text = self
            .g()
            .svcs
            .values()
            .flat_map(|s| s.incs.iter())
            .find(|i| i.id == *inc)
            .map(|i| i.log.clone())
            .ok_or_else(|| BackendError::Refused(Refusal::new("incarnation", "unknown", None)))?;
        let (tx, rx) = stream(8, None);
        let gap = StreamItem::Gap {
            snapshot_revision: 0,
            earliest_cursor: Cursor(0),
        };
        tx.offer(
            LogChunk {
                incarnation: inc.clone(),
                at: LogCursor {
                    segment: 0,
                    offset: 0,
                },
                text,
            },
            gap,
        );
        tx.end_with_reason(StreamEnd::Closed);
        Ok(rx)
    }
}

// ---- the wire ---------------------------------------------------------------

fn ok_line(result: Value) -> String {
    json!({"ok": true, "result": result}).to_string()
}

fn err_line(e: &BackendError) -> String {
    match e {
        BackendError::Refused(r) => json!({"ok": false, "error": {
            "kind": "refused", "message": r.reason, "refusal": r }})
        .to_string(),
        other => json!({"ok": false, "error": {"kind": "failed", "message": other.to_string()}})
            .to_string(),
    }
}

fn answer(b: &dyn Backend, line: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(line) else {
        return json!({"ok": false, "error": {"kind": "bad_request", "message": "not json"}})
            .to_string();
    };
    // The client presents its job token on every line. The fixture has no authority to check it against.
    if let Some(o) = v.as_object_mut() {
        o.remove("token");
    }
    if v.get("hello").is_some() {
        return match b.capabilities() {
            Ok(c) => ok_line(json!({"version": PROTOCOL_VERSION, "capabilities": c})),
            Err(e) => err_line(&e),
        };
    }
    match v.get("query").and_then(Value::as_str) {
        Some("snapshot") => {
            let Ok(scope) = serde_json::from_value::<Scope>(v["scope"].clone()) else {
                return err_line(&BackendError::Frame("bad scope".into()));
            };
            return match b.snapshot(&scope) {
                Ok(s) => ok_line(serde_json::to_value(s).unwrap_or(Value::Null)),
                Err(e) => err_line(&e),
            };
        }
        Some("operation") => {
            let (Ok(s), Ok(r)) = (
                serde_json::from_value::<SessionId>(v["session"].clone()),
                serde_json::from_value::<RequestId>(v["request"].clone()),
            ) else {
                return err_line(&BackendError::Frame("bad ids".into()));
            };
            return match b.operation(&s, &r) {
                Ok(o) => ok_line(serde_json::to_value(o).unwrap_or(Value::Null)),
                Err(e) => err_line(&e),
            };
        }
        Some(_) => return err_line(&BackendError::Frame("unknown query".into())),
        None => {}
    }
    match serde_json::from_value::<Envelope>(v) {
        Ok(env) => match b.submit(&env) {
            Ok(o) => ok_line(serde_json::to_value(o).unwrap_or(Value::Null)),
            Err(e) => err_line(&e),
        },
        Err(e) => err_line(&BackendError::Frame(e.to_string())),
    }
}

fn serve_log_stream(b: &dyn Backend, v: &Value, w: &mut UnixStream) {
    let Ok(inc) = serde_json::from_value::<IncarnationId>(v["incarnation"].clone()) else {
        let _ = writeln!(
            w,
            "{}",
            err_line(&BackendError::Frame("bad incarnation".into()))
        );
        return;
    };
    let stream = match b.logs(
        &inc,
        LogCursor {
            segment: 0,
            offset: 0,
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(w, "{}", err_line(&e));
            return;
        }
    };
    let _ = writeln!(w, "{}", ok_line(json!({"stream": {"buffer": 8}})));
    loop {
        match stream.next(std::time::Duration::from_millis(100)) {
            Next::Item(StreamItem::Item(c)) => {
                let _ = writeln!(w, "{}", json!({"item": c, "through": c.at}));
            }
            Next::Item(_) | Next::Idle => {}
            Next::End(_) => break,
        }
    }
    let _ = writeln!(w, "{}", json!({"end": {"reason": "closed", "note": ""}}));
}

/// What a check says of one request line of a connection: the refusal line to answer with, or `None` to
/// let the fixture answer it.
pub type LineCheck = Box<dyn FnMut(&str) -> Option<String> + Send>;

/// Makes the check of one connection.
type Checks = Arc<dyn Fn(&UnixStream) -> LineCheck + Send + Sync>;

fn serve_connection(b: Arc<dyn Backend>, mut check: LineCheck, stream: UnixStream) {
    let Ok(mut w) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        if let Some(refusal) = check(&line) {
            if writeln!(w, "{refusal}").is_err() {
                return;
            }
            continue;
        }
        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        if v.get("query").and_then(Value::as_str) == Some("logs") {
            serve_log_stream(b.as_ref(), &v, &mut w);
            return;
        }
        if writeln!(w, "{}", answer(b.as_ref(), &line)).is_err() {
            return;
        }
    }
}

/// Control over a served socket: drop every open connection, as a restarted or wedged server would.
///
/// It holds a second handle to each connection only while that connection is served. A handle kept after its
/// connection ended would hold the socket open and spend one descriptor of the test process per connection ever
/// made, for as long as the process runs. A melt-cli scheduler test polls the fixture many times a second, and on a
/// loaded host it runs long enough for those handles, across every test in the one test process, to reach the
/// descriptor limit (`EMFILE`) and break other tests' sockets (feature `melt-tests-hold-under-host-load`).
/// Once its handler returns, a connection is closed, as a real server's would be.
#[derive(Clone, Default)]
pub struct ServerControl(Arc<Mutex<OpenConnections>>);

#[derive(Default)]
struct OpenConnections {
    next: u64,
    open: BTreeMap<u64, UnixStream>,
}

impl ServerControl {
    /// Close every connection now. The listener keeps accepting, so a client may dial again.
    pub fn drop_connections(&self) {
        let mut v = self.0.lock().unwrap_or_else(|p| p.into_inner());
        for (_, s) in std::mem::take(&mut v.open) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Keep a handle to `conn` while it is served. [`ServerControl::release`] with the returned key lets it go.
    fn hold(&self, conn: &UnixStream) -> Option<u64> {
        let c = conn.try_clone().ok()?;
        let mut v = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let id = v.next;
        v.next += 1;
        v.open.insert(id, c);
        Some(id)
    }

    /// Let go of the handle `hold` kept, once its connection is served.
    fn release(&self, id: Option<u64>) {
        if let Some(id) = id {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .open
                .remove(&id);
        }
    }

    /// How many connections are held now.
    pub fn open_connections(&self) -> usize {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).open.len()
    }
}

/// Serve `backend` on a unix socket in a background thread. Each connection is served on a thread of its own.
/// The token a client presents is not checked: the fixture has no authority.
pub fn serve(socket: &Path, backend: Arc<dyn Backend>) -> std::io::Result<()> {
    serve_controlled(socket, backend).map(|_| ())
}

/// [`serve`], with a handle that can drop the open connections.
pub fn serve_controlled(
    socket: &Path,
    backend: Arc<dyn Backend>,
) -> std::io::Result<ServerControl> {
    listen(socket, backend, Arc::new(|_| Box::new(|_| None)))
}

/// [`serve`], asking `check` about every request line first, so a test can put a token authority in
/// front of the fixture.
pub fn serve_checked(
    socket: &Path,
    backend: Arc<dyn Backend>,
    check: impl Fn(&UnixStream) -> LineCheck + Send + Sync + 'static,
) -> std::io::Result<()> {
    listen(socket, backend, Arc::new(check)).map(|_| ())
}

fn listen(
    socket: &Path,
    backend: Arc<dyn Backend>,
    checks: Checks,
) -> std::io::Result<ServerControl> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    let control = ServerControl::default();
    let held = control.clone();
    std::thread::Builder::new()
        .name("melt-job-fixture".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let id = held.hold(&conn);
                let b = backend.clone();
                let check = checks(&conn);
                let held = held.clone();
                std::thread::spawn(move || {
                    serve_connection(b, check, conn);
                    held.release(id);
                });
            }
        })?;
    Ok(control)
}
