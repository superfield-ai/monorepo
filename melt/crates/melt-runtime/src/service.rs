//! Services on one host: deploy a digest behind a health gate, replace it, roll back to the previous digest, stop
//! it, and collect images no service uses. Each service's digests, spec, and running container are persisted in
//! `services/<name>.json` (`state.rs`), so a runtime that restarts adopts the containers the last one started.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anomaly::trace::TraceContext;

use crate::cgroup::{self, Cgroup};
use crate::error::{Error, Result};
use crate::health::{probe_once, Health, HealthCheck};
use crate::launch::{adopt, launch, Adoption, Container, Exit, LaunchSpec, Limits, Mount, Network};
use crate::reference::{Digest, ImageRef};
use crate::registry::Registry;
use crate::rootless::Mode;
use crate::state::{self, SpecRecord, State};
use crate::store::{ImageStore, ResolvedImage};
use crate::sys;
use crate::telemetry::{Span, Telemetry, TelemetryConfig};
use crate::unpack::{ensure_layer, ensure_plain_layer, remove_tree};
use crate::unpriv::{self, Tier};
use crate::usage::Sampler;

pub struct RuntimeConfig {
    /// Where the image store, unpacked layers, containers, and service state live. It must be on a file system
    /// overlayfs accepts as an upper directory (ext4, xfs, tmpfs), not on overlayfs.
    pub root: PathBuf,
    /// The cgroup under which each container gets its own, for example `/sys/fs/cgroup/melt`. Only the root tier
    /// reads it.
    pub cgroup_root: PathBuf,
}

/// What to run, and how.
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    /// `[a-z0-9-]`, 1 to 63 characters. It is also the container's hostname.
    pub name: String,
    pub image: Digest,
    /// Replaces the image's `Cmd` when set. The image's `Entrypoint` is kept unless `entrypoint` is set.
    pub args: Option<Vec<String>>,
    /// Replaces the image's `Entrypoint` when set: the program of the image to run, and its first arguments. The
    /// image's `Cmd` is then dropped unless `args` is set, as `docker run --entrypoint` does, because that `Cmd` was
    /// written for the image's own entrypoint. Every tier reads it.
    pub entrypoint: Option<Vec<String>>,
    /// Added to the image's environment, replacing a variable of the same name.
    pub env: Vec<(String, String)>,
    pub limits: Limits,
    pub network: Network,
    /// With `Network::Bridge`, the names of the bridged services this one may reach, and that may reach it. A
    /// pair is linked when either side names the other. Any other network refuses a non-empty list.
    pub peers: Vec<String>,
    pub health: HealthCheck,
    /// The default is true: the service cannot write to `/`. `/tmp`, `/run`, and `/dev/shm` stay writable.
    pub read_only_root: bool,
    /// How long `SIGTERM` has before the cgroup is killed.
    pub stop_grace: Duration,
    /// Replaces the image's `User` when set, resolved against the image's own passwd and group files.
    pub user: Option<String>,
    /// Host directories mounted into the container: volumes (read-write) and secrets (read-only).
    pub mounts: Vec<Mount>,
    /// TCP ports the service may bind and connect to besides the health check's port. The unprivileged tier builds
    /// its Landlock rules from these and the probe port (0 allows a random port). The other tiers do not read it.
    pub tcp_ports: Vec<u16>,
    /// Accept weak isolation. The unprivileged tier has no network, user, or PID namespace, so it refuses a spec
    /// that asks for a private network or another user unless this is set. The other tiers ignore it.
    pub weak_isolation_ok: bool,
    /// Run as the numeric `user` itself, an account of its own (`accounts: separate`, "Separate accounts" in
    /// `docs/design/deploy.md`). The unprivileged tier, which otherwise runs every service as the invoking user,
    /// then switches to that UID and GID with no supplementary group and gives it the service's own directories.
    /// That needs `CAP_SETUID`, `CAP_SETGID`, `CAP_CHOWN` and `CAP_KILL` on the invoking account. A user that is not
    /// numeric, root or the invoking UID is refused. The root tier always runs as `user`.
    pub own_account: bool,
}

impl ServiceSpec {
    pub fn new(name: &str, image: Digest, health: HealthCheck) -> ServiceSpec {
        ServiceSpec {
            name: name.to_string(),
            image,
            args: None,
            entrypoint: None,
            env: Vec::new(),
            limits: Limits::default(),
            network: Network::Private,
            peers: Vec::new(),
            health,
            read_only_root: true,
            stop_grace: Duration::from_secs(10),
            user: None,
            mounts: Vec::new(),
            tcp_ports: Vec::new(),
            weak_isolation_ok: false,
            own_account: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deployed {
    pub name: String,
    pub digest: Digest,
    pub previous: Option<Digest>,
    pub container_id: String,
    pub pid: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    pub current: Option<Digest>,
    pub previous: Option<Digest>,
    pub health: Health,
    pub pid: Option<i32>,
    pub container_id: Option<String>,
    pub cgroup: Option<PathBuf>,
    /// The container was started by an earlier runtime process and adopted by this one.
    pub adopted: bool,
    /// The launcher tier of the service's last deploy.
    pub tier: Option<Tier>,
    /// Why no container runs, when a runtime found it dead or refused its record.
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub blobs_removed: usize,
    pub layers_removed: usize,
}

struct Running {
    /// Declared first, so it drops, and sampling ends, before the container is stopped.
    sampler: Option<Sampler>,
    container: Container,
    spec: ServiceSpec,
}

pub struct Runtime {
    root: PathBuf,
    cgroup_root: PathBuf,
    tier: Tier,
    /// What the probe found: why a better tier was not used, and limits the host cannot give.
    notes: Vec<String>,
    /// The unprivileged tier: the user's delegated cgroup, if there is one, and the layer cache.
    plain_cgroups: Option<PathBuf>,
    plain_cache: PathBuf,
    /// The unprivileged tier: whether a supervisor translates absolute image paths into the tree.
    plain_paths: bool,
    store: ImageStore,
    telemetry: Telemetry,
    services: Mutex<HashMap<String, Running>>,
    /// Services whose state file this runtime refused to read.
    unreadable: HashMap<String, String>,
    /// Held for the runtime's life. A second runtime on the same root cannot adopt the same containers.
    _lock: RootLock,
    detached: bool,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// The lock files (device, inode) this process holds, one per open runtime. A POSIX lock never conflicts with
/// another lock of the same process, so this set refuses a second runtime in this process.
static HELD_ROOTS: Mutex<BTreeSet<(u64, u64)>> = Mutex::new(BTreeSet::new());

/// The exclusive lock on `<root>/lock`. It is a POSIX record lock, which belongs to this process and is never
/// inherited, so a child that any thread forks cannot keep the root locked after the runtime is dropped. See
/// `docs/design/runtime.md`, section One runtime per root.
struct RootLock {
    file: Option<File>,
    key: (u64, u64),
}

impl RootLock {
    fn take(root: &Path) -> Result<RootLock> {
        let path = root.join("lock");
        let refuse = |why: String| {
            Error::Host(format!(
                "another runtime holds {} ({why}); one runtime per root",
                root.display()
            ))
        };
        let mut held = HELD_ROOTS.lock().unwrap_or_else(|p| p.into_inner());
        // Check before opening: closing a second descriptor of a held lock file would release its POSIX lock.
        if let Ok(m) = fs::metadata(&path) {
            if held.contains(&(m.dev(), m.ino())) {
                return Err(refuse("a runtime in this process".into()));
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        let m = file.metadata()?;
        let key = (m.dev(), m.ino());
        if held.contains(&key) {
            return Err(refuse("a runtime in this process".into()));
        }
        sys::lock_exclusive(&file).map_err(|e| refuse(e.to_string()))?;
        held.insert(key);
        Ok(RootLock {
            file: Some(file),
            key,
        })
    }
}

impl Drop for RootLock {
    fn drop(&mut self) {
        let mut held = HELD_ROOTS.lock().unwrap_or_else(|p| p.into_inner());
        // Close first, under the registry lock, so no new runtime in this process opens the file in between.
        drop(self.file.take());
        held.remove(&self.key);
    }
}

impl Runtime {
    /// Probe the host and open the runtime on the first tier that works: root, then unprivileged. It never requires
    /// root. Root is an explicit opt-in. Fails with [`Error::Host`] naming why each tier did not work. As root, the
    /// root tier's checks apply: cgroup v2, a controller, and a root directory overlayfs can use.
    pub fn open(config: RuntimeConfig) -> Result<Runtime> {
        Self::open_on(config, Self::choose_tier()?)
    }

    /// The tier [`Runtime::open`] would choose on this host, probed the same way. It opens nothing and writes
    /// nothing, so `melt deploy plan` can check a spec against the tier without touching the runtime root.
    pub fn probe_tier() -> Result<Tier> {
        Self::choose_tier().map(|c| c.tier)
    }

    fn choose_tier() -> Result<unpriv::Chosen> {
        unpriv::choose(
            sys::geteuid(),
            unpriv::cap_from_env().map_err(Error::Host)?,
            unpriv::probe_unprivileged,
        )
        .map_err(Error::Host)
    }

    fn open_on(config: RuntimeConfig, chosen: unpriv::Chosen) -> Result<Runtime> {
        let tier = chosen.tier;
        let cgroup_root = config.cgroup_root;
        let root = config.root;
        let text = root.to_string_lossy();
        if !root.is_absolute() || text.contains(',') || text.contains(':') {
            return Err(Error::Host(format!(
                "runtime root {} must be an absolute path with no ',' or ':' (overlay options use them)",
                root.display()
            )));
        }
        fs::create_dir_all(&root)?;
        let mut notes = chosen.skipped;
        let (mut plain_cgroups, mut plain_cache, mut plain_paths) = (None, PathBuf::new(), false);
        match tier {
            Tier::Root => {
                // The magic is a c_long on some targets and a c_uint on others.
                #[allow(clippy::unnecessary_cast)]
                let overlay = libc::OVERLAYFS_SUPER_MAGIC as i64;
                if sys::fs_type(&root)? == overlay {
                    return Err(Error::Host(format!(
                        "runtime root {} is on overlayfs, which cannot hold an overlay upper directory; use ext4, xfs, or tmpfs",
                        root.display()
                    )));
                }
                cgroup::prepare_root(&cgroup_root)?;
            }
            Tier::Unprivileged => {
                plain_cache = unpriv::cache_dir().map_err(Error::Host)?;
                let (cgroups, note) = unpriv::delegated_cgroups();
                plain_cgroups = cgroups;
                notes.extend(note);
                match crate::translate::available() {
                    Ok(()) => plain_paths = true,
                    Err(why) => notes.push(why),
                }
            }
        }
        fs::create_dir_all(root.join("containers"))?;
        state::prepare(&root.join("services"))?;
        let lock = RootLock::take(&root)?;
        let store = ImageStore::open(root.join("images"))?;
        let mut rt = Runtime {
            root,
            cgroup_root,
            tier,
            notes,
            plain_cgroups,
            plain_cache,
            plain_paths,
            store,
            telemetry: Telemetry::default(),
            services: Mutex::new(HashMap::new()),
            unreadable: HashMap::new(),
            _lock: lock,
            detached: false,
        };
        rt.recover()?;
        Ok(rt)
    }

    /// Emit one span per lifecycle step to `config.sink`, scoped to its tenant. See `telemetry.rs`.
    pub fn with_telemetry(mut self, config: TelemetryConfig) -> Runtime {
        self.telemetry = Telemetry::new(config);
        self
    }

    /// Pull `reference` into the store by digest, as one `pull` span of `service`.
    pub fn pull(&self, service: &str, registry: &Registry, reference: &ImageRef) -> Result<Digest> {
        let span = self
            .telemetry
            .span("pull", None)
            .service(service)
            .digest(reference.digest());
        span.end(
            self.store.pull(registry, reference),
            anomaly::code_function!(),
        )
    }

    /// The tier this runtime chose.
    pub fn tier(&self) -> Tier {
        self.tier
    }

    /// What the probe found: why a better tier was not used, and limits this host cannot give.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// The warning `melt` prints before it runs services on this runtime, when its tier isolates weakly.
    pub fn warning(&self) -> Option<String> {
        self.tier.warning().map(|w| {
            let mut out = w.to_string();
            for n in self
                .notes
                .iter()
                .filter(|n| n.starts_with("no cgroup limits"))
            {
                out.push_str(". ");
                out.push_str(n);
            }
            out
        })
    }

    /// The cgroup under which containers of this runtime get their own, when there is one.
    fn container_cgroups(&self) -> Option<&Path> {
        match self.tier {
            Tier::Unprivileged => self.plain_cgroups.as_deref(),
            _ => Some(&self.cgroup_root),
        }
    }

    /// Adopt every container a state file names, after verifying it is the container that was recorded. A dead
    /// container is cleaned up and noted. A record whose PID is not the container is refused and noted, and its
    /// process is not touched.
    fn recover(&mut self) -> Result<()> {
        let containers = self.root.join("containers");
        for name in state::names(&self.services_dir())? {
            if validate_name(&name).is_err() {
                continue;
            }
            let mut st = match state::read(&self.services_dir(), &name) {
                Ok(st) => st,
                Err(e) => {
                    self.unreadable.insert(name, e.to_string());
                    continue;
                }
            };
            let Some(record) = st.container.clone() else {
                continue;
            };
            let spec = st.spec.as_ref().map(SpecRecord::to_spec).transpose()?;
            if record.tier != self.tier {
                st.container = None;
                st.note = Some(format!(
                    "the container was started by the {} tier and this runtime is the {} tier, so it was not adopted",
                    record.tier, self.tier
                ));
                state::write(&self.services_dir(), &name, &st)?;
                continue;
            }
            let note = match (adopt(&record, self.container_cgroups(), &containers), spec) {
                (Adoption::Adopted(container), Some(spec)) => {
                    // Telemetry is wired after `open`, so an adopted container is not sampled.
                    self.services
                        .get_mut()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(
                            name.clone(),
                            Running {
                                sampler: None,
                                container,
                                spec,
                            },
                        );
                    continue;
                }
                (Adoption::Adopted(container), None) => {
                    container.detach();
                    "the state file names a container but no spec, so it was not adopted"
                        .to_string()
                }
                (Adoption::Dead(why), _) => {
                    // Nothing runs in its cgroup, so its leftovers can go now.
                    if let Some(cg) = self.container_cgroups() {
                        let _ = Cgroup::existing(cg.join(&record.id)).remove();
                    }
                    let dir = containers.join(&record.id);
                    let _ = if self.tier == Tier::Unprivileged {
                        crate::unpriv::remove_container_dir(&dir)
                    } else {
                        remove_tree(&dir)
                    };
                    why
                }
                (Adoption::Refused(why), _) => why,
            };
            st.container = None;
            st.note = Some(note);
            state::write(&self.services_dir(), &name, &st)?;
        }
        Ok(())
    }

    fn services_dir(&self) -> PathBuf {
        self.root.join("services")
    }

    /// Kill and remove containers of `name` that no runtime tracks: leftovers of a refused record or of a crash
    /// during deploy. Only cgroups under this runtime's own cgroup root, named by this runtime, are touched. On the
    /// unprivileged tier every runtime of the user shares one delegated cgroup, so a cgroup counts as this runtime's
    /// only when its container directory is under this runtime's root. Otherwise another runtime's service of the
    /// same name would be killed.
    fn sweep(&self, name: &str, keep: Option<&str>) {
        let Some(cgroups) = self.container_cgroups() else {
            return;
        };
        let Ok(entries) = fs::read_dir(cgroups) else {
            return;
        };
        for e in entries.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            if Some(id.as_str()) == keep || !belongs(name, &id) || !e.path().is_dir() {
                continue;
            }
            if self.tier == Tier::Unprivileged && !self.root.join("containers").join(&id).is_dir() {
                continue;
            }
            let cg = Cgroup::existing(e.path());
            cg.kill();
            let _ = cg.remove();
            let dir = self.root.join("containers").join(&id);
            let _ = if self.tier == Tier::Unprivileged {
                crate::unpriv::remove_container_dir(&dir)
            } else {
                remove_tree(&dir)
            };
        }
    }

    pub fn store(&self) -> &ImageStore {
        &self.store
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The launcher mode this runtime reports. Every tier reports root mode, so tiers are told apart by
    /// [`Runtime::tier`].
    pub fn mode(&self) -> Mode {
        Mode::Root
    }

    /// The cgroup under which this runtime makes its containers' cgroups.
    pub fn cgroup_root(&self) -> &Path {
        &self.cgroup_root
    }

    /// Start a container from `spec` with no health gate, and hand it to the caller, who stops it. The service is
    /// not tracked and its digests are not recorded. This is for one-shot jobs.
    pub fn run(&self, spec: &ServiceSpec) -> Result<Container> {
        self.start(spec, None).map(|(c, _)| c)
    }

    /// Unpack the image's layers, so the `unpack` step is its own span. Launching finds them ready.
    fn unpack(&self, image: &ResolvedImage) -> Result<()> {
        for layer in &image.layers {
            match self.tier {
                Tier::Unprivileged => ensure_plain_layer(&self.store, layer, &self.plain_cache)?,
                _ => ensure_layer(&self.store, layer)?,
            };
        }
        Ok(())
    }

    /// Start a container. The `start` span is the parent of the workload's spans: its context is the workload's
    /// `TRACEPARENT`. `parent` is the span of the operation that asked.
    fn start(
        &self,
        spec: &ServiceSpec,
        parent: Option<&TraceContext>,
    ) -> Result<(Container, Option<TraceContext>)> {
        validate_name(&spec.name)?;
        validate_peers(spec)?;
        let image = self.store.resolve(&spec.image)?;
        self.telemetry
            .span("unpack", parent)
            .service(&spec.name)
            .digest(&spec.image)
            .end(self.unpack(&image), anomaly::code_function!())?;
        let span = self
            .telemetry
            .span("start", parent)
            .service(&spec.name)
            .digest(&spec.image)
            .redact(&spec.env);
        let traced;
        let spec = match span.traceparent() {
            Some(tp) => {
                traced = ServiceSpec {
                    env: spec
                        .env
                        .iter()
                        .filter(|(k, _)| k != "TRACEPARENT")
                        .cloned()
                        .chain([("TRACEPARENT".to_string(), tp)])
                        .collect(),
                    ..spec.clone()
                };
                &traced
            }
            None => spec,
        };
        let ctx = span.ctx().cloned();
        let container = span.end(self.launch_image(spec, &image), anomaly::code_function!())?;
        Ok((container, ctx))
    }

    /// Begin sampling the usage of `container`. The exemplar of its points is the span that started it.
    fn sampler(
        &self,
        container: &Container,
        service: &str,
        start: Option<&TraceContext>,
    ) -> Option<Sampler> {
        self.telemetry
            .sampler(container.cgroup(), service, container.id(), start)
    }

    fn launch_image(&self, spec: &ServiceSpec, image: &ResolvedImage) -> Result<Container> {
        let id = format!(
            "{}-{}-{}",
            spec.name,
            &spec.image.hex()[..12],
            unique_suffix()
        );
        if self.tier == Tier::Unprivileged {
            return unpriv::launch(unpriv::Launch {
                id,
                spec,
                image,
                store: &self.store,
                containers: &self.root.join("containers"),
                cache: &self.plain_cache,
                cgroups: self.plain_cgroups.as_deref(),
                translate_paths: self.plain_paths,
            });
        }
        launch(
            &self.store,
            &self.cgroup_root,
            &self.root.join("containers"),
            LaunchSpec {
                id,
                hostname: spec.name.clone(),
                image,
                args: spec.args.clone(),
                entrypoint: spec.entrypoint.clone(),
                env: spec.env.clone(),
                limits: spec.limits,
                network: spec.network,
                peers: spec.peers.clone(),
                read_only_root: spec.read_only_root,
                user: spec.user.clone(),
                mounts: spec.mounts.clone(),
            },
        )
    }

    /// Start `spec.image` beside the running container, if any, and wait for its health check. A healthy new
    /// container replaces the old one, and the old digest becomes `previous`. An unhealthy one is stopped, and
    /// the old one keeps running untouched.
    pub fn deploy(&self, spec: &ServiceSpec) -> Result<Deployed> {
        let mut op = self
            .telemetry
            .span("deploy", None)
            .service(&spec.name)
            .digest(&spec.image)
            .redact(&spec.env);
        let parent = op.ctx().cloned();
        let r = self.deploy_in(spec, parent.as_ref(), &mut op);
        op.end(r, anomaly::code_function!())
    }

    /// `op` is the lifecycle span of the operation. It gets the usage of the container this deploy replaced.
    fn deploy_in(
        &self,
        spec: &ServiceSpec,
        parent: Option<&TraceContext>,
        op: &mut Span<'_>,
    ) -> Result<Deployed> {
        validate_name(&spec.name)?;
        let mut services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let keep = services
            .get(&spec.name)
            .map(|r| r.container.id().to_string());
        self.sweep(&spec.name, keep.as_deref());
        let (container, started) = self.start(spec, parent)?;
        let healthy = self
            .telemetry
            .span("healthy", parent)
            .service(&spec.name)
            .digest(&spec.image)
            .redact(&spec.env)
            .end(
                wait_healthy(&container, &spec.health),
                anomaly::code_function!(),
            );
        if let Err(reason) = healthy {
            let tail = container.log_tail(2048);
            let _ = container.stop(Duration::ZERO);
            return Err(Error::Unhealthy(format!(
                "{} at {}: {reason}; log tail: {tail}",
                spec.name, spec.image
            )));
        }
        let deployed = Deployed {
            name: spec.name.clone(),
            digest: spec.image.clone(),
            previous: None,
            container_id: container.id().to_string(),
            pid: container.pid(),
        };
        let record = container.record()?;
        let old = services.insert(
            spec.name.clone(),
            Running {
                sampler: self.sampler(&container, &spec.name, started.as_ref()),
                container,
                spec: spec.clone(),
            },
        );
        let mut state = self.read_state(&spec.name)?;
        let current = state.current.take();
        if current.as_deref() != Some(&spec.image.to_string()) {
            state.previous = current;
        }
        state.current = Some(spec.image.to_string());
        state.tier = Some(self.tier);
        state.spec = Some(SpecRecord::from(spec));
        state.container = Some(record);
        state.note = None;
        self.write_state(&spec.name, &state)?;
        if let Some(old) = old {
            // Sampling ends before the container does.
            drop(old.sampler);
            // A bridged service's peers resolve its name to the old container until now. The new one is healthy, so
            // the name moves to it first, and the old one then drains. A failure here still stops the old one: its
            // cleanup rewrites the policy and the hosts files with the same tools, and reports the host's refusal.
            if old.container.network() == Network::Bridge {
                let _ = old.container.retire_name();
                // A peer that looked the name up just before the move still connects to the old address. It gets
                // this long to do so before the old one is asked to stop.
                sleep(NAME_SETTLE);
            }
            let mut stop = self
                .telemetry
                .span("stop", parent)
                .service(&old.spec.name)
                .digest(&old.spec.image)
                .container(old.container.id());
            let exit = old
                .container
                .stop_with(self.stop_signal(&old.spec.image), old.spec.stop_grace);
            let usage = old.container.final_usage();
            stop.set_usage(usage.clone());
            op.set_usage(usage);
            stop.end(exit, anomaly::code_function!())?;
        }
        Ok(Deployed {
            previous: state.previous.as_deref().map(Digest::parse).transpose()?,
            ..deployed
        })
    }

    /// Deploy the previous digest with the last spec. Rolling back twice returns to where you started. The digests
    /// and the spec are persisted, so this works after a runtime restart too.
    pub fn rollback(&self, name: &str) -> Result<Deployed> {
        let mut op = self.telemetry.span("rollback", None).service(name);
        let parent = op.ctx().cloned();
        let r = self.rollback_in(name, parent.as_ref(), &mut op);
        op.end(r, anomaly::code_function!())
    }

    fn rollback_in(
        &self,
        name: &str,
        parent: Option<&TraceContext>,
        op: &mut Span<'_>,
    ) -> Result<Deployed> {
        let state = self.read_state(name)?;
        let previous = state
            .previous
            .clone()
            .ok_or_else(|| Error::Service(format!("{name} has no previous digest")))?;
        op.set_digest(&previous);
        let spec = self.last_spec(name, &state)?;
        op.set_redact(&spec.env);
        self.deploy_in(
            &ServiceSpec {
                image: Digest::parse(&previous)?,
                ..spec
            },
            parent,
            op,
        )
    }

    /// Deploy the current digest again with the last spec: for a service whose container died, was stopped, or
    /// whose record was refused. A running container is replaced as by [`Runtime::deploy`].
    pub fn restart(&self, name: &str) -> Result<Deployed> {
        let mut op = self.telemetry.span("restart", None).service(name);
        let parent = op.ctx().cloned();
        let r = self.restart_in(name, parent.as_ref(), &mut op);
        op.end(r, anomaly::code_function!())
    }

    fn restart_in(
        &self,
        name: &str,
        parent: Option<&TraceContext>,
        op: &mut Span<'_>,
    ) -> Result<Deployed> {
        let state = self.read_state(name)?;
        let current = state
            .current
            .clone()
            .ok_or_else(|| Error::Service(format!("{name} has never been deployed")))?;
        op.set_digest(&current);
        let spec = self.last_spec(name, &state)?;
        op.set_redact(&spec.env);
        self.deploy_in(
            &ServiceSpec {
                image: Digest::parse(&current)?,
                ..spec
            },
            parent,
            op,
        )
    }

    fn last_spec(&self, name: &str, state: &State) -> Result<ServiceSpec> {
        if let Some(r) = self
            .services
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
        {
            return Ok(r.spec.clone());
        }
        state
            .spec
            .as_ref()
            .ok_or_else(|| Error::Service(format!("{name} has no recorded spec")))?
            .to_spec()
    }

    /// Stop the service's container and report how it ended. The digests and the spec stay recorded, so
    /// [`Runtime::restart`] and [`Runtime::rollback`] still work.
    pub fn stop(&self, name: &str) -> Result<Exit> {
        let mut op = self.telemetry.span("stop", None).service(name);
        let r = self.stop_in(name, &mut op);
        op.end(r, anomaly::code_function!())
    }

    fn stop_in(&self, name: &str, op: &mut Span<'_>) -> Result<Exit> {
        let mut services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let running = services
            .remove(name)
            .ok_or_else(|| Error::Service(format!("{name} is not running")))?;
        op.set_digest(&running.spec.image);
        // Sampling ends before the container does.
        drop(running.sampler);
        let exit = running.container.stop_with(
            self.stop_signal(&running.spec.image),
            running.spec.stop_grace,
        );
        op.set_usage(running.container.final_usage());
        let exit = exit?;
        let mut state = self.read_state(name)?;
        state.container = None;
        state.note = None;
        self.write_state(name, &state)?;
        Ok(exit)
    }

    /// Leave every container running and exit this runtime without stopping them, so a later runtime adopts
    /// them: an upgrade of the host process, or a `melt deploy` command that returns. Dropping a runtime stops
    /// its containers instead.
    pub fn detach(mut self) {
        self.detached = true;
        let services = std::mem::take(self.services.get_mut().unwrap_or_else(|p| p.into_inner()));
        for (_, r) in services {
            drop(r.sampler);
            r.container.detach();
        }
    }

    /// The signal that asks a container of `image` to stop: the image's own `StopSignal`, as `docker stop` reads it,
    /// or `SIGTERM` when the image names none, names one this launcher does not know, or cannot be read.
    fn stop_signal(&self, image: &Digest) -> i32 {
        self.store
            .resolve(image)
            .ok()
            .and_then(|i| i.process().and_then(|p| p.stop_signal.clone()))
            .and_then(|s| parse_stop_signal(&s))
            .unwrap_or(libc::SIGTERM)
    }

    /// [`Runtime::status`] for a decision that ends a container. One failed probe of a live process does not make
    /// it unhealthy: on a loaded host a probe can run past its limit while the service is fine. The probe is tried
    /// again, at the health check's interval, for as long as a new container of the service gets to become healthy
    /// (the check's deadline). A service whose process is gone reads `Stopped` at once.
    pub fn settled_status(&self, name: &str) -> Result<ServiceStatus> {
        let mut status = self.status(name)?;
        if status.health != Health::Unhealthy {
            return Ok(status);
        }
        let check = {
            let services = self.services.lock().unwrap_or_else(|p| p.into_inner());
            match services.get(name) {
                Some(r) => r.spec.health.clone(),
                None => return Ok(status),
            }
        };
        let deadline = Instant::now() + check.deadline;
        while status.health == Health::Unhealthy && Instant::now() < deadline {
            sleep(check.interval);
            status = self.status(name)?;
        }
        Ok(status)
    }

    pub fn status(&self, name: &str) -> Result<ServiceStatus> {
        let state = self.read_state(name)?;
        let services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let running = services.get(name);
        let health = match running {
            None => Health::Stopped,
            Some(r) if r.container.try_wait()?.is_some() => Health::Stopped,
            Some(r) => match probe_once(&r.container, &r.spec.health) {
                Ok(()) => Health::Healthy,
                Err(_) => Health::Unhealthy,
            },
        };
        Ok(ServiceStatus {
            current: state.current.as_deref().map(Digest::parse).transpose()?,
            previous: state.previous.as_deref().map(Digest::parse).transpose()?,
            health,
            pid: running.map(|r| r.container.pid()),
            container_id: running.map(|r| r.container.id().to_string()),
            cgroup: running
                .map(|r| r.container.cgroup().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty()),
            adopted: running.is_some_and(|r| r.container.adopted()),
            tier: state.tier,
            note: if running.is_some() { None } else { state.note },
        })
    }

    /// Run `f` with the service's running container.
    pub fn with_container<T>(&self, name: &str, f: impl FnOnce(&Container) -> T) -> Result<T> {
        let services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let r = services
            .get(name)
            .ok_or_else(|| Error::Service(format!("{name} is not running")))?;
        Ok(f(&r.container))
    }

    /// Delete every blob and unpacked layer that no service's `current` or `previous` image uses. An image that
    /// was imported but never deployed is deleted too.
    pub fn gc(&self) -> Result<GcReport> {
        let _services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let mut keep: BTreeSet<Digest> = BTreeSet::new();
        for name in state::names(&self.services_dir())? {
            let state = self.read_state(&name)?;
            for d in [state.current, state.previous].into_iter().flatten() {
                let image = self.store.resolve(&Digest::parse(&d)?)?;
                keep.extend(image.blobs());
            }
        }
        let mut report = GcReport::default();
        for d in self.store.blobs()? {
            if !keep.contains(&d) {
                fs::remove_file(self.store.blob_path(&d))?;
                report.blobs_removed += 1;
            }
        }
        for e in fs::read_dir(self.store.root().join("layers"))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let used = Digest::parse(&format!("sha256:{name}")).is_ok_and(|d| keep.contains(&d));
            if !used {
                remove_tree(&e.path())?;
                report.layers_removed += 1;
            }
        }
        Ok(report)
    }

    fn read_state(&self, name: &str) -> Result<State> {
        validate_name(name)?;
        if let Some(why) = self.unreadable.get(name) {
            return Err(Error::Service(why.clone()));
        }
        state::read(&self.services_dir(), name)
    }

    fn write_state(&self, name: &str, state: &State) -> Result<()> {
        state::write(&self.services_dir(), name, state)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        let services = std::mem::take(self.services.get_mut().unwrap_or_else(|p| p.into_inner()));
        for (_, r) in services {
            let signal = self.stop_signal(&r.spec.image);
            let _ = r.container.stop_with(signal, r.spec.stop_grace);
        }
    }
}

/// An image's `StopSignal` as a signal number: a name with or without `SIG`, or a number. `None` for anything else.
fn parse_stop_signal(s: &str) -> Option<i32> {
    let s = s.trim();
    if let Ok(n) = s.parse::<i32>() {
        return (1..=64).contains(&n).then_some(n);
    }
    let upper = s.to_ascii_uppercase();
    Some(match upper.strip_prefix("SIG").unwrap_or(&upper) {
        "TERM" => libc::SIGTERM,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "HUP" => libc::SIGHUP,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "WINCH" => libc::SIGWINCH,
        "KILL" => libc::SIGKILL,
        _ => return None,
    })
}

fn wait_healthy(c: &Container, check: &HealthCheck) -> std::result::Result<(), String> {
    let deadline = Instant::now() + check.deadline;
    loop {
        match c.try_wait() {
            Ok(Some(exit)) => return Err(format!("PID 1 exited ({exit:?}) before it was healthy")),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        let last = match probe_once(c, check) {
            Ok(()) => return Ok(()),
            Err(why) => why,
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "not healthy within {:?}; last probe: {last}",
                check.deadline
            ));
        }
        sleep(check.interval);
    }
}

/// How long a replaced bridged container keeps serving after its name moved to its replacement, before `SIGTERM`
/// (docs/decisions.md, 4 Nov 2026).
const NAME_SETTLE: Duration = Duration::from_millis(500);

/// Peers only mean something on the bridge, and each one must be a name a service can carry.
fn validate_peers(spec: &ServiceSpec) -> Result<()> {
    if spec.network != Network::Bridge {
        if !spec.peers.is_empty() {
            return Err(Error::Invalid(format!(
                "{} names peers, and peers need network bridge",
                spec.name
            )));
        }
        return Ok(());
    }
    for peer in &spec.peers {
        validate_name(peer)?;
        if *peer == spec.name {
            return Err(Error::Invalid(format!(
                "{} names itself as a peer",
                spec.name
            )));
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(Error::Service(format!(
            "service name {name:?} must be 1 to 63 of [a-z0-9-], not starting or ending with '-'"
        )))
    }
}

/// Whether container `id` is one of service `name`'s: `<name>-<12 hex>-<hex>`, as [`Runtime`] names them.
fn belongs(name: &str, id: &str) -> bool {
    let Some(rest) = id.strip_prefix(name).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    let Some((digest, suffix)) = rest.split_once('-') else {
        return false;
    };
    let hex = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    digest.len() == 12 && hex(digest) && hex(suffix)
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}{:x}",
        nanos & 0xffff_ffff,
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::{belongs, validate_name};

    #[test]
    fn container_ids_belong_to_one_service() {
        assert!(belongs("a", "a-0123456789ab-ff01"));
        assert!(
            !belongs("a", "a-b-0123456789ab-ff01"),
            "a-b is another service"
        );
        assert!(!belongs("a", "ab-0123456789ab-ff01"));
        assert!(!belongs("a", "a-0123456789ab"));
        assert!(!belongs("a", "a-0123456789ab-ff-01"));
    }

    #[test]
    fn service_names() {
        assert!(validate_name("hello-1").is_ok());
        for bad in ["", "-a", "a-", "Hello", "a/b", "a.b", &"x".repeat(64)] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }
}
