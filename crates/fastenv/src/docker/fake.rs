// docker/fake.rs — an in-memory engine for the Docker adapter's own tests.
//
// It is a model of the parts of Docker the adapter depends on, with the faults
// the adapter must survive: an engine error, and a reply lost after the effect
// happened. It starts nothing and isolates nothing, so a run against it is
// fixture evidence (`EvidenceTier::Fixture`) about the adapter's decisions, and
// says nothing about Docker. The real engine is `DockerCli`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use super::engine::{ContainerState, CreateSpec, Engine, EngineError, EngineInfo, ExecResult};
use crate::backend::RequestId;

/// A fault queued for the next call of one engine operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeFault {
    /// The engine refuses. Nothing happens.
    Refuse(String),
    /// The effect happens and the reply is lost.
    LoseReply,
    /// The request is lost on the way. Nothing happens, and the caller cannot tell.
    LoseRequest,
}

#[derive(Default)]
struct Inner {
    containers: BTreeMap<String, ContainerState>,
    next: u64,
    faults: VecDeque<(String, FakeFault)>,
    execs: BTreeMap<String, usize>,
    calls: Vec<String>,
    exec_refused: Option<String>,
    missing_images: Vec<String>,
}

/// An in-memory engine. Clone the `Arc` to share it with a test.
#[derive(Default)]
pub struct FakeEngine {
    inner: Mutex<Inner>,
}

impl FakeEngine {
    pub fn new() -> Arc<FakeEngine> {
        Arc::new(FakeEngine::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Queue a fault for the next call of `op` (`create`, `start`, `stop`,
    /// `kill`, `exec`, `remove`).
    pub fn fault_next(&self, op: &str, f: FakeFault) {
        self.lock().faults.push_back((op.to_owned(), f));
    }

    /// Refuse every `exec`, as a policy proxy does.
    pub fn refuse_exec(&self, why: &str) {
        self.lock().exec_refused = Some(why.to_owned());
    }

    /// Treat `image` as absent from the engine.
    pub fn lack_image(&self, image: &str) {
        self.lock().missing_images.push(image.to_owned());
    }

    /// Put a container in the engine as another Docker user would. Returns its ID.
    pub fn plant(&self, labels: BTreeMap<String, String>, name: &str) -> String {
        let mut g = self.lock();
        let id = new_id(&mut g);
        g.containers.insert(
            id.clone(),
            ContainerState {
                id: id.clone(),
                name: name.to_owned(),
                labels,
                status: "created".into(),
                network_mode: "default".into(),
                ..ContainerState::default()
            },
        );
        id
    }

    /// The container exits on its own, as an application does.
    pub fn exit_container(&self, id: &str, code: i32) {
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.running = false;
            c.status = "exited".into();
            c.exit_code = Some(code);
        }
    }

    /// The container disappears from the engine without the adapter asking.
    pub fn vanish(&self, id: &str) {
        self.lock().containers.remove(id);
    }

    pub fn set_health(&self, id: &str, health: Option<&str>) {
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.health = health.map(str::to_owned);
        }
    }

    pub fn container(&self, id: &str) -> Option<ContainerState> {
        self.lock().containers.get(id).cloned()
    }

    pub fn all(&self) -> Vec<ContainerState> {
        self.lock().containers.values().cloned().collect()
    }

    /// How many times `exec` ran for this request.
    pub fn exec_count(&self, request: &RequestId) -> usize {
        self.lock()
            .execs
            .get(request.as_str())
            .copied()
            .unwrap_or(0)
    }

    /// Every call that reached the engine, in order.
    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }
}

fn new_id(g: &mut Inner) -> String {
    g.next += 1;
    format!("{:064x}", 0xfa4e_0000_0000_0000u64 + g.next)
}

/// Take the queued fault for `op`, if the next one is for it.
fn take(g: &mut Inner, op: &str) -> Option<FakeFault> {
    g.calls.push(op.to_owned());
    let at = g.faults.iter().position(|(o, _)| o == op)?;
    g.faults.remove(at).map(|(_, f)| f)
}

fn lost() -> EngineError {
    EngineError::Lost("the reply was lost".into())
}

impl Engine for FakeEngine {
    fn info(&self) -> Result<EngineInfo, EngineError> {
        Ok(EngineInfo {
            engine_version: "fake-1".into(),
            api_version: "0".into(),
            os: "linux".into(),
            arch: "fake".into(),
            cgroup_driver: None,
            cgroup_version: None,
            rootless: None,
        })
    }

    fn image_present(&self, image: &str) -> Result<bool, EngineError> {
        let mut g = self.lock();
        g.calls.push("image_present".into());
        Ok(!g.missing_images.iter().any(|i| i == image))
    }

    fn create(&self, spec: &CreateSpec) -> Result<String, EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "create");
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        let id = new_id(&mut g);
        let binds: Vec<String> = spec
            .mounts
            .iter()
            .map(|m| {
                let mode = if m.read_only { "ro" } else { "rw" };
                format!("{}:{}:{}", m.host_path, m.container_path, mode)
            })
            .collect();
        let bridge = spec.bridge || !spec.ports.is_empty();
        g.containers.insert(
            id.clone(),
            ContainerState {
                id: id.clone(),
                name: format!("fake-{}", &id[60..]),
                labels: spec.labels.clone(),
                status: "created".into(),
                network_mode: if bridge { "bridge" } else { "none" }.into(),
                memory_bytes: spec.memory_bytes.unwrap_or(0),
                nano_cpus: spec.cpus.map_or(0, |c| (c * 1e9) as u64),
                pids_limit: spec.pids.map_or(0, |p| p as i64),
                binds,
                ..ContainerState::default()
            },
        );
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(id),
        }
    }

    fn start(&self, id: &str) -> Result<(), EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "start");
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        let c = g
            .containers
            .get_mut(id)
            .ok_or_else(|| EngineError::Failed(format!("No such container: {id}")))?;
        c.running = true;
        c.started = true;
        c.status = "running".into();
        c.exit_code = None;
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(()),
        }
    }

    fn stop(&self, id: &str, _grace_secs: u64) -> Result<(), EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "stop");
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        let c = g
            .containers
            .get_mut(id)
            .ok_or_else(|| EngineError::Failed(format!("No such container: {id}")))?;
        if c.running {
            c.running = false;
            c.status = "exited".into();
            c.exit_code = Some(143);
        }
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(()),
        }
    }

    fn kill(&self, id: &str, signal: i32) -> Result<(), EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "kill");
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        let c = g
            .containers
            .get_mut(id)
            .ok_or_else(|| EngineError::Failed(format!("No such container: {id}")))?;
        if !c.running {
            return Err(EngineError::Failed(format!(
                "Container {id} is not running"
            )));
        }
        c.running = false;
        c.status = "exited".into();
        c.exit_code = Some(128 + signal);
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(()),
        }
    }

    fn exec(
        &self,
        id: &str,
        request: &RequestId,
        _argv: &[String],
    ) -> Result<ExecResult, EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "exec");
        if let Some(why) = g.exec_refused.clone() {
            return Ok(ExecResult {
                exit_code: 1,
                engine_error: Some(why),
            });
        }
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        let running = g.containers.get(id).is_some_and(|c| c.running);
        if !running {
            return Ok(ExecResult {
                exit_code: 1,
                engine_error: Some(format!("container {id} is not running")),
            });
        }
        *g.execs.entry(request.to_string()).or_default() += 1;
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(ExecResult {
                exit_code: 0,
                engine_error: None,
            }),
        }
    }

    fn inspect(&self, id: &str) -> Result<Option<ContainerState>, EngineError> {
        let mut g = self.lock();
        g.calls.push("inspect".into());
        Ok(g.containers.get(id).cloned())
    }

    fn list_by_label(&self, key: &str, value: &str) -> Result<Vec<ContainerState>, EngineError> {
        let mut g = self.lock();
        g.calls.push("list".into());
        Ok(g.containers
            .values()
            .filter(|c| c.labels.get(key).is_some_and(|v| v == value))
            .cloned()
            .collect())
    }

    fn list_all(&self) -> Result<Vec<ContainerState>, EngineError> {
        let mut g = self.lock();
        g.calls.push("list_all".into());
        Ok(g.containers.values().cloned().collect())
    }

    fn remove(&self, id: &str, force: bool) -> Result<(), EngineError> {
        let mut g = self.lock();
        let fault = take(&mut g, "remove");
        match &fault {
            Some(FakeFault::Refuse(m)) => return Err(EngineError::Failed(m.clone())),
            Some(FakeFault::LoseRequest) => return Err(lost()),
            _ => {}
        }
        if let Some(c) = g.containers.get(id) {
            if c.running && !force {
                return Err(EngineError::Failed(format!(
                    "cannot remove a running container {id}"
                )));
            }
        }
        g.containers.remove(id);
        match fault {
            Some(FakeFault::LoseReply) => Err(lost()),
            _ => Ok(()),
        }
    }

    fn logs(&self, id: &str, _tail: Option<usize>) -> Result<Vec<String>, EngineError> {
        let g = self.lock();
        if !g.containers.contains_key(id) {
            return Err(EngineError::Failed(format!("No such container: {id}")));
        }
        Ok(vec![
            "fake engine log line 1".into(),
            "fake engine log line 2".into(),
        ])
    }
}
