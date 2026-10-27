//! The conformance harness for the Docker backend (feature `docker`).
//!
//! It runs the shared suite against [`DockerBackend`] over an engine. With
//! [`EngineKind::Cli`] the engine is real Docker, and the evidence tier is
//! [`EvidenceTier::Docker`]. With [`EngineKind::Fake`] the engine is an
//! in-memory model, the subject is labeled `fixture`, and the run proves only
//! the adapter's decisions. A report never says more than its engine allows.
//!
//! Faults are the journal's own crash and torn-write faults followed by a reopen
//! of the adapter from disk. Containers keep running in the engine across that
//! reopen, as they do when the controller process dies. A lost reply is the
//! harness dropping the adapter's answer after the effect happened. The effect
//! count is taken at the adapter's engine boundary, per request ID.
//!
//! Nothing here is grant-tier proof. [`Report::validate`] rejects a Docker
//! subject that claims it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{
    ContainerFacts, EvidenceTier, FaultControl, Harness, HostInfo, Lookalike, ProviderKind,
    ProviderSignals, Subject, Workload,
};
use crate::backend::*;
use crate::docker::engine::{
    ContainerState, CreateSpec, Engine, EngineError, EngineInfo, ExecResult,
};
use crate::docker::fake::FakeEngine;
use crate::docker::{DockerBackend, DockerCli, DockerConfig, DockerDefeat, LABEL_OWNER};
use crate::journal::{fresh_uuid, Fault, FaultHook, Point};

/// Which engine the harness drives.
pub enum EngineKind {
    /// The `docker` command line client, honoring `DOCKER_HOST`.
    Cli,
    /// An in-memory model.
    Fake(Arc<FakeEngine>),
}

/// An engine that counts the execs that reach it, per request ID.
struct CountingEngine {
    inner: Arc<dyn Engine>,
    execs: Mutex<BTreeMap<String, usize>>,
}

impl Engine for CountingEngine {
    fn info(&self) -> Result<EngineInfo, EngineError> {
        self.inner.info()
    }
    fn image_present(&self, image: &str) -> Result<bool, EngineError> {
        self.inner.image_present(image)
    }
    fn create(&self, spec: &CreateSpec) -> Result<String, EngineError> {
        self.inner.create(spec)
    }
    fn start(&self, id: &str) -> Result<(), EngineError> {
        self.inner.start(id)
    }
    fn stop(&self, id: &str, grace_secs: u64) -> Result<(), EngineError> {
        self.inner.stop(id, grace_secs)
    }
    fn kill(&self, id: &str, signal: i32) -> Result<(), EngineError> {
        self.inner.kill(id, signal)
    }
    fn exec(
        &self,
        id: &str,
        request: &RequestId,
        argv: &[String],
    ) -> Result<ExecResult, EngineError> {
        *self
            .execs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(request.to_string())
            .or_default() += 1;
        self.inner.exec(id, request, argv)
    }
    fn inspect(&self, id: &str) -> Result<Option<ContainerState>, EngineError> {
        self.inner.inspect(id)
    }
    fn list_by_label(&self, key: &str, value: &str) -> Result<Vec<ContainerState>, EngineError> {
        self.inner.list_by_label(key, value)
    }
    fn list_all(&self) -> Result<Vec<ContainerState>, EngineError> {
        self.inner.list_all()
    }
    fn remove(&self, id: &str, force: bool) -> Result<(), EngineError> {
        self.inner.remove(id, force)
    }
    fn logs(&self, id: &str, tail: Option<usize>) -> Result<Vec<String>, EngineError> {
        self.inner.logs(id, tail)
    }
}

#[derive(Default)]
struct Plan {
    die: Option<(String, Point, Fault)>,
    lose_reply: bool,
}

struct HarnessAuthorizer {
    #[allow(dead_code)]
    allowed_repo: String,
}

impl crate::docker::ImageAuthorizer for HarnessAuthorizer {
    fn authorize_image(&self, image: &ImageRef) -> Result<(), String> {
        if image.repository.contains("unauthorized") || image.repository.contains("untrusted") {
            return Err(format!("image {:?} is not authorized", image.repository));
        }
        Ok(())
    }
}

pub struct DockerHarness {
    dir: tempfile::TempDir,
    counting: Arc<CountingEngine>,
    live: Mutex<Option<DockerBackend>>,
    plan: Arc<Mutex<Plan>>,
    max_events: Mutex<usize>,
    defeat: Option<DockerDefeat>,
    workload: Workload,
    exec_unavailable: Option<String>,
    real: bool,
    owner: String,
    info: EngineInfo,
    planted: Mutex<Vec<String>>,
}

impl DockerHarness {
    /// Open the adapter over the engine and probe whether a command can run in a
    /// service. A probe that cannot is recorded, and the cases that need it skip.
    pub fn new(kind: EngineKind, workload: Workload) -> Result<DockerHarness, String> {
        Self::build(kind, workload, None)
    }

    /// The same, with one bug put into the adapter so the suite can show it notices.
    pub fn defeated(
        kind: EngineKind,
        workload: Workload,
        defeat: DockerDefeat,
    ) -> Result<DockerHarness, String> {
        Self::build(kind, workload, Some(defeat))
    }

    fn build(
        kind: EngineKind,
        workload: Workload,
        defeat: Option<DockerDefeat>,
    ) -> Result<DockerHarness, String> {
        let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let dir = tempfile::Builder::new()
            .prefix("fastenv-docker-conformance-")
            .tempdir_in(base)
            .map_err(|e| e.to_string())?;
        let (inner, real): (Arc<dyn Engine>, bool) = match kind {
            EngineKind::Cli => (
                Arc::new(DockerCli::new("docker", dir.path().join("scratch"))),
                true,
            ),
            EngineKind::Fake(f) => (f, false),
        };
        let counting = Arc::new(CountingEngine {
            inner,
            execs: Mutex::new(BTreeMap::new()),
        });
        let exec_unavailable = probe_exec(&counting, &workload)?;
        let mut h = DockerHarness {
            dir,
            counting,
            live: Mutex::new(None),
            plan: Arc::new(Mutex::new(Plan::default())),
            max_events: Mutex::new(crate::journal::DEFAULT_MAX_EVENTS),
            defeat,
            workload,
            exec_unavailable,
            real,
            owner: String::new(),
            info: EngineInfo::default(),
            planted: Mutex::new(vec![]),
        };
        let (b, _) = h.open().map_err(|e| e.to_string())?;
        h.owner = b.owner().to_owned();
        h.info = b.engine_info().clone();
        *h.live.lock().unwrap() = Some(b);
        Ok(h)
    }

    fn open(&self) -> Result<(DockerBackend, crate::journal::Recovery), BackendError> {
        let mut cfg = DockerConfig::new(self.dir.path().join("adapter"));
        cfg.max_events = *self.max_events.lock().unwrap();
        cfg.defeat = self.defeat;
        cfg.authorizer = Some(Arc::new(HarnessAuthorizer {
            allowed_repo: self.workload.image.repository.clone(),
        }));
        let plan = self.plan.clone();
        let hook: FaultHook = Arc::new(move |kind, point, _attempt| {
            let mut p = plan.lock().unwrap();
            match &p.die {
                Some((k, pt, f)) if k == kind && *pt == point => {
                    let f = *f;
                    p.die = None;
                    f
                }
                _ => Fault::None,
            }
        });
        cfg.journal_fault = Some(hook);
        DockerBackend::open(cfg, self.counting.clone())
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&DockerBackend) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        let live = self.live.lock().unwrap();
        let b = live
            .as_ref()
            .ok_or_else(|| BackendError::Backend("the daemon is down".into()))?;
        f(b)
    }

    /// The engine facts the adapter read when it opened.
    pub fn engine_info(&self) -> &EngineInfo {
        &self.info
    }
}

/// Start a throwaway service and run a command in it. `Err` when the engine
/// cannot hold or start the workload at all, so no case can run. `Ok(Some)` when
/// it can, and refuses to run a command in it: the cases that need one skip.
fn probe_exec(e: &CountingEngine, w: &Workload) -> Result<Option<String>, String> {
    let image = format!("{}@{}", w.image.repository, w.image.digest);
    match e.image_present(&image) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "image {image} is not in the engine, so no service can start"
            ))
        }
        Err(err) => return Err(format!("the engine cannot be asked about {image}: {err}")),
    }
    let spec = CreateSpec {
        image,
        argv: w.service.clone(),
        env: BTreeMap::new(),
        labels: BTreeMap::from([("fastenv.probe".to_owned(), "1".to_owned())]),
        memory_bytes: None,
        cpus: None,
        pids: None,
        bridge: false,
        name: None,
        mounts: vec![],
        ports: vec![],
    };
    let id = e
        .create(&spec)
        .map_err(|err| format!("the engine cannot create a probe service: {err}"))?;
    let started = e.start(&id);
    let verdict = match started {
        Err(err) => Err(format!("the probe service did not start: {err}")),
        Ok(()) => {
            let req = RequestId::parse(&fresh_uuid().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            Ok(match e.exec(&id, &req, &w.exec) {
                Ok(ExecResult {
                    exit_code: 0,
                    engine_error: None,
                }) => None,
                Ok(ExecResult {
                    engine_error: Some(m),
                    ..
                }) => Some(format!(
                    "the engine refuses to run a command in a service: {m}"
                )),
                Ok(ExecResult { exit_code, .. }) => {
                    Some(format!("the probe command exited {exit_code}"))
                }
                Err(err) => Some(format!(
                    "the engine cannot run a command in a service: {err}"
                )),
            })
        }
    };
    let _ = e.remove(&id, true);
    // The probe's own exec must not count against any case.
    e.execs.lock().unwrap_or_else(|p| p.into_inner()).clear();
    verdict
}

impl Drop for DockerHarness {
    fn drop(&mut self) {
        // Remove what this run made and nothing else.
        let _ = self.live.lock().map(|mut l| *l = None);
        if !self.owner.is_empty() {
            if let Ok(list) = self.counting.list_by_label(LABEL_OWNER, &self.owner) {
                for c in list {
                    let _ = self.counting.remove(&c.id, true);
                }
            }
        }
        for id in self.planted.lock().map(|p| p.clone()).unwrap_or_default() {
            let _ = self.counting.remove(&id, true);
        }
    }
}

impl Backend for DockerHarness {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.with(|b| b.capabilities())
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        let op = self.with(|b| b.submit(env))?;
        if std::mem::take(&mut self.plan.lock().unwrap().lose_reply) {
            return Err(BackendError::Backend("the reply was lost".into()));
        }
        Ok(op)
    }

    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        self.with(|b| b.operation(session, request))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.with(|b| b.snapshot(scope))
    }

    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.with(|b| b.events(scope, after))
    }

    fn logs(&self, inc: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.with(|b| b.logs(inc, from))
    }
}

impl FaultControl for DockerHarness {
    fn effects(&self, request: &RequestId) -> usize {
        self.counting
            .execs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(request.as_str())
            .copied()
            .unwrap_or(0)
    }

    fn lose_next_reply(&self) {
        self.plan.lock().unwrap().lose_reply = true;
    }

    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        self.plan.lock().unwrap().die = Some((record_kind.to_owned(), point, fault));
    }

    fn restart(&self) -> Result<Vec<RequestId>, String> {
        {
            let mut p = self.plan.lock().unwrap();
            p.die = None;
            p.lose_reply = false;
        }
        let mut live = self.live.lock().unwrap();
        *live = None; // the old instance releases the journal lock first
        let (b, rec) = self.open().map_err(|e| e.to_string())?;
        *live = Some(b);
        Ok(rec.interrupted)
    }

    fn limit_event_retention(&self, max_events: usize) -> Result<(), String> {
        *self.max_events.lock().unwrap() = max_events;
        self.restart().map(|_| ())
    }
}

impl ProviderSignals for DockerHarness {
    fn facts(&self, inc: &IncarnationId) -> Result<Option<ContainerFacts>, String> {
        let s = self
            .with(|b| b.container_state(inc))
            .map_err(|e| e.to_string())?;
        Ok(s.map(|c| ContainerFacts {
            id: c.id,
            labels: c.labels,
            running: c.running,
            network_mode: c.network_mode,
            privileged: c.privileged,
            binds: c.binds,
            cap_add: c.cap_add,
            memory_bytes: c.memory_bytes,
            nano_cpus: c.nano_cpus,
            pids_limit: c.pids_limit,
        }))
    }

    fn adopted(&self) -> Vec<String> {
        self.with(|b| Ok(b.adopted_ids())).unwrap_or_default()
    }

    fn plant_lookalike(&self, inc: &IncarnationId, kind: Lookalike) -> Result<String, String> {
        let real = self
            .with(|b| b.container_state(inc))
            .map_err(|e| e.to_string())?
            .ok_or("no container is bound to plant a lookalike of")?;
        let suffix = &fresh_uuid().map_err(|e| e.to_string())?[..8];
        let (labels, name) = match kind {
            Lookalike::CopiedLabels => {
                // Only the controlled labels are copied. A policy proxy stamps its own
                // labels and refuses a caller that supplies them.
                let mut l: BTreeMap<String, String> = real
                    .labels
                    .iter()
                    .filter(|(k, _)| k.starts_with("fastenv."))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                l.insert(LABEL_OWNER.to_owned(), "another-docker-user".to_owned());
                (l, format!("copy-{suffix}"))
            }
            Lookalike::NameOnly => {
                let svc = real
                    .labels
                    .get("fastenv.service")
                    .cloned()
                    .unwrap_or_default();
                (BTreeMap::new(), format!("{svc}-{suffix}"))
            }
        };
        let id = self
            .counting
            .create(&CreateSpec {
                image: format!(
                    "{}@{}",
                    self.workload.image.repository, self.workload.image.digest
                ),
                argv: self.workload.service.clone(),
                env: BTreeMap::new(),
                labels,
                memory_bytes: None,
                cpus: None,
                pids: None,
                bridge: false,
                name: Some(name),
                mounts: vec![],
                ports: vec![],
            })
            .map_err(|e| e.to_string())?;
        self.planted.lock().unwrap().push(id.clone());
        Ok(id)
    }

    fn untouched(&self, id: &str) -> bool {
        matches!(self.counting.inspect(id), Ok(Some(c)) if !c.running && !c.started)
    }
}

impl Harness for DockerHarness {
    fn subject(&self) -> Subject {
        let (kind, tier, evidence) = if self.real {
            (ProviderKind::Docker, "docker", EvidenceTier::Docker)
        } else {
            (ProviderKind::Fixture, "fixture", EvidenceTier::Fixture)
        };
        Subject {
            provider: if self.real {
                "docker".into()
            } else {
                "docker-over-fake-engine".into()
            },
            kind,
            tier_label: tier.into(),
            evidence,
            backend_version: 1,
            protected: false,
            host: HostInfo::observe(),
        }
    }

    fn backend(&self) -> &dyn Backend {
        self
    }

    fn faults(&self) -> Option<&dyn FaultControl> {
        Some(self)
    }

    fn signals(&self) -> Option<&dyn ProviderSignals> {
        Some(self)
    }

    fn workload(&self) -> Workload {
        self.workload.clone()
    }

    fn exec_unavailable(&self) -> Option<String> {
        self.exec_unavailable.clone()
    }

    fn method(&self) -> Vec<String> {
        let mut m = if self.real {
            self.info.describe()
        } else {
            vec!["engine: an in-memory model; no container exists and nothing is isolated".into()]
        };
        m.push(format!(
            "image: {}@{}",
            self.workload.image.repository, self.workload.image.digest
        ));
        m.push("journal: the shipped fastenv::journal under a scratch directory; containers are bound by label and immutable ID".into());
        m.push("daemon death: the journal's crash and torn-write faults, then a reopen from disk; containers keep running in the engine; no operating system process is killed".into());
        m.push(
            "effect count: exec calls that reached the adapter's engine boundary, per request ID"
                .into(),
        );
        m.push("lost reply: the adapter's answer dropped after the effect happened".into());
        m.push("lookalikes: containers made through the engine outside the adapter, as another Docker user could".into());
        if let Some(why) = &self.exec_unavailable {
            m.push(format!("exec unavailable, dependent cases skipped: {why}"));
        }
        if let Some(d) = self.defeat {
            m.push(format!("DEFEAT RUN: {d:?}"));
        }
        m
    }
}
