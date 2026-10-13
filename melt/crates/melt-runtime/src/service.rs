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

use crate::cgroup::{self, Cgroup};
use crate::error::{Error, Result};
use crate::health::{probe_once, Health, HealthCheck};
use crate::launch::{adopt, launch, Adoption, Container, Exit, LaunchSpec, Limits, Mount, Network};
use crate::reference::Digest;
use crate::rootless::{self, Access, HostFacts, Mode};
use crate::state::{self, SpecRecord, State};
use crate::store::ImageStore;
use crate::sys;

pub struct RuntimeConfig {
    /// Where the image store, unpacked layers, containers, and service state live. It must be on a file system
    /// overlayfs accepts as an upper directory (ext4, xfs, tmpfs), not on overlayfs.
    pub root: PathBuf,
    /// The cgroup under which each container gets its own, for example `/sys/fs/cgroup/melt`. Rootless, a relative
    /// path is made below the cgroup systemd delegated to the user, and an absolute path outside it keeps only
    /// its last part there.
    pub cgroup_root: PathBuf,
}

/// What to run, and how.
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    /// `[a-z0-9-]`, 1 to 63 characters. It is also the container's hostname.
    pub name: String,
    pub image: Digest,
    /// Replaces the image's `Cmd` when set. The image's `Entrypoint` is kept.
    pub args: Option<Vec<String>>,
    /// Added to the image's environment, replacing a variable of the same name.
    pub env: Vec<(String, String)>,
    pub limits: Limits,
    pub network: Network,
    pub health: HealthCheck,
    /// The default is true: the service cannot write to `/`. `/tmp`, `/run`, and `/dev/shm` stay writable.
    pub read_only_root: bool,
    /// How long `SIGTERM` has before the cgroup is killed.
    pub stop_grace: Duration,
    /// Replaces the image's `User` when set, resolved against the image's own passwd and group files.
    pub user: Option<String>,
    /// Host directories mounted into the container: volumes (read-write) and secrets (read-only).
    pub mounts: Vec<Mount>,
}

impl ServiceSpec {
    pub fn new(name: &str, image: Digest, health: HealthCheck) -> ServiceSpec {
        ServiceSpec {
            name: name.to_string(),
            image,
            args: None,
            env: Vec::new(),
            limits: Limits::default(),
            network: Network::Private,
            health,
            read_only_root: true,
            stop_grace: Duration::from_secs(10),
            user: None,
            mounts: Vec::new(),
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
    /// Why no container runs, when a runtime found it dead or refused its record.
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub blobs_removed: usize,
    pub layers_removed: usize,
}

struct Running {
    container: Container,
    spec: ServiceSpec,
}

pub struct Runtime {
    root: PathBuf,
    cgroup_root: PathBuf,
    access: Access,
    store: ImageStore,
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
    /// Check the host and open the runtime in [`Mode::from_euid`]: rootless for an ordinary user, root mode only
    /// when the process is root. Fails with [`Error::Host`] naming every missing prerequisite.
    pub fn open(config: RuntimeConfig) -> Result<Runtime> {
        Runtime::open_with(config, Mode::from_euid())
    }

    /// Check the host and open the runtime in `mode`. Root mode needs a root process. Rootless mode needs the
    /// `uidmap` helpers, a subordinate id range, a working user namespace, a kernel that mounts overlayfs inside
    /// one, and a delegated cgroup subtree. Every missing one is named in the error.
    pub fn open_with(config: RuntimeConfig, mode: Mode) -> Result<Runtime> {
        let (access, cgroup_root, delegated) = match mode {
            Mode::Root => {
                if sys::geteuid() != 0 {
                    return Err(Error::Host(
                        "root mode was asked for, and this process is not root; run as an ordinary user for rootless mode"
                            .into(),
                    ));
                }
                (Access::Root, config.cgroup_root.clone(), None)
            }
            Mode::Rootless => {
                let facts = HostFacts::probe();
                let problems = facts.problems();
                match (facts.id_map(), facts.cgroup.clone()) {
                    (Some(map), Ok(base)) if problems.is_empty() => {
                        let root = rootless::rootless_cgroup_root(&config.cgroup_root, &base);
                        (Access::Rootless(map), root, Some(base))
                    }
                    _ => {
                        return Err(Error::Host(format!(
                            "rootless mode is missing {} prerequisite(s):\n  - {}",
                            problems.len(),
                            problems.join("\n  - ")
                        )))
                    }
                }
            }
        };
        let root = config.root;
        let text = root.to_string_lossy();
        if !root.is_absolute() || text.contains(',') || text.contains(':') {
            return Err(Error::Host(format!(
                "runtime root {} must be an absolute path with no ',' or ':' (overlay options use them)",
                root.display()
            )));
        }
        fs::create_dir_all(&root)?;
        // The magic is a c_long on some targets and a c_uint on others.
        #[allow(clippy::unnecessary_cast)]
        let overlay = libc::OVERLAYFS_SUPER_MAGIC as i64;
        if sys::fs_type(&root)? == overlay {
            return Err(Error::Host(format!(
                "runtime root {} is on overlayfs, which cannot hold an overlay upper directory; use ext4, xfs, or tmpfs",
                root.display()
            )));
        }
        match &delegated {
            Some(base) => cgroup::prepare_root_rootless(&cgroup_root, base)?,
            None => cgroup::prepare_root(&cgroup_root)?,
        }
        fs::create_dir_all(root.join("containers"))?;
        state::prepare(&root.join("services"))?;
        let lock = RootLock::take(&root)?;
        let store = ImageStore::open(root.join("images"))?;
        let mut rt = Runtime {
            root,
            cgroup_root,
            access,
            store,
            services: Mutex::new(HashMap::new()),
            unreadable: HashMap::new(),
            _lock: lock,
            detached: false,
        };
        rt.recover()?;
        Ok(rt)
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
            let note = match (
                adopt(&record, &self.cgroup_root, &containers, &self.access),
                spec,
            ) {
                (Adoption::Adopted(container), Some(spec)) => {
                    self.services
                        .get_mut()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(name.clone(), Running { container, spec });
                    continue;
                }
                (Adoption::Adopted(container), None) => {
                    container.detach();
                    "the state file names a container but no spec, so it was not adopted"
                        .to_string()
                }
                (Adoption::Dead(why), _) => {
                    // Nothing runs in its cgroup, so its leftovers can go now.
                    let _ = Cgroup::existing(self.cgroup_root.join(&record.id)).remove();
                    let _ = self.access.remove_tree(&containers.join(&record.id));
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
    /// during deploy. Only cgroups under this runtime's own cgroup root, named by this runtime, are touched.
    fn sweep(&self, name: &str, keep: Option<&str>) {
        let Ok(entries) = fs::read_dir(&self.cgroup_root) else {
            return;
        };
        for e in entries.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            if Some(id.as_str()) == keep || !belongs(name, &id) || !e.path().is_dir() {
                continue;
            }
            let cg = Cgroup::existing(e.path());
            cg.kill();
            let _ = cg.remove();
            let _ = self
                .access
                .remove_tree(&self.root.join("containers").join(&id));
        }
    }

    pub fn store(&self) -> &ImageStore {
        &self.store
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The mode this runtime opened in.
    pub fn mode(&self) -> Mode {
        match self.access {
            Access::Root => Mode::Root,
            Access::Rootless(_) => Mode::Rootless,
        }
    }

    /// Remove a tree this runtime made, whoever owns its files (rootless: through the user namespace).
    pub(crate) fn remove_tree(&self, p: &Path) -> std::io::Result<()> {
        self.access.remove_tree(p)
    }

    /// The cgroup under which this runtime makes its containers' cgroups.
    pub fn cgroup_root(&self) -> &Path {
        &self.cgroup_root
    }

    /// Start a container from `spec` with no health gate, and hand it to the caller, who stops it. The service is
    /// not tracked and its digests are not recorded. This is for one-shot jobs.
    pub fn run(&self, spec: &ServiceSpec) -> Result<Container> {
        self.start(spec)
    }

    fn start(&self, spec: &ServiceSpec) -> Result<Container> {
        validate_name(&spec.name)?;
        let image = self.store.resolve(&spec.image)?;
        let id = format!(
            "{}-{}-{}",
            spec.name,
            &spec.image.hex()[..12],
            unique_suffix()
        );
        launch(
            &self.store,
            &self.cgroup_root,
            &self.root.join("containers"),
            &self.access,
            LaunchSpec {
                id,
                hostname: spec.name.clone(),
                image: &image,
                args: spec.args.clone(),
                env: spec.env.clone(),
                limits: spec.limits,
                network: spec.network,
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
        validate_name(&spec.name)?;
        let mut services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let keep = services
            .get(&spec.name)
            .map(|r| r.container.id().to_string());
        self.sweep(&spec.name, keep.as_deref());
        let container = self.start(spec)?;
        if let Err(reason) = wait_healthy(&container, &spec.health) {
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
        state.spec = Some(SpecRecord::from(spec));
        state.container = Some(record);
        state.note = None;
        self.write_state(&spec.name, &state)?;
        if let Some(old) = old {
            old.container.stop(old.spec.stop_grace)?;
        }
        Ok(Deployed {
            previous: state.previous.as_deref().map(Digest::parse).transpose()?,
            ..deployed
        })
    }

    /// Deploy the previous digest with the last spec. Rolling back twice returns to where you started. The digests
    /// and the spec are persisted, so this works after a runtime restart too.
    pub fn rollback(&self, name: &str) -> Result<Deployed> {
        let state = self.read_state(name)?;
        let previous = state
            .previous
            .clone()
            .ok_or_else(|| Error::Service(format!("{name} has no previous digest")))?;
        let spec = self.last_spec(name, &state)?;
        self.deploy(&ServiceSpec {
            image: Digest::parse(&previous)?,
            ..spec
        })
    }

    /// Deploy the current digest again with the last spec: for a service whose container died, was stopped, or
    /// whose record was refused. A running container is replaced as by [`Runtime::deploy`].
    pub fn restart(&self, name: &str) -> Result<Deployed> {
        let state = self.read_state(name)?;
        let current = state
            .current
            .clone()
            .ok_or_else(|| Error::Service(format!("{name} has never been deployed")))?;
        let spec = self.last_spec(name, &state)?;
        self.deploy(&ServiceSpec {
            image: Digest::parse(&current)?,
            ..spec
        })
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
        let mut services = self.services.lock().unwrap_or_else(|p| p.into_inner());
        let running = services
            .remove(name)
            .ok_or_else(|| Error::Service(format!("{name} is not running")))?;
        let exit = running.container.stop(running.spec.stop_grace)?;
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
            r.container.detach();
        }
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
            cgroup: running.map(|r| r.container.cgroup().to_path_buf()),
            adopted: running.is_some_and(|r| r.container.adopted()),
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
                self.access.remove_tree(&e.path())?;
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
            let _ = r.container.stop(r.spec.stop_grace);
        }
    }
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
