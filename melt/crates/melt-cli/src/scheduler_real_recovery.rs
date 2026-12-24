//! Real-process recovery run of the scheduler (feature `melt-scheduler-real-recovery-run`).
//!
//! Evidence class: ADVISORY, developer host. Nothing here is protected evidence and nothing here ran on a
//! native container.
//!
//! What is real in these tests:
//! - The queue is the real `melt-queue` registry on a real Postgres (the host's test container), behind a real
//!   `WorkerApiServer` on mutual-TLS QUIC.
//! - The controller is a real OS process: this test binary re-executed with `MELT_RR_ROLE=controller`. It runs
//!   `wire` and `run_loop` over the real `Reservations` authority, the real `QuicQueueApi` and the real
//!   `NativeLauncher`. A restart is `SIGKILL` of that process and a new process over the same on-disk state.
//! - The service is a real OS process: the same binary re-executed with `MELT_RR_ROLE=worker`. It runs the real
//!   `melt_worker::Worker` over `QuicWorkerApi`. It holds no database credentials. A restart is a process that
//!   dies after a durable effect and a new process with a new incarnation.
//! - The provider is `ProcBackend`, a `fastenv::backend::Backend` that keeps a durable per-incarnation record on
//!   disk and starts and stops host processes. It lists every incarnation under a name as its own view.
//!
//! What is NOT real, and is unsupported here:
//! - No native container, cgroup, image or fastenv server ran. `ProcBackend` never reads the image. The
//!   installed `fastenv-ns` has no pinned root, so a native task image cannot start on this host.
//! - `ProcBackend` declares `incarnation_env` and hands `MELT_INCARNATION_ID` to the process at activation, as
//!   the launcher asks every replica spec to. The real version 1 server does not declare it, because its
//!   launcher passes no spec environment to a job (scheduler.md, "Delivering MELT_INCARNATION_ID to a native
//!   job"), so there the start is refused by name.
//! - The worker's certificate is issued and enrolled by the test (a stand-in for credential orchestration).
//! - The destination of the effect is a directory of files, a fixture for an external system.
//! - No protected runner, flowd or root-installed launcher was used.

use super::tests::{resources, tmp, wire_config, Dir, Pki};
use super::*;
use fastenv::backend::*;
use fastenv::quota::admission::{DomainConfig, Ledger, DOMAIN};
use fastenv::reservations::{DurableRecord, Liveness, Settings};
use melt_core::Redacted;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{ControllerBinding, WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{Identity, Trust};
use melt_runtime::scheduler_launcher::LauncherDefeat;
use melt_runtime::testpg::{shared, Scope as PgScope, DATABASE, USER};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::{Outcome, QuicWorkerApi, Shutdown, Task, Worker, WorkerConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU32;
use std::sync::Mutex;
use std::time::Instant;

const TENANT: &str = "tenant_a";
const AGENT: &str = "render";

// ---- processes ------------------------------------------------------------------------------------------------

/// The state letter and start time of a pid. The start time is what tells a reused pid from the process.
fn proc_start(pid: u32) -> Option<(char, String)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &s[s.rfind(')')? + 1..];
    let mut f = after.split_whitespace();
    let state = f.next()?.chars().next()?;
    let start = f.nth(18)?.to_owned();
    Some((state, start))
}

fn alive(pid: u32, start: &str) -> bool {
    matches!(proc_start(pid), Some((st, s)) if s == start && st != 'Z' && st != 'X')
}

fn pid_alive(pid: u32) -> bool {
    matches!(proc_start(pid), Some((st, _)) if st != 'Z' && st != 'X')
}

struct Flock(std::fs::File);
impl Flock {
    fn take(path: &Path) -> Flock {
        use std::os::fd::AsRawFd as _;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .unwrap();
        // SAFETY: flock on a file descriptor this process owns.
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
        Flock(f)
    }
}
impl Drop for Flock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        // SAFETY: as above.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn digest_uuid(parts: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let d = Sha256::digest(parts.as_bytes());
    let h: String = d[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

/// The libtest name of [`child_process_entry`], so a child runs only that function.
fn child_test_name() -> String {
    let m = module_path!();
    let rest = m.split_once("::").map(|x| x.1).unwrap_or(m);
    format!("{rest}::child_process_entry")
}

// ---- the process-backed provider ------------------------------------------------------------------------------

/// A provider that starts host processes and keeps its record on disk, so a restarted controller finds what the
/// last one started. It lists every incarnation under a name as its own view.
pub(super) struct ProcBackend {
    root: PathBuf,
    exe: PathBuf,
}

impl ProcBackend {
    pub(super) fn new(root: &Path) -> ProcBackend {
        for d in ["svc", "ops", "logs"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        ProcBackend {
            root: root.to_path_buf(),
            exe: std::env::current_exe().unwrap(),
        }
    }

    fn lock(&self) -> Flock {
        Flock::take(&self.root.join("lock"))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join("svc").join(format!("{name}.json"))
    }

    pub(super) fn read(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.path(name)).ok()?).ok()
    }

    fn write(&self, name: &str, v: &Value) {
        let tmp = self.root.join("svc").join(format!(".{name}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(v).unwrap()).unwrap();
        std::fs::rename(&tmp, self.path(name)).unwrap();
    }

    /// Every service name the provider holds.
    pub(super) fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.root.join("svc"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_suffix(".json")
                    .map(str::to_owned)
            })
            .filter(|n| !n.starts_with('.'))
            .collect();
        out.sort();
        out
    }

    /// `(incarnation, state, pid, alive)` of every incarnation of a service, in start order.
    pub(super) fn incarnations(&self, name: &str) -> Vec<(String, String, u32, bool)> {
        self.read(name)
            .map(|v| {
                v["incs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| {
                        let pid = i["pid"].as_u64().unwrap_or(0) as u32;
                        let live = i["state"] == "running"
                            && alive(pid, i["start"].as_str().unwrap_or(""));
                        (
                            i["id"].as_str().unwrap().to_owned(),
                            i["state"].as_str().unwrap().to_owned(),
                            pid,
                            live,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn all_incarnations(&self) -> Vec<(String, String, u32, bool)> {
        self.names()
            .iter()
            .flat_map(|n| self.incarnations(n))
            .collect()
    }

    fn spawn(&self, name: &str, inc: &str, env: &BTreeMap<String, String>) -> (u32, String) {
        let log = std::fs::File::create(self.root.join("logs").join(format!("{name}-{inc}.log")))
            .unwrap();
        let mut cmd = Command::new(&self.exe);
        cmd.args([
            "--exact",
            &child_test_name(),
            "--nocapture",
            "--test-threads=1",
        ])
        .envs(env)
        .env("MELT_RR_ROLE", "worker")
        .env("MELT_INCARNATION_ID", inc)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0);
        let child = cmd.spawn().expect("the child process starts");
        let pid = child.id();
        // A dead child is reaped by a waiter, so it is never a zombie while this process lives.
        std::thread::spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
        let start = (0..400)
            .find_map(|_| {
                proc_start(pid).map(|(_, s)| s).or_else(|| {
                    std::thread::sleep(Duration::from_millis(5));
                    None
                })
            })
            .expect("the child has a start time");
        (pid, start)
    }

    /// Start a process under `name` without the authority: no reservation, no binding, no credential.
    pub(super) fn start_outside_the_authority(
        &self,
        name: &str,
        extra: &BTreeMap<String, String>,
    ) -> (String, u32) {
        let _g = self.lock();
        let mut v = self.read(name).expect("the service exists");
        let mut env: BTreeMap<String, String> = serde_json::from_value(v["env"].clone()).unwrap();
        env.extend(extra.clone());
        let n = v["incs"].as_array().unwrap().len();
        let inc = digest_uuid(&format!("foreign:{name}:{n}:{:?}", Instant::now()));
        let (pid, start) = self.spawn(name, &inc, &env);
        v["incs"].as_array_mut().unwrap().push(json!({
            "id": inc, "state": "running", "pid": pid, "start": start, "foreign": true
        }));
        self.write(name, &v);
        (inc, pid)
    }

    fn kill_inc(&self, pid: u32, start: &str, grace: Duration) {
        if !alive(pid, start) {
            return;
        }
        // SAFETY: signalling a process this provider started, identified by pid and start time.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let end = Instant::now() + grace;
        while Instant::now() < end {
            if !alive(pid, start) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: as above.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        for _ in 0..300 {
            if !alive(pid, start) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn caps() -> Capabilities {
        Capabilities {
            provider: "melt-test-process".into(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            tiers: vec!["grant".into()],
            profiles: vec!["native-worker".into()],
            credential_modes: vec!["none".into()],
            operations: ["create", "prepare", "activate", "stop", "remove"]
                .map(String::from)
                .to_vec(),
            egress_endpoints: vec![],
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
}

impl DurableRecord for ProcBackend {
    fn current_generation(&self, _: &str, _: &Scope) -> Option<Generation> {
        // The generation is the deployment's and is known before any replica's service exists. The authority
        // asks about the worker type's scope, and a replica's service is named `<type>-r<n>`.
        Generation::new(1)
    }
    fn holds(&self, _: &str, _: &Scope, inc: &IncarnationId) -> bool {
        self.all_incarnations()
            .iter()
            .any(|i| i.0 == inc.to_string())
    }
    fn liveness(&self, _: &str, _: &Scope, inc: &IncarnationId) -> Liveness {
        match self
            .all_incarnations()
            .iter()
            .find(|i| i.0 == inc.to_string())
        {
            Some(i) if i.3 => Liveness::Live,
            Some(_) => Liveness::Gone,
            None => Liveness::Unknown,
        }
    }
}

impl Backend for ProcBackend {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(Self::caps())
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        Self::caps().admit(env)?;
        let _g = self.lock();
        let digest = env.body_digest();
        let op_path = self
            .root
            .join("ops")
            .join(format!("{}-{}.json", env.session, env.request));
        if let Ok(b) = std::fs::read(&op_path) {
            let prev: Value = serde_json::from_slice(&b).unwrap();
            assert_eq!(
                prev["digest"], digest,
                "a request id was reused with another body"
            );
            return Ok(Operation {
                request: env.request.clone(),
                digest,
                state: serde_json::from_value(prev["state"].clone()).unwrap(),
            });
        }
        let name = env.scope.service_id.to_string();
        let fail = |why: &str| OperationState::Failed {
            reason: why.to_owned(),
        };
        let mut v = self.read(&name);
        let state = match &env.body {
            Mutation::Create { spec } => match &v {
                Some(_) => fail("already-exists"),
                None => {
                    self.write(
                        &name,
                        &json!({"generation": 1, "env": spec.env, "incs": []}),
                    );
                    OperationState::Succeeded {
                        result: json!({"generation": 1}),
                    }
                }
            },
            Mutation::Prepare => match v.as_mut() {
                None => fail("no such service"),
                Some(sv)
                    if env.expected_generation.map(|g| g.get()) != sv["generation"].as_u64() =>
                {
                    fail("generation-conflict")
                }
                Some(sv) => {
                    let n = sv["incs"].as_array().unwrap().len();
                    let id =
                        digest_uuid(&format!("inc:{name}:{n}:{}:{}", env.session, env.request));
                    sv["incs"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"id": id, "state": "prepared"}));
                    self.write(&name, sv);
                    OperationState::Succeeded {
                        result: json!({"incarnation": id}),
                    }
                }
            },
            Mutation::Activate => {
                let want = env.incarnation.as_ref().unwrap().to_string();
                match v.as_mut() {
                    None => fail("no such service"),
                    Some(sv) => {
                        let senv: BTreeMap<String, String> =
                            serde_json::from_value(sv["env"].clone()).unwrap();
                        let slot = sv["incs"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|i| i["id"] == want);
                        match slot {
                            Some(i) if i["state"] == "prepared" => {
                                let (pid, start) = self.spawn(&name, &want, &senv);
                                i["state"] = json!("running");
                                i["pid"] = json!(pid);
                                i["start"] = json!(start);
                                self.write(&name, sv);
                                OperationState::Succeeded {
                                    result: json!({"incarnation": want}),
                                }
                            }
                            _ => fail("not prepared"),
                        }
                    }
                }
            }
            Mutation::Stop { grace_secs } => {
                let want = env.incarnation.as_ref().unwrap().to_string();
                match v.as_mut() {
                    None => fail("no such service"),
                    Some(sv) => {
                        let slot = sv["incs"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|i| i["id"] == want);
                        match slot {
                            Some(i)
                                if i["state"] == "running"
                                    && alive(
                                        i["pid"].as_u64().unwrap() as u32,
                                        i["start"].as_str().unwrap(),
                                    ) =>
                            {
                                self.kill_inc(
                                    i["pid"].as_u64().unwrap() as u32,
                                    i["start"].as_str().unwrap(),
                                    Duration::from_secs((*grace_secs).max(1)),
                                );
                                i["state"] = json!("exited");
                                self.write(&name, sv);
                                OperationState::Succeeded {
                                    result: json!({"incarnation": want}),
                                }
                            }
                            _ => fail("wrong-incarnation or not running"),
                        }
                    }
                }
            }
            Mutation::Remove => {
                let want = env.incarnation.as_ref().unwrap().to_string();
                match v.as_mut() {
                    None => fail("no such service"),
                    Some(sv) => {
                        let slot = sv["incs"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|i| i["id"] == want);
                        match slot {
                            Some(i) if i["state"] != "running" => {
                                i["state"] = json!("removed");
                                self.write(&name, sv);
                                OperationState::Succeeded { result: json!({}) }
                            }
                            _ => fail("cannot remove"),
                        }
                    }
                }
            }
            other => fail(&format!("melt-test-process does not run {}", other.op())),
        };
        std::fs::write(
            &op_path,
            serde_json::to_vec(&json!({"digest": digest, "state": state})).unwrap(),
        )
        .unwrap();
        Ok(Operation {
            request: env.request.clone(),
            digest,
            state,
        })
    }

    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        let b = std::fs::read(self.root.join("ops").join(format!("{s}-{r}.json")))
            .map_err(|_| BackendError::Refused(Refusal::new("request", "no record", None)))?;
        let prev: Value = serde_json::from_slice(&b).unwrap();
        Ok(Operation {
            request: r.clone(),
            digest: prev["digest"].as_str().unwrap().to_owned(),
            state: serde_json::from_value(prev["state"].clone()).unwrap(),
        })
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let mut services = Vec::new();
        if let Some(v) = self.read(scope.service_id.as_str()) {
            for i in v["incs"].as_array().unwrap() {
                let state = i["state"].as_str().unwrap();
                let pid = i["pid"].as_u64().unwrap_or(0) as u32;
                let lifecycle = match state {
                    "prepared" => Lifecycle::Prepared,
                    "removed" => continue,
                    "running" if alive(pid, i["start"].as_str().unwrap_or("")) => {
                        Lifecycle::Running
                    }
                    _ => Lifecycle::Exited,
                };
                services.push(ServiceView {
                    root_pid: None,
                    scope: scope.clone(),
                    generation: Generation::new(v["generation"].as_u64().unwrap()),
                    incarnation: IncarnationId::parse(i["id"].as_str().unwrap()).ok(),
                    lifecycle,
                    health: HealthState::Unobserved,
                    exit: None,
                    note: None,
                    disk: None,
                });
            }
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

// ---- the real child processes ---------------------------------------------------------------------------------

fn env_req(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"))
}

fn load_identity(pki: &Path, name: &str) -> Option<Identity> {
    Identity::from_pem(
        &std::fs::read(pki.join(format!("{name}.pem"))).ok()?,
        &std::fs::read(pki.join(format!("{name}.key"))).ok()?,
    )
    .ok()
}

fn line(path: &Path, s: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{s}").unwrap();
}

fn dest_dir() -> PathBuf {
    PathBuf::from(env_req("MELT_RR_DIR")).join("effects")
}

/// The destination of the effect. It deduplicates on the idempotency key unless the defeat run turns that off
/// with `MELT_RR_NO_DEDUP=1`.
fn apply_effect(t: &Task) {
    let d = dest_dir();
    std::fs::create_dir_all(&d).unwrap();
    let key = &t.idempotency_key;
    let who = format!("{key} fence={} pid={}", t.fence(), std::process::id());
    if std::env::var("MELT_RR_NO_DEDUP").as_deref() == Ok("1") {
        line(&d.join("applied.log"), &who);
        return;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(d.join(format!("key-{key}")))
    {
        Ok(mut f) => {
            writeln!(f, "{who}").unwrap();
            line(&d.join("applied.log"), &who);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => line(&d.join("dedup.log"), &who),
        Err(e) => panic!("destination: {e}"),
    }
}

fn run_worker() {
    let agent = env_req("MELT_AGENT_TYPE");
    let wid = env_req("MELT_WORKER_ID");
    let inc = env_req("MELT_INCARNATION_ID");
    let pki = PathBuf::from(env_req("MELT_RR_DIR")).join("pki");
    // Wait for the test to issue and enroll this incarnation's certificate.
    let cert = format!("w-{inc}");
    let end = Instant::now() + Duration::from_secs(150);
    while !pki.join(format!("{cert}.ready")).exists() {
        assert!(Instant::now() < end, "never enrolled");
        std::thread::sleep(Duration::from_millis(20));
    }
    let id = load_identity(&pki, &cert).expect("worker identity");
    let trust = Trust::from_ca_pem(&std::fs::read(pki.join("ca.pem")).unwrap()).unwrap();
    let api = QuicWorkerApi::connect(
        env_req("MELT_RR_API").parse().unwrap(),
        "localhost",
        &id,
        &trust,
        WorkerScope {
            tenant: TENANT.into(),
            agent_type: agent.clone(),
            worker_id: wid.clone(),
            incarnation: inc.clone(),
        },
    )
    .expect("worker connects");
    let crash_key = std::env::var("MELT_RR_CRASH_KEY").ok();
    let handler = move |t: &Task| -> Outcome {
        apply_effect(t);
        if let Some(k) = &crash_key {
            let marker = dest_dir().join(format!("crashed-{k}"));
            if &t.idempotency_key == k
                && std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                    .is_ok()
            {
                // The effect is durable and the completion is lost: the process dies before it reports.
                // SAFETY: killing this process.
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            }
        }
        Outcome::Done(b"ok".to_vec())
    };
    let cfg = WorkerConfig {
        agent_type: agent,
        worker_id: wid,
        max_concurrent: 1,
        claim_secs: 3,
        drain_secs: 2,
        poll_ms: 100,
        incarnation: Some(inc),
        report_ms: 200,
    };
    let _ = Worker::new(cfg, Arc::new(api), Arc::new(handler)).run(&Shutdown::new());
}

fn run_controller() {
    let base = PathBuf::from(env_req("MELT_RR_DIR"));
    let pki = base.join("pki");
    let log = base.join(format!("controller-{}.log", std::process::id()));
    let id = load_identity(&pki, "controller").expect("controller identity");
    let trust = Trust::from_ca_pem(&std::fs::read(pki.join("ca.pem")).unwrap()).unwrap();
    let client = QuicControllerClient::connect(
        env_req("MELT_RR_API").parse().unwrap(),
        "localhost",
        &id,
        &trust,
        TENANT,
    )
    .expect("controller connects");
    let backend = Arc::new(ProcBackend::new(&base.join("provider")));
    let config = DomainConfig {
        capacity: resources(true),
        control_plane: resources(false),
        headroom: resources(false),
    };
    let ledger = Ledger::open(&base.join("admission"), config).unwrap();
    // A restarted controller reopens the stored ledger, so the grant exists already.
    let _ = ledger.add_grant(DOMAIN, "grant-root", config.work_budget().unwrap());
    let settings = Settings {
        grant_node: "grant-root".into(),
        grant_limits: resources(true),
        lease_ms: 20_000,
        renew_ms: 5_000,
        worker_max: [(AGENT.to_owned(), 2)].into_iter().collect(),
    };
    let (authority, _) = Reservations::open(
        &base.join("controllers"),
        Arc::new(ledger),
        Arc::clone(&backend) as Arc<dyn DurableRecord>,
        Arc::new(fastenv::journal::SystemClock),
        settings,
    )
    .unwrap();
    let min: u64 = std::env::var("MELT_RR_MIN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut cfg = wire_config(
        melt_runtime::native::select(Some("fastenv"), Some("grant")).unwrap(),
        &base,
    );
    cfg.scale = {
        let mut s = ScaleConfig::new(AGENT, min, 2);
        s.reconcile_interval_ms = 100;
        s.renew_every_ms = 200;
        s.idle_after_ms = 600_000;
        s.stale_after_ms = 30_000;
        s.drain_grace_ms = 5_000;
        s.budgets.launch_ms = 5_000;
        s.budgets.ready_ms = 30_000;
        s
    };
    cfg.orphans = if std::env::var("MELT_RR_ORPHANS").as_deref() == Ok("stop") {
        OrphanPolicy::Stop
    } else {
        OrphanPolicy::Report
    };
    // Each controller process has its own session, as a restarted controller would.
    cfg.session = digest_uuid(&format!("session:{}", std::process::id()));
    let mut wired = wire(
        cfg,
        Arc::new(authority),
        backend,
        client,
        Arc::new(fastenv::journal::SystemClock),
        // This harness issues and enrolls each incarnation's certificate itself (see the module header).
        None,
    )
    .expect("the scheduler is wired");
    if std::env::var("MELT_RR_DEFEAT").as_deref() == Ok("first-view") {
        wired.launcher.set_defeat(LauncherDefeat::FirstViewOnly);
    }
    line(&log, &format!("controller pid={} up", std::process::id()));
    let stop = AtomicBool::new(false);
    let mut last = String::new();
    run_loop(&mut wired, &stop, |r, findings| {
        let mut parts = Vec::new();
        if let Some(e) = r.epoch {
            parts.push(format!("epoch={e}"));
        }
        for (k, v) in [
            ("started", &r.started),
            ("ready", &r.ready),
            ("draining", &r.draining),
            ("stopped", &r.stopped),
            ("released", &r.released),
            ("failed", &r.failed),
        ] {
            if !v.is_empty() {
                parts.push(format!("{k}={v:?}"));
            }
        }
        if r.standby {
            parts.push("standby".into());
        }
        if r.fenced {
            parts.push("fenced".into());
        }
        parts.push(format!("held={}", r.held));
        for o in &r.observations {
            parts.push(format!("obs=[{o}]"));
        }
        parts.push(format!("orphan_pass_findings={}", findings.len()));
        for f in findings {
            parts.push(format!("finding={f:?}"));
        }
        let s = parts.join(" ");
        if s != last {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() % 1_000_000)
                .unwrap_or(0);
            line(&log, &format!("t={ms} {s}"));
            last = s;
        }
    });
}

/// Runs only when the orchestrating test re-executes this binary with `MELT_RR_ROLE`. In an ordinary run it
/// returns at once. It is a process entry point and tests nothing.
#[test]
fn child_process_entry() {
    match std::env::var("MELT_RR_ROLE").as_deref() {
        Ok("controller") => run_controller(),
        Ok("worker") => run_worker(),
        _ => {}
    }
}

// ---- the orchestrating tests ----------------------------------------------------------------------------------

fn opts(pg: &PgScope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out after {secs}s waiting for: {what}");
}

fn real_pg() -> Option<PgScope> {
    match std::panic::catch_unwind(|| shared().scope()) {
        Ok(s) => Some(s),
        Err(_) if std::env::var("MELT_REQUIRE_REAL_QUEUE").as_deref() == Ok("1") => {
            panic!("the Postgres harness is required and not usable")
        }
        Err(_) => {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), "the Postgres harness cannot start here, so the real-process recovery run did not happen");
            None
        }
    }
}

struct Rig {
    pg: PgScope,
    queue: Arc<Queue>,
    base: PathBuf,
    _server: WorkerApiServer,
    addr: std::net::SocketAddr,
    backend: ProcBackend,
    stop: Arc<AtomicBool>,
    helpers: Vec<std::thread::JoinHandle<()>>,
    controllers: AtomicU32,
    started: Mutex<Vec<u32>>,
    _dir: Option<Dir>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // Every process this rig started dies first, so nothing outlives the test or its directory.
        self.stop.store(true, Ordering::SeqCst);
        for pid in self.started.lock().unwrap().iter() {
            if pid_alive(*pid) {
                // SAFETY: a controller this rig started.
                unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
            }
        }
        for (_, _, pid, live) in self.backend.all_incarnations() {
            if live {
                // SAFETY: a process this rig's provider started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
        for h in self.helpers.drain(..) {
            let _ = h.join();
        }
        // MELT_RR_KEEP=1 keeps the run directory (logs, provider records) for a post-mortem.
        if std::env::var("MELT_RR_KEEP").as_deref() == Ok("1") {
            std::mem::forget(self._dir.take());
        }
    }
}

impl Rig {
    fn new() -> Option<Rig> {
        let pg = real_pg()?;
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let admin_app = || {
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
        };
        apply(&mut admin_app()).unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        melt_queue::views::create_type_view(&mut admin_app(), AGENT, &pg.name("app_rw")).unwrap();
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            8,
        )));
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                2,
            ),
            Arc::new(melt_cred::kms::Kms::new(vec![(1, [1u8; 32])]).unwrap()),
        ));
        let handler = WorkerApiHandler::new(Arc::clone(&queue));

        let dir = tmp("melt-real-recovery");
        let base = dir.0.clone();
        let pki_out = base.join("pki");
        std::fs::create_dir_all(&pki_out).unwrap();
        let pki = Arc::new(Pki::new());
        std::fs::copy(pki.dir.0.join("ca.pem"), pki_out.join("ca.pem")).unwrap();
        let (server_id, ctrl_id) = (pki.issue("api"), pki.issue("controller"));
        for ext in ["key", "pem"] {
            std::fs::copy(
                pki.dir.0.join(format!("controller.{ext}")),
                pki_out.join(format!("controller.{ext}")),
            )
            .unwrap();
        }
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &server_id,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        handler.enroll_controller(
            ctrl_id.fingerprint(),
            ControllerBinding {
                tenant: TENANT.into(),
            },
        );
        let addr = server.local_addr();
        let backend = ProcBackend::new(&base.join("provider"));
        let stop = Arc::new(AtomicBool::new(false));
        let mut helpers = Vec::new();

        // Credential stand-in: for every incarnation the authority path activated, issue a certificate, enroll
        // its fingerprint to the exact (worker, incarnation), then publish it. A process started outside the
        // authority is given nothing. The real orchestration is a separate feature.
        {
            let (stop, pki, handler, out) = (
                Arc::clone(&stop),
                Arc::clone(&pki),
                Arc::clone(&handler),
                pki_out.clone(),
            );
            let be = ProcBackend::new(&base.join("provider"));
            helpers.push(std::thread::spawn(move || {
                let mut done = std::collections::BTreeSet::new();
                while !stop.load(Ordering::SeqCst) {
                    for name in be.names() {
                        let Some(v) = be.read(&name) else { continue };
                        for i in v["incs"].as_array().unwrap() {
                            let id = i["id"].as_str().unwrap();
                            if i["state"] != "running" || i["foreign"] == true || done.contains(id)
                            {
                                continue;
                            }
                            let Some(wid) = v["env"]["MELT_WORKER_ID"].as_str() else {
                                continue;
                            };
                            let cert = format!("w-{id}");
                            let ident = pki.issue(&cert);
                            handler.enroll_worker(
                                ident.fingerprint(),
                                WorkerBinding {
                                    tenant: TENANT.into(),
                                    agent_type: AGENT.into(),
                                    worker_id: wid.to_owned(),
                                    incarnation: id.to_owned(),
                                },
                            );
                            for ext in ["key", "pem"] {
                                std::fs::copy(
                                    pki.dir.0.join(format!("{cert}.{ext}")),
                                    out.join(format!("{cert}.{ext}")),
                                )
                                .unwrap();
                            }
                            std::fs::write(out.join(format!("{cert}.ready")), b"").unwrap();
                            done.insert(id.to_owned());
                        }
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
            }));
        }
        // The API process sweeps expired claims.
        {
            let (stop, q, a) = (Arc::clone(&stop), Arc::clone(&queue), Arc::clone(&audit));
            helpers.push(std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let _ = q.sweep(&a);
                    std::thread::sleep(Duration::from_millis(300));
                }
            }));
        }
        Some(Rig {
            pg,
            queue,
            base,
            _server: server,
            addr,
            backend,
            stop,
            helpers,
            controllers: AtomicU32::new(0),
            started: Mutex::new(Vec::new()),
            _dir: Some(dir),
        })
    }

    /// Start a controller process. Returns its pid and its log.
    fn start_controller(&self, extra: &[(&str, &str)]) -> (u32, PathBuf) {
        let n = self.controllers.fetch_add(1, Ordering::SeqCst);
        let out =
            |ext: &str| std::fs::File::create(self.base.join(format!("ctl-{n}.{ext}"))).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            &child_test_name(),
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MELT_RR_ROLE", "controller")
        .env("MELT_RR_DIR", &self.base)
        .env("MELT_RR_API", self.addr.to_string())
        .envs(extra.iter().copied())
        .stdin(Stdio::null())
        .stdout(out("out"))
        .stderr(out("err"))
        .process_group(0);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        self.started.lock().unwrap().push(pid);
        std::thread::spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
        (pid, self.base.join(format!("controller-{pid}.log")))
    }

    fn kill9(&self, pid: u32) {
        // SAFETY: a process this rig started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        wait_for("the killed process is gone", 10, || !pid_alive(pid));
    }

    fn task_state(&self, key: &str) -> Option<(String, String)> {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap();
        let r = c
            .query(
                "select status, attempts::text from task_queue where idempotency_key = $1",
                &[Some(key)],
            )
            .unwrap();
        r.rows
            .first()
            .map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap()))
    }

    fn enqueue(&self, key: &str) {
        self.queue
            .enqueue(&NewTask::new(
                AGENT,
                "run_step",
                &json!({"item_id": key}),
                key,
            ))
            .unwrap();
    }

    fn effects(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.base.join("effects").join(file))
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Keys the destination applied more than once. Empty means no duplicate effect.
    fn violations(&self) -> Vec<String> {
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for l in self.effects("applied.log") {
            *seen
                .entry(l.split(' ').next().unwrap().to_owned())
                .or_default() += 1;
        }
        seen.into_iter()
            .filter(|(_, n)| *n > 1)
            .map(|(k, _)| k)
            .collect()
    }

    fn live_workers(&self) -> Vec<(String, String, u32)> {
        let mut out = Vec::new();
        for n in self.backend.names() {
            for (id, _, pid, live) in self.backend.incarnations(&n) {
                if live {
                    out.push((n.clone(), id, pid));
                }
            }
        }
        out
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn epoch_of(log: &str) -> Option<u64> {
    log.lines()
        .filter_map(|l| l.split(' ').find_map(|p| p.strip_prefix("epoch=")))
        .filter_map(|e| e.parse().ok())
        .max()
}

struct Lost {
    first_inc: String,
    second_inc: String,
    first_epoch: u64,
    second_epoch: u64,
    applied: Vec<String>,
    dedup: Vec<String>,
    violations: Vec<String>,
    attempts: String,
}

/// Lose the completion after a durable effect, then restart both the controller and the service.
fn lost_completion_with_both_restarted(dedupe: bool) -> Option<Lost> {
    let rig = Rig::new()?;
    let key = "lost-1";
    rig.enqueue(key);
    let mut env = vec![("MELT_RR_CRASH_KEY", key), ("MELT_RR_MIN", "0")];
    if !dedupe {
        env.push(("MELT_RR_NO_DEDUP", "1"));
    }
    let (c1, log1) = rig.start_controller(&env);
    // The first service process starts, applies the effect, and dies before it reports completion.
    wait_for("the effect is applied", 120, || {
        !rig.effects("applied.log").is_empty()
    });
    wait_for("the first service process is dead", 30, || {
        !rig.backend.all_incarnations().is_empty()
            && rig.backend.all_incarnations().iter().all(|i| !i.3)
    });
    let first = rig.backend.all_incarnations()[0].0.clone();
    // The controller reports one pass, so its epoch is known. Then it dies too, with the completion unreported.
    wait_for("the first controller reports a pass", 90, || {
        epoch_of(&read(&log1)).is_some()
    });
    rig.kill9(c1);
    let first_epoch = epoch_of(&read(&log1)).expect("the first controller held an epoch");
    assert_ne!(
        rig.task_state(key).map(|t| t.0).as_deref(),
        Some("completed"),
        "the completion was lost"
    );
    // A new controller process adopts the authority's records, replaces the dead replica, and the sweep hands
    // the task to a new service process.
    let (_c2, log2) = rig.start_controller(&env);
    wait_for(
        "the task is completed by a new service process",
        150,
        || rig.task_state(key).map(|t| t.0).as_deref() == Some("completed"),
    );
    let second = rig
        .backend
        .all_incarnations()
        .into_iter()
        .map(|i| i.0)
        .find(|i| *i != first)
        .expect("a new incarnation ran the retry");
    let second_epoch = epoch_of(&read(&log2)).expect("the second controller held an epoch");
    Some(Lost {
        first_inc: first,
        second_inc: second,
        first_epoch,
        second_epoch,
        applied: rig.effects("applied.log"),
        dedup: rig.effects("dedup.log"),
        violations: rig.violations(),
        attempts: rig.task_state(key).unwrap().1,
    })
}

#[test]
fn a_lost_completion_after_a_durable_effect_survives_a_controller_and_service_restart_on_real_processes(
) {
    let Some(l) = lost_completion_with_both_restarted(true) else {
        return;
    };
    assert_ne!(
        l.first_inc, l.second_inc,
        "the retry ran in a new incarnation"
    );
    assert!(
        l.second_epoch > l.first_epoch,
        "the successor holds a later epoch: {} then {}",
        l.first_epoch,
        l.second_epoch
    );
    assert_eq!(
        l.applied.len(),
        1,
        "the effect applied once: {:?}",
        l.applied
    );
    assert!(
        !l.dedup.is_empty(),
        "the retry reached the destination and was deduplicated"
    );
    assert!(l.violations.is_empty(), "{:?}", l.violations);
    assert_eq!(l.attempts, "2", "the queue ran the task twice");
}

#[test]
fn defeat_run_without_destination_deduplication_the_repeat_is_applied_and_detected_on_the_real_path(
) {
    let Some(l) = lost_completion_with_both_restarted(false) else {
        return;
    };
    assert_eq!(l.applied.len(), 2, "the effect repeated: {:?}", l.applied);
    assert_eq!(
        l.violations,
        vec!["lost-1".to_owned()],
        "the repeat is detected"
    );
    assert!(l.dedup.is_empty());
}

struct Orphan {
    findings: Vec<String>,
    foreign: String,
    foreign_alive: bool,
    bound_alive: bool,
    started_again: bool,
}

/// A replica bound by the authority, then a process the authority never bound under its name, then a controller
/// restart. The successor must find it.
fn orphan_beside_a_bound_replica(
    policy: &str,
    defeat: &str,
    wait_for_finding: &str,
) -> Option<Orphan> {
    let rig = Rig::new()?;
    let mut env = vec![("MELT_RR_MIN", "1"), ("MELT_RR_ORPHANS", policy)];
    if !defeat.is_empty() {
        env.push(("MELT_RR_DEFEAT", defeat));
    }
    let (c1, log1) = rig.start_controller(&env);
    wait_for("one replica is ready", 120, || {
        read(&log1).contains("ready=[")
    });
    let (name, bound, bound_pid) = {
        let w = rig.live_workers();
        assert_eq!(w.len(), 1, "{w:?}");
        w[0].clone()
    };
    let (foreign, foreign_pid) = rig.backend.start_outside_the_authority(
        &name,
        &BTreeMap::from([
            ("MELT_RR_DIR".to_owned(), rig.base.display().to_string()),
            ("MELT_RR_API".to_owned(), rig.addr.to_string()),
        ]),
    );
    assert_ne!(foreign, bound);
    // The controller dies and a new process takes over, so a successor finds the orphan.
    rig.kill9(c1);
    let (_c2, log2) = rig.start_controller(&env);
    let end = Instant::now() + Duration::from_secs(if defeat.is_empty() { 90 } else { 10 });
    let seen = loop {
        let l = read(&log2);
        if l.contains(wait_for_finding) || Instant::now() > end {
            break l;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Some(Orphan {
        findings: seen
            .lines()
            .filter(|l| l.contains("finding="))
            .map(str::to_owned)
            .collect(),
        foreign,
        foreign_alive: pid_alive(foreign_pid),
        bound_alive: pid_alive(bound_pid),
        started_again: seen.contains("started=["),
    })
}

#[test]
fn a_process_outside_the_authority_under_a_bound_replicas_name_is_reported_by_a_successor_controller(
) {
    let Some(o) = orphan_beside_a_bound_replica("report", "", "Reported") else {
        return;
    };
    assert!(
        o.findings
            .iter()
            .any(|l| l.contains("Reported") && l.contains(&o.foreign)),
        "{:?}",
        o.findings
    );
    assert!(o.foreign_alive, "report leaves the orphan running");
    assert!(
        o.bound_alive && !o.started_again,
        "the bound replica is untouched"
    );
}

#[test]
fn a_process_outside_the_authority_under_a_bound_replicas_name_is_stopped_by_exact_incarnation_under_the_stop_policy(
) {
    let Some(o) = orphan_beside_a_bound_replica("stop", "", "Stopped") else {
        return;
    };
    assert!(
        o.findings
            .iter()
            .any(|l| l.contains("Stopped") && l.contains(&o.foreign)),
        "{:?}",
        o.findings
    );
    assert!(!o.foreign_alive, "the orphan is gone");
    assert!(
        o.bound_alive && !o.started_again,
        "the bound replica still runs, nothing replaced it"
    );
}

#[test]
fn defeat_run_reading_only_the_first_view_the_orphan_is_ignored_on_the_real_path() {
    let Some(o) = orphan_beside_a_bound_replica("stop", "first-view", "Stopped") else {
        return;
    };
    assert!(
        !o.findings.iter().any(|l| l.contains(&o.foreign)),
        "the first-view reader never sees the orphan: {:?}",
        o.findings
    );
    assert!(o.foreign_alive, "so the orphan runs on, ignored");
}
