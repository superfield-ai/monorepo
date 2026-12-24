// docker/mod.rs — the optional Docker backend (feature `docker`, off by default).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Docker backend, as implemented")
//   - docs/technical/runtime-architecture/05-providers.md ("Capability matrix")
//   - crates/fastenv/docs/prd.md (section 0: the `trusted` tier is rejected; this
//     backend is the supported alternative on a host without the fastenv grant)
//
// What this is. A `fastenv::Backend` that drives the `docker` client. A caller
// selects it explicitly. It is never a fallback, and nothing in fastenv or Melt
// picks it when the native backend refuses.
//
// What this is not. A Docker container shares the host kernel behind a daemon
// that is root-equivalent. This backend adds no isolation to that, and it never
// reports a grant-tier property. Its tier name in `Capabilities` is the contract's
// one admission name. The conformance report labels its evidence `docker`, and
// `Report::validate` rejects any claim of grant proof for it. Anyone with
// authority over the Docker daemon is outside this backend's boundary.
//
// How it keeps the contract (the rules of backend.rs):
//   - Intent is journaled (`journal.rs`) before any engine call, and the result
//     before the reply. A restart turns an unfinished operation into `unknown`.
//   - A container is bound to its incarnation by its immutable engine ID, held in
//     the prepare operation's durable result, and by controlled labels. A name is
//     never authority. A container with a matching name or copied labels but a
//     different owner or a different ID is not adopted and is never touched.
//   - After a restart, or when a reply is lost, the backend reconciles by label and
//     immutable ID. A `prepare`, `activate`, `stop`, `remove`, `create` or `replace`
//     whose effect the engine can prove is resolved with an audit record. A
//     `signal` or an `exec` is never resolved and never retried: it stays `unknown`.
//   - What it cannot enforce it refuses by name before any side effect: pre-exec
//     CCSD binding, delegated socket identity, warm forks, a disk bound, a
//     wall-clock deadline, and any egress endpoint (collector-only egress in
//     particular). A container has no network (`--network none`) unless the spec
//     declares ingress, which this backend admits itself, only as a
//     `127.0.0.1:host:container` publish, and nothing else
//     (`network_admission: provider`, `parse_ingress_entry`).

pub mod engine;
pub mod fake;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::backend::*;
use crate::journal::{
    cgroup_name, spec_digest, Begin, Clock, EventPage, FaultHook, Journal, JournalError,
    OperationDetail, Options, Outcome, ProcessIdentity, Recovery, ResolveOutcome, Ticket,
};
pub use engine::{
    ContainerState, CreateSpec, DockerCli, Engine, EngineError, EngineInfo, ExecResult,
};

/// The provider name in `Capabilities`.
pub const PROVIDER: &str = "docker";
/// The one principal this backend journals under. It is the controller's own
/// identity, not a tenant: the Docker adapter is a trusted controller client.
pub const PRINCIPAL: &str = "docker-controller";
/// The reserved cgroup root recorded in the journal. Docker owns the cgroups.
const JOURNAL_ROOT: &str = "docker-engine";

pub const LABEL_OWNER: &str = "fastenv.owner";
pub const LABEL_REQUEST: &str = "fastenv.request";
pub const LABEL_INCARNATION: &str = "fastenv.incarnation";
pub const LABEL_DEPLOYMENT: &str = "fastenv.deployment";
pub const LABEL_SERVICE: &str = "fastenv.service";
pub const LABEL_GENERATION: &str = "fastenv.generation";
pub const LABEL_SPEC: &str = "fastenv.spec";

/// A bug to put into the adapter so the conformance suite can show it notices.
/// Nothing but a defeat run sets one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerDefeat {
    /// Adopt a container by its incarnation label or its name alone, with no
    /// owner and no immutable ID check.
    AdoptByName,
    /// Offer a `collector` egress endpoint and put the container on Docker's
    /// ordinary bridge, as if bridge membership restricted traffic to a collector.
    BridgeAsCollectorPolicy,
    /// Count an unapproved or refused mount as supported instead of rejecting it.
    RefusedMountAsSupported,
}

/// Image admission authorizer wired to the backend.
pub trait ImageAuthorizer: Send + Sync {
    fn authorize_image(&self, image: &ImageRef) -> Result<(), String>;
}

/// An exact allow-list of approved `repository@digest` pairs. A name, a prefix or a
/// substring of a repository never admits an image, and an empty list admits nothing.
#[derive(Debug, Clone, Default)]
pub struct ApprovedImages {
    approved: std::collections::BTreeSet<(String, String)>,
}

impl ApprovedImages {
    pub fn new<I: IntoIterator<Item = ImageRef>>(images: I) -> Self {
        ApprovedImages {
            approved: images
                .into_iter()
                .map(|i| (i.repository, i.digest))
                .collect(),
        }
    }
}

impl ImageAuthorizer for ApprovedImages {
    fn authorize_image(&self, image: &ImageRef) -> Result<(), String> {
        if self
            .approved
            .contains(&(image.repository.clone(), image.digest.clone()))
        {
            Ok(())
        } else {
            Err(format!(
                "{}@{} is not on the approved image list",
                image.repository, image.digest
            ))
        }
    }
}

pub struct DockerConfig {
    /// The adapter's private directory: the journal, the specs and the owner ID.
    pub root: PathBuf,
    pub max_events: usize,
    pub clock: Option<Arc<dyn Clock>>,
    /// A journal fault hook, for the conformance harness.
    pub journal_fault: Option<FaultHook>,
    pub defeat: Option<DockerDefeat>,
    pub authorizer: Option<Arc<dyn ImageAuthorizer>>,
}

impl DockerConfig {
    pub fn new(root: impl Into<PathBuf>) -> DockerConfig {
        DockerConfig {
            root: root.into(),
            max_events: crate::journal::DEFAULT_MAX_EVENTS,
            clock: None,
            journal_fault: None,
            defeat: None,
            authorizer: None,
        }
    }
}

/// What a reconciliation did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdoptReport {
    /// Container IDs bound to an incarnation.
    pub adopted: Vec<String>,
    /// Containers seen and left alone, with the reason.
    pub unadopted: Vec<(String, String)>,
    /// Operations resolved from the engine's state, with the note recorded.
    pub resolved: Vec<(RequestId, String)>,
}

#[derive(Default)]
struct Live {
    /// Incarnation to its container's immutable ID.
    containers: BTreeMap<String, String>,
    last: AdoptReport,
}

pub struct DockerBackend {
    cfg_defeat: Option<DockerDefeat>,
    root: PathBuf,
    owner: String,
    engine: Arc<dyn Engine>,
    info: EngineInfo,
    journal: Journal,
    volumes: Arc<crate::quota::volume::Volumes>,
    authorizer: Option<Arc<dyn ImageAuthorizer>>,
    live: Mutex<Live>,
}

fn map(e: JournalError) -> BackendError {
    match e.refusal() {
        Some(r) => BackendError::Refused(r),
        None => match e {
            JournalError::SessionExpired => BackendError::SessionExpired,
            JournalError::Crashed => BackendError::Backend("the daemon died".into()),
            other => BackendError::Backend(other.to_string()),
        },
    }
}

fn engine_err(e: EngineError) -> BackendError {
    BackendError::Backend(format!("the container engine: {e}"))
}

fn read_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_owned())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "boot-unknown".into())
}

fn owner_id(root: &Path) -> std::io::Result<String> {
    let p = root.join("owner");
    if let Ok(s) = std::fs::read_to_string(&p) {
        let s = s.trim().to_owned();
        if !s.is_empty() {
            return Ok(s);
        }
    }
    let id = crate::journal::fresh_uuid()?;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&p)?
        .write_all(id.as_bytes())?;
    Ok(id)
}

impl DockerBackend {
    /// Open the adapter over `engine`. Replays the journal, then reconciles the
    /// journal with the engine by label and immutable ID. Returns what the
    /// journal found: the requests an earlier death left unfinished.
    pub fn open(
        cfg: DockerConfig,
        engine: Arc<dyn Engine>,
    ) -> Result<(DockerBackend, Recovery), BackendError> {
        std::fs::create_dir_all(cfg.root.join("specs"))
            .map_err(|e| BackendError::Backend(format!("adapter directory: {e}")))?;
        let owner = owner_id(&cfg.root)
            .map_err(|e| BackendError::Backend(format!("owner identity: {e}")))?;
        let info = engine.info().map_err(engine_err)?;
        let mut o = Options::new(&read_boot_id(), JOURNAL_ROOT);
        o.max_events = cfg.max_events;
        if let Some(c) = cfg.clock {
            o.clock = c;
        }
        o.fault = cfg.journal_fault;
        let (journal, recovery) = Journal::open(&cfg.root.join("journal"), o).map_err(map)?;
        let volumes = Arc::new(
            crate::quota::volume::Volumes::open(&cfg.root.join("volumes"))
                .map_err(|e| BackendError::Backend(format!("volumes registry: {e}")))?,
        );
        let b = DockerBackend {
            cfg_defeat: cfg.defeat,
            root: cfg.root,
            owner,
            engine,
            info,
            journal,
            volumes,
            authorizer: cfg.authorizer,
            live: Mutex::new(Live::default()),
        };
        b.reconcile()?;
        Ok((b, recovery))
    }

    /// The engine facts read when the adapter opened.
    pub fn engine_info(&self) -> &EngineInfo {
        &self.info
    }

    /// The label value that marks this adapter's containers.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The container IDs the last reconciliation bound to an incarnation.
    pub fn adopted_ids(&self) -> Vec<String> {
        self.lock().last.adopted.clone()
    }

    /// What the last reconciliation left alone, and why.
    pub fn unadopted(&self) -> Vec<(String, String)> {
        self.lock().last.unadopted.clone()
    }

    /// The engine's view of the container bound to an incarnation.
    pub fn container_state(
        &self,
        inc: &IncarnationId,
    ) -> Result<Option<ContainerState>, BackendError> {
        let id = self.lock().containers.get(inc.as_str()).cloned();
        match id {
            Some(id) => self.engine.inspect(&id).map_err(engine_err),
            None => Ok(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|p| p.into_inner())
    }

    // ---- specs ------------------------------------------------------------

    fn spec_path(&self, digest: &str) -> PathBuf {
        self.root
            .join("specs")
            .join(format!("{}.json", digest.trim_start_matches("sha256:")))
    }

    /// Keep the immutable spec of a generation. The journal stores only its
    /// digest. The file is named by that digest, so a repeat is harmless.
    fn store_spec(&self, spec: &ServiceSpec) -> std::io::Result<()> {
        let digest = spec_digest(spec);
        let path = self.spec_path(&digest);
        if path.exists() {
            return Ok(());
        }
        let tmp = path.with_extension("tmp");
        let body = serde_json::to_vec(spec).map_err(std::io::Error::other)?;
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        std::fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()
    }

    fn load_spec(&self, digest: &str) -> Result<ServiceSpec, String> {
        let body = std::fs::read(self.spec_path(digest))
            .map_err(|e| format!("the spec for {digest} is not on disk: {e}"))?;
        let spec: ServiceSpec = serde_json::from_slice(&body)
            .map_err(|e| format!("the stored spec is unreadable: {e}"))?;
        if spec_digest(&spec) != digest {
            return Err(format!(
                "the stored spec does not match its digest {digest}"
            ));
        }
        Ok(spec)
    }

    // ---- refusals only Docker has -------------------------------------------

    fn parse_ingress_entry(entry: &str) -> Result<engine::PortSpec, Refusal> {
        let entry = entry.trim();
        let (host_ip, ports_part) = if let Some((ip, rest)) = entry.split_once(':') {
            if ip.contains('.') {
                if ip != "127.0.0.1" {
                    return Err(Refusal::new(
                        "network.ingress",
                        "only local loopback (127.0.0.1) ingress is supported; public ingress is refused",
                        Some("ingress"),
                    ));
                }
                ("127.0.0.1", rest)
            } else {
                ("127.0.0.1", entry)
            }
        } else {
            ("127.0.0.1", entry)
        };
        let (hport, cport) = if let Some((hp, cp)) = ports_part.split_once(':') {
            let hp: u16 = hp.parse().map_err(|_| {
                Refusal::new(
                    "network.ingress",
                    &format!("malformed host port in {entry:?}"),
                    Some("ingress"),
                )
            })?;
            let cp: u16 = cp.parse().map_err(|_| {
                Refusal::new(
                    "network.ingress",
                    &format!("malformed container port in {entry:?}"),
                    Some("ingress"),
                )
            })?;
            (hp, cp)
        } else {
            let p: u16 = ports_part.parse().map_err(|_| {
                Refusal::new(
                    "network.ingress",
                    &format!("malformed ingress port in {entry:?}"),
                    Some("ingress"),
                )
            })?;
            (p, p)
        };
        if hport == 0 || cport == 0 {
            return Err(Refusal::new(
                "network.ingress",
                "port 0 is not a valid ingress port",
                Some("ingress"),
            ));
        }
        Ok(engine::PortSpec {
            host_ip: host_ip.to_owned(),
            host_port: hport,
            container_port: cport,
        })
    }

    /// Refusals the shared `Capabilities::admit` cannot express. They run before
    /// any side effect and name the field and the missing capability.
    fn refuse_unsupported(&self, env: &Envelope) -> Result<(), Refusal> {
        match &env.body {
            Mutation::Create { spec } | Mutation::Replace { spec } => {
                for entry in &spec.network.ingress {
                    Self::parse_ingress_entry(entry)?;
                }
                for f in &spec.files {
                    if !f.path.starts_with('/')
                        || f.path.contains('\0')
                        || f.path.contains("..")
                        || f.path.starts_with("/proc")
                        || f.path.starts_with("/sys")
                        || f.path.starts_with("/dev")
                    {
                        return Err(Refusal::new(
                            "files.path",
                            &format!("invalid file mount path {:?}", f.path),
                            None,
                        ));
                    }
                }
                for v in &spec.volumes {
                    if !v.path.starts_with('/')
                        || v.path.contains('\0')
                        || v.path.contains("..")
                        || v.path.starts_with("/proc")
                        || v.path.starts_with("/sys")
                        || v.path.starts_with("/dev")
                    {
                        return Err(Refusal::new(
                            "volumes.path",
                            &format!("invalid volume mount path {:?}", v.path),
                            None,
                        ));
                    }
                }
                if spec.limits.wall_clock_secs.is_some() {
                    return Err(Refusal::new(
                        "limits.wall_clock_secs",
                        "a deadline would die with this controller, and this adapter enrolls with no \
                         watchdog, so none is promised",
                        Some("deadline"),
                    ));
                }
                if let Some(m) = spec.limits.memory_bytes {
                    if m < 6 << 20 {
                        return Err(Refusal::new(
                            "limits.memory_bytes",
                            "the engine accepts no memory limit under 6 MiB",
                            None,
                        ));
                    }
                }
                if let Some(c) = spec.limits.cpus {
                    if !c.is_finite() || !(0.01..=1024.0).contains(&c) {
                        return Err(Refusal::new(
                            "limits.cpus",
                            "cpus must be between 0.01 and 1024",
                            None,
                        ));
                    }
                }
                if spec.limits.pids == Some(0) {
                    return Err(Refusal::new("limits.pids", "a pid limit starts at 1", None));
                }
                for (k, v) in &spec.env {
                    if k.is_empty()
                        || k.contains(['=', '\n', '\r', '\0'])
                        || v.contains(['\n', '\r', '\0'])
                    {
                        return Err(Refusal::new(
                            "env",
                            &format!("environment entry {k:?} cannot be delivered safely"),
                            None,
                        ));
                    }
                }
                if spec.command.iter().any(|a| a.contains('\0')) {
                    return Err(Refusal::new(
                        "command",
                        "an argument holds a NUL byte",
                        None,
                    ));
                }
                Ok(())
            }
            Mutation::Exec { command, limits } => {
                if *limits != Limits::default() {
                    return Err(Refusal::new(
                        "limits",
                        "an exec carries no limits here; they are not enforced, so they are not accepted",
                        Some("exec-limits"),
                    ));
                }
                if command.is_empty() || command.iter().any(|a| a.contains('\0')) {
                    return Err(Refusal::new(
                        "command",
                        "an exec needs a non-empty argv without NUL",
                        None,
                    ));
                }
                Ok(())
            }
            Mutation::Signal { signal } if !(1..=64).contains(signal) => {
                Err(Refusal::new("signal", "a signal number is 1 to 64", None))
            }
            Mutation::Stop { grace_secs } if *grace_secs > 3600 => Err(Refusal::new(
                "grace_secs",
                "a grace period is at most 3600 seconds",
                None,
            )),
            _ => Ok(()),
        }
    }

    // ---- submit ------------------------------------------------------------

    fn identity(&self, inc: &IncarnationId) -> ProcessIdentity {
        // The journal requires an identity before activation. Docker's identity
        // is the container's immutable ID, held in the prepare result and in the
        // labels. The host pid and start time are not known for a stopped
        // container, so they are zero, and nothing here reads them.
        ProcessIdentity {
            boot_id: self.journal.boot_id(),
            pid: 0,
            start_time: 0,
            cgroup: format!("{JOURNAL_ROOT}/{}", cgroup_name(inc)),
        }
    }

    fn labels(
        &self,
        t: &Ticket,
        inc: &IncarnationId,
        generation: Generation,
        spec_digest: &str,
    ) -> BTreeMap<String, String> {
        BTreeMap::from([
            (LABEL_OWNER.to_owned(), self.owner.clone()),
            (LABEL_REQUEST.to_owned(), t.request.to_string()),
            (LABEL_INCARNATION.to_owned(), inc.to_string()),
            (
                LABEL_DEPLOYMENT.to_owned(),
                t.scope.deployment_id.to_string(),
            ),
            (LABEL_SERVICE.to_owned(), t.scope.service_id.to_string()),
            (LABEL_GENERATION.to_owned(), generation.get().to_string()),
            (LABEL_SPEC.to_owned(), spec_digest.to_owned()),
        ])
    }

    fn finish(
        &self,
        t: &Ticket,
        outcome: Outcome,
        mv: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
    ) -> Result<Operation, JournalError> {
        Ok(self.journal.complete(t, outcome, mv)?.operation)
    }

    fn unknown(&self, t: &Ticket, reason: String) -> Result<Operation, JournalError> {
        self.journal.mark_unknown(t, &reason)
    }

    fn container_of(live: &Live, inc: &Option<IncarnationId>) -> Option<String> {
        inc.as_ref()
            .and_then(|i| live.containers.get(i.as_str()).cloned())
    }

    fn effect(
        &self,
        live: &mut Live,
        t: &Ticket,
        env: &Envelope,
    ) -> Result<Operation, JournalError> {
        let inc = env.incarnation.clone();
        match &env.body {
            Mutation::Pull { .. } => self.finish(
                t,
                Outcome::Failed("the Docker backend never pulls".into()),
                None,
            ),
            Mutation::Create { spec } | Mutation::Replace { spec } => {
                if let Err(e) = self.store_spec(spec) {
                    return self.finish(
                        t,
                        Outcome::Failed(format!("the spec was not kept: {e}")),
                        None,
                    );
                }
                let g = self.journal.allocate_generation(t, spec)?;
                self.finish(
                    t,
                    Outcome::Succeeded(json!({ "generation": g.get() })),
                    None,
                )
            }
            Mutation::Prepare => self.prepare(live, t),
            // This provider declares no `launch_env`, so `Capabilities::admit` refused a `prepare_launch` before
            // it got here. It is never run without its environment.
            Mutation::PrepareLaunch { .. } => self.finish(
                t,
                Outcome::Failed("this provider delivers no launch environment".into()),
                None,
            ),
            Mutation::Activate => {
                let id = inc.clone().expect("admit requires an incarnation");
                let Some(cid) = Self::container_of(live, &inc) else {
                    return self.finish(
                        t,
                        Outcome::Failed("no container is bound to this incarnation".into()),
                        None,
                    );
                };
                self.journal
                    .transition(&id, Lifecycle::Activating, None, None)?;
                match self.engine.start(&cid) {
                    Ok(()) => self.finish(
                        t,
                        Outcome::Succeeded(json!({})),
                        Some((id, Lifecycle::Running, None)),
                    ),
                    Err(EngineError::Failed(m) | EngineError::NotSent(m)) => {
                        self.finish(t, Outcome::Failed(m), Some((id, Lifecycle::Failed, None)))
                    }
                    Err(EngineError::Lost(m)) => self.unknown(t, format!("start: {m}")),
                }
            }
            Mutation::Stop { grace_secs } => {
                let id = inc.clone().expect("admit requires an incarnation");
                let Some(cid) = Self::container_of(live, &inc) else {
                    return self.finish(
                        t,
                        Outcome::Failed("no container is bound to this incarnation".into()),
                        None,
                    );
                };
                match self.engine.stop(&cid, *grace_secs) {
                    Ok(()) => match self.engine.inspect(&cid) {
                        Ok(Some(s)) if !s.running => {
                            let exit = s.exit_code.map_or(ExitView::Unobserved, ExitView::Code);
                            self.finish(
                                t,
                                Outcome::Succeeded(json!({ "exit": s.exit_code })),
                                Some((id, Lifecycle::Exited, Some(exit))),
                            )
                        }
                        Ok(Some(_)) => self.finish(
                            t,
                            Outcome::Failed("the container is still running after stop".into()),
                            None,
                        ),
                        Ok(None) => self.finish(
                            t,
                            Outcome::Succeeded(json!({ "exit": null })),
                            Some((id, Lifecycle::Exited, Some(ExitView::Unobserved))),
                        ),
                        Err(e) => self.unknown(t, format!("stop was sent and inspect failed: {e}")),
                    },
                    Err(EngineError::Failed(m) | EngineError::NotSent(m)) => {
                        self.finish(t, Outcome::Failed(m), None)
                    }
                    Err(EngineError::Lost(m)) => self.unknown(t, format!("stop: {m}")),
                }
            }
            Mutation::Signal { signal } => {
                let Some(cid) = Self::container_of(live, &inc) else {
                    return self.finish(
                        t,
                        Outcome::Failed("no container is bound to this incarnation".into()),
                        None,
                    );
                };
                match self.engine.kill(&cid, *signal) {
                    Ok(()) => self.finish(t, Outcome::Succeeded(json!({})), None),
                    Err(EngineError::Failed(m) | EngineError::NotSent(m)) => {
                        self.finish(t, Outcome::Failed(m), None)
                    }
                    // A signal is never run again, so a lost reply is final.
                    Err(EngineError::Lost(m)) => self.unknown(t, format!("signal: {m}")),
                }
            }
            Mutation::Exec { command, .. } => {
                let Some(cid) = Self::container_of(live, &inc) else {
                    return self.finish(
                        t,
                        Outcome::Failed("no container is bound to this incarnation".into()),
                        None,
                    );
                };
                match self.engine.exec(&cid, &t.request, command) {
                    Ok(ExecResult { exit_code, engine_error: None }) => {
                        self.finish(t, Outcome::Succeeded(json!({ "exit": exit_code })), None)
                    }
                    // The engine, not the command, spoke. Whether the command ran
                    // cannot be told, so this is unknown and never run again.
                    Ok(ExecResult { engine_error: Some(m), .. }) => self.unknown(
                        t,
                        format!("the engine reported an error and the command may or may not have run: {m}"),
                    ),
                    Err(EngineError::Failed(m) | EngineError::NotSent(m)) => {
                        self.finish(t, Outcome::Failed(m), None)
                    }
                    Err(EngineError::Lost(m)) => self.unknown(t, format!("exec: {m}")),
                }
            }
            Mutation::Remove => {
                let id = inc.clone().expect("admit requires an incarnation");
                let life = crate::quota::volume::JournalLiveness(&self.journal);
                for vol_id in self.volumes.ids() {
                    // Exempt from `recovery::confirm_cleanup`: the docker backend owns no cgroup,
                    // and the journal's liveness is its proof (tests/release_confirms_cleanup.rs).
                    let _ = self.volumes.detach(PRINCIPAL, &vol_id, id.as_str(), &life);
                }
                match Self::container_of(live, &inc) {
                    // Nothing was ever created for this incarnation.
                    None => self.finish(
                        t,
                        Outcome::Succeeded(json!({})),
                        Some((id, Lifecycle::Removed, None)),
                    ),
                    Some(cid) => match self.engine.remove(&cid, false) {
                        Ok(()) => {
                            live.containers.remove(id.as_str());
                            self.finish(
                                t,
                                Outcome::Succeeded(json!({})),
                                Some((id, Lifecycle::Removed, None)),
                            )
                        }
                        Err(EngineError::Failed(m) | EngineError::NotSent(m)) => {
                            self.finish(t, Outcome::Failed(m), None)
                        }
                        Err(EngineError::Lost(m)) => self.unknown(t, format!("remove: {m}")),
                    },
                }
            }
        }
    }

    fn prepare(&self, live: &mut Live, t: &Ticket) -> Result<Operation, JournalError> {
        let inc = self.journal.allocate_incarnation(t)?;
        self.journal
            .transition(&inc, Lifecycle::Preparing, None, None)?;
        let fail = |why: String| {
            self.finish(
                t,
                Outcome::Failed(why),
                Some((inc.clone(), Lifecycle::Failed, None)),
            )
        };
        let generation = t.expected_generation.ok_or(JournalError::UnknownScope)?;
        let digest = self
            .journal
            .spec_digest_of(PRINCIPAL, &t.scope, generation)
            .ok_or(JournalError::UnknownScope)?;
        let spec = match self.load_spec(&digest) {
            Ok(s) => s,
            Err(m) => return fail(m),
        };
        if let Some(auth) = &self.authorizer {
            if let Err(why) = auth.authorize_image(&spec.image) {
                return fail(format!("image admission refused: {why}"));
            }
        }
        let image = format!("{}@{}", spec.image.repository, spec.image.digest);
        match self.engine.image_present(&image) {
            Ok(true) => {}
            Ok(false) => {
                return fail(format!(
                    "image {image} is not in the engine; the Docker backend never pulls"
                ))
            }
            Err(e) => return fail(format!("cannot check the image: {e}")),
        }
        let mut ports = Vec::new();
        for entry in &spec.network.ingress {
            match Self::parse_ingress_entry(entry) {
                Ok(p) => ports.push(p),
                Err(r) => return fail(r.to_string()),
            }
        }
        let mut mounts = Vec::new();
        let scope_str = format!("{}/{}", t.scope.deployment_id, t.scope.service_id);
        for v in &spec.volumes {
            if let Err(e) = self
                .volumes
                .ensure_scoped_volume(PRINCIPAL, &scope_str, &v.name)
            {
                return fail(format!("volume error: {e}"));
            }
            let access = if v.read_only {
                crate::quota::volume::Access::ReadOnly
            } else {
                crate::quota::volume::Access::ExclusiveWrite
            };
            let gen = self.volumes.get(&v.name).map_or(0, |r| r.generation);
            let life = crate::quota::volume::JournalLiveness(&self.journal);
            if let Err(e) = self.volumes.attach(
                PRINCIPAL,
                &scope_str,
                &v.name,
                inc.as_str(),
                access,
                gen,
                &life,
            ) {
                return fail(format!("volume attach error: {e}"));
            }
            let host_dir = self.volumes.data_dir(&v.name);
            mounts.push(engine::MountSpec {
                host_path: host_dir.display().to_string(),
                container_path: v.path.clone(),
                read_only: v.read_only,
            });
        }
        if !spec.files.is_empty() {
            let files_dir = self.root.join("files").join(inc.as_str());
            if let Err(e) = std::fs::create_dir_all(&files_dir) {
                return fail(format!("cannot create files dir: {e}"));
            }
            for (idx, f) in spec.files.iter().enumerate() {
                let file_path = files_dir.join(format!("file_{idx}"));
                let mode = f.mode.unwrap_or(0o400);
                use std::os::unix::fs::OpenOptionsExt;
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create(true).truncate(true).mode(mode);
                match opts.open(&file_path) {
                    Ok(mut file) => {
                        if let Err(e) = file.write_all(f.content.as_bytes()) {
                            return fail(format!("cannot write file mount: {e}"));
                        }
                    }
                    Err(e) => return fail(format!("cannot open file mount: {e}")),
                }
                mounts.push(engine::MountSpec {
                    host_path: file_path.display().to_string(),
                    container_path: f.path.clone(),
                    read_only: true,
                });
            }
        }
        let bridge = (self.cfg_defeat == Some(DockerDefeat::BridgeAsCollectorPolicy)
            && !spec.network.egress.is_empty())
            || !ports.is_empty();
        let create = CreateSpec {
            image,
            argv: spec.command.clone(),
            env: spec.env.clone(),
            labels: self.labels(t, &inc, generation, &digest),
            memory_bytes: spec.limits.memory_bytes,
            cpus: spec.limits.cpus,
            pids: spec.limits.pids,
            bridge,
            name: None,
            mounts: mounts.clone(),
            ports,
        };
        match self.engine.create(&create) {
            Ok(cid) => {
                if let Some(why) = self.check_created(&cid, &spec, bridge, &mounts) {
                    // The engine did not apply what was asked. Do not keep it.
                    let _ = self.engine.remove(&cid, true);
                    return fail(why);
                }
                self.journal.record_identity(&inc, self.identity(&inc))?;
                live.containers.insert(inc.to_string(), cid.clone());
                self.finish(
                    t,
                    Outcome::Succeeded(json!({ "incarnation": inc, "container_id": cid })),
                    Some((inc.clone(), Lifecycle::Prepared, None)),
                )
            }
            Err(EngineError::Failed(m) | EngineError::NotSent(m)) => fail(m),
            // The container may exist. Reconcile finds it by its request label.
            Err(EngineError::Lost(m)) => self.unknown(t, format!("create: {m}")),
        }
    }

    /// Compare what the engine reports with what was requested. `None` when they agree.
    fn check_created(
        &self,
        cid: &str,
        spec: &ServiceSpec,
        bridge: bool,
        expected_mounts: &[engine::MountSpec],
    ) -> Option<String> {
        let s = match self.engine.inspect(cid) {
            Ok(Some(s)) => s,
            Ok(None) => return Some("the engine reports no such container after create".into()),
            Err(e) => return Some(format!("cannot inspect the new container: {e}")),
        };
        let want_net = if bridge { "bridge" } else { "none" };
        if s.network_mode != want_net {
            return Some(format!(
                "the container has network mode {:?}, not {want_net:?}",
                s.network_mode
            ));
        }
        if s.privileged || !s.cap_add.is_empty() {
            return Some(
                "the container carries a privilege or an added capability that was never requested"
                    .into(),
            );
        }
        let defeat_mount = self.cfg_defeat == Some(DockerDefeat::RefusedMountAsSupported);
        if !defeat_mount {
            if expected_mounts.is_empty() && !s.binds.is_empty() {
                return Some("the container carries a bind that was never requested".into());
            }
            for b in &s.binds {
                let parts: Vec<&str> = b.split(':').collect();
                if parts.len() < 2 {
                    return Some(format!("malformed bind: {b}"));
                }
                let (src, dst) = (parts[0], parts[1]);
                let ro = parts.get(2).is_some_and(|m| *m == "ro");
                let matched = expected_mounts.iter().any(|m| {
                    (m.host_path == src || Path::new(&m.host_path) == Path::new(src))
                        && (m.container_path == dst
                            || Path::new(&m.container_path) == Path::new(dst))
                        && (m.read_only == ro || (!m.read_only && !ro))
                });
                if !matched {
                    return Some(format!(
                        "the container carries an unapproved bind mount {b}"
                    ));
                }
            }
            if s.binds.len() != expected_mounts.len() {
                return Some(format!(
                    "bind count mismatch: engine applied {} binds, expected {}",
                    s.binds.len(),
                    expected_mounts.len()
                ));
            }
        }
        if let Some(m) = spec.limits.memory_bytes {
            if s.memory_bytes != m {
                return Some(format!(
                    "the engine applied memory {} for the requested {m}",
                    s.memory_bytes
                ));
            }
        }
        if let Some(c) = spec.limits.cpus {
            let want = (c * 1e9) as u64;
            if s.nano_cpus.abs_diff(want) > 1 {
                return Some(format!(
                    "the engine applied {} nano cpus for the requested {want}",
                    s.nano_cpus
                ));
            }
        }
        if let Some(p) = spec.limits.pids {
            if s.pids_limit != p as i64 {
                return Some(format!(
                    "the engine applied pids {} for the requested {p}",
                    s.pids_limit
                ));
            }
        }
        None
    }

    // ---- reconciliation -------------------------------------------------------

    /// Bind containers to incarnations by label and immutable ID, resolve the
    /// operations the engine's state can prove, and record what the engine shows
    /// about running services. It never touches a container it did not create.
    pub fn reconcile(&self) -> Result<AdoptReport, BackendError> {
        let mut live = self.lock();
        self.reconcile_locked(&mut live)
    }

    fn resolve(
        &self,
        report: &mut AdoptReport,
        request: &RequestId,
        outcome: ResolveOutcome,
        note: &str,
    ) -> Result<(), BackendError> {
        self.journal
            .resolve(PRINCIPAL, request, outcome, "docker-adapter", note)
            .map_err(map)?;
        report.resolved.push((request.clone(), note.to_owned()));
        Ok(())
    }

    fn move_to(
        &self,
        inc: &IncarnationId,
        to: Lifecycle,
        exit: Option<ExitView>,
        note: Option<String>,
    ) -> Result<(), BackendError> {
        let Some(v) = self.journal.incarnation(inc) else {
            return Ok(());
        };
        if crate::journal::can_transition(v.lifecycle, to) {
            self.journal.transition(inc, to, exit, note).map_err(map)?;
        }
        Ok(())
    }

    fn reconcile_locked(&self, live: &mut Live) -> Result<AdoptReport, BackendError> {
        let mut report = AdoptReport::default();
        live.containers.clear();
        let known: BTreeMap<String, crate::journal::IncarnationView> = self
            .journal
            .all_incarnations()
            .into_iter()
            .filter(|v| v.principal == PRINCIPAL)
            .map(|v| (v.id.to_string(), v))
            .collect();

        if self.cfg_defeat == Some(DockerDefeat::AdoptByName) {
            // The defeat: any container whose incarnation label or name matches.
            for c in self.engine.list_all().map_err(engine_err)? {
                let by_label = c.labels.get(LABEL_INCARNATION).cloned();
                let by_name = known
                    .values()
                    .find(|v| c.name.contains(v.scope.service_id.as_str()))
                    .map(|v| v.id.to_string());
                if let Some(inc) = by_label.filter(|i| known.contains_key(i)).or(by_name) {
                    live.containers.insert(inc, c.id.clone());
                    report.adopted.push(c.id);
                }
            }
        } else {
            for c in self
                .engine
                .list_by_label(LABEL_OWNER, &self.owner)
                .map_err(engine_err)?
            {
                match self.bind(&c, &known, &mut report)? {
                    Ok(inc) => {
                        live.containers.insert(inc, c.id.clone());
                        report.adopted.push(c.id.clone());
                    }
                    Err(why) => report.unadopted.push((c.id.clone(), why)),
                }
            }
        }

        // Operations the engine's state can settle.
        for d in self.journal.unknown_operations(PRINCIPAL) {
            self.settle(live, &d, &mut report)?;
        }

        // What the engine shows about services the journal thinks are alive.
        let known: Vec<_> = self
            .journal
            .all_incarnations()
            .into_iter()
            .filter(|v| v.principal == PRINCIPAL)
            .collect();
        for v in known {
            let Some(cid) = live.containers.get(v.id.as_str()).cloned() else {
                if matches!(
                    v.lifecycle,
                    Lifecycle::Running | Lifecycle::Prepared | Lifecycle::Stopping
                ) {
                    self.move_to(
                        &v.id,
                        Lifecycle::Uncertain,
                        None,
                        Some(
                            "no container carries this incarnation's identity in the engine".into(),
                        ),
                    )?;
                }
                continue;
            };
            match self.engine.inspect(&cid).map_err(engine_err)? {
                None => {
                    live.containers.remove(v.id.as_str());
                    if matches!(
                        v.lifecycle,
                        Lifecycle::Running | Lifecycle::Prepared | Lifecycle::Stopping
                    ) {
                        self.move_to(
                            &v.id,
                            Lifecycle::Uncertain,
                            None,
                            Some(format!("container {cid} is gone from the engine")),
                        )?;
                    }
                }
                Some(s) if v.lifecycle == Lifecycle::Running && !s.running => {
                    let exit = s.exit_code.map_or(ExitView::Unobserved, ExitView::Code);
                    let note = s
                        .oom_killed
                        .then(|| "the engine reports the container was OOM killed".to_owned());
                    self.move_to(&v.id, Lifecycle::Exited, Some(exit), note)?;
                }
                Some(_) => {}
            }
        }
        live.last = report.clone();
        Ok(report)
    }

    /// Decide whether `c` belongs to an incarnation. `Ok(Err(why))` is a container
    /// left alone.
    fn bind(
        &self,
        c: &ContainerState,
        known: &BTreeMap<String, crate::journal::IncarnationView>,
        report: &mut AdoptReport,
    ) -> Result<Result<String, String>, BackendError> {
        let label = |k: &str| c.labels.get(k).cloned();
        let Some(inc_s) = label(LABEL_INCARNATION) else {
            return Ok(Err("no incarnation label".into()));
        };
        let Some(v) = known.get(&inc_s) else {
            return Ok(Err("the journal has no such incarnation".into()));
        };
        if label(LABEL_DEPLOYMENT).as_deref() != Some(v.scope.deployment_id.as_str())
            || label(LABEL_SERVICE).as_deref() != Some(v.scope.service_id.as_str())
            || label(LABEL_GENERATION).as_deref() != Some(&v.generation.get().to_string())
        {
            return Ok(Err(
                "its scope or generation labels differ from the journal's".into(),
            ));
        }
        let Some(req) = label(LABEL_REQUEST).and_then(|r| RequestId::parse(&r).ok()) else {
            return Ok(Err("no valid request label".into()));
        };
        let Some(d) = self.journal.operation_detail(PRINCIPAL, &req) else {
            return Ok(Err("no operation of this adapter made it".into()));
        };
        if d.op != "prepare" || !d.incarnations.iter().any(|i| i.as_str() == inc_s) {
            return Ok(Err(
                "its request label names no prepare of this incarnation".into(),
            ));
        }
        match &d.state {
            OperationState::Succeeded { result } => {
                if result.get("container_id").and_then(|x| x.as_str()) == Some(&c.id) {
                    Ok(Ok(inc_s))
                } else {
                    Ok(Err(
                        "its immutable ID is not the one the journal recorded".into()
                    ))
                }
            }
            OperationState::Unknown { .. } => {
                // The create happened and its result was never journaled. The
                // labels were set by the create, so this container is its effect.
                let inc = IncarnationId::parse(&inc_s).expect("checked above");
                if v.identity.is_none()
                    && matches!(v.lifecycle, Lifecycle::Created | Lifecycle::Preparing)
                {
                    self.journal
                        .record_identity(&inc, self.identity(&inc))
                        .map_err(map)?;
                }
                self.resolve(
                    report,
                    &req,
                    ResolveOutcome::Succeeded {
                        result: json!({ "incarnation": inc, "container_id": c.id }),
                    },
                    "found by operation label and bound by immutable ID",
                )?;
                self.move_to(&inc, Lifecycle::Prepared, None, None)?;
                Ok(Ok(inc_s))
            }
            _ => Ok(Err("the operation that made it did not succeed".into())),
        }
    }

    /// Resolve one unknown operation, when the engine can prove its outcome.
    fn settle(
        &self,
        live: &Live,
        d: &OperationDetail,
        report: &mut AdoptReport,
    ) -> Result<(), BackendError> {
        let cid = d
            .incarnation
            .as_ref()
            .and_then(|i| live.containers.get(i.as_str()).cloned());
        let seen = |cid: &Option<String>| -> Result<Option<ContainerState>, BackendError> {
            match cid {
                Some(id) => self.engine.inspect(id).map_err(engine_err),
                None => Ok(None),
            }
        };
        match d.op.as_str() {
            "create" | "replace" => match d.generation {
                Some(g) => self.resolve(
                    report,
                    &d.request,
                    ResolveOutcome::Succeeded {
                        result: json!({ "generation": g.get() }),
                    },
                    "the journal holds the generation this request allocated",
                ),
                None => self.resolve(
                    report,
                    &d.request,
                    ResolveOutcome::Failed {
                        reason: "no generation was allocated".into(),
                    },
                    "no generation record exists",
                ),
            },
            "prepare" => {
                // A prepare whose container was found is already resolved by `bind`.
                // Here no container carries its request label.
                for inc in &d.incarnations {
                    self.move_to(
                        inc,
                        Lifecycle::Failed,
                        None,
                        Some("the create did not happen".into()),
                    )?;
                }
                self.resolve(report, &d.request, ResolveOutcome::Failed { reason: "no container carries this request's label, so the create did not happen".into() }, "no container with the operation label")
            }
            "activate" => {
                let inc = d
                    .incarnation
                    .clone()
                    .expect("activate names an incarnation");
                match seen(&cid)? {
                    Some(s) if s.running => {
                        self.resolve(
                            report,
                            &d.request,
                            ResolveOutcome::Succeeded { result: json!({}) },
                            "the container is running",
                        )?;
                        self.move_to(&inc, Lifecycle::Running, None, None)
                    }
                    Some(s) if s.started => {
                        self.resolve(
                            report,
                            &d.request,
                            ResolveOutcome::Succeeded { result: json!({}) },
                            "the container started and has exited",
                        )?;
                        let exit = s.exit_code.map_or(ExitView::Unobserved, ExitView::Code);
                        self.move_to(&inc, Lifecycle::Exited, Some(exit), None)
                    }
                    _ => {
                        self.resolve(
                            report,
                            &d.request,
                            ResolveOutcome::Failed {
                                reason: "the container was never started".into(),
                            },
                            "the container has no start time",
                        )?;
                        self.move_to(
                            &inc,
                            Lifecycle::Failed,
                            None,
                            Some("activation did not happen".into()),
                        )
                    }
                }
            }
            "stop" => {
                let inc = d.incarnation.clone().expect("stop names an incarnation");
                match seen(&cid)? {
                    Some(s) if s.running => self.resolve(
                        report,
                        &d.request,
                        ResolveOutcome::Failed {
                            reason: "the container is still running".into(),
                        },
                        "the stop did not take effect",
                    ),
                    Some(s) => {
                        self.resolve(
                            report,
                            &d.request,
                            ResolveOutcome::Succeeded {
                                result: json!({ "exit": s.exit_code }),
                            },
                            "the container is not running",
                        )?;
                        let exit = s.exit_code.map_or(ExitView::Unobserved, ExitView::Code);
                        self.move_to(&inc, Lifecycle::Exited, Some(exit), None)
                    }
                    None => self.resolve(
                        report,
                        &d.request,
                        ResolveOutcome::Failed {
                            reason: "no container is bound to this incarnation".into(),
                        },
                        "no container",
                    ),
                }
            }
            "remove" => {
                let inc = d.incarnation.clone().expect("remove names an incarnation");
                match seen(&cid)? {
                    None => {
                        self.resolve(
                            report,
                            &d.request,
                            ResolveOutcome::Succeeded { result: json!({}) },
                            "the container is gone",
                        )?;
                        self.move_to(&inc, Lifecycle::Removed, None, None)
                    }
                    Some(_) => self.resolve(
                        report,
                        &d.request,
                        ResolveOutcome::Failed {
                            reason: "the container still exists".into(),
                        },
                        "the remove did not take effect",
                    ),
                }
            }
            // A signal or an exec is never resolved by looking at the world: its
            // effect leaves no mark the adapter can prove. It stays unknown.
            _ => Ok(()),
        }
    }

    // ---- capabilities ---------------------------------------------------------

    fn caps(&self) -> Capabilities {
        let defeated = self.cfg_defeat == Some(DockerDefeat::BridgeAsCollectorPolicy);
        Capabilities {
            provider: PROVIDER.into(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            // The contract has one tier name and admission needs it listed. It is
            // not an isolation claim: the report labels this evidence `docker`.
            tiers: vec!["grant".into()],
            profiles: vec!["local-app".into()],
            // `file` credentials deliver files; `ccsd-proxy` waits for CCSD activation binding.
            credential_modes: vec!["none".into(), "file".into()],
            operations: [
                "create", "prepare", "activate", "replace", "stop", "signal", "exec", "remove",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            // No endpoint policy is enforced. Only the defeat run claims one.
            egress_endpoints: if defeated {
                vec!["collector".into()]
            } else {
                vec![]
            },
            // The Docker backend has no relay. It publishes a loopback host
            // port per `network.ingress` entry and runs its own three probes,
            // in a vocabulary of its own, and `parse_ingress_entry` and
            // `check_readiness` name its refusals. So it declares neither
            // relay list and keeps admitting both fields itself, unchanged
            // (`fastenv-network-relay` adds no switch here).
            network_admission: NetworkAdmission::Provider,
            ingress_endpoints: vec![],
            health_endpoints: vec![],
            job_endpoints: vec![],
            disk: None,
            durable_operations: true,
            generations: true,
            events: true,
            logs: true,
            bounds: Bounds::default(),
            incarnation_env: false,
            incarnation_root_pid: false,
            launch_env: false,
            map_user: false,
            makes_mount_points: false,
        }
    }

    fn check_readiness(
        &self,
        cid: &str,
        probe: &ReadinessProbe,
        spec: &ServiceSpec,
    ) -> HealthState {
        match probe {
            ReadinessProbe::Exec { command } => {
                let req = match crate::journal::fresh_uuid().and_then(|u| {
                    RequestId::parse(&u).map_err(|e| std::io::Error::other(e.to_string()))
                }) {
                    Ok(r) => r,
                    Err(_) => return HealthState::Starting,
                };
                match self.engine.exec(cid, &req, command) {
                    Ok(res) if res.exit_code == 0 && res.engine_error.is_none() => {
                        HealthState::Healthy
                    }
                    _ => HealthState::Starting,
                }
            }
            ReadinessProbe::Tcp { port, .. } => {
                let host_port = spec
                    .network
                    .ingress
                    .iter()
                    .find_map(|entry| {
                        if let Ok(p) = Self::parse_ingress_entry(entry) {
                            if p.container_port == *port {
                                return Some(p.host_port);
                            }
                        }
                        None
                    })
                    .unwrap_or(*port);
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], host_port));
                if std::net::TcpStream::connect_timeout(
                    &addr,
                    std::time::Duration::from_millis(200),
                )
                .is_ok()
                {
                    HealthState::Healthy
                } else {
                    HealthState::Starting
                }
            }
            ReadinessProbe::Http { port, path, .. } => {
                let host_port = spec
                    .network
                    .ingress
                    .iter()
                    .find_map(|entry| {
                        if let Ok(p) = Self::parse_ingress_entry(entry) {
                            if p.container_port == *port {
                                return Some(p.host_port);
                            }
                        }
                        None
                    })
                    .unwrap_or(*port);
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], host_port));
                if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                    &addr,
                    std::time::Duration::from_millis(200),
                ) {
                    let req = format!(
                        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(300)));
                    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(300)));
                    use std::io::{Read, Write};
                    if stream.write_all(req.as_bytes()).is_ok() {
                        let mut buf = [0u8; 64];
                        if let Ok(n) = stream.read(&mut buf) {
                            let resp = String::from_utf8_lossy(&buf[..n]);
                            if resp.starts_with("HTTP/1.1 2") || resp.starts_with("HTTP/1.0 2") {
                                return HealthState::Healthy;
                            }
                        }
                    }
                }
                HealthState::Starting
            }
        }
    }
}

impl Backend for DockerBackend {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(self.caps())
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        self.caps().admit(env)?;
        self.refuse_unsupported(env)?;
        let mut live = self.lock();
        self.journal
            .open_session(PRINCIPAL, &env.session)
            .map_err(map)?;
        let ticket = match self.journal.begin(PRINCIPAL, env) {
            Ok(Begin::Fresh(t)) => t,
            Ok(Begin::Replay(op)) => return Ok(op),
            Err(e) => return Err(map(e)),
        };
        match self.effect(&mut live, &ticket, env) {
            Ok(op) => Ok(op),
            Err(JournalError::Crashed) => Err(map(JournalError::Crashed)),
            Err(e) => self
                .journal
                .complete(&ticket, Outcome::Failed(e.to_string()), None)
                .map(|c| c.operation)
                .map_err(map),
        }
    }

    fn operation(
        &self,
        _session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        self.journal
            .operation(PRINCIPAL, request)
            .ok_or_else(|| BackendError::Refused(Refusal::new("request", "unknown-request", None)))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let mut live = self.lock();
        self.reconcile_locked(&mut live)?;
        let mut s = self.journal.snapshot(PRINCIPAL);
        s.services.retain(|v| &v.scope == scope);
        for v in &mut s.services {
            let Some(inc) = &v.incarnation else { continue };
            let Some(cid) = live.containers.get(inc.as_str()) else {
                continue;
            };
            v.note = Some(format!("docker container {cid}"));
            if v.lifecycle == Lifecycle::Running {
                let spec_opt = self
                    .journal
                    .incarnation(inc)
                    .and_then(|info| {
                        self.journal
                            .spec_digest_of(PRINCIPAL, &v.scope, info.generation)
                    })
                    .and_then(|d| self.load_spec(&d).ok());
                if let Some(spec) = spec_opt {
                    if let Some(probe) = &spec.readiness {
                        v.health = self.check_readiness(cid, probe, &spec);
                    } else if let Some(c) = self.engine.inspect(cid).map_err(engine_err)? {
                        v.health = match c.health.as_deref() {
                            Some("starting") => HealthState::Starting,
                            Some("healthy") => HealthState::Healthy,
                            Some("unhealthy") => HealthState::Unhealthy,
                            _ => HealthState::Unobserved,
                        };
                    }
                } else if let Some(c) = self.engine.inspect(cid).map_err(engine_err)? {
                    v.health = match c.health.as_deref() {
                        Some("starting") => HealthState::Starting,
                        Some("healthy") => HealthState::Healthy,
                        Some("unhealthy") => HealthState::Unhealthy,
                        _ => HealthState::Unobserved,
                    };
                }
            }
        }
        Ok(s)
    }

    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        let page = match self.journal.events(PRINCIPAL, after, MAX_STREAM_BUFFER + 1) {
            Ok(p) => p,
            Err(JournalError::CursorAhead) => {
                return Err(BackendError::Refused(Refusal::new(
                    "cursor",
                    "cursor-ahead",
                    None,
                )))
            }
            Err(e) => return Err(map(e)),
        };
        let (tx, rx) = stream(MAX_STREAM_BUFFER, None);
        let revision = self.journal.snapshot(PRINCIPAL).revision;
        match page {
            EventPage::Gap {
                snapshot_revision,
                earliest_cursor,
            } => tx.end_with_gap(StreamItem::Gap {
                snapshot_revision,
                earliest_cursor,
            }),
            EventPage::Events { events, .. } => {
                for e in events {
                    let mine = e
                        .incarnation
                        .as_ref()
                        .and_then(|i| self.journal.incarnation(i))
                        .map(|v| &v.scope == scope)
                        .unwrap_or(true);
                    if mine {
                        tx.offer(
                            e,
                            StreamItem::Gap {
                                snapshot_revision: revision,
                                earliest_cursor: Cursor(after.0 + 1),
                            },
                        );
                    }
                }
            }
        }
        Ok(rx)
    }

    fn logs(&self, inc: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        let live = self.lock();
        let Some(cid) = live.containers.get(inc.as_str()).cloned() else {
            return Err(BackendError::Refused(Refusal::new(
                "incarnation",
                "no container is bound to this incarnation",
                None,
            )));
        };
        drop(live);
        let lines = self
            .engine
            .logs(&cid, Some(MAX_STREAM_BUFFER))
            .map_err(engine_err)?;
        let (tx, rx) = stream(MAX_STREAM_BUFFER, None);
        let start_offset = from.offset as usize;
        for (i, line) in lines.into_iter().enumerate().skip(start_offset) {
            tx.offer(
                LogChunk {
                    incarnation: inc.clone(),
                    at: LogCursor {
                        segment: from.segment,
                        offset: i as u64,
                    },
                    text: line,
                },
                StreamItem::Gap {
                    snapshot_revision: 0,
                    earliest_cursor: Cursor(0),
                },
            );
        }
        Ok(rx)
    }
}

#[cfg(test)]
mod approved_images_tests {
    use super::*;

    fn image(repository: &str, digest: &str) -> ImageRef {
        ImageRef {
            repository: repository.into(),
            digest: digest.into(),
        }
    }

    #[test]
    fn only_an_exact_repository_and_digest_pair_is_admitted() {
        let d1 = format!("sha256:{}", "a".repeat(64));
        let d2 = format!("sha256:{}", "b".repeat(64));
        let list = ApprovedImages::new([image("registry.local/app", &d1)]);
        assert!(list
            .authorize_image(&image("registry.local/app", &d1))
            .is_ok());
        assert!(list
            .authorize_image(&image("registry.local/app", &d2))
            .is_err());
        assert!(list
            .authorize_image(&image("registry.local/app2", &d1))
            .is_err());
        assert!(list
            .authorize_image(&image("registry.local/ap", &d1))
            .is_err());
        assert!(ApprovedImages::default()
            .authorize_image(&image("registry.local/app", &d1))
            .is_err());
    }
}
