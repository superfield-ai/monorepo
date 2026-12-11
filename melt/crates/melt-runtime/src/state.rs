//! The persisted state of each service, `services/<name>.json` under the runtime root: its current and previous
//! digests, the spec it was deployed with, and the identity of its running container. A later runtime reads it to
//! adopt the container, report its health, replace it, roll it back, or restart it. See `docs/design/runtime.md`,
//! section Restart recovery.
//!
//! The directory is 0700 and each file 0600, owned by the runtime's user (root). A file is written to a fresh
//! temporary file in the same directory, synced, and renamed over the old one, and the directory is synced, so a
//! crash leaves either the old file or the new one. A file that is not a regular file, belongs to another user, is
//! writable by group or others, names another service, or has a field this version does not know is refused.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::health::{HealthCheck, Probe};
use crate::launch::{ContainerRecord, Limits, Mount, Network};
use crate::reference::Digest;
use crate::service::ServiceSpec;
use crate::sys;
use crate::unpriv::Tier;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct State {
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub previous: Option<String>,
    /// The spec of the last deploy, so a restarted runtime can health-check, roll back, and restart.
    #[serde(default)]
    pub spec: Option<SpecRecord>,
    /// The running container, while one runs.
    #[serde(default)]
    pub container: Option<ContainerRecord>,
    /// Why no container runs, when a runtime found it dead or refused its record.
    #[serde(default)]
    pub note: Option<String>,
    /// The launcher tier of the last deploy. A file from before tiers existed reads as none.
    #[serde(default)]
    pub tier: Option<Tier>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum ProbeRecord {
    Http {
        port: u16,
        path: String,
    },
    Tcp {
        port: u16,
    },
    Postgres {
        port: u16,
        user: String,
        database: String,
        password_file: String,
    },
    /// The admin role's CCSD broker. The record holds where it listens, never a password.
    #[serde(rename = "pg_broker")]
    PostgresBroker {
        endpoint: String,
        socket: u16,
        user: String,
        database: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpecRecord {
    pub name: String,
    pub image: String,
    pub args: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    pub memory_bytes: Option<u64>,
    pub pids: Option<u64>,
    pub cpu_millis: Option<u64>,
    pub network: Network,
    pub probe: ProbeRecord,
    pub probe_timeout_ms: u64,
    pub probe_interval_ms: u64,
    pub health_deadline_ms: u64,
    pub read_only_root: bool,
    pub stop_grace_ms: u64,
    /// The user the service was deployed with. A state file from before this field existed reads as none.
    #[serde(default)]
    pub user: Option<String>,
    /// The directories mounted into the container. The paths are recorded, never what the files hold.
    #[serde(default)]
    pub mounts: Vec<MountRecord>,
    #[serde(default)]
    pub tcp_ports: Vec<u16>,
    #[serde(default)]
    pub weak_isolation_ok: bool,
    /// The program that replaced the image's entrypoint. A state file from before this field existed reads as none.
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub peers: Vec<String>,
    /// The service ran as its own account (`ServiceSpec::own_account`). Older state reads as false.
    #[serde(default)]
    pub own_account: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MountRecord {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

fn ms(d: Duration) -> u64 {
    d.as_millis().min(u64::MAX as u128) as u64
}

impl From<&ServiceSpec> for SpecRecord {
    fn from(s: &ServiceSpec) -> SpecRecord {
        SpecRecord {
            name: s.name.clone(),
            image: s.image.to_string(),
            args: s.args.clone(),
            env: s.env.clone(),
            memory_bytes: s.limits.memory_bytes,
            pids: s.limits.pids,
            cpu_millis: s.limits.cpu_millis,
            network: s.network,
            probe: match &s.health.probe {
                Probe::Http { port, path } => ProbeRecord::Http {
                    port: *port,
                    path: path.clone(),
                },
                Probe::Tcp { port } => ProbeRecord::Tcp { port: *port },
                Probe::Postgres {
                    port,
                    user,
                    database,
                    password_file,
                    ..
                } => ProbeRecord::Postgres {
                    port: *port,
                    user: user.clone(),
                    database: database.clone(),
                    password_file: password_file.clone(),
                },
                Probe::PostgresBroker {
                    endpoint,
                    socket,
                    user,
                    database,
                } => ProbeRecord::PostgresBroker {
                    endpoint: endpoint.to_string_lossy().into_owned(),
                    socket: *socket,
                    user: user.clone(),
                    database: database.clone(),
                },
            },
            probe_timeout_ms: ms(s.health.timeout),
            probe_interval_ms: ms(s.health.interval),
            health_deadline_ms: ms(s.health.deadline),
            read_only_root: s.read_only_root,
            stop_grace_ms: ms(s.stop_grace),
            user: s.user.clone(),
            mounts: s
                .mounts
                .iter()
                .map(|m| MountRecord {
                    source: m.source.to_string_lossy().into_owned(),
                    target: m.target.clone(),
                    read_only: m.read_only,
                })
                .collect(),
            tcp_ports: s.tcp_ports.clone(),
            weak_isolation_ok: s.weak_isolation_ok,
            entrypoint: s.entrypoint.clone(),
            peers: s.peers.clone(),
            own_account: s.own_account,
        }
    }
}

impl SpecRecord {
    pub fn to_spec(&self) -> Result<ServiceSpec> {
        Ok(ServiceSpec {
            name: self.name.clone(),
            image: Digest::parse(&self.image)?,
            args: self.args.clone(),
            entrypoint: self.entrypoint.clone(),
            env: self.env.clone(),
            limits: Limits {
                memory_bytes: self.memory_bytes,
                pids: self.pids,
                cpu_millis: self.cpu_millis,
            },
            network: self.network,
            health: HealthCheck {
                probe: match &self.probe {
                    ProbeRecord::Http { port, path } => Probe::Http {
                        port: *port,
                        path: path.clone(),
                    },
                    ProbeRecord::Tcp { port } => Probe::Tcp { port: *port },
                    ProbeRecord::Postgres {
                        port,
                        user,
                        database,
                        password_file,
                    } => {
                        let source = self
                            .mounts
                            .iter()
                            .find(|m| m.target == "/run/secrets")
                            .map(|m| PathBuf::from(&m.source).join(password_file))
                            .ok_or_else(|| {
                                Error::Service("Postgres health probe has no secrets mount".into())
                            })?;
                        let password = fs::read_to_string(source).map_err(|e| {
                            Error::Service(format!("cannot read Postgres health secret: {e}"))
                        })?;
                        Probe::Postgres {
                            port: *port,
                            user: user.clone(),
                            database: database.clone(),
                            password: password.trim_end().into(),
                            password_file: password_file.clone(),
                        }
                    }
                    ProbeRecord::PostgresBroker {
                        endpoint,
                        socket,
                        user,
                        database,
                    } => Probe::PostgresBroker {
                        endpoint: PathBuf::from(endpoint),
                        socket: *socket,
                        user: user.clone(),
                        database: database.clone(),
                    },
                },
                timeout: Duration::from_millis(self.probe_timeout_ms),
                interval: Duration::from_millis(self.probe_interval_ms),
                deadline: Duration::from_millis(self.health_deadline_ms),
            },
            read_only_root: self.read_only_root,
            stop_grace: Duration::from_millis(self.stop_grace_ms),
            user: self.user.clone(),
            mounts: self
                .mounts
                .iter()
                .map(|m| Mount {
                    source: PathBuf::from(&m.source),
                    target: m.target.clone(),
                    read_only: m.read_only,
                })
                .collect(),
            tcp_ports: self.tcp_ports.clone(),
            weak_isolation_ok: self.weak_isolation_ok,
            peers: self.peers.clone(),
            own_account: self.own_account,
        })
    }
}

/// Create the state directory, owner-only.
pub(crate) fn prepare(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

fn refused(name: &str, why: String) -> Error {
    Error::Service(format!("state file of {name} refused: {why}"))
}

/// Read the state of `name`. A missing file is an empty state.
pub(crate) fn read(dir: &Path, name: &str) -> Result<State> {
    let p = path(dir, name);
    let meta = match fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_file() {
        return Err(refused(name, "it is not a regular file".into()));
    }
    if meta.uid() != sys::geteuid() {
        return Err(refused(
            name,
            format!("it belongs to uid {}, not the runtime's", meta.uid()),
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(refused(
            name,
            format!("its mode {:o} lets others write it", meta.mode() & 0o777),
        ));
    }
    let state: State = serde_json::from_slice(&fs::read(&p)?)
        .map_err(|e| refused(name, format!("it does not parse: {e}")))?;
    if let Some(spec) = &state.spec {
        if spec.name != name {
            return Err(refused(
                name,
                format!("it holds the spec of {:?}", spec.name),
            ));
        }
    }
    Ok(state)
}

/// Write the state of `name`: a new 0600 file, synced, renamed over the old one, and the directory synced.
pub(crate) fn write(dir: &Path, name: &str, state: &State) -> Result<()> {
    let tmp = dir.join(format!(
        ".{name}.json.tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let outcome = (|| -> Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(state).expect("state serialises"))?;
        f.sync_all()?;
        fs::rename(&tmp, path(dir, name))?;
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome
}

/// The services that have a state file.
pub(crate) fn names(dir: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if let Some(n) = name.strip_suffix(".json") {
            out.push(n.to_string());
        }
    }
    out.sort();
    Ok(out)
}
