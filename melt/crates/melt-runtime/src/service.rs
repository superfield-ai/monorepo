//! Services on one host: deploy a digest behind a health gate, replace it, roll back to the previous digest, stop
//! it, and collect images no service uses. The digests live in `services/<name>.json`. Running containers are
//! tracked in memory.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::cgroup;
use crate::error::{Error, Result};
use crate::health::{probe_once, Health, HealthCheck};
use crate::launch::{launch, Container, Exit, LaunchSpec, Limits, Network};
use crate::reference::Digest;
use crate::store::ImageStore;
use crate::sys;

pub struct RuntimeConfig {
    /// Where the image store, unpacked layers, containers, and service state live. It must be on a file system
    /// overlayfs accepts as an upper directory (ext4, xfs, tmpfs), not on overlayfs.
    pub root: PathBuf,
    /// The cgroup under which each container gets its own, for example `/sys/fs/cgroup/melt`.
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub blobs_removed: usize,
    pub layers_removed: usize,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    current: Option<String>,
    previous: Option<String>,
}

struct Running {
    container: Container,
    spec: ServiceSpec,
}

pub struct Runtime {
    root: PathBuf,
    cgroup_root: PathBuf,
    store: ImageStore,
    services: Mutex<HashMap<String, Running>>,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

impl Runtime {
    /// Check the host and open the runtime. Fails with [`Error::Host`] naming what is missing: root, cgroup v2, a
    /// controller, or a root directory overlayfs can use.
    pub fn open(config: RuntimeConfig) -> Result<Runtime> {
        if sys::geteuid() != 0 {
            return Err(Error::Host(
                "melt-runtime launches containers as root, and this process is not root".into(),
            ));
        }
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
        cgroup::prepare_root(&config.cgroup_root)?;
        fs::create_dir_all(root.join("containers"))?;
        fs::create_dir_all(root.join("services"))?;
        let store = ImageStore::open(root.join("images"))?;
        Ok(Runtime {
            root,
            cgroup_root: config.cgroup_root,
            store,
            services: Mutex::new(HashMap::new()),
        })
    }

    pub fn store(&self) -> &ImageStore {
        &self.store
    }

    pub fn root(&self) -> &Path {
        &self.root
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
            LaunchSpec {
                id,
                hostname: spec.name.clone(),
                image: &image,
                args: spec.args.clone(),
                env: spec.env.clone(),
                limits: spec.limits,
                network: spec.network,
                read_only_root: spec.read_only_root,
            },
        )
    }

    /// Start `spec.image` beside the running container, if any, and wait for its health check. A healthy new
    /// container replaces the old one, and the old digest becomes `previous`. An unhealthy one is stopped, and
    /// the old one keeps running untouched.
    pub fn deploy(&self, spec: &ServiceSpec) -> Result<Deployed> {
        let mut services = self.services.lock().unwrap_or_else(|p| p.into_inner());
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
        self.write_state(&spec.name, &state)?;
        if let Some(old) = old {
            old.container.stop(old.spec.stop_grace)?;
        }
        Ok(Deployed {
            previous: state.previous.as_deref().map(Digest::parse).transpose()?,
            ..deployed
        })
    }

    /// Deploy the previous digest with the running spec. Rolling back twice returns to where you started.
    pub fn rollback(&self, name: &str) -> Result<Deployed> {
        let state = self.read_state(name)?;
        let previous = state
            .previous
            .ok_or_else(|| Error::Service(format!("{name} has no previous digest")))?;
        let spec = {
            let services = self.services.lock().unwrap_or_else(|p| p.into_inner());
            services.get(name).map(|r| r.spec.clone()).ok_or_else(|| {
                Error::Service(format!(
                    "{name} is not running here, so its spec is unknown; deploy {previous} explicitly"
                ))
            })?
        };
        self.deploy(&ServiceSpec {
            image: Digest::parse(&previous)?,
            ..spec
        })
    }

    /// Stop the service's container and report how it ended. The digests stay recorded.
    pub fn stop(&self, name: &str) -> Result<Exit> {
        let running = self
            .services
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name)
            .ok_or_else(|| Error::Service(format!("{name} is not running")))?;
        running.container.stop(running.spec.stop_grace)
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
        for e in fs::read_dir(self.root.join("services"))? {
            let name = e?.file_name().to_string_lossy().into_owned();
            let Some(name) = name.strip_suffix(".json") else {
                continue;
            };
            let state = self.read_state(name)?;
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
                fs::remove_dir_all(e.path())?;
                report.layers_removed += 1;
            }
        }
        Ok(report)
    }

    fn state_path(&self, name: &str) -> PathBuf {
        self.root.join("services").join(format!("{name}.json"))
    }

    fn read_state(&self, name: &str) -> Result<State> {
        validate_name(name)?;
        match fs::read(self.state_path(name)) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| Error::Service(format!("state of {name} is unreadable: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn write_state(&self, name: &str, state: &State) -> Result<()> {
        let path = self.state_path(name);
        let tmp = path.with_extension("json.tmp");
        fs::write(
            &tmp,
            serde_json::to_vec_pretty(state).expect("state serialises"),
        )?;
        fs::rename(tmp, path)?;
        Ok(())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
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
    use super::validate_name;

    #[test]
    fn service_names() {
        assert!(validate_name("hello-1").is_ok());
        for bad in ["", "-a", "a-", "Hello", "a/b", "a.b", &"x".repeat(64)] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }
}
