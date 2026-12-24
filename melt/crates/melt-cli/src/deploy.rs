//! `melt deploy`: run a release on a host as digest-pinned OCI images through `melt-runtime` (docs/design/runtime.md,
//! docs/design/deploy.md). No Kubernetes, no Docker daemon.
//!
//! A deploy spec is one YAML file. It names the runtime root, an ordered list of one-shot `jobs` (a schema seed, for
//! example), and an ordered list of `services`. Every image is named by digest. A secret is a host file that the
//! service sees under `/run/secrets` through a read-only mount. A volume is a host directory that survives a
//! release. A secret never travels in an environment variable, and the spec refuses a variable that looks like one.
//!
//! One run does this:
//!
//! 1. Parse and check the spec, then make sure every image is in the runtime's store, verified by digest.
//! 2. Work out what changed. A service changed when its fingerprint (its whole configuration and the hash of each
//!    secret) is not the one recorded for the last release, or when it does not run healthy on that digest. When
//!    nothing changed the run ends here, so the same release twice changes nothing.
//! 3. Run each job to the end. A job that fails stops the run before any service is touched. With `snapshot:`, the
//!    first guarded job is preceded by a labeled, verified dump of the database (`snapshot.rs`), and a snapshot
//!    that cannot be taken stops the run the same way. `melt deploy restore` returns the database to a label.
//! 4. Roll the services out in order. A service on the host network stops first, because the new container
//!    would fight the old one for its ports. On the unprivileged tier every service is on the host network, since
//!    the tier has no network namespace, so every replaced service stops first. Any other service starts beside
//!    the old one, which keeps serving until the new one is healthy. A bridged service's peers resolve its name
//!    to the old container until then (melt-runtime `net.rs`). A spec that names `network: bridge` on any tier
//!    but root is refused before step 1 touches the store.
//! 5. A service that never becomes healthy, or a service that is unhealthy at the end, rolls the whole release
//!    back: every service the run replaced is deployed again from its recorded configuration, and a service the
//!    release added is stopped.
//! 6. On success the release is recorded, and the containers are left running for the next `melt deploy`.
//!
//! State lives under `<root>/deploy/`: `current.json` (the last good release, atomically replaced) and
//! `deployments.jsonl` (one line per run that did something). Neither file holds a secret.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use melt_runtime::fastenv_token::TokenSource;
use melt_runtime::{
    Digest, Exit, Health, HealthCheck, ImageRef, Limits, Mount, Network, Probe, Registry, Runtime,
    RuntimeConfig, ServiceSpec, Tier, Trust,
};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

pub(crate) mod backup;
pub(crate) mod pg_rotation;
pub(crate) mod pg_session;
pub(crate) mod plan;
pub(crate) mod snapshot;
pub(crate) mod telemetry_readers;

/// Where a service sees its secrets.
pub const SECRETS_TARGET: &str = "/run/secrets";
const MAX_SECRET_BYTES: u64 = 1 << 20;
const DEFAULT_JOB_TIMEOUT_SECS: u64 = 600;
/// The variable that carries a job's SCRAM-SHA-256 verifier from CCSD (`scram_verifier` in the spec). melt deploy sets
/// it when it runs the job, from CCSD's answer, and never writes it to a file or a record. A spec cannot set it.
pub const SCRAM_VERIFIER_ENV: &str = "MELT_PG_ADMIN_VERIFIER";
const CA_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

// ---------------------------------------------------------------------------------------------------------------
// The spec
// ---------------------------------------------------------------------------------------------------------------

/// One service or one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workload {
    pub name: String,
    /// `[registry/]repository[:tag]@sha256:<hex>`. A tag alone is refused.
    pub image: String,
    /// A local OCI image layout to import the image from, instead of pulling it from its registry.
    pub layout: Option<PathBuf>,
    pub args: Option<Vec<String>>,
    /// The program to run from the image, and its first arguments, in place of the image's entrypoint. The image's
    /// own command is then dropped unless `args` is given. On the unprivileged tier it runs with the image's own
    /// loader and libraries, like every program of the image.
    pub entrypoint: Option<Vec<String>>,
    /// Jobs only: the service whose volumes this job's volumes are, so a setup job and its service share a directory.
    pub volumes_of: Option<String>,
    /// Jobs only: a path at or under one of the job's volume targets. The job is skipped when that file exists, so a
    /// one-shot setup (`initdb`) runs once and a redeploy keeps what it made.
    pub skip_if_exists: Option<String>,
    /// Names of jobs and services that must be done first: a job has run, a service is started and healthy.
    /// Empty means the legacy order (all jobs in listed order, then the services in listed order).
    pub after: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub user: Option<String>,
    /// The spec says `accounts: separate`: the workload runs as its numeric `user`, an account of its own, on every
    /// tier ("Separate accounts" in `docs/design/deploy.md`, `ServiceSpec::own_account`).
    pub own_account: bool,
    /// `provider: fastenv` with `fastenv.accounts` only: the host UID this workload runs under, one of the
    /// `fastenv.accounts` entries. Its jobs run under that account's own fastenv server, so their kernel UID is the
    /// account's. `user` stays the image's user on this provider ("Separate accounts" in
    /// `docs/design/deploy.md`).
    pub account: Option<u32>,
    pub network: Network,
    /// With `network: bridge`, the names of the other jobs and services of this spec that this one may reach, and
    /// that may reach it (docs/design/runtime.md, "Bridge network"). Refused on any other network.
    pub peers: Vec<String>,
    pub read_only_root: bool,
    pub memory_mb: Option<u64>,
    pub pids: Option<u64>,
    pub cpu_millis: Option<u64>,
    /// Services only.
    pub health: Option<HealthSpec>,
    pub stop_grace_secs: u64,
    /// Jobs only: how long the job may run.
    pub timeout_secs: u64,
    /// File name under `/run/secrets` to where the secret comes from. Only a scaled service may name a CCSD static
    /// secret ([`SecretSource::Ccsd`]). Every other workload's secrets are host files.
    pub secrets: BTreeMap<String, SecretSource>,
    /// Volume name to the path where it appears in the container.
    pub volumes: BTreeMap<String, String>,
    /// TCP ports the service may bind and connect to besides its health check's port. The unprivileged tier
    /// confines the service to these (Landlock). Port 0 allows a random port. Other tiers ignore them.
    pub ports: Vec<u16>,
    /// Native provider fields. Empty on the legacy path, where they are refused when set.
    pub native: NativeFields,
    /// The databases this workload reaches, one CCSD broker endpoint per role, and how CCSD gives each role's
    /// password ("Database passwords" and "One broker per role" in `docs/design/deploy.md`). A `database` block is
    /// the one-entry case of `databases`. Each entry's `MELT_DB_*` settings, under its `env_prefix`, are already in
    /// `env`.
    pub databases: Vec<DatabaseSpec>,
    /// Jobs only: the CCSD entry whose SCRAM-SHA-256 verifier this job gets in [`SCRAM_VERIFIER_ENV`], so `initdb`
    /// makes the Postgres admin role with no password file (ccsd ADR 0013, step 10).
    pub scram_verifier: Option<ScramVerifierSpec>,
    /// The entry as written in the spec, so the record of a release can be parsed again by the same code.
    raw: Value,
}

/// Where one entry of a workload's `secrets` comes from (`docs/design/deploy.md`, "Secrets of a scaled service").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretSource {
    /// `<name>: <host file>`.
    File(PathBuf),
    /// `<name>: {ccsd: <path>, ccsd_socket: <socket>}`, a CCSD static secret (ccsd ADR 0012, socket release). Only a
    /// scaled service names one: the scheduler releases it as its own UID and leases it to each replica, so no host
    /// file holds it.
    Ccsd { path: String, socket: PathBuf },
}

impl SecretSource {
    /// The host file, or `None` for a CCSD secret.
    pub fn host_file(&self) -> Option<&Path> {
        match self {
            SecretSource::File(p) => Some(p),
            SecretSource::Ccsd { .. } => None,
        }
    }
}

/// The refusal of [`SecretSource::Ccsd`] on a workload that is not a scaled service.
pub(crate) const CCSD_SECRET_NEEDS_SCALE: &str = "a CCSD secret is served only to a scaled service";

/// The `{ccsd, ccsd_socket}` form of one `secrets` entry. `what` is `<section>.<name>.secrets.<secret>`.
fn parse_ccsd_secret(what: &str, v: &Value) -> Result<SecretSource, String> {
    let mut f = Fields::new(what, v)?;
    let path = f.required("ccsd")?;
    if !path.starts_with('/') || path.len() < 2 {
        return Err(format!(
            "{what}: ccsd must be a CCSD static secret path that starts with /, such as /app/api-key"
        ));
    }
    let socket = PathBuf::from(f.required("ccsd_socket")?);
    if !socket.is_absolute() {
        return Err(format!(
            "{what}: ccsd_socket must be the absolute path of the CCSD daemon's socket"
        ));
    }
    f.done()?;
    Ok(SecretSource::Ccsd { path, socket })
}

/// A job's `scram_verifier` block (feature `melt-postgres-admin-password-via-ccsd`, ccsd ADR 0013, "The server's own
/// bootstrap"). melt deploy asks CCSD over `ccsd_socket` for a SCRAM-SHA-256 verifier of the vault entry `path`, as
/// its own UID, which must own the entry. CCSD sends only the verifier, never the password. The job gets it in
/// [`SCRAM_VERIFIER_ENV`] and hands it to `initdb` through a pipe (`--pwfile=/dev/stdin`). Postgres stores a verifier
/// unchanged as the role's password, so the admin password itself never leaves CCSD and no file holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScramVerifierSpec {
    pub ccsd_socket: PathBuf,
    pub path: String,
    /// The database server the verifier is for, `HOST:PORT`. On the native provider the session `melt deploy` prepares
    /// for the job names it, so CCSD's policy can limit it. The legacy launcher prepares no session and sends it
    /// nowhere.
    pub destination: Option<String>,
}

fn parse_scram_verifier(what: &str, v: &Value) -> Result<ScramVerifierSpec, String> {
    let mut f = Fields::new(&format!("{what} scram_verifier"), v)?;
    let ccsd_socket = f.required("ccsd_socket").map(PathBuf::from)?;
    if !ccsd_socket.is_absolute() {
        return Err(format!(
            "{what}: scram_verifier ccsd_socket must be an absolute path to the CCSD daemon's socket"
        ));
    }
    let path = f.required("path")?;
    if !path.starts_with('/') || path.len() < 2 {
        return Err(format!(
            "{what}: scram_verifier path must be the CCSD path of the admin role's broker entry, such as /melt/db/postgres"
        ));
    }
    let destination = f.string("destination")?;
    if let Some(d) = destination
        .as_deref()
        .filter(|d| !pg_rotation::is_host_port(d))
    {
        return Err(format!(
            "{what}: scram_verifier destination must be HOST:PORT, not {d:?}"
        ));
    }
    f.done()?;
    Ok(ScramVerifierSpec {
        ccsd_socket,
        path,
        destination,
    })
}

/// A workload's `database` block (feature `melt-deploy-db-password-via-lease`). A database password always comes from
/// CCSD (owner decisions of 6 November 2026, `docs/decisions.md`). The spec names the role and the database, never a
/// password, a password file or a mount that holds one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseSpec {
    pub role: String,
    pub name: String,
    pub credentials: DbCredentials,
    /// Put before each `MELT_DB_*` key this entry sets, such as `AUDIT_` for `AUDIT_MELT_DB_HOST`. Empty for the
    /// plain keys, which at most one entry of a workload uses (feature `melt-deploy-multiple-database-brokers`).
    pub env_prefix: String,
}

/// How CCSD gives the workload its role's password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DbCredentials {
    /// The default, `ccsd-broker`: the CCSD Postgres broker's endpoint `<endpoint>/.s.PGSQL.<socket>`, which serves
    /// this workload alone. The workload never holds the password (ccsd ADR 0013). `volume` is the native provider's
    /// form of the endpoint mount: the provider volume the operator registered over the `endpoint` directory (feature
    /// `melt-deploy-native-provider-broker-database-entry`). The workload mounts it read-only at the in-job `path`
    /// ([`DbCredentials::job_path`]), so no image holds a host directory. The native provider needs `volume`, and the
    /// legacy launcher, which mounts the directory itself at `endpoint`, refuses `volume` and `path`.
    Broker {
        endpoint: PathBuf,
        socket: u16,
        volume: Option<String>,
        path: Option<String>,
    },
    /// The opt-in, `ccsd-env-lower-security`: CCSD sets `MELT_DB_PASSWORD` in the workload's environment at
    /// activation, and the workload connects to Postgres at `host:port` with it (ccsd ADR 0012). Lower security, and
    /// development-only (ccsd ADR 0008). Only the native provider delivers it, through the CCSD daemon at
    /// `ccsd_socket` between the workload's prepare and its activate (`native_deploy::EnvOptIn`). The legacy launcher
    /// refuses it by name: see [`refuse_database_credentials`].
    EnvLowerSecurity {
        host: String,
        port: u16,
        ccsd_socket: Option<PathBuf>,
    },
}

/// The settings `melt deploy` owns for a workload with a `database` block, so a spec may not set them in `env`.
pub(crate) const DB_ENV_KEYS: [&str; 5] = [
    "MELT_DB_CREDENTIALS",
    "MELT_DB_HOST",
    "MELT_DB_PORT",
    "MELT_DB_USER",
    "MELT_DB_NAME",
];

/// Where a native job mounts a broker volume whose entry names no `path`: `<BROKER_MOUNT_DIR>/<volume>`.
pub const BROKER_MOUNT_DIR: &str = "/run/melt-db";

/// A Unix socket path holds at most 107 bytes and a NUL.
pub(crate) const MAX_SOCKET_PATH: usize = 107;

impl DbCredentials {
    /// The broker's socket, `<endpoint>/.s.PGSQL.<socket>`, as libpq derives it from `host=<dir> port=<n>`.
    pub fn socket_path(&self) -> Option<PathBuf> {
        match self {
            DbCredentials::Broker {
                endpoint, socket, ..
            } => Some(endpoint.join(format!(".s.PGSQL.{socket}"))),
            DbCredentials::EnvLowerSecurity { .. } => None,
        }
    }

    /// Where a native job mounts the broker volume, which its `MELT_DB_HOST` names: the entry's `path`, else
    /// `/run/melt-db/<volume>`. `None` without `volume`, as in every legacy entry, which mounts `endpoint`.
    pub fn job_path(&self) -> Option<String> {
        match self {
            DbCredentials::Broker {
                volume: Some(v),
                path,
                ..
            } => Some(
                path.clone()
                    .unwrap_or_else(|| format!("{BROKER_MOUNT_DIR}/{v}")),
            ),
            _ => None,
        }
    }

    pub fn mode(&self) -> &'static str {
        match self {
            DbCredentials::Broker { .. } => melt_pg::CredentialMode::BROKER,
            DbCredentials::EnvLowerSecurity { .. } => melt_pg::CredentialMode::ENVIRONMENT,
        }
    }
}

impl DatabaseSpec {
    /// The `MELT_DB_*` settings melt-pg reads (`docs/design/pg.md`, "Connection settings"), each under
    /// `env_prefix`. With the prefix taken off, they are the keys `melt_pg::ConnectOptions::from_config` reads. None
    /// is a password.
    pub fn env(&self) -> Vec<(String, String)> {
        let (host, port) = match &self.credentials {
            DbCredentials::Broker {
                endpoint, socket, ..
            } => {
                let host = self
                    .credentials
                    .job_path()
                    .unwrap_or_else(|| endpoint.display().to_string());
                (host, *socket)
            }
            DbCredentials::EnvLowerSecurity { host, port, .. } => (host.clone(), *port),
        };
        // In the order of DB_ENV_KEYS: credentials, host, port, user, name.
        let values = [
            self.credentials.mode().to_string(),
            host,
            port.to_string(),
            self.role.clone(),
            self.name.clone(),
        ];
        DB_ENV_KEYS
            .iter()
            .zip(values)
            .map(|(k, v)| (format!("{}{k}", self.env_prefix), v))
            .collect()
    }
}

/// An `env_prefix`: 1 to 32 of A-Z, 0-9 and '_', starting with a letter and ending with '_', so the keys read
/// `AUDIT_MELT_DB_HOST`.
fn valid_env_prefix(p: &str) -> bool {
    (1..=32).contains(&p.len())
        && p.as_bytes()[0].is_ascii_uppercase()
        && p.ends_with('_')
        && p.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// A workload's `database` block or its `databases` list (feature `melt-deploy-multiple-database-brokers`). A
/// `database` block is the one-entry case. Two entries never share an `env_prefix`, so at most one sets the plain
/// keys, and never share a broker socket, because a broker serves one role on one database (ccsd ADR 0013).
fn parse_databases(
    what: &str,
    one: Option<&Value>,
    many: Option<&Value>,
) -> Result<Vec<DatabaseSpec>, String> {
    let dbs = match (one, many) {
        (None, None) => return Ok(Vec::new()),
        (Some(_), Some(_)) => {
            return Err(format!(
                "{what}: name database or databases, not both. A database block is the one-entry case of databases"
            ))
        }
        (Some(v), None) => vec![parse_database(what, v)?],
        (None, Some(Value::Array(a))) if !a.is_empty() => a
            .iter()
            .map(|v| parse_database(what, v))
            .collect::<Result<Vec<_>, _>>()?,
        (None, Some(_)) => {
            return Err(format!(
                "{what}: databases must be a list of one or more database blocks, one per role"
            ))
        }
    };
    let mut prefixes = BTreeSet::new();
    let mut sockets = BTreeSet::new();
    for db in &dbs {
        if !prefixes.insert(db.env_prefix.as_str()) {
            return Err(if db.env_prefix.is_empty() {
                format!(
                    "{what}: databases has two entries with no env_prefix. At most one sets the plain MELT_DB_* keys, and each other names its own env_prefix"
                )
            } else {
                format!(
                    "{what}: databases names env_prefix {} twice. Each entry sets its own keys",
                    db.env_prefix
                )
            });
        }
        if let Some(path) = db.credentials.socket_path() {
            if !sockets.insert(path.clone()) {
                return Err(format!(
                    "{what}: databases names the database endpoint {} twice. A broker serves one role on one database, so each entry needs its own",
                    path.display()
                ));
            }
        }
    }
    Ok(dbs)
}

fn valid_db_name(n: &str) -> bool {
    (1..=63).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !n.as_bytes()[0].is_ascii_digit()
}

fn parse_database(what: &str, v: &Value) -> Result<DatabaseSpec, String> {
    let mut f = Fields::new(&format!("{what} database"), v)?;
    let role = f.required("role")?;
    let name = f.required("name")?;
    for (key, value) in [("role", &role), ("name", &name)] {
        if !valid_db_name(value) {
            return Err(format!(
                "{what}: database {key} {value:?} must be 1 to 63 of a-z, 0-9 and '_', not starting with a digit"
            ));
        }
    }
    let env_prefix = match f.string("env_prefix")? {
        None => String::new(),
        Some(p) if valid_env_prefix(&p) => p,
        Some(p) => {
            return Err(format!(
                "{what}: database env_prefix {p:?} must be 1 to 32 of A-Z, 0-9 and '_', starting with a letter and ending with '_', such as AUDIT_"
            ))
        }
    };
    let mode = f.string("credentials")?;
    let port_of = |f: &mut Fields, key: &'static str| -> Result<Option<u16>, String> {
        match f.number(key)? {
            None => Ok(None),
            Some(n) if (1..=65535).contains(&n) => Ok(Some(n as u16)),
            Some(_) => Err(format!("{what}: database {key} must be from 1 to 65535")),
        }
    };
    let credentials = match mode.as_deref() {
        None | Some(melt_pg::CredentialMode::BROKER) => {
            if f.get("host").is_some() || f.get("port").is_some() {
                return Err(format!(
                    "{what}: database host and port are for {}. The broker's endpoint is `endpoint` and `socket`",
                    melt_pg::CredentialMode::ENVIRONMENT
                ));
            }
            let endpoint = PathBuf::from(f.required("endpoint")?);
            if !endpoint.is_absolute() {
                return Err(format!(
                    "{what}: database endpoint must be an absolute path, the broker's socket directory"
                ));
            }
            if endpoint.starts_with(SECRETS_TARGET) {
                return Err(format!(
                    "{what}: database endpoint must not be under {SECRETS_TARGET}"
                ));
            }
            // Required: the number is part of the broker's socket name, so the spec states it.
            let socket = port_of(&mut f, "socket")?
                .ok_or_else(|| format!("{what} database: socket is required"))?;
            let volume = f.string("volume")?;
            if volume.as_deref().is_some_and(|v| !valid_file_name(v)) {
                return Err(format!(
                    "{what}: database volume must be a plain provider volume name"
                ));
            }
            let c = DbCredentials::Broker {
                endpoint,
                socket,
                volume,
                path: f.string("path")?,
            };
            let path = c.socket_path().expect("a broker has a socket");
            if path.as_os_str().len() > MAX_SOCKET_PATH {
                return Err(format!(
                    "{what}: database endpoint socket {} is longer than {MAX_SOCKET_PATH} bytes, the limit of a Unix socket path",
                    path.display()
                ));
            }
            c
        }
        Some(melt_pg::CredentialMode::ENVIRONMENT) => {
            if f.get("endpoint").is_some() || f.get("socket").is_some() {
                return Err(format!(
                    "{what}: database endpoint and socket are for the broker, and {} connects to host and port",
                    melt_pg::CredentialMode::ENVIRONMENT
                ));
            }
            let host = f.required("host")?;
            let port = port_of(&mut f, "port")?
                .ok_or_else(|| format!("{what} database: port is required"))?;
            // The CCSD daemon `melt deploy` binds the workload's session through. Only the native provider reads it.
            let ccsd_socket = f.string("ccsd_socket")?.map(PathBuf::from);
            if ccsd_socket.as_ref().is_some_and(|p| !p.is_absolute()) {
                return Err(format!(
                    "{what}: database ccsd_socket must be the absolute path of the CCSD daemon's socket"
                ));
            }
            DbCredentials::EnvLowerSecurity {
                host,
                port,
                ccsd_socket,
            }
        }
        Some(other) => {
            return Err(format!(
                "{what}: database credentials must be {} (the default) or {}, not {other:?}. A password never comes from a file",
                melt_pg::CredentialMode::BROKER,
                melt_pg::CredentialMode::ENVIRONMENT
            ))
        }
    };
    f.done()?;
    Ok(DatabaseSpec {
        role,
        name,
        credentials,
        env_prefix,
    })
}

/// The per-service fields only the native provider reads. A spec that sets one without `provider: fastenv` is
/// refused at parse time, so no field is silently ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeFields {
    pub profile: Option<String>,
    pub credentials: Option<String>,
    pub egress: Vec<String>,
    pub ingress: Vec<String>,
    /// `code` (the default) or `data`. A `data` claim is refused at preflight.
    pub rollback: Option<String>,
    /// Worker scaling by the scheduler loop. `provider: fastenv` only (`docs/design/deploy.md`, "Worker scaling").
    pub scale: Option<ScaleSpec>,
    /// Whole seconds a drain waits for live claims before it is forced. Needs `scale`.
    pub drain_grace_secs: Option<u64>,
    /// Where a scaled replica reaches its lease socket inside its job. Needs `scale`. `wire_configs` refuses a
    /// scaled service without one (`docs/design/deploy.md`, "Replica credentials").
    pub lease_volume: Option<LeaseVolume>,
    /// Jobs only: run the job once per deployment. A later run skips it when the native deployment record shows
    /// it ran to exit 0. The native replacement for `skip_if_exists`, which reads a host path
    /// (`docs/design/deploy.md`, "Native replacements").
    pub run_once: bool,
    /// `limits.disk_mb`: the workload's writable disk bound in MiB, sent as `limits.disk_bytes`. The native
    /// provider admits no workload without one, so a native workload that omits it is refused at plan time
    /// (`docs/design/deploy.md`, "Native resource bounds"). The legacy launcher bounds no disk and refuses it.
    pub disk_mb: Option<u64>,
    /// Names of the `volumes` entries written `{path, read_only: true}`. The native provider mounts each one
    /// read-only (`docs/design/deploy.md`, "Read-only volume mounts"). The legacy launcher refuses them.
    pub read_only_volumes: std::collections::BTreeSet<String>,
}

impl NativeFields {
    fn is_set(&self) -> bool {
        self.profile.is_some()
            || self.credentials.is_some()
            || !self.egress.is_empty()
            || !self.ingress.is_empty()
            || self.rollback.is_some()
            || self.scale.is_some()
            || self.drain_grace_secs.is_some()
            || self.lease_volume.is_some()
            || self.run_once
            || self.disk_mb.is_some()
            || !self.read_only_volumes.is_empty()
    }
}

/// A scaled service's `lease_volume` block (feature `melt-deploy-replica-lease-socket-on-provider-volume`). The
/// scheduler binds each replica's lease socket in `volume_dir`, the host directory the operator registered as the
/// provider volume `volume`. Each replica's create mounts `volume` read-only at `path`, and `MELT_CRED_SOCKET` names
/// `<path>/<seq>.sock`, so the replica reaches its socket inside its own mount namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseVolume {
    pub volume: String,
    pub volume_dir: PathBuf,
    pub path: String,
}

/// A service's `scale` block. The scheduler keeps between `min` and `max` replicas of the service, each a copy of
/// the service's own spec, and scales them from the queue of `agent_type`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScaleSpec {
    /// The queue type the replicas serve. Defaults to the service name.
    pub agent_type: Option<String>,
    pub min: u64,
    pub max: u64,
    /// Concurrency slots one replica serves. Defaults to 1.
    pub slots_per_replica: Option<u64>,
    /// Whole seconds of idle, claim-free reports before a replica above `min` is drained. Defaults to 120.
    pub idle_after_secs: Option<u64>,
    /// Milliseconds a new replica has to report ready before it is stopped as a failed start. Defaults to
    /// `scheduler_controller::DEFAULT_READY_BUDGET_MS`.
    pub ready_budget_ms: Option<u64>,
    /// The worker class's initial task payload option (`melt-deploy-manifest-initial-task-key`): each launch carries
    /// the replica's first task in `MELT_INITIAL_TASK`. Off when absent.
    pub initial_task: Option<melt_runtime::scheduler_launcher::InitialTaskOption>,
}

/// Where the scheduler reaches the queue API: the API server's QUIC address and name, the tenant, and the
/// controller's mutual-TLS identity. Required by, and only allowed with, a service that sets `scale`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueApiConn {
    pub address: std::net::SocketAddr,
    pub server_name: String,
    pub tenant: String,
    pub ca_file: PathBuf,
    pub cert_file: PathBuf,
    /// The controller's private key: `key_file` or `key_ccsd`.
    pub key: KeySource,
    /// The certificate authority the API server trusts for client certificates, and its key. The scheduler signs
    /// one certificate per replica incarnation with it (feature `melt-deploy-scaled-worker-credentials`,
    /// `docs/design/deploy.md`, "Replica credentials"). The key stays with the scheduler. No replica sees it.
    pub worker_ca_file: PathBuf,
    /// `worker_ca_key_file` or `worker_ca_key_ccsd`.
    pub worker_ca_key: KeySource,
}

/// Where one private key of `queue_api` comes from. A spec names exactly one source for each key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource {
    /// `*_file`: a host file, read when the scheduler uses the key.
    File(PathBuf),
    /// `*_ccsd`: the CCSD static secret `path`, which the CCSD daemon at `queue_api.ccsd_socket` releases to the
    /// scheduler once, when it starts (ccsd ADR 0012, socket release).
    Ccsd { socket: PathBuf, path: String },
}

/// Where the native provider's service listens, and who this client is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastenvConn {
    pub socket: PathBuf,
    /// `token_file`, or `token_ccsd` with `ccsd_socket`: a spec names exactly one.
    pub token: TokenSource,
    pub deployment: String,
    /// The node registry (`http://name[:port]`) a workload's `layout` is imported into before the deploy, so the
    /// provider pulls it by digest. Required by a native `layout`, and only allowed with one.
    pub registry: Option<String>,
    /// The most one blob of an upstream image import may be, in bytes. Absent means 4 GiB. A value of 0 is refused.
    pub upstream_max_blob_bytes: Option<u64>,
    /// The most the layers and config of one upstream image import may add up to, in bytes. Absent means 16 GiB.
    pub upstream_max_import_bytes: Option<u64>,
}

/// One `fastenv.accounts` entry: a fastenv server that runs as the workload account `uid` and serves only the
/// workloads that name it in `account` ("Separate accounts" in `docs/design/deploy.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastenvAccount {
    pub uid: u32,
    /// The account's group. A bare `uid` is its own group, as `melt deploy` reads a numeric user.
    pub gid: u32,
    /// The account's server: its socket, its deployment and its token source. The section's `registry` and
    /// import caps are copied into it. Its token source is always `token_file`: the file `fastenv run-enrolled`
    /// writes for the account's client.
    pub conn: FastenvConn,
    /// `wire_config`: the account's fastenv operator file, the one its `fastenv serve --wire-config` reads.
    /// `fastenv run-enrolled` reads it to reach that server's operator socket.
    pub wire_config: PathBuf,
    /// `principal`: the controller principal of that operator file the account's client is enrolled as.
    pub principal: String,
}

impl FastenvConn {
    /// The byte caps of an upstream import: the spec's, else the defaults.
    pub fn import_caps(&self) -> melt_runtime::ImportCaps {
        let d = melt_runtime::ImportCaps::default();
        melt_runtime::ImportCaps {
            blob: self.upstream_max_blob_bytes.unwrap_or(d.blob),
            total: self.upstream_max_import_bytes.unwrap_or(d.total),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthSpec {
    pub probe: Probe,
    /// The port the health check names. A broker probe dials the broker's socket, not this port, so the service
    /// is let bind it here (the unprivileged tier confines a service to the ports it names).
    pub port: u16,
    pub password_secret: Option<String>,
    pub timeout_ms: u64,
    pub interval_ms: u64,
    pub deadline_secs: u64,
}

/// Where a deploy sends its own lifecycle spans and usage metrics (`telemetry:` in the spec). The receiver is an
/// OTLP/HTTP endpoint, such as Platform's `/v1/telemetry`. The receiver decides tenant, project, deployment and
/// incarnation from the token. Nothing here is attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetrySpec {
    /// The receiver's base URL. https, or http to a loopback host.
    pub collector: String,
    /// A file holding the bearer token. Absolute. Read at deploy time, never stored in the spec or a record.
    pub token_file: PathBuf,
}

/// `snapshot:` in the spec: a labeled logical dump of a Postgres service, taken before a guarded job runs
/// (docs/design/deploy.md, "Snapshot before a migration"). Blueprint DEPLOY-P-017 and DEPLOY-C-034.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSpec {
    /// The database service. It has a `pg` health check, which names its port, user, database and password, and
    /// it runs on the host network, so a tool container reaches it on 127.0.0.1.
    pub service: String,
    /// The jobs the snapshot guards. The first one to run in a run is preceded by the snapshot.
    pub before: Vec<String>,
    /// The directory in the database service's image that holds `pg_dump`, `pg_restore` and `psql`.
    pub pg_bin: String,
    /// How long one tool container (the dump, its check, or a restore step) may run.
    pub timeout_secs: u64,
    /// `provider: fastenv` only: how the tool jobs reach the database and where the dump lives. Required there,
    /// refused on the legacy launcher, which reads the same facts from the `pg` health check.
    pub native: Option<NativeSnapshot>,
    /// The CCSD Postgres brokers of the database's admin role for the databases a restore and a backup's check
    /// touch besides the snapshot's own, which the `pg` health check's broker serves. Required when that health
    /// check names `broker`, and refused otherwise (feature `melt-snapshot-through-ccsd-broker`, ccsd ADR 0013).
    pub brokers: Option<SnapshotBrokers>,
    /// How many scheduled backups the retention keeps, the newest first ("Scheduled backup" in deploy.md). A
    /// snapshot before a migration is never counted or removed.
    pub keep_backups: u64,
    /// `snapshot: databases:`, the other databases of the same Postgres service that every snapshot, backup and
    /// restore covers, in spec order, after the snapshot's own (feature `melt-snapshot-covers-several-databases`).
    /// Each names the admin role's CCSD broker on it. Empty for a spec that names none, which behaves as before.
    pub databases: Vec<SnapshotDatabase>,
}

/// One entry of `snapshot: databases:`: another database of the snapshot's Postgres service, and the admin role's
/// CCSD broker on it. A broker serves one role on one database (ccsd ADR 0013, step 11), so each has its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDatabase {
    pub name: String,
    pub broker: SnapshotDatabaseBroker,
}

/// How a `snapshot: databases:` entry names its broker: `broker: {endpoint, socket}` on the legacy launcher, or
/// `socket`, a socket in the snapshot's `broker_volume`, on the native provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotDatabaseBroker {
    Endpoint(BrokerEndpoint),
    Socket(u16),
}

/// The backups the retention keeps when `snapshot:` names no `keep_backups`.
pub const DEFAULT_KEEP_BACKUPS: u64 = 7;
/// The most backups `keep_backups` may keep.
pub const MAX_KEEP_BACKUPS: u64 = 1000;

/// The native half of `snapshot:`. The native provider maps no `pg` health check, so the connection is named here.
/// The dump goes to a provider volume that the operator registered over a host directory, so `melt deploy` can
/// check it and keep the record next to it. The tools reach Postgres only through the admin role's CCSD brokers,
/// whose sockets are in a provider volume of their own, mounted read-only (ccsd ADR 0013, step 12). No password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSnapshot {
    /// The provider volume the tool jobs write the dump to.
    pub volume: String,
    /// The host directory behind `volume`. The labeled snapshots live here: `<volume_dir>/<label>/`.
    pub volume_dir: PathBuf,
    /// The admin role the tools log in as, through its brokers.
    pub user: String,
    pub database: String,
    /// The admin role's brokers, one per database, in one read-only provider volume.
    pub brokers: NativeBrokers,
}

/// `snapshot: broker_volume:` on the native provider. A provider volume the operator registered over the one
/// directory the admin role's CCSD Postgres brokers listen in, `<volume_dir>/.s.PGSQL.<socket>`. It holds only those
/// sockets. Each tool job mounts it read-only and reaches each database through that database's broker (ccsd ADR
/// 0013, steps 11 and 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBrokers {
    /// The provider volume over `volume_dir`. Never the snapshot's own volume, which is writable.
    pub volume: String,
    /// The host directory behind `volume`, where the brokers listen.
    pub volume_dir: PathBuf,
    /// The broker on the snapshot's own database: the dump goes through it.
    pub main: u16,
    /// The broker on `template1`.
    pub maintenance: u16,
    /// The broker on `melt_restore`.
    pub staging: u16,
    /// The broker on `melt_verify`, which a backup's check needs.
    pub scratch: Option<u16>,
}

impl NativeBrokers {
    /// Each broker by its key, the optional scratch only when named.
    pub fn sockets(&self) -> Vec<(&'static str, u16)> {
        let mut v = vec![
            ("main", self.main),
            ("maintenance", self.maintenance),
            ("staging", self.staging),
        ];
        v.extend(self.scratch.map(|s| ("scratch", s)));
        v
    }
}

/// One CCSD Postgres broker endpoint: the broker listens at `<endpoint>/.s.PGSQL.<socket>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerEndpoint {
    pub endpoint: PathBuf,
    pub socket: u16,
}

impl BrokerEndpoint {
    /// The broker's socket.
    pub fn path(&self) -> PathBuf {
        self.endpoint.join(format!(".s.PGSQL.{}", self.socket))
    }
}

/// `snapshot: brokers:`. A CCSD broker serves one role on one database and refuses a startup that names another
/// (ccsd ADR 0013, step 2), so each database the snapshot's tools touch has a broker of its own, all for the admin
/// role the `pg` health check names. The databases are fixed, so each broker is configured for its one name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotBrokers {
    /// The dump's own broker on the snapshot's database, for the tools' principal, when the tools run as another
    /// UID than the deployer's health check (ccsd ADR 0013, step 13). Required when the database service names a
    /// `user`. Without it the dump goes through the health check's broker.
    pub dump: Option<BrokerEndpoint>,
    /// Serves `template1`, where a restore and a backup's check create, drop and rename databases.
    pub maintenance: BrokerEndpoint,
    /// Serves `melt_restore`, the database a restore builds before it swaps it in.
    pub staging: BrokerEndpoint,
    /// Serves `melt_verify`, the database a backup's check restores into. Only a backup needs it.
    pub scratch: Option<BrokerEndpoint>,
}

impl SnapshotSpec {
    /// The name of the tool container that dumps and restores the database.
    pub(crate) fn tool_name(&self) -> String {
        format!("{}-snapshot", self.service)
    }
}

/// One step of a run: a job or a service, by index in the spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Job(usize),
    Service(usize),
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub release: String,
    pub root: PathBuf,
    pub cgroup: PathBuf,
    pub jobs: Vec<Workload>,
    pub services: Vec<Workload>,
    /// `fastenv` when the spec chose the native provider. `None` is today's launcher and today's defaults.
    pub provider: Option<String>,
    pub tier: Option<String>,
    pub fastenv: Option<FastenvConn>,
    /// `fastenv.accounts`: one fastenv server per workload account, under `accounts: separate` with
    /// `provider: fastenv`. `fastenv` is then `None`, and `melt deploy` runs the native client of each account as
    /// that account (`crate::native_deploy::accounts`).
    pub fastenv_accounts: Vec<FastenvAccount>,
    /// Set only on the spec of one account that [`Spec::for_account`] makes: the account's UID. Its native record,
    /// file store and scheduler directory live in `<root>/native/accounts/<uid>/`.
    pub native_account: Option<u32>,
    /// The queue API the scheduler loop reads, when a service sets `scale`.
    pub queue_api: Option<QueueApiConn>,
    /// Export this deploy's spans and usage metrics to a collector. Legacy launcher only.
    pub telemetry: Option<TelemetrySpec>,
    /// A labeled database snapshot before the guarded jobs. Legacy launcher only.
    pub snapshot: Option<SnapshotSpec>,
    /// ccsd-managed database credentials: a blue and green login pair CCSD rotates, which `melt deploy` provisions and
    /// whose broker it starts in rotation mode. Empty is today's deploy.
    pub pg_rotation: Vec<pg_rotation::PgRotationSpec>,
    /// An operator's read-only telemetry roles (`docs/design/deploy.md`, "An operator's telemetry reader"): for each,
    /// `melt deploy` provisions a login that may only read schema `episodes`, stores its password in CCSD for the
    /// operator's UID and starts a plain `ccsd-pg-broker` for it. Empty is today's deploy.
    pub telemetry_readers: Vec<pg_rotation::PgRotationSpec>,
    /// `accounts: separate`: CCSD's administrator, each broker and each workload run as accounts of their own, and
    /// the deploy refuses a spec that leaves one to the deploying UID (ccsd ADR 0035, item 14). The default is the
    /// one-account model. `accounts: separate` is an opt-in (owner decision of 15 December 2026, `docs/decisions.md`).
    pub separate_accounts: bool,
    /// The text the spec was parsed from. `melt deploy` hands it to each workload account's native client under
    /// `fastenv.accounts`, which may not read the administrator's spec file.
    pub source: String,
}

/// Reads one YAML mapping and refuses any key nobody asked for.
pub(crate) struct Fields<'a> {
    pub(crate) what: String,
    map: &'a Map<String, Value>,
    seen: BTreeSet<&'static str>,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(what: &str, v: &'a Value) -> Result<Fields<'a>, String> {
        let map = v
            .as_object()
            .ok_or_else(|| format!("{what} must be a mapping"))?;
        Ok(Fields {
            what: what.to_string(),
            map,
            seen: BTreeSet::new(),
        })
    }

    pub(crate) fn get(&mut self, key: &'static str) -> Option<&'a Value> {
        self.seen.insert(key);
        self.map.get(key).filter(|v| !v.is_null())
    }

    pub(crate) fn string(&mut self, key: &'static str) -> Result<Option<String>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{}: {key} must be text", self.what)),
        }
    }

    pub(crate) fn required(&mut self, key: &'static str) -> Result<String, String> {
        self.string(key)?
            .ok_or_else(|| format!("{}: {key} is required", self.what))
    }

    fn number(&mut self, key: &'static str) -> Result<Option<u64>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{}: {key} must be a whole number", self.what)),
        }
    }

    fn flag(&mut self, key: &'static str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(format!("{}: {key} must be true or false", self.what)),
        }
    }

    pub(crate) fn done(self) -> Result<(), String> {
        for k in self.map.keys() {
            if !self.seen.contains(k.as_str()) {
                return Err(format!("{}: unknown field {k}", self.what));
            }
        }
        Ok(())
    }
}

pub(crate) fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub(crate) fn valid_service_name(n: &str) -> bool {
    (1..=63).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn valid_file_name(n: &str) -> bool {
    (1..=128).contains(&n.len())
        && n != "."
        && n != ".."
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// An environment name that stands for a secret. Such a value belongs in a mounted file, so the spec refuses it
/// (the `_FILE` form names a path and is fine).
pub(crate) fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "PASSWORD",
        "PASSWD",
        "TOKEN",
        "SECRET",
        "PRIVATE_KEY",
        "API_KEY",
        "MASTER_KEY",
    ]
    .iter()
    .any(|w| upper.ends_with(w))
}

/// The numeric `uid[:gid]` of a user setting, when it is one.
fn numeric_user(user: &str) -> Option<(u32, u32)> {
    let (u, g) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    let uid: u32 = u.parse().ok()?;
    let gid: u32 = match g {
        Some(g) => g.parse().ok()?,
        None => uid,
    };
    Some((uid, gid))
}

fn parse_workload(entry: &Value, job: bool) -> Result<Workload, String> {
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .ok_or("every service and job needs a name")?
        .to_string();
    if !valid_service_name(&name) {
        return Err(format!(
            "{name:?} is not a valid name (1 to 63 of a-z, 0-9, and dashes)"
        ));
    }
    let what = format!("{} {name}", if job { "job" } else { "service" });
    let mut f = Fields::new(&what, entry)?;
    f.get("name");
    let image = f.required("image")?;
    ImageRef::parse(&image).map_err(|e| format!("{what}: {e}"))?;
    let layout = f.string("layout")?.map(PathBuf::from);
    if let Some(l) = &layout {
        if !l.is_absolute() {
            return Err(format!("{what}: layout must be an absolute path"));
        }
    }
    let args = match f.get("args") {
        None => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| {
                    scalar_text(v).ok_or_else(|| format!("{what}: args must be a list of text"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(format!("{what}: args must be a list")),
    };
    let entrypoint = match f.get("entrypoint") {
        None => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| {
                    scalar_text(v)
                        .ok_or_else(|| format!("{what}: entrypoint must be a list of text"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(format!("{what}: entrypoint must be a list")),
    };
    if entrypoint
        .as_ref()
        .is_some_and(|e| e.first().is_none_or(|p| p.is_empty()))
    {
        return Err(format!("{what}: entrypoint must name a program"));
    }
    let volumes_of = f.string("volumes_of")?;
    if !job && volumes_of.is_some() {
        return Err(format!("{what}: volumes_of is for jobs"));
    }
    let skip_if_exists = f.string("skip_if_exists")?;
    if !job && skip_if_exists.is_some() {
        return Err(format!("{what}: skip_if_exists is for jobs"));
    }
    let after = match f.get("after") {
        None => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                scalar_text(v)
                    .ok_or_else(|| format!("{what}: after must be a name or a list of names"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(v) => vec![scalar_text(v)
            .ok_or_else(|| format!("{what}: after must be a name or a list of names"))?],
    };
    let mut env = BTreeMap::new();
    match f.get("env") {
        None => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                if k.is_empty() || k.contains('=') {
                    return Err(format!("{what}: environment name {k:?} is not valid"));
                }
                if k == "MELT_DB_PASSWORD_FILE" {
                    return Err(format!(
                        "{what}: MELT_DB_PASSWORD_FILE is refused. A database password never comes from a file or a mount: name `database:` and melt deploy gives the workload its CCSD broker endpoint"
                    ));
                }
                if looks_secret(k) {
                    return Err(format!(
                        "{what}: {k} looks like a secret. Mount it as a file under {SECRETS_TARGET} through `secrets`, and set {k}_FILE to its path"
                    ));
                }
                let text = scalar_text(v)
                    .ok_or_else(|| format!("{what}: environment value of {k} must be text"))?;
                env.insert(k.clone(), text);
            }
        }
        Some(_) => return Err(format!("{what}: env must be a mapping")),
    }
    let user = f.string("user")?;
    let network = match f.string("network")?.as_deref() {
        None | Some("private") => Network::Private,
        Some("host") => Network::Host,
        Some("bridge") => Network::Bridge,
        Some(other) => {
            return Err(format!(
                "{what}: network must be private, host or bridge, not {other:?}"
            ))
        }
    };
    let peers = match f.get("peers") {
        None => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{what}: peers must be a list of names"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(format!("{what}: peers must be a list of names")),
    };
    if !peers.is_empty() && network != Network::Bridge {
        return Err(format!(
            "{what}: peers need network: bridge, and this one is on the {} network",
            format!("{network:?}").to_lowercase()
        ));
    }
    let mut seen_peers = BTreeSet::new();
    for p in &peers {
        if *p == name {
            return Err(format!("{what}: peers names itself"));
        }
        if !seen_peers.insert(p) {
            return Err(format!("{what}: peers names {p} twice"));
        }
    }
    let read_only_root = f.flag("read_only_root")?.unwrap_or(true);
    let (mut memory_mb, mut pids, mut cpu_millis, mut disk_mb) = (None, None, None, None);
    if let Some(l) = f.get("limits") {
        let mut lf = Fields::new(&format!("{what} limits"), l)?;
        memory_mb = lf.number("memory_mb")?;
        pids = lf.number("pids")?;
        cpu_millis = lf.number("cpu_millis")?;
        disk_mb = lf.number("disk_mb")?;
        lf.done()?;
    }
    // A zero bound is no bound: the native provider refuses it as unbounded, and a zero cpu quota starves.
    for (key, v) in [("cpu_millis", cpu_millis), ("disk_mb", disk_mb)] {
        if v == Some(0) {
            return Err(format!("{what}: limits.{key} must be at least 1"));
        }
    }
    let health = match f.get("health") {
        None => None,
        Some(h) => Some(parse_health(&what, h)?),
    };
    if job && health.is_some() {
        return Err(format!(
            "{what}: a job has no health check. It succeeds by exiting 0"
        ));
    }
    let stop_grace_secs = f.number("stop_grace_secs")?.unwrap_or(10);
    let timeout_secs = f.number("timeout_secs")?;
    if !job && timeout_secs.is_some() {
        return Err(format!("{what}: timeout_secs is for jobs"));
    }
    let section = if job { "jobs" } else { "services" };
    let mut secrets = BTreeMap::new();
    match f.get("secrets") {
        None => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                if !valid_file_name(k) {
                    return Err(format!(
                        "{what}: secret name {k:?} is not a plain file name"
                    ));
                }
                let source = if v.is_object() {
                    parse_ccsd_secret(&format!("{section}.{name}.secrets.{k}"), v)?
                } else {
                    v.as_str()
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .map(SecretSource::File)
                        .ok_or_else(|| {
                            format!("{what}: secret {k} must name an absolute path on the host")
                        })?
                };
                secrets.insert(k.clone(), source);
            }
        }
        Some(_) => return Err(format!("{what}: secrets must be a mapping")),
    }
    if let Some(h) = &health {
        if let Some(secret) = &h.password_secret {
            if !secrets.contains_key(secret) {
                return Err(format!(
                    "{what}: health password_secret {secret:?} is not listed in secrets"
                ));
            }
        }
    }
    let mut volumes = BTreeMap::new();
    let mut read_only_volumes = std::collections::BTreeSet::new();
    match f.get("volumes") {
        None => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                if !valid_file_name(k) {
                    return Err(format!(
                        "{what}: volume name {k:?} is not a plain file name"
                    ));
                }
                let (path, ro) = match v {
                    Value::Object(o) => {
                        if let Some(bad) = o.keys().find(|x| *x != "path" && *x != "read_only") {
                            return Err(format!(
                                "{what}: volume {k} has an unknown key {bad:?}; the long form has path and read_only"
                            ));
                        }
                        let ro = match o.get("read_only") {
                            None => false,
                            Some(Value::Bool(b)) => *b,
                            Some(_) => {
                                return Err(format!(
                                    "{what}: volume {k} read_only must be true or false"
                                ))
                            }
                        };
                        (o.get("path"), ro)
                    }
                    other => (Some(other), false),
                };
                let target = path
                    .and_then(|p| p.as_str())
                    .filter(|t| t.starts_with('/'))
                    .ok_or_else(|| format!("{what}: volume {k} must name an absolute path"))?;
                if ro {
                    read_only_volumes.insert(k.clone());
                }
                if target == SECRETS_TARGET {
                    return Err(format!("{what}: volume {k} would cover {SECRETS_TARGET}"));
                }
                volumes.insert(k.clone(), target.to_string());
            }
        }
        Some(_) => return Err(format!("{what}: volumes must be a mapping")),
    }
    let mut ports = Vec::new();
    match f.get("ports") {
        None => {}
        Some(Value::Array(a)) => {
            for v in a {
                let p = v
                    .as_u64()
                    .filter(|p| *p <= 65535)
                    .ok_or_else(|| format!("{what}: ports must be numbers from 0 to 65535"))?;
                ports.push(p as u16);
            }
        }
        Some(_) => return Err(format!("{what}: ports must be a list")),
    }
    let mut native = NativeFields {
        profile: f.string("profile")?,
        disk_mb,
        read_only_volumes,
        ..NativeFields::default()
    };
    if let Some(c) = f.get("credentials") {
        let mut cf = Fields::new(&format!("{what} credentials"), c)?;
        native.credentials = Some(cf.required("mode")?);
        cf.done()?;
    }
    for (key, out) in [
        ("egress", &mut native.egress),
        ("ingress", &mut native.ingress),
    ] {
        match f.get(key) {
            None => {}
            Some(Value::Array(a)) => {
                for v in a {
                    let entry = v
                        .as_str()
                        .ok_or_else(|| format!("{what}: {key} entries must be endpoint names"))?;
                    // An egress entry may name an outside host as host:port (deploy.md, "Egress to an outside
                    // host"). The relay's rule refuses a wildcard and a bare IP here, before the host is touched.
                    out.push(if key == "egress" {
                        crate::native_deploy::egress_entry(entry)
                            .map_err(|why| format!("{what}: egress {entry:?}: {why}"))?
                    } else {
                        entry.to_string()
                    });
                }
            }
            Some(_) => return Err(format!("{what}: {key} must be a list")),
        }
    }
    native.rollback = f.string("rollback")?;
    if let Some(r) = &native.rollback {
        if r != "code" && r != "data" {
            return Err(format!("{what}: rollback must be code or data"));
        }
    }
    if let Some(v) = f.get("scale") {
        native.scale = Some(parse_scale(&what, v)?);
    }
    if let Some(v) = f.get("lease_volume") {
        let name = what.strip_prefix("service ").unwrap_or(&what);
        let mut lf = Fields::new(&format!("services.{name}.lease_volume"), v)?;
        native.lease_volume = Some(LeaseVolume {
            volume: lf.required("volume")?,
            volume_dir: PathBuf::from(lf.required("volume_dir")?),
            path: lf.required("path")?,
        });
        lf.done()?;
    }
    // `initial_task` is a key of `scale`. A service-level one is refused by name, never ignored.
    if f.get("initial_task").is_some() {
        let name = what.strip_prefix("service ").unwrap_or(&what);
        return Err(if native.scale.is_none() {
            format!("services.{name}.initial_task: a service with no scale has no initial task. It is a key of scale, services.{name}.scale.initial_task")
        } else {
            format!("services.{name}.initial_task: it is a key of scale, services.{name}.scale.initial_task")
        });
    }
    let databases = parse_databases(&what, f.get("database"), f.get("databases"))?;
    for db in &databases {
        for (k, v) in db.env() {
            if env.contains_key(&k) {
                return Err(format!(
                    "{what}: {k} is set by melt deploy from `database` or `databases`, so env must not name it"
                ));
            }
            env.insert(k, v);
        }
    }
    let scram_verifier = f
        .get("scram_verifier")
        .map(|v| parse_scram_verifier(&what, v))
        .transpose()?;
    if scram_verifier.is_some() && !job {
        return Err(format!(
            "{what}: scram_verifier is for jobs. It bootstraps a Postgres cluster once, with initdb"
        ));
    }
    if env.contains_key(SCRAM_VERIFIER_ENV) {
        return Err(format!(
            "{what}: {SCRAM_VERIFIER_ENV} is set by melt deploy from CCSD through `scram_verifier`, so env must not name it"
        ));
    }
    native.drain_grace_secs = f.number("drain_grace")?;
    native.run_once = f.flag("run_once")?.unwrap_or(false);
    if !job && native.run_once {
        return Err(format!("{what}: run_once is for jobs"));
    }
    // A scaled service's readiness is its workers' `accepting` report to the queue, not a probe.
    if !job && health.is_none() && native.scale.is_none() {
        return Err(format!("{what}: a service needs a health check"));
    }
    if native.drain_grace_secs == Some(0) {
        return Err(format!("{what}: drain_grace must be at least 1 second"));
    }
    // A native job (feature melt-native-provider-typical-app-profile) names its profile, credential mode and
    // egress like a service. It cannot scale, drain, roll back or take ingress.
    if job
        && (native.scale.is_some()
            || native.lease_volume.is_some()
            || native.drain_grace_secs.is_some()
            || native.rollback.is_some()
            || !native.ingress.is_empty())
    {
        return Err(format!(
            "{what}: a job has no native provider fields but profile, credentials and egress"
        ));
    }
    // A job never scales, so this also refuses every job. Only the scheduler releases a CCSD secret.
    if native.scale.is_none() {
        if let Some((secret, _)) = secrets.iter().find(|(_, s)| s.host_file().is_none()) {
            return Err(format!(
                "{section}.{name}.secrets.{secret}: {CCSD_SECRET_NEEDS_SCALE}"
            ));
        }
    }
    let account = match f.number("account")? {
        None => None,
        Some(n) => Some(
            u32::try_from(n).map_err(|_| format!("{section}.{name}.account must be a host UID"))?,
        ),
    };
    f.done()?;
    if let Some(skip) = &skip_if_exists {
        if !volumes.values().any(|t| under_target(skip, t).is_some()) {
            return Err(format!(
                "{what}: skip_if_exists {skip:?} must be at or under one of the job's volumes"
            ));
        }
    }
    Ok(Workload {
        own_account: false,
        account,
        name,
        image,
        layout,
        args,
        entrypoint,
        volumes_of,
        skip_if_exists,
        after,
        env,
        user,
        network,
        peers,
        read_only_root,
        memory_mb,
        pids,
        cpu_millis,
        health,
        stop_grace_secs,
        timeout_secs: timeout_secs.unwrap_or(DEFAULT_JOB_TIMEOUT_SECS),
        secrets,
        volumes,
        ports,
        native,
        databases,
        scram_verifier,
        raw: entry.clone(),
    })
}

/// A service's `scale` block. Unknown keys are refused by name.
fn parse_scale(what: &str, v: &Value) -> Result<ScaleSpec, String> {
    let mut sf = Fields::new(&format!("{what} scale"), v)?;
    let s = ScaleSpec {
        agent_type: sf.string("agent_type")?,
        min: sf.number("min")?.unwrap_or(0),
        max: sf
            .number("max")?
            .ok_or_else(|| format!("{what} scale: max is required"))?,
        slots_per_replica: sf.number("slots_per_replica")?,
        idle_after_secs: sf.number("idle_after_secs")?,
        ready_budget_ms: sf.number("ready_budget_ms")?,
        initial_task: sf
            .get("initial_task")
            .map(|v| parse_initial_task(what, v))
            .transpose()?,
    };
    sf.done()?;
    if s.max == 0 {
        return Err(format!("{what} scale: max must be at least 1"));
    }
    if s.min > s.max {
        return Err(format!("{what} scale: min {} exceeds max {}", s.min, s.max));
    }
    if s.slots_per_replica == Some(0) || s.idle_after_secs == Some(0) {
        return Err(format!(
            "{what} scale: slots_per_replica and idle_after_secs must be above zero"
        ));
    }
    if let Some(t) = &s.agent_type {
        if t.is_empty()
            || t.len() > 64
            || !t
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "{what} scale: agent_type must be 1 to 64 of letters, digits, '_' and '-'"
            ));
        }
    }
    Ok(s)
}

/// A scale block's `initial_task`: `{payload, lease_secs}`. Every refusal names
/// `services.<name>.scale.initial_task` and the field, and the value checks are the launcher's own
/// ([`melt_runtime::scheduler_launcher::InitialTaskOption::check`]), so a spec and a launcher cannot disagree.
fn parse_initial_task(
    what: &str,
    v: &Value,
) -> Result<melt_runtime::scheduler_launcher::InitialTaskOption, String> {
    let path = format!(
        "services.{}.scale.initial_task",
        what.strip_prefix("service ").unwrap_or(what)
    );
    let mut f = Fields::new(&path, v)?;
    let payload = f.required("payload")?;
    let lease = f
        .number("lease_secs")?
        .ok_or_else(|| format!("{path}: lease_secs is required"))?;
    f.done()?;
    let lease_secs = u32::try_from(lease)
        .map_err(|_| format!("{path}.lease_secs: lease {lease} must be 5 to 3600 seconds"))?;
    let option = melt_runtime::scheduler_launcher::InitialTaskOption {
        payload,
        lease_secs,
    };
    option.check().map_err(|e| {
        let field = if e.contains("lease") {
            "lease_secs"
        } else {
            "payload"
        };
        format!("{path}.{field}: {e}")
    })?;
    Ok(option)
}

fn parse_queue_api(v: &Value) -> Result<QueueApiConn, String> {
    let mut qf = Fields::new("queue_api", v)?;
    let address = qf.required("address")?;
    let socket = qf.string("ccsd_socket")?.map(PathBuf::from);
    if socket.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err(
            "queue_api: ccsd_socket must be the absolute path of the CCSD daemon's socket".into(),
        );
    }
    let c = QueueApiConn {
        address: address.parse().map_err(|_| {
            format!("queue_api: address {address:?} must be an IP address and port")
        })?,
        server_name: qf.required("server_name")?,
        tenant: qf.required("tenant")?,
        ca_file: PathBuf::from(qf.required("ca_file")?),
        cert_file: PathBuf::from(qf.required("cert_file")?),
        key: parse_key_source(&mut qf, "key_file", "key_ccsd", socket.as_deref())?,
        worker_ca_file: PathBuf::from(qf.required("worker_ca_file")?),
        worker_ca_key: parse_key_source(
            &mut qf,
            "worker_ca_key_file",
            "worker_ca_key_ccsd",
            socket.as_deref(),
        )?,
    };
    qf.done()?;
    let key_files = [&c.key, &c.worker_ca_key].map(|k| match k {
        KeySource::File(p) => Some(p),
        KeySource::Ccsd { .. } => None,
    });
    if ![&c.ca_file, &c.cert_file, &c.worker_ca_file]
        .into_iter()
        .chain(key_files.into_iter().flatten())
        .all(|p| p.is_absolute())
    {
        return Err("queue_api: ca_file, cert_file, key_file, worker_ca_file and worker_ca_key_file must be absolute paths".into());
    }
    Ok(c)
}

/// The source of one `queue_api` private key: exactly one of the fields `file` and `ccsd`. A `ccsd` field needs
/// `ccsd_socket` and names a CCSD path.
fn parse_key_source(
    qf: &mut Fields,
    file: &'static str,
    ccsd: &'static str,
    socket: Option<&Path>,
) -> Result<KeySource, String> {
    match (qf.string(file)?, qf.string(ccsd)?) {
        (Some(_), Some(_)) => Err(format!("queue_api: name {file} or {ccsd}, not both")),
        (None, None) => Err(format!("queue_api: name {file} or {ccsd}")),
        (Some(host), None) => Ok(KeySource::File(PathBuf::from(host))),
        (None, Some(path)) => {
            let socket = socket.ok_or_else(|| {
                format!("queue_api: {ccsd} needs ccsd_socket, the absolute path of the CCSD daemon's socket")
            })?;
            if !path.starts_with('/') {
                return Err(format!(
                    "queue_api: {ccsd} must be the CCSD path of a static secret, starting with /"
                ));
            }
            Ok(KeySource::Ccsd {
                socket: socket.to_owned(),
                path,
            })
        }
    }
}

/// The fields of the single-server `fastenv` section that belong to each `fastenv.accounts` entry instead.
const ONE_SERVER_FIELDS: [&str; 5] = [
    "socket",
    "deployment",
    "token_file",
    "token_ccsd",
    "ccsd_socket",
];

/// The `fastenv` section: one server (`socket`, `deployment`, a token source), or `accounts:`, one server per workload
/// account. `registry` and the import caps belong to the section and are copied into every account's server.
fn parse_fastenv_section(v: &Value) -> Result<(Option<FastenvConn>, Vec<FastenvAccount>), String> {
    let mut ff = Fields::new("fastenv", v)?;
    let registry = ff.string("registry")?;
    let upstream_max_blob_bytes = ff.number("upstream_max_blob_bytes")?;
    let upstream_max_import_bytes = ff.number("upstream_max_import_bytes")?;
    for (key, v) in [
        ("upstream_max_blob_bytes", upstream_max_blob_bytes),
        ("upstream_max_import_bytes", upstream_max_import_bytes),
    ] {
        if v == Some(0) {
            return Err(format!("fastenv: {key} must be more than 0"));
        }
    }
    if let Some(r) = &registry {
        crate::native_deploy::registry_host(r).map_err(|e| format!("fastenv: registry {e}"))?;
    }
    let server = |ff: &mut Fields, what: &str| -> Result<FastenvConn, String> {
        let c = FastenvConn {
            socket: PathBuf::from(ff.required("socket")?),
            token: parse_fastenv_token(ff).map_err(|e| match what {
                "fastenv" => e,
                _ => format!("{what}: {}", e.trim_start_matches("fastenv: ")),
            })?,
            deployment: ff.required("deployment")?,
            registry: registry.clone(),
            upstream_max_blob_bytes,
            upstream_max_import_bytes,
        };
        if !c.socket.is_absolute() {
            return Err(if what == "fastenv" {
                "fastenv socket must be an absolute path".into()
            } else {
                format!("{what}.socket must be an absolute path")
            });
        }
        Ok(c)
    };
    let Some(list) = ff.get("accounts") else {
        let c = server(&mut ff, "fastenv")?;
        ff.done()?;
        return Ok((Some(c), Vec::new()));
    };
    let named: Vec<&str> = ONE_SERVER_FIELDS
        .iter()
        .copied()
        .filter(|k| ff.get(k).is_some())
        .collect();
    if !named.is_empty() {
        return Err(format!(
            "fastenv: {} name one server, and fastenv.accounts names one server per workload account. Put the socket, deployment and token of each server in its fastenv.accounts entry",
            named.join(", ")
        ));
    }
    ff.done()?;
    let Value::Array(entries) = list else {
        return Err("fastenv.accounts must be a list".into());
    };
    if entries.is_empty() {
        return Err("fastenv.accounts must name at least one account".into());
    }
    let mut out: Vec<FastenvAccount> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let what = format!("fastenv.accounts[{i}]");
        let mut ef = Fields::new(&what, e)?;
        let id = |ef: &mut Fields, key: &'static str| -> Result<Option<u32>, String> {
            ef.number(key)?
                .map(|n| u32::try_from(n).map_err(|_| format!("{what}.{key} must be a host id")))
                .transpose()
        };
        let uid = id(&mut ef, "uid")?.ok_or_else(|| format!("{what}.uid is required"))?;
        let gid = id(&mut ef, "gid")?.unwrap_or(uid);
        // A token is bound to the one process enrolled for it (fastenv `service-seam.md`, "The native deploy
        // token, as implemented"), and each account's client is a process of its own. So `melt deploy` enrolls
        // each client through `fastenv run-enrolled`, as the account, and the token is the file it writes. A CCSD
        // token would be stored by a workload account, which is no CCSD administrator.
        if ef.get("token_ccsd").is_some() || ef.get("ccsd_socket").is_some() {
            return Err(format!(
                "{what}.token_ccsd: under fastenv.accounts each account's client is enrolled by melt deploy through fastenv run-enrolled, which writes its token to token_file. A token is bound to the process enrolled for it, so name token_file"
            ));
        }
        let conn = server(&mut ef, &what)?;
        let wire_config = PathBuf::from(ef.string("wire_config")?.ok_or_else(|| {
            format!(
                "{what}.wire_config is required: the account's fastenv operator file, which fastenv run-enrolled reads to enroll the account's client"
            )
        })?);
        if !wire_config.is_absolute() {
            return Err(format!("{what}.wire_config must be an absolute path"));
        }
        let principal = ef.string("principal")?.ok_or_else(|| {
            format!(
                "{what}.principal is required: the controller principal of the account's operator file that its client is enrolled as"
            )
        })?;
        if principal.is_empty() {
            return Err(format!("{what}.principal must not be empty"));
        }
        ef.done()?;
        if uid == 0 || gid == 0 {
            return Err(format!(
                "{what}: an account of root (0) is refused. Each workload account is an account of its own, never root"
            ));
        }
        for (j, o) in out.iter().enumerate() {
            let clash = |field: &str, value: String| {
                Err(format!(
                    "{what}.{field}: {value} is also fastenv.accounts[{j}].{field}. Each workload account runs a fastenv server of its own, with its own socket and deployment"
                ))
            };
            if o.conn.socket == conn.socket {
                return clash("socket", conn.socket.display().to_string());
            }
            if o.conn.deployment == conn.deployment {
                return clash("deployment", conn.deployment.clone());
            }
            if o.uid == uid {
                return clash("uid", uid.to_string());
            }
        }
        out.push(FastenvAccount {
            uid,
            gid,
            conn,
            wire_config,
            principal,
        });
    }
    Ok((None, out))
}

/// The spec-level rules of `fastenv.accounts` and `account`, at parse time, so a refused spec changes nothing. The
/// image user never stands in for a host account: under `accounts: separate` the native provider needs one fastenv
/// server per workload account, because one server runs every job as its own UID (fastenv RL-6, "Separate accounts"
/// in `docs/design/deploy.md`).
fn check_fastenv_accounts(
    native: bool,
    separate: bool,
    accounts: &[FastenvAccount],
    jobs: &[Workload],
    services: &[Workload],
    snapshot: Option<&SnapshotSpec>,
) -> Result<(), String> {
    if native && separate && accounts.is_empty() {
        return Err("deploy spec: accounts: separate with provider: fastenv needs fastenv.accounts, one fastenv server per workload account, each running as that account. One fastenv server runs every job as its own UID, and a workload's user is a user of its image, not a host account, so the single-server fastenv section is refused".into());
    }
    if !accounts.is_empty() && !separate {
        return Err("deploy spec: fastenv.accounts needs accounts: separate. The one-account model runs one fastenv server, named by fastenv.socket".into());
    }
    let workloads = jobs
        .iter()
        .map(|w| ("jobs", w))
        .chain(services.iter().map(|w| ("services", w)));
    for (section, w) in workloads {
        let at = format!("{section}.{}", w.name);
        let Some(uid) = w.account else {
            continue;
        };
        if accounts.is_empty() {
            return Err(format!(
                "{at}.account needs fastenv.accounts with accounts: separate and provider: fastenv. On every other spec the workload runs under the one server or launcher of the deploy"
            ));
        }
        if uid == 0 {
            return Err(format!(
                "{at}.account is root (0). A workload account is an account of its own, never root"
            ));
        }
        if !accounts.iter().any(|a| a.uid == uid) {
            return Err(format!(
                "{at}.account: {uid} is no fastenv.accounts entry's uid. Each workload account runs a fastenv server of its own, named in fastenv.accounts"
            ));
        }
        // A job writes a volume for its service under the server that holds the volume, so the service runs under
        // the job's own account. A service that is not in the spec is refused by the parse after this one.
        if let Some(owner) = &w.volumes_of {
            if let Some(o) = services.iter().find(|s| &s.name == owner) {
                if o.account != Some(uid) {
                    return Err(format!(
                        "{at}.volumes_of: {owner} runs under account {}, and {} runs under account {uid}. Under fastenv.accounts each workload account runs a fastenv server of its own, and one server's volumes are not another's, so a job names in volumes_of only a service of its own account",
                        account_name(o.account),
                        w.name
                    ));
                }
            }
        }
    }
    // The snapshot's tool jobs run under the server of the account that owns the database service, whose server
    // holds the snapshot volume and the broker volume. A guarded job of another account is preceded by the snapshot
    // the administrator asks of the database's account.
    if let (false, Some(s)) = (accounts.is_empty(), snapshot) {
        if let Some(db) = services.iter().find(|w| w.name == s.service) {
            if db.account.is_none() {
                return Err(format!(
                    "snapshot: service {} names no account. Under fastenv.accounts the snapshot's tool jobs run under the fastenv server of the account that owns the database service",
                    s.service
                ));
            }
        }
    }
    Ok(())
}

/// A workload's account as a refusal names it.
fn account_name(account: Option<u32>) -> String {
    account.map_or_else(|| "none".to_string(), |u| u.to_string())
}

/// The token source of the `fastenv` section: exactly one of `token_file`, a host file, and `token_ccsd`, the CCSD
/// static secret that the daemon at `ccsd_socket` releases (ccsd ADR 0012). Nothing here asks CCSD.
fn parse_fastenv_token(ff: &mut Fields) -> Result<TokenSource, String> {
    let file = ff.string("token_file")?;
    let path = ff.string("token_ccsd")?;
    let socket = ff.string("ccsd_socket")?.map(PathBuf::from);
    match (file, path, socket) {
        (Some(_), Some(_), _) => Err("fastenv: name token_file or token_ccsd, not both".into()),
        (_, Some(_), None) => Err(
            "fastenv: token_ccsd needs ccsd_socket, the absolute path of the CCSD daemon's socket"
                .into(),
        ),
        (_, None, Some(_)) => {
            Err("fastenv: ccsd_socket needs token_ccsd, the CCSD path of the token".into())
        }
        (None, None, None) => {
            Err("fastenv: name token_file, or token_ccsd with ccsd_socket".into())
        }
        (Some(file), None, None) => {
            let file = PathBuf::from(file);
            if !file.is_absolute() {
                return Err("fastenv token_file must be an absolute path".into());
            }
            Ok(TokenSource::File(file))
        }
        (None, Some(path), Some(socket)) => {
            if !path.starts_with('/') {
                return Err(
                    "fastenv: token_ccsd must be the CCSD path of a static secret, starting with /"
                        .into(),
                );
            }
            if !socket.is_absolute() {
                return Err(
                    "fastenv: ccsd_socket must be the absolute path of the CCSD daemon's socket"
                        .into(),
                );
            }
            Ok(crate::native_deploy::ccsd_token_source(socket, path))
        }
    }
}

/// The `snapshot:` section. Unknown keys are refused by name.
fn parse_snapshot(v: &Value) -> Result<SnapshotSpec, String> {
    let bad_before = || "snapshot: before must be a job name or a list of job names".to_string();
    let mut sf = Fields::new("snapshot", v)?;
    let service = sf.required("service")?;
    let before = match sf.get("before") {
        None => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(bad_before))
            .collect::<Result<Vec<_>, _>>()?,
        Some(Value::String(n)) => vec![n.clone()],
        Some(_) => return Err(bad_before()),
    };
    let pg_bin = sf.required("pg_bin")?;
    let timeout_secs = sf
        .number("timeout_secs")?
        .unwrap_or(DEFAULT_JOB_TIMEOUT_SECS);
    let volume = sf.string("volume")?;
    let volume_dir = sf.string("volume_dir")?;
    let user = sf.string("user")?;
    let database = sf.string("database")?;
    // A snapshot never reads a password: the tools reach Postgres only through the admin role's CCSD brokers. The
    // two keys of the password path are refused by name, never ignored (ccsd ADR 0013, step 12).
    if sf.get("password_secret").is_some() {
        return Err(format!(
            "snapshot: password_secret is refused. {NO_SNAPSHOT_PASSWORD}"
        ));
    }
    if sf.get("port").is_some() {
        return Err(format!(
            "snapshot: port is refused. A snapshot opens no TCP connection to the database. {NO_SNAPSHOT_PASSWORD}"
        ));
    }
    let keep_backups = sf.number("keep_backups")?.unwrap_or(DEFAULT_KEEP_BACKUPS);
    let databases = sf
        .get("databases")
        .map(parse_snapshot_databases)
        .transpose()?
        .unwrap_or_default();
    let brokers = sf.get("brokers").map(parse_snapshot_brokers).transpose()?;
    let broker_volume = sf
        .get("broker_volume")
        .map(parse_native_brokers)
        .transpose()?;
    sf.done()?;
    let any_native = volume.is_some()
        || volume_dir.is_some()
        || user.is_some()
        || database.is_some()
        || broker_volume.is_some();
    let native = if any_native {
        let need = |v: Option<String>, k: &str| {
            v.ok_or_else(|| format!("snapshot: {k} is required with the native fields (volume, volume_dir, user, database, broker_volume)"))
        };
        let volume = need(volume, "volume")?;
        let volume_dir = PathBuf::from(need(volume_dir, "volume_dir")?);
        let n = NativeSnapshot {
            volume,
            volume_dir,
            user: need(user, "user")?,
            database: need(database, "database")?,
            brokers: broker_volume.ok_or_else(|| {
                "snapshot: broker_volume is required with the native fields (volume, volume_dir, user, database, broker_volume): the tools reach Postgres only through the admin role's CCSD brokers".to_string()
            })?,
        };
        if !valid_file_name(&n.volume) {
            return Err("snapshot: volume must be a plain volume name".into());
        }
        if !n.volume_dir.is_absolute() {
            return Err("snapshot: volume_dir must be an absolute path".into());
        }
        let b = &n.brokers;
        if b.volume == n.volume {
            return Err(format!(
                "snapshot: broker_volume volume {} is the snapshot's own volume, which the tools write. A broker socket is never mounted writable, so the brokers need a volume of their own",
                b.volume
            ));
        }
        if b.volume_dir.starts_with(&n.volume_dir) || n.volume_dir.starts_with(&b.volume_dir) {
            return Err(format!(
                "snapshot: broker_volume volume_dir {} and volume_dir {} overlap. A broker volume holds only broker sockets, and the dumps are written elsewhere",
                b.volume_dir.display(),
                n.volume_dir.display()
            ));
        }
        Some(n)
    } else {
        None
    };
    if before.is_empty() {
        return Err("snapshot: before must name at least one job".into());
    }
    let mut seen = BTreeSet::new();
    for j in &before {
        if !seen.insert(j) {
            return Err(format!("snapshot: before names {j} twice"));
        }
    }
    if !pg_bin.starts_with('/') {
        return Err("snapshot: pg_bin must be an absolute path in the database image".into());
    }
    if timeout_secs == 0 {
        return Err("snapshot: timeout_secs must be above zero".into());
    }
    if !(1..=MAX_KEEP_BACKUPS).contains(&keep_backups) {
        return Err(format!(
            "snapshot: keep_backups must be from 1 to {MAX_KEEP_BACKUPS}"
        ));
    }
    Ok(SnapshotSpec {
        service,
        before,
        pg_bin: pg_bin.trim_end_matches('/').to_string(),
        timeout_secs,
        native,
        brokers,
        keep_backups,
        databases,
    })
}

/// The names a `snapshot: databases:` entry may not take: the databases the snapshot's own tools create, drop and
/// rename (`template1`, `melt_restore`, `melt_restore_<n>`, `melt_verify`), and `template0`.
pub(crate) fn snapshot_reserved_database(name: &str) -> bool {
    ["template0", "template1", "melt_restore", "melt_verify"].contains(&name)
        || name
            .strip_prefix("melt_restore_")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `snapshot: databases: [{name, broker: {endpoint, socket}} | {name, socket}, ..]`. A name is also a directory of
/// the label (`<label>/databases/<name>/`), so it is 1 to 63 of letters, digits, `_` and `-`. The rules that need
/// the provider or the other brokers are in `check_snapshot`.
fn parse_snapshot_databases(v: &Value) -> Result<Vec<SnapshotDatabase>, String> {
    let list = v
        .as_array()
        .ok_or("snapshot: databases must be a list of {name, broker} or {name, socket}")?;
    let mut out: Vec<SnapshotDatabase> = Vec::new();
    for (i, e) in list.iter().enumerate() {
        let mut f = Fields::new(&format!("snapshot databases {i}"), e)?;
        let name = f.required("name")?;
        let what = format!("snapshot: databases {name}");
        let broker = f
            .get("broker")
            .map(|b| parse_broker_endpoint(&format!("{what}: broker"), b))
            .transpose()?;
        let socket = f
            .number("socket")?
            .map(|n| {
                u16::try_from(n)
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{what}: socket needs a number from 1 to 65535"))
            })
            .transpose()?;
        f.done()?;
        if name.is_empty()
            || name.len() > 63
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "{what}: a listed database name is 1 to 63 of letters, digits, '_' and '-', because it also names the label's directory databases/<name>"
            ));
        }
        if snapshot_reserved_database(&name) {
            return Err(format!(
                "{what}: {name} is a database the snapshot's own tools create, drop or rename (template0, template1, melt_restore, melt_restore_<n>, melt_verify), so it cannot be covered"
            ));
        }
        if out.iter().any(|d| d.name == name) {
            return Err(format!("snapshot: databases names {name} twice"));
        }
        let broker = match (broker, socket) {
            (Some(b), None) => SnapshotDatabaseBroker::Endpoint(b),
            (None, Some(s)) => SnapshotDatabaseBroker::Socket(s),
            _ => {
                return Err(format!(
                    "{what} needs one of broker {{endpoint, socket}} (the legacy launcher) or socket (in the native broker_volume), the admin role's CCSD broker on it"
                ))
            }
        };
        out.push(SnapshotDatabase { name, broker });
    }
    Ok(out)
}

/// The refusal of a legacy snapshot whose database's `pg` health check names `password_secret`: the snapshot would
/// hand the tools that password through a file. Both the parse and the snapshot code give it.
pub(crate) fn snapshot_password_refused(service: &str) -> String {
    format!(
        "snapshot: password_secret is refused: service {service}'s pg health check names it. {NO_SNAPSHOT_PASSWORD}"
    )
}

/// Why a snapshot names no password, in each refusal of the password path.
const NO_SNAPSHOT_PASSWORD: &str = "A snapshot reaches Postgres only through the admin role's CCSD brokers, with no password: on the native provider name broker_volume, on the legacy launcher a pg health check with broker and snapshot brokers";

/// `snapshot: broker_volume: {volume, volume_dir, main, maintenance, staging, scratch}`: the provider volume over the
/// brokers' directory, and the socket number of each broker in it. No two brokers share a socket, because each
/// serves its own database.
fn parse_native_brokers(v: &Value) -> Result<NativeBrokers, String> {
    let mut f = Fields::new("snapshot broker_volume", v)?;
    let volume = f.required("volume")?;
    let volume_dir = PathBuf::from(f.required("volume_dir")?);
    let mut socket = |k: &'static str| -> Result<Option<u16>, String> {
        f.number(k)?
            .map(|n| {
                u16::try_from(n).ok().filter(|n| *n > 0).ok_or_else(|| {
                    format!("snapshot: broker_volume {k} needs a socket number from 1 to 65535")
                })
            })
            .transpose()
    };
    let main = socket("main")?;
    let maintenance = socket("maintenance")?;
    let staging = socket("staging")?;
    let scratch = socket("scratch")?;
    f.done()?;
    let need = |s: Option<u16>, k: &str, db: &str| {
        s.ok_or_else(|| {
            format!(
                "snapshot: broker_volume needs {k}, the socket of the admin role's CCSD broker on the database {db}"
            )
        })
    };
    let b = NativeBrokers {
        main: need(main, "main", "of the snapshot")?,
        maintenance: need(maintenance, "maintenance", "template1")?,
        staging: need(staging, "staging", "melt_restore")?,
        scratch,
        volume,
        volume_dir,
    };
    if !valid_file_name(&b.volume) {
        return Err("snapshot: broker_volume volume must be a plain volume name".into());
    }
    if !b.volume_dir.is_absolute() {
        return Err(
            "snapshot: broker_volume volume_dir must be the absolute directory the brokers listen in"
                .into(),
        );
    }
    let mut seen = BTreeSet::new();
    for (k, s) in b.sockets() {
        if !seen.insert(s) {
            return Err(format!(
                "snapshot: broker_volume names socket {s} twice ({k} among them). A broker serves one database, so each needs its own"
            ));
        }
        let path = b.volume_dir.join(format!(".s.PGSQL.{s}"));
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(format!(
                "snapshot: broker_volume {k} socket {} is longer than {MAX_SOCKET_PATH} bytes, the limit of a Unix socket path",
                path.display()
            ));
        }
    }
    Ok(b)
}

/// `snapshot: brokers: {maintenance, staging, scratch}`, each `{endpoint, socket}`. No two name one socket, because
/// each serves its own database.
fn parse_snapshot_brokers(v: &Value) -> Result<SnapshotBrokers, String> {
    let mut f = Fields::new("snapshot brokers", v)?;
    let mut one = |k: &'static str| {
        f.get(k)
            .map(|b| parse_broker_endpoint(&format!("snapshot: brokers {k}"), b))
            .transpose()
    };
    let dump = one("dump")?;
    let maintenance = one("maintenance")?;
    let staging = one("staging")?;
    let scratch = one("scratch")?;
    f.done()?;
    let need = |b: Option<BrokerEndpoint>, k: &str, db: &str| {
        b.ok_or_else(|| {
            format!(
                "snapshot: brokers needs {k}, the admin role's CCSD broker on the database {db}"
            )
        })
    };
    let b = SnapshotBrokers {
        dump,
        maintenance: need(maintenance, "maintenance", "template1")?,
        staging: need(staging, "staging", "melt_restore")?,
        scratch,
    };
    let mut seen = BTreeSet::new();
    for e in [
        b.dump.as_ref(),
        Some(&b.maintenance),
        Some(&b.staging),
        b.scratch.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !seen.insert(e.path()) {
            return Err(format!(
                "snapshot: brokers name {} twice. A broker serves one database, so each needs its own",
                e.path().display()
            ));
        }
    }
    Ok(b)
}

/// The rest of `path` below the volume target `target`, when `path` is at or under it: `""` for the target itself.
fn under_target<'a>(path: &'a str, target: &str) -> Option<&'a str> {
    let t = target.trim_end_matches('/');
    path.strip_prefix(t)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .map(|rest| rest.trim_start_matches('/'))
}

/// A pg health check's `broker: {endpoint, socket}`: the admin role's CCSD Postgres broker listens at
/// `<endpoint>/.s.PGSQL.<socket>`.
fn parse_health_broker(what: &str, v: &Value) -> Result<(PathBuf, u16), String> {
    let what = format!("{what}: health broker");
    let b = parse_broker_endpoint(&what, v)?;
    Ok((b.endpoint, b.socket))
}

/// A broker endpoint `{endpoint, socket}`, with the rules every one keeps: an absolute directory and a socket path
/// that fits a Unix socket. `what` names it in a refusal.
fn parse_broker_endpoint(what: &str, v: &Value) -> Result<BrokerEndpoint, String> {
    let mut f = Fields::new(&what.replace(':', ""), v)?;
    let endpoint = PathBuf::from(f.required("endpoint")?);
    let socket =
        f.number("socket")?
            .filter(|n| (1..=65535).contains(n))
            .ok_or_else(|| format!("{what} needs a socket number from 1 to 65535"))? as u16;
    f.done()?;
    if !endpoint.is_absolute() {
        return Err(format!(
            "{what} endpoint must be the absolute directory the CCSD broker listens in"
        ));
    }
    let b = BrokerEndpoint { endpoint, socket };
    if b.path().as_os_str().len() > MAX_SOCKET_PATH {
        return Err(format!(
            "{what} socket {} is longer than {MAX_SOCKET_PATH} bytes, the limit of a Unix socket path",
            b.path().display()
        ));
    }
    Ok(b)
}

fn parse_health(what: &str, h: &Value) -> Result<HealthSpec, String> {
    let mut hf = Fields::new(&format!("{what} health"), h)?;
    let port =
        hf.number("port")?
            .filter(|p| (1..=65535).contains(p))
            .ok_or_else(|| format!("{what}: health needs a port from 1 to 65535"))? as u16;
    let probe = match hf.string("kind")?.as_deref() {
        Some("http") => Probe::Http {
            port,
            path: hf
                .string("path")?
                .filter(|p| p.starts_with('/'))
                .ok_or_else(|| format!("{what}: an http health check needs a path from /"))?,
        },
        Some("tcp") => {
            hf.get("path");
            Probe::Tcp { port }
        }
        Some("pg") => {
            hf.get("path");
            let user = hf.string("user")?.unwrap_or_else(|| "postgres".into());
            let database = hf.string("database")?.unwrap_or_else(|| "postgres".into());
            let secret = hf.string("password_secret")?;
            // The admin role's CCSD broker (feature `melt-postgres-admin-password-via-ccsd`): the probe logs in
            // through it with no password and reads no file.
            let broker = hf
                .get("broker")
                .map(|b| parse_health_broker(what, b))
                .transpose()?;
            match (secret, broker) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "{what}: a pg health check names broker or password_secret, not both. The broker holds the password, so no file is read"
                    ))
                }
                (None, Some((endpoint, socket))) => Probe::PostgresBroker {
                    endpoint,
                    socket,
                    user,
                    database,
                },
                (Some(password_file), None) => Probe::Postgres {
                    port,
                    user,
                    database,
                    password: String::new(),
                    password_file,
                },
                (None, None) => {
                    return Err(format!(
                        "{what}: a pg health check needs broker, the admin role's CCSD Postgres broker endpoint, or password_secret"
                    ))
                }
            }
        }
        _ => return Err(format!("{what}: health kind must be http, tcp or pg")),
    };
    let timeout_ms = hf.number("timeout_ms")?.unwrap_or(2000);
    let interval_ms = hf.number("interval_ms")?.unwrap_or(200);
    let deadline_secs = hf.number("deadline_secs")?.unwrap_or(30);
    hf.done()?;
    if interval_ms == 0 || timeout_ms == 0 || deadline_secs == 0 {
        return Err(format!("{what}: health timings must be above zero"));
    }
    let password_secret = match &probe {
        Probe::Postgres { password_file, .. } => Some(password_file.clone()),
        _ => None,
    };
    Ok(HealthSpec {
        probe,
        port,
        password_secret,
        timeout_ms,
        interval_ms,
        deadline_secs,
    })
}

/// The deploy spec version this build reads. A spec may name it as `version: 1` or leave the field out.
pub const SPEC_VERSION: u64 = 1;

impl Spec {
    pub fn parse(text: &str) -> Result<Spec, String> {
        let doc: Value = serde_saphyr::from_str(text).map_err(|e| format!("deploy spec: {e}"))?;
        let mut f = Fields::new("deploy spec", &doc)?;
        // The spec's one version marker. Absent means `SPEC_VERSION`, so a spec written before the field still
        // parses. Any other value is refused by name, which tells a future field rename from a typo.
        if let Some(version) = f.number("version")? {
            if version != SPEC_VERSION {
                return Err(format!(
                    "deploy spec: version {version} is not supported (this melt reads version {SPEC_VERSION})"
                ));
            }
        }
        let release = f.required("release")?;
        if !valid_file_name(&release) {
            return Err(format!(
                "release {release:?} must be 1 to 128 of letters, digits, '.', '_', and '-'"
            ));
        }
        let rt = f.get("runtime").ok_or("deploy spec: runtime is required")?;
        let mut rf = Fields::new("runtime", rt)?;
        let root = PathBuf::from(rf.required("root")?);
        let cgroup = PathBuf::from(rf.required("cgroup")?);
        rf.done()?;
        let provider = f.string("provider")?;
        let tier = f.string("tier")?;
        let (fastenv, fastenv_accounts) = match f.get("fastenv") {
            None => (None, Vec::new()),
            Some(v) => parse_fastenv_section(v)?,
        };
        let queue_api = f.get("queue_api").map(parse_queue_api).transpose()?;
        let telemetry = match f.get("telemetry") {
            None => None,
            Some(v) => {
                let mut tf = Fields::new("telemetry", v)?;
                let t = TelemetrySpec {
                    collector: tf.required("collector")?,
                    token_file: PathBuf::from(tf.required("token_file")?),
                };
                tf.done()?;
                if !melt_telemetry::exporter::endpoint_is_safe(&t.collector) {
                    return Err(format!("telemetry: collector {} must be an https URL, or an http URL on a loopback host, so the token never crosses a network in the clear", t.collector));
                }
                if !t.token_file.is_absolute() {
                    return Err("telemetry: token_file must be an absolute path".into());
                }
                Some(t)
            }
        };
        if telemetry.is_some() && provider.is_some() {
            return Err("deploy spec: telemetry is not supported with provider: fastenv. The native provider builds no runtime telemetry for a deployment yet (fastenv-runtime-telemetry is a library nothing constructs), so the request is refused instead of exporting nothing".into());
        }
        let selection = melt_runtime::native::select(provider.as_deref(), tier.as_deref())
            .map_err(|r| format!("deploy spec: {r}"))?;
        if matches!(selection, melt_runtime::native::Selection::Native { .. })
            && fastenv.is_none()
            && fastenv_accounts.is_empty()
        {
            return Err("deploy spec: provider fastenv needs a fastenv section (socket, token_file or token_ccsd with ccsd_socket, deployment)".into());
        }
        if provider.is_none() && (fastenv.is_some() || !fastenv_accounts.is_empty()) {
            return Err("deploy spec: a fastenv section needs provider: fastenv".into());
        }
        if !root.is_absolute() || !cgroup.is_absolute() {
            return Err("runtime root and cgroup must be absolute paths".into());
        }
        let list = |v: Option<&Value>, job: bool| -> Result<Vec<Workload>, String> {
            match v {
                None => Ok(Vec::new()),
                Some(Value::Array(a)) => a.iter().map(|e| parse_workload(e, job)).collect(),
                Some(_) => Err(format!(
                    "{} must be a list",
                    if job { "jobs" } else { "services" }
                )),
            }
        };
        let mut jobs = list(f.get("jobs"), true)?;
        let mut services = list(f.get("services"), false)?;
        // The legacy launcher gives host files to the workload's user, so it needs the numbers. The native
        // provider owns no host file by this name: it resolves the name in the image (`native_deploy`).
        if !matches!(selection, melt_runtime::native::Selection::Native { .. }) {
            for (kind, w) in jobs
                .iter()
                .map(|w| ("job", w))
                .chain(services.iter().map(|w| ("service", w)))
            {
                if (!w.secrets.is_empty() || !w.volumes.is_empty())
                    && w.user.as_deref().is_some_and(|u| numeric_user(u).is_none())
                {
                    return Err(format!(
                        "{kind} {}: a service that owns secrets or volumes needs a numeric user (uid or uid:gid), so the host files can be given to it",
                        w.name
                    ));
                }
            }
        }
        let snapshot = f.get("snapshot").map(parse_snapshot).transpose()?;
        let separate_accounts = match f.string("accounts")?.as_deref() {
            None | Some("one") => false,
            Some("separate") => true,
            Some(other) => {
                return Err(format!(
                    "deploy spec: accounts must be one or separate, got {other:?}"
                ))
            }
        };
        for w in jobs.iter_mut().chain(services.iter_mut()) {
            w.own_account = separate_accounts;
        }
        check_fastenv_accounts(
            provider.is_some(),
            separate_accounts,
            &fastenv_accounts,
            &jobs,
            &services,
            snapshot.as_ref(),
        )?;
        let pg_rotation = match f.get("pg_rotation") {
            None => Vec::new(),
            Some(v) => pg_rotation::parse_list(v)?,
        };
        let telemetry_readers = match f.get("telemetry_readers") {
            None => Vec::new(),
            Some(v) => telemetry_readers::parse_list(v)?,
        };
        f.done()?;
        if services.is_empty() {
            return Err("deploy spec: at least one service is required".into());
        }
        let mut names = BTreeSet::new();
        for w in jobs.iter().chain(&services) {
            if !names.insert(w.name.clone()) {
                return Err(format!("the name {} is used twice", w.name));
            }
        }
        // Each workload gets its own broker endpoints, so no two name the same one. One workload never names one
        // twice either (`parse_databases`).
        let mut endpoints: BTreeMap<PathBuf, &str> = BTreeMap::new();
        let mut broker_volumes: BTreeMap<String, (PathBuf, &str)> = BTreeMap::new();
        for w in jobs.iter().chain(&services) {
            for path in w
                .databases
                .iter()
                .filter_map(|d| d.credentials.socket_path())
            {
                if let Some(first) = endpoints.insert(path.clone(), &w.name) {
                    return Err(format!(
                        "{first} and {} name the same database endpoint {}. Each workload gets its own CCSD broker endpoint",
                        w.name,
                        path.display()
                    ));
                }
            }
            // A scaled replica reaches data through the queue API and holds no database credential
            // (`docs/design/deploy.md`, "Worker scaling"), so a scaled service names no database entry.
            if provider.is_some() && w.native.scale.is_some() && !w.databases.is_empty() {
                return Err(format!(
                    "service {}: scale with a database entry is refused. A scaled replica reaches data through the queue API and holds no database credential; drop database or scale",
                    w.name
                ));
            }
            // The broker endpoint's provider volume (`native_deploy::map_as` mounts it read-only at the in-job path).
            for d in &w.databases {
                if provider.is_none()
                    && matches!(&d.credentials, DbCredentials::Broker { path: Some(_), .. })
                {
                    return Err(format!(
                        "{}: database path is where a native job mounts its broker volume, which needs provider: fastenv. The legacy launcher mounts the endpoint directory at its own path",
                        w.name
                    ));
                }
                let DbCredentials::Broker {
                    endpoint,
                    volume: Some(v),
                    ..
                } = &d.credentials
                else {
                    continue;
                };
                if provider.is_none() {
                    return Err(format!(
                        "{}: database volume {v} names a provider volume, which needs provider: fastenv. The legacy launcher mounts the endpoint directory {} itself",
                        w.name,
                        endpoint.display()
                    ));
                }
                match broker_volumes.insert(v.clone(), (endpoint.clone(), &w.name)) {
                    Some((other, first)) if &other != endpoint => {
                        return Err(format!(
                            "{first} and {}: database volume {v} is named over two endpoint directories, {} and {}. A provider volume is one host directory",
                            w.name,
                            other.display(),
                            endpoint.display()
                        ));
                    }
                    _ => {}
                }
            }
        }
        // A broker volume is mounted only read-only and holds only broker sockets: it is never a writable volume of
        // any workload, and never the snapshot's dump volume or the admin role's broker volume.
        for (v, (_, owner)) in &broker_volumes {
            if let Some(w) = jobs
                .iter()
                .chain(&services)
                .find(|w| w.volumes.contains_key(v))
            {
                return Err(format!(
                    "{owner}: database volume {v} is mounted writable by {} in volumes. A broker volume holds only broker sockets and is mounted read-only",
                    w.name
                ));
            }
            if let Some(n) = snapshot.as_ref().and_then(|s| s.native.as_ref()) {
                if &n.volume == v || &n.brokers.volume == v {
                    return Err(format!(
                        "{owner}: database volume {v} is a volume of the snapshot section. A workload's broker volume holds only its own brokers' sockets"
                    ));
                }
            }
        }
        for j in &jobs {
            if let Some(owner) = &j.volumes_of {
                if !services.iter().any(|s| &s.name == owner) {
                    return Err(format!(
                        "job {}: volumes_of names {owner}, which is not a service of this spec",
                        j.name
                    ));
                }
            }
        }
        if provider.is_none() {
            // Name the scaling field itself: it is the one a legacy spec most likely meant.
            for w in &services {
                if w.native
                    .scale
                    .as_ref()
                    .is_some_and(|s| s.initial_task.is_some())
                {
                    return Err(format!("services.{}.scale.initial_task needs provider: fastenv and tier: grant. The legacy launcher has no worker scaling", w.name));
                }
                if w.native.scale.is_some() {
                    return Err(format!("service {}: scale needs provider: fastenv and tier: grant. The legacy launcher has no worker scaling", w.name));
                }
                if w.native.drain_grace_secs.is_some() {
                    return Err(format!("service {}: drain_grace needs provider: fastenv and tier: grant. The legacy launcher has no worker scaling", w.name));
                }
            }
            // Name the disk bound itself: the legacy launcher bounds no disk, so it would be silently ignored.
            if let Some(w) = jobs
                .iter()
                .chain(&services)
                .find(|w| w.native.disk_mb.is_some())
            {
                return Err(format!(
                    "{}: limits.disk_mb needs provider: fastenv. The legacy launcher bounds no disk",
                    w.name
                ));
            }
            if let Some(w) = services.iter().find(|w| w.native.is_set()) {
                return Err(format!(
                    "service {}: profile, credentials, egress, ingress and rollback need provider: fastenv",
                    w.name
                ));
            }
            if let Some(w) = jobs.iter().find(|w| w.native.run_once) {
                return Err(format!(
                    "job {}: run_once needs provider: fastenv. On the legacy launcher, skip_if_exists names the file that marks the job done",
                    w.name
                ));
            }
            // A job reads the same native fields since the native provider maps jobs, so none is ignored here.
            if let Some(w) = jobs.iter().find(|w| w.native.is_set()) {
                return Err(format!(
                    "job {}: profile, credentials, egress, ingress and rollback need provider: fastenv",
                    w.name
                ));
            }
        }
        if let Some(w) = services
            .iter()
            .find(|w| w.native.lease_volume.is_some() && w.native.scale.is_none())
        {
            return Err(format!(
                "services.{}.lease_volume: needs scale: only a scaled replica leases from the scheduler's socket",
                w.name
            ));
        }
        if let Some(w) = services
            .iter()
            .find(|w| w.native.drain_grace_secs.is_some() && w.native.scale.is_none())
        {
            return Err(format!(
                "service {}: drain_grace needs scale: only a scaled service is drained",
                w.name
            ));
        }
        let scaled = services.iter().any(|w| w.native.scale.is_some());
        if scaled && queue_api.is_none() {
            return Err("deploy spec: a service with scale needs a queue_api section (address, server_name, tenant, ca_file, cert_file, key_file or key_ccsd, worker_ca_file, worker_ca_key_file or worker_ca_key_ccsd), where the scheduler reads the queue".into());
        }
        if !scaled && queue_api.is_some() {
            return Err("deploy spec: a queue_api section needs a service with scale".into());
        }
        // A peer is another job or service of this spec, so a typo is refused here and not discovered as a refused
        // connection on the host.
        for w in jobs.iter().chain(&services) {
            for p in &w.peers {
                if !jobs.iter().chain(&services).any(|o| &o.name == p) {
                    let kind = if jobs.iter().any(|j| j.name == w.name) {
                        "job"
                    } else {
                        "service"
                    };
                    return Err(format!(
                        "{kind} {}: peers names {p}, which is not a job or service of this spec",
                        w.name
                    ));
                }
            }
        }
        let all: Vec<&Workload> = jobs.iter().chain(&services).collect();
        pg_rotation::check_against_workloads(&pg_rotation, &all)?;
        telemetry_readers::check(&telemetry_readers, &jobs, &services, &pg_rotation)?;
        let spec = Spec {
            release,
            root,
            cgroup,
            jobs,
            services,
            provider,
            tier,
            fastenv,
            fastenv_accounts,
            native_account: None,
            queue_api,
            telemetry,
            snapshot,
            pg_rotation,
            telemetry_readers,
            separate_accounts,
            source: text.to_string(),
        };
        spec.order()?;
        spec.check_snapshot()?;
        spec.check_registry()?;
        Ok(spec)
    }

    /// The spec one account's native client runs: the account's own server as `fastenv`, only the workloads that
    /// name the account, and no broker, because brokers are the administrator's and stay outside fastenv. Each
    /// workload of the account keeps only the `after` names of its own account: the order across accounts is the
    /// administrator's, which runs one account's client at a time in the run order. The `snapshot:` section stays
    /// only in the spec of the account that owns its database service. `None` for a UID that is no
    /// `fastenv.accounts` entry's.
    pub fn for_account(&self, uid: u32) -> Option<Spec> {
        let a = self.fastenv_accounts.iter().find(|a| a.uid == uid)?;
        let mine = |w: &&Workload| w.account == Some(uid);
        let keep =
            |list: &[Workload]| -> Vec<Workload> { list.iter().filter(mine).cloned().collect() };
        let mut jobs = keep(&self.jobs);
        let mut services = keep(&self.services);
        let names: BTreeSet<String> = jobs
            .iter()
            .chain(&services)
            .map(|w| w.name.clone())
            .collect();
        for w in jobs.iter_mut().chain(services.iter_mut()) {
            w.after.retain(|n| names.contains(n));
        }
        // The snapshot belongs to the account of its database service: only that account's client runs its tool
        // jobs, and a guarded job of another account asks for it through the administrator.
        let snapshot = self
            .snapshot
            .clone()
            .filter(|_| crate::native_deploy::accounts::snapshot_account(self) == Some(uid));
        Some(Spec {
            jobs,
            services,
            snapshot,
            fastenv: Some(a.conn.clone()),
            fastenv_accounts: Vec::new(),
            native_account: Some(uid),
            pg_rotation: Vec::new(),
            telemetry_readers: Vec::new(),
            ..self.clone()
        })
    }

    /// Every broker `melt deploy` starts and keeps: each `pg_rotation:` entry's, then each `telemetry_readers:`
    /// entry's. They share the session supervisor, `melt deploy status`, `resume` and `stop`.
    pub(crate) fn brokers(&self) -> impl Iterator<Item = &pg_rotation::PgRotationSpec> {
        self.pg_rotation.iter().chain(&self.telemetry_readers)
    }

    /// The order in which a run does its steps. Without any `after` it is every job in listed order, then every
    /// service in listed order. With `after`, each step waits for the steps it names, and otherwise the listed
    /// order (jobs before services) decides: the next step is always the first listed one whose `after` are done.
    /// Refuses a self-reference, a repeated name, an unknown name, and a cycle, naming the names involved.
    pub(crate) fn order(&self) -> Result<Vec<Step>, String> {
        let all: Vec<(Step, &Workload)> = (0..self.jobs.len())
            .map(|i| (Step::Job(i), &self.jobs[i]))
            .chain((0..self.services.len()).map(|i| (Step::Service(i), &self.services[i])))
            .collect();
        let kind = |n: &str| {
            if self.jobs.iter().any(|j| j.name == n) {
                "job"
            } else {
                "service"
            }
        };
        for (_, w) in &all {
            let what = format!("{} {}", kind(&w.name), w.name);
            let mut seen = BTreeSet::new();
            for dep in &w.after {
                if dep == &w.name {
                    return Err(format!("{what}: after names itself"));
                }
                if !all.iter().any(|(_, o)| &o.name == dep) {
                    return Err(format!(
                        "{what}: after names {dep}, which is not a job or service of this spec"
                    ));
                }
                if !seen.insert(dep) {
                    return Err(format!("{what}: after names {dep} twice"));
                }
            }
        }
        let mut done: BTreeSet<&str> = BTreeSet::new();
        let mut order = Vec::new();
        while order.len() < all.len() {
            let next = all.iter().find(|(_, w)| {
                !done.contains(w.name.as_str()) && w.after.iter().all(|d| done.contains(d.as_str()))
            });
            let Some((step, w)) = next else {
                // Every step left waits for another one left, so following the waits finds a cycle.
                let waiting: BTreeMap<&str, &Vec<String>> = all
                    .iter()
                    .filter(|(_, w)| !done.contains(w.name.as_str()))
                    .map(|(_, w)| (w.name.as_str(), &w.after))
                    .collect();
                let mut path: Vec<&str> = vec![*waiting.keys().next().unwrap()];
                loop {
                    let here = *path.last().unwrap();
                    let dep = waiting[here]
                        .iter()
                        .find(|d| waiting.contains_key(d.as_str()))
                        .unwrap()
                        .as_str();
                    if let Some(at) = path.iter().position(|p| *p == dep) {
                        let mut cycle: Vec<&str> = path[at..].to_vec();
                        cycle.push(dep);
                        return Err(format!(
                            "after makes a cycle: {} (each name runs after the next)",
                            cycle.join(" -> ")
                        ));
                    }
                    path.push(dep);
                }
            };
            done.insert(w.name.as_str());
            order.push(*step);
        }
        Ok(order)
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("deploy")
    }

    /// Where the labeled snapshots live: `<root>/deploy/snapshots/<label>/`.
    /// On the native provider they live in the snapshot volume's host directory: `<volume_dir>/<label>/`.
    pub(crate) fn snapshots_dir(&self) -> PathBuf {
        match self.snapshot.as_ref().and_then(|s| s.native.as_ref()) {
            Some(n) => n.volume_dir.clone(),
            None => self.state_dir().join("snapshots"),
        }
    }

    /// A native `layout` is imported into the node registry, so it needs `fastenv.registry`. A registry with
    /// nothing to import, no layout and no upstream image, is refused rather than ignored.
    fn check_registry(&self) -> Result<(), String> {
        let Some(c) = &self.fastenv else {
            return Ok(());
        };
        let mut all = self.jobs.iter().chain(&self.services);
        let Some(registry) = &c.registry else {
            return match all.find(|w| w.layout.is_some()) {
                Some(w) => Err(format!(
                    "{} {}: layout on the native provider is imported into the node registry, so it needs fastenv.registry (http://name[:port])",
                    if self.jobs.iter().any(|j| j.name == w.name) { "job" } else { "service" },
                    w.name
                )),
                None => Ok(()),
            };
        };
        // A value that is no registry address was refused where the field was read.
        let node = crate::native_deploy::registry_host(registry).unwrap_or_default();
        if all.any(|w| crate::native_deploy::imported_into(w, node)) {
            Ok(())
        } else {
            Err("fastenv: registry is only used to import a layout or an upstream image, and no job or service has a layout or an image on another registry".into())
        }
    }

    /// Whether `name` waits, directly or through other steps, for `target` by `after`.
    fn waits_for(&self, name: &str, target: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![name.to_string()];
        while let Some(n) = todo.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            if let Some(w) = self.jobs.iter().chain(&self.services).find(|w| w.name == n) {
                for d in &w.after {
                    if d == target {
                        return true;
                    }
                    todo.push(d.clone());
                }
            }
        }
        false
    }

    /// The rules of `snapshot:` that need the whole spec. A refusal names the field and the reason.
    fn check_snapshot(&self) -> Result<(), String> {
        let Some(s) = &self.snapshot else {
            return Ok(());
        };
        let Some(db) = self.services.iter().find(|w| w.name == s.service) else {
            return Err(format!(
                "snapshot: service {} is not a service of this spec",
                s.service
            ));
        };
        match (&s.native, self.provider.is_some()) {
            (Some(_), false) => return Err("snapshot: volume, volume_dir, user, database and broker_volume need provider: fastenv. The legacy launcher reads the connection from the pg health check".into()),
            (None, true) => return Err("snapshot: on provider: fastenv, the snapshot names volume, volume_dir, user, database and broker_volume, because the native provider maps no pg health check".into()),
            (Some(n), true) => {
                if s.brokers.is_some() {
                    return Err("snapshot: brokers names host endpoint directories, which the native provider does not mount. On provider: fastenv name broker_volume, the provider volume over the brokers' directory".into());
                }
                return self.check_native_snapshot(s, db, n);
            }
            (None, false) => {}
        }
        // A listed database on the legacy launcher names its broker's endpoint directory, as every legacy broker does.
        for d in &s.databases {
            if let SnapshotDatabaseBroker::Socket(_) = d.broker {
                return Err(format!(
                    "snapshot: databases {} names socket, a socket in the native broker_volume. The legacy launcher has no broker volume: name broker {{endpoint, socket}}, the admin role's CCSD broker on {}",
                    d.name, d.name
                ));
            }
        }
        match (db.health.as_ref().map(|h| &h.probe), &s.brokers) {
            (
                Some(Probe::PostgresBroker {
                    endpoint,
                    socket,
                    database: own,
                    ..
                }),
                Some(b),
            ) => {
                // The health check's broker serves the snapshot's own database, so no other may share its socket.
                let main = BrokerEndpoint {
                    endpoint: endpoint.clone(),
                    socket: *socket,
                };
                // Each listed database is another database, with a broker no other broker shares.
                let mut taken: Vec<(String, PathBuf)> = vec![("the pg health check's broker".into(), main.path())];
                for (k, e) in [
                    ("dump", b.dump.as_ref()),
                    ("maintenance", Some(&b.maintenance)),
                    ("staging", Some(&b.staging)),
                    ("scratch", b.scratch.as_ref()),
                ] {
                    if let Some(e) = e {
                        taken.push((format!("brokers {k}"), e.path()));
                    }
                }
                for d in &s.databases {
                    if &d.name == own {
                        return Err(format!(
                            "snapshot: databases names {}, the snapshot's own database, which every snapshot covers first",
                            d.name
                        ));
                    }
                    let SnapshotDatabaseBroker::Endpoint(e) = &d.broker else {
                        unreachable!("refused above");
                    };
                    if let Some((k, _)) = taken.iter().find(|(_, p)| *p == e.path()) {
                        return Err(format!(
                            "snapshot: databases {} broker {} is also {k}. A broker serves one database, so each needs its own",
                            d.name,
                            e.path().display()
                        ));
                    }
                    taken.push((format!("the broker of databases {}", d.name), e.path()));
                }
                if b.dump.as_ref().is_some_and(|d| d.path() == main.path()) {
                    return Err(format!(
                        "snapshot: brokers dump is {}, the pg health check's broker. A broker admits only its session's principal UID, so the tools' dump broker is never the health check's",
                        main.path().display()
                    ));
                }
                for e in [Some(&b.maintenance), Some(&b.staging), b.scratch.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    if e.path() == main.path() {
                        return Err(format!(
                            "snapshot: brokers name {}, the pg health check's broker. A broker serves one database, so each needs its own",
                            main.path().display()
                        ));
                    }
                }
                // The tools run as the service's user, and the deployer runs the health check: two principals,
                // and a broker admits one. So the tools get a dump broker of their own (ccsd ADR 0013, step 13).
                if let (Some(user), None) = (&db.user, &b.dump) {
                    return Err(format!(
                        "snapshot: service {} runs as user {user}, so the snapshot's tools do too, and the pg health check's broker admits only the deployer. Name brokers: dump, the CCSD broker on the snapshot's database whose session is bound to that user",
                        s.service
                    ));
                }
            }
            (Some(Probe::PostgresBroker { .. }), None) => {
                return Err(format!(
                    "snapshot: service {}'s pg health check goes through the admin role's CCSD broker, so the snapshot needs brokers: {{maintenance, staging}}, the admin role's brokers on template1 and melt_restore. A broker serves one database, and a restore touches those too",
                    s.service
                ))
            }
            (Some(Probe::Postgres { .. }), Some(_)) => {
                return Err(format!(
                    "snapshot: brokers needs service {}'s pg health check to name broker, the admin role's CCSD broker on the snapshot's database. {}",
                    s.service,
                    snapshot_password_refused(&s.service)
                ))
            }
            // The password path is refused by name: a snapshot's tools never read a password (feature
            // `melt-snapshot-password-secret-refused-and-grant-run`, ccsd ADR 0013, step 11).
            (Some(Probe::Postgres { .. }), None) => {
                return Err(snapshot_password_refused(&s.service))
            }
            _ => {
                return Err(format!(
                    "snapshot: service {} is not a database. A snapshot needs a service with a pg health check, which names the user and database the dump uses and the admin role's broker",
                    s.service
                ))
            }
        }
        // A tool reaches the database through the brokers' sockets, so the database's network is its own.
        let tool = s.tool_name();
        if !valid_service_name(&tool) {
            return Err(format!(
                "snapshot: service name {} is too long for its tool container {tool}",
                s.service
            ));
        }
        if self
            .jobs
            .iter()
            .chain(&self.services)
            .any(|w| w.name == tool)
        {
            return Err(format!(
                "snapshot: the name {tool} is the snapshot's tool container, and a job or service of this spec uses it"
            ));
        }
        self.check_guarded(s)
    }

    /// The `before` rules both providers share: each guarded job exists and waits for the database.
    fn check_guarded(&self, s: &SnapshotSpec) -> Result<(), String> {
        for j in &s.before {
            if !self.jobs.iter().any(|w| &w.name == j) {
                return Err(format!(
                    "snapshot: before names {j}, which is not a job of this spec"
                ));
            }
            if !self.waits_for(j, &s.service) {
                return Err(format!(
                    "snapshot: job {j} must run after {} (after: {}), so the database is healthy when the snapshot is taken",
                    s.service, s.service
                ));
            }
        }
        Ok(())
    }

    /// The native rules of `snapshot:`. The tool jobs run from the database's image, reach it by its egress
    /// name, and write to the snapshot volume.
    fn check_native_snapshot(
        &self,
        s: &SnapshotSpec,
        db: &Workload,
        n: &NativeSnapshot,
    ) -> Result<(), String> {
        if db.native.scale.is_some() {
            return Err(format!(
                "snapshot: service {} is scaled, and a snapshot needs one database",
                s.service
            ));
        }
        // A listed database on the native provider names a socket in the broker volume, as every native broker is.
        let mut taken: Vec<(String, u16)> = n
            .brokers
            .sockets()
            .into_iter()
            .map(|(k, s)| (format!("broker_volume {k}"), s))
            .collect();
        for d in &s.databases {
            let socket = match d.broker {
                SnapshotDatabaseBroker::Socket(socket) => socket,
                SnapshotDatabaseBroker::Endpoint(_) => {
                    return Err(format!(
                        "snapshot: databases {} names broker, a host endpoint directory, which the native provider does not mount. On provider: fastenv name socket, the socket of the admin role's CCSD broker on {} in broker_volume",
                        d.name, d.name
                    ))
                }
            };
            if d.name == n.database {
                return Err(format!(
                    "snapshot: databases names {}, the snapshot's own database, which every snapshot covers first",
                    d.name
                ));
            }
            if let Some((k, _)) = taken.iter().find(|(_, t)| *t == socket) {
                return Err(format!(
                    "snapshot: databases {} socket {socket} is also {k}. A broker serves one database, so each needs its own",
                    d.name
                ));
            }
            let path = n.brokers.volume_dir.join(format!(".s.PGSQL.{socket}"));
            if path.as_os_str().len() > MAX_SOCKET_PATH {
                return Err(format!(
                    "snapshot: databases {} socket {} is longer than {MAX_SOCKET_PATH} bytes, the limit of a Unix socket path",
                    d.name,
                    path.display()
                ));
            }
            taken.push((format!("the broker of databases {}", d.name), socket));
        }
        let bv = &n.brokers.volume;
        if self
            .jobs
            .iter()
            .chain(&self.services)
            .any(|w| w.volumes.contains_key(bv))
        {
            return Err(format!(
                "snapshot: broker_volume volume {bv} is a volume of a workload of this spec. It holds only the admin role's broker sockets, and only the snapshot's tools mount it, read-only"
            ));
        }
        if db.volumes.contains_key(&n.volume) {
            return Err(format!(
                "snapshot: volume {} is a volume of service {}. The dumps need a volume of their own",
                n.volume, s.service
            ));
        }
        let tool = s.tool_name();
        if !valid_service_name(&tool) {
            return Err(format!(
                "snapshot: service name {} is too long for its tool job {tool}",
                s.service
            ));
        }
        if self
            .jobs
            .iter()
            .chain(&self.services)
            .any(|w| w.name == tool)
        {
            return Err(format!(
                "snapshot: the name {tool} is the snapshot's tool job, and a job or service of this spec uses it"
            ));
        }
        self.check_guarded(s)
    }
}

impl Workload {
    fn image_ref(&self) -> ImageRef {
        ImageRef::parse(&self.image).expect("checked when the spec was parsed")
    }

    fn digest(&self) -> Digest {
        self.image_ref().digest().clone()
    }

    fn secrets_dir(&self, root: &Path) -> PathBuf {
        root.join("secrets").join(&self.name)
    }

    fn volume_dir(&self, root: &Path, volume: &str) -> PathBuf {
        let owner = self.volumes_of.as_ref().unwrap_or(&self.name);
        root.join("volumes").join(owner).join(volume)
    }

    /// The host file that `skip_if_exists` names, through the volume that holds it.
    fn skip_file(&self, root: &Path) -> Option<PathBuf> {
        let skip = self.skip_if_exists.as_ref()?;
        self.volumes.iter().find_map(|(name, target)| {
            under_target(skip, target).map(|rest| {
                let dir = self.volume_dir(root, name);
                if rest.is_empty() {
                    dir
                } else {
                    dir.join(rest)
                }
            })
        })
    }

    /// The mounts a workload gets: its volumes read-write, and its secrets read-only.
    pub(crate) fn mounts(&self, root: &Path) -> Vec<Mount> {
        let mut m: Vec<Mount> = self
            .volumes
            .iter()
            .map(|(name, target)| Mount {
                source: self.volume_dir(root, name),
                target: target.clone(),
                read_only: false,
            })
            .collect();
        if !self.secrets.is_empty() {
            m.push(Mount {
                source: self.secrets_dir(root),
                target: SECRETS_TARGET.into(),
                read_only: true,
            });
        }
        // Each broker's endpoint directory, at its own path: the unprivileged tier does not translate a socket path
        // (`docs/design/runtime-unprivileged.md`), so the workload dials the host path on every tier. It holds a
        // socket and no password. Connecting to a socket on a read-only mount works. Two entries whose sockets share
        // one directory get one mount.
        let mut mounted = BTreeSet::new();
        for d in &self.databases {
            let DbCredentials::Broker { endpoint, .. } = &d.credentials else {
                continue;
            };
            if !mounted.insert(endpoint) {
                continue;
            }
            m.push(Mount {
                source: endpoint.clone(),
                target: endpoint.display().to_string(),
                read_only: true,
            });
        }
        m
    }

    fn service_spec(&self, root: &Path) -> Result<ServiceSpec, String> {
        let health = match &self.health {
            Some(h) => {
                let probe = match &h.probe {
                    Probe::Postgres {
                        port,
                        user,
                        database,
                        password_file,
                        ..
                    } => Probe::Postgres {
                        port: *port,
                        user: user.clone(),
                        database: database.clone(),
                        password: fs::read_to_string(self.secrets_dir(root).join(password_file))
                            .map_err(|e| {
                                format!(
                                    "{}: cannot read health secret {password_file}: {e}",
                                    self.name
                                )
                            })?
                            .trim_end()
                            .into(),
                        password_file: password_file.clone(),
                    },
                    other => other.clone(),
                };
                HealthCheck {
                    probe,
                    timeout: Duration::from_millis(h.timeout_ms),
                    interval: Duration::from_millis(h.interval_ms),
                    deadline: Duration::from_secs(h.deadline_secs),
                }
            }
            // A job has no gate: it is run, not deployed.
            None => HealthCheck::http(1, "/"),
        };
        let mut s = ServiceSpec::new(&self.name, self.digest(), health);
        s.args = self.args.clone();
        s.entrypoint = self.entrypoint.clone();
        s.env = self.env.clone().into_iter().collect();
        s.limits = Limits {
            memory_bytes: self.memory_mb.map(|m| m.saturating_mul(1 << 20)),
            pids: self.pids,
            cpu_millis: self.cpu_millis,
        };
        s.network = self.network;
        s.peers = self.peers.clone();
        s.read_only_root = self.read_only_root;
        s.stop_grace = Duration::from_secs(self.stop_grace_secs);
        s.user = self.user.clone();
        s.own_account = self.own_account;
        s.mounts = self.mounts(root);
        s.tcp_ports = self.ports.clone();
        if let Some(h) = self
            .health
            .as_ref()
            .filter(|h| matches!(h.probe, Probe::PostgresBroker { .. }))
        {
            if !s.tcp_ports.contains(&h.port) {
                s.tcp_ports.push(h.port);
            }
        }
        // `melt deploy` runs on any tier and prints the weak-isolation warning on the unprivileged one.
        s.weak_isolation_ok = true;
        Ok(s)
    }

    /// The bytes of one secret file, checked as a deploy checks it: a regular file of at most
    /// [`MAX_SECRET_BYTES`]. Reads only. A CCSD secret is refused: parsing admits one only on a scaled service, which
    /// the legacy launcher refuses.
    fn read_secret(&self, name: &str, source: &SecretSource) -> Result<Vec<u8>, String> {
        let from = source
            .host_file()
            .ok_or_else(|| format!("{}: secret {name}: {CCSD_SECRET_NEEDS_SCALE}", self.name))?;
        let meta = fs::symlink_metadata(from).map_err(|e| {
            format!(
                "{}: secret {name}: cannot read {}: {e}",
                self.name,
                from.display()
            )
        })?;
        if !meta.is_file() || meta.len() > MAX_SECRET_BYTES {
            return Err(format!(
                "{}: secret {name}: {} must be a regular file of at most {MAX_SECRET_BYTES} bytes",
                self.name,
                from.display()
            ));
        }
        fs::read(from).map_err(|e| format!("{}: secret {name}: {}: {e}", self.name, from.display()))
    }

    /// The SHA-256 of each secret, as [`Workload::prepare`] returns them, without copying a secret or making a
    /// directory. `melt deploy plan` works out the fingerprint with it. Every unreadable secret is named.
    fn secret_hashes(&self) -> Result<BTreeMap<String, String>, Vec<String>> {
        let mut hashes = BTreeMap::new();
        let mut refusals = Vec::new();
        for (name, from) in &self.secrets {
            match self.read_secret(name, from) {
                Ok(bytes) => {
                    hashes.insert(name.clone(), hex(&Sha256::digest(&bytes)));
                }
                Err(e) => refusals.push(e),
            }
        }
        if refusals.is_empty() {
            Ok(hashes)
        } else {
            Err(refusals)
        }
    }

    /// Give the workload its host directories: each volume, and the secrets directory with a copy of each secret,
    /// owned by the workload's user and readable by nobody else. Returns the SHA-256 of each secret, which goes into
    /// the fingerprint so a rotated secret redeploys the service.
    fn prepare(&self, root: &Path) -> Result<BTreeMap<String, String>, String> {
        let owner = self.user.as_deref().and_then(numeric_user);
        let own = |p: &Path| -> Result<(), String> {
            if let Some((uid, gid)) = owner {
                chown(p, Some(uid), Some(gid)).map_err(|e| {
                    format!("{}: cannot give {} to {uid}: {e}", self.name, p.display())
                })?;
            }
            Ok(())
        };
        for v in self.volumes.keys() {
            let dir = self.volume_dir(root, v);
            fs::create_dir_all(&dir)
                .map_err(|e| format!("{}: {}: {e}", self.name, dir.display()))?;
            // The parents hold every volume of the service, so only the service's own account may enter them.
            if let Some(parent) = dir.parent() {
                fs::set_permissions(parent, fs::Permissions::from_mode(0o711)).ok();
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {}: {e}", self.name, dir.display()))?;
            own(&dir)?;
        }
        let mut hashes = BTreeMap::new();
        if self.secrets.is_empty() {
            return Ok(hashes);
        }
        let dir = self.secrets_dir(root);
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {}: {e}", self.name, dir.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {}: {e}", self.name, dir.display()))?;
        for (name, from) in &self.secrets {
            let bytes = self.read_secret(name, from)?;
            hashes.insert(name.clone(), hex(&Sha256::digest(&bytes)));
            let to = dir.join(name);
            let tmp = dir.join(format!(".{name}.new"));
            let _ = fs::remove_file(&tmp);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&tmp)
                .map_err(|e| format!("{}: secret {name}: {e}", self.name))?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| format!("{}: secret {name}: {e}", self.name))?;
            own(&tmp)?;
            fs::rename(&tmp, &to).map_err(|e| format!("{}: secret {name}: {e}", self.name))?;
        }
        // A secret the spec no longer lists goes away with the next release.
        for e in fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", self.name))?
            .flatten()
        {
            if !self
                .secrets
                .contains_key(e.file_name().to_string_lossy().as_ref())
            {
                let _ = fs::remove_file(e.path());
            }
        }
        own(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500))
            .map_err(|e| format!("{}: {}: {e}", self.name, dir.display()))?;
        Ok(hashes)
    }

    /// A hash of everything that decides how the service runs. The secrets count by content.
    /// The SHA-256 of the service's deploy-relevant fields as one JSON object. The keys are written in the order
    /// below, key by key: the recorded fingerprints were taken in that order, and `serde_json::Map` keeps an order
    /// only when some crate in the build turns on `preserve_order`, which no Melt crate does
    /// (`scripts/check-melt-preserve-order.sh`).
    fn fingerprint(&self, secret_hashes: &BTreeMap<String, String>) -> String {
        let probe = self.health.as_ref().map(|h| {
            ordered_object(&[
                (
                    "probe",
                    match &h.probe {
                        Probe::Http { port, path } => json!({"http": [port, path]}),
                        Probe::Tcp { port } => json!({"tcp": port}),
                        Probe::Postgres {
                            port,
                            user,
                            database,
                            password_file,
                            ..
                        } => json!({"pg": [port, user, database, password_file]}),
                        Probe::PostgresBroker {
                            endpoint,
                            socket,
                            user,
                            database,
                        } => json!({"pg_broker": [endpoint, socket, user, database]}),
                    }
                    .to_string(),
                ),
                ("timeout_ms", json!(h.timeout_ms).to_string()),
                ("interval_ms", json!(h.interval_ms).to_string()),
                ("deadline_secs", json!(h.deadline_secs).to_string()),
            ])
        });
        let mut doc = vec![
            ("image", json!(self.digest().to_string()).to_string()),
            ("args", json!(self.args).to_string()),
            ("env", json!(self.env).to_string()),
            ("user", json!(self.user).to_string()),
            ("network", json!(format!("{:?}", self.network)).to_string()),
            ("read_only_root", json!(self.read_only_root).to_string()),
            ("memory_mb", json!(self.memory_mb).to_string()),
            ("pids", json!(self.pids).to_string()),
            ("cpu_millis", json!(self.cpu_millis).to_string()),
            ("health", probe.unwrap_or_else(|| "null".into())),
            ("stop_grace_secs", json!(self.stop_grace_secs).to_string()),
            ("volumes", json!(self.volumes).to_string()),
            ("secrets", json!(secret_hashes).to_string()),
        ];
        // Added after the first releases were recorded, so a spec that does not use it keeps its fingerprint.
        if let Some(e) = &self.entrypoint {
            doc.push(("entrypoint", json!(e).to_string()));
        }
        // The same rule: a service with no peers keeps the fingerprint it had before peers existed.
        if !self.peers.is_empty() {
            doc.push(("peers", json!(self.peers).to_string()));
        }
        if !self.native.read_only_volumes.is_empty() {
            doc.push((
                "read_only_volumes",
                json!(self.native.read_only_volumes).to_string(),
            ));
        }
        hex(&Sha256::digest(ordered_object(&doc).as_bytes()))
    }
}

/// A JSON object of already-encoded values, with its keys in the order given.
fn ordered_object(pairs: &[(&str, String)]) -> String {
    let body: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}:{v}", serde_json::Value::String((*k).to_string())))
        .collect();
    format!("{{{}}}", body.join(","))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// What the last release left behind
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Recorded {
    release: String,
    /// Service name to its fingerprint and the spec entry it was deployed from.
    services: BTreeMap<String, (String, Value)>,
}

fn read_recorded(spec: &Spec) -> Result<Option<Recorded>, String> {
    let path = spec.state_dir().join("current.json");
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let doc: Value =
        serde_json::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))?;
    let bad = || format!("{} is not a deploy record", path.display());
    let mut out = Recorded {
        release: doc["release"].as_str().ok_or_else(bad)?.to_string(),
        services: BTreeMap::new(),
    };
    for (name, v) in doc["services"].as_object().ok_or_else(bad)? {
        out.services.insert(
            name.clone(),
            (
                v["fingerprint"].as_str().ok_or_else(bad)?.to_string(),
                v["entry"].clone(),
            ),
        );
    }
    Ok(Some(out))
}

fn write_recorded(spec: &Spec, rec: &Recorded) -> Result<(), String> {
    let dir = spec.state_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let services: Map<String, Value> = rec
        .services
        .iter()
        .map(|(n, (fp, entry))| (n.clone(), json!({"fingerprint": fp, "entry": entry})))
        .collect();
    let doc = json!({"release": rec.release, "services": services});
    let tmp = dir.join("current.json.new");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(format!("{doc:#}\n").as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, dir.join("current.json")).map_err(|e| format!("current.json: {e}"))
}

/// The line of a run that took no snapshot. The deploy itself calls [`log_run_with`] for every outcome.
#[cfg(test)]
fn log_run(spec: &Spec, tier: Tier, outcome: &str, changed: &[String], reason: Option<&str>) {
    log_run_with(spec, tier, outcome, changed, reason, None)
}

/// [`log_run`], with the label of the snapshot the run took. A run that took none writes the line it always did.
fn log_run_with(
    spec: &Spec,
    tier: Tier,
    outcome: &str,
    changed: &[String],
    reason: Option<&str>,
    snapshot: Option<&str>,
) {
    log_line(spec, tier.as_str(), outcome, changed, reason, snapshot)
}

/// The `tier` a line of the native provider carries. It is not a legacy `Tier` value.
pub(crate) const NATIVE_TIER: &str = "native";

/// The one writer of a `deployments.jsonl` line. `tier` is a legacy `Tier` name or [`NATIVE_TIER`].
pub(crate) fn log_line(
    spec: &Spec,
    tier: &str,
    outcome: &str,
    changed: &[String],
    reason: Option<&str>,
    snapshot: Option<&str>,
) {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut line = json!({
        "at": at,
        "release": spec.release,
        "tier": tier,
        "outcome": outcome,
        "services": changed,
        "reason": reason,
    });
    if let Some(label) = snapshot {
        line["snapshot"] = json!(label);
    }
    let dir = spec.state_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("deployments.jsonl"))
    {
        let _ = writeln!(f, "{line}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Deciding what to do
// ---------------------------------------------------------------------------------------------------------------

/// What the runtime says about one service, reduced to what the decision needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    pub current: Option<Digest>,
    pub health: Health,
}

/// The reason [`needs_deploy`] gives for a service that runs the right image and configuration and fails its probe.
const NOT_HEALTHY: &str = "it is not healthy";

/// Why a service needs a deploy, or `None` when it is as the release says.
pub fn needs_deploy(
    fingerprint: &str,
    digest: &Digest,
    recorded: Option<&str>,
    observed: Option<&Observed>,
) -> Option<&'static str> {
    match (recorded, observed) {
        (None, _) => Some("new in this release"),
        (Some(r), _) if r != fingerprint => Some("its configuration changed"),
        (_, None) => Some("it has never run"),
        (_, Some(o)) if o.current.as_ref() != Some(digest) => Some("it runs another image"),
        (_, Some(o)) if o.health != Health::Healthy => Some(NOT_HEALTHY),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Running it
// ---------------------------------------------------------------------------------------------------------------

/// Leaves the containers running when it goes out of scope. A dropped `Runtime` would stop them all.
struct Hold(
    Option<Runtime>,
    /// The deploy's telemetry exporter, flushed when the hold goes out of scope.
    Option<std::sync::Arc<melt_telemetry::exporter::OtlpExporter>>,
);

impl Hold {
    fn rt(&self) -> &Runtime {
        self.0.as_ref().expect("held until drop")
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.detach();
        }
        // Telemetry never fails a deploy: a collector that is down only costs this bounded wait, and the loss is
        // counted in the exporter's stats.
        if let Some(exporter) = self.1.take() {
            exporter.flush(TELEMETRY_FLUSH);
        }
    }
}

/// The longest the end of a run waits for the collector.
const TELEMETRY_FLUSH: std::time::Duration = std::time::Duration::from_secs(5);

fn open_runtime(spec: &Spec, emit: bool) -> Result<Hold, String> {
    let open = || {
        Runtime::open(RuntimeConfig {
            root: spec.root.clone(),
            cgroup_root: spec.cgroup.clone(),
        })
        .map_err(|e| format!("cannot open the runtime at {}: {e}", spec.root.display()))
    };
    let (Some(t), true) = (&spec.telemetry, emit) else {
        return Ok(Hold(Some(open()?), None));
    };
    // The token is read before the runtime is opened, so an unreadable file stops the run before any change.
    let token = fs::read_to_string(&t.token_file).map_err(|e| {
        format!(
            "cannot read the telemetry token {}: {e}",
            t.token_file.display()
        )
    })?;
    let exporter = std::sync::Arc::new(melt_telemetry::exporter::to_otlp(
        &t.collector,
        token.trim(),
        melt_telemetry::exporter::ExporterConfig::default(),
    )?);
    // The receiver stamps tenant, project, deployment and incarnation from the token. The labels here are only
    // what the runtime needs to build a resource, and they are overwritten there.
    let cfg = melt_runtime::TelemetryConfig::new(exporter.clone(), "unknown", "unknown")
        .with_deployment(&spec.release);
    Ok(Hold(Some(open()?.with_telemetry(cfg)), Some(exporter)))
}

pub(crate) fn system_roots() -> Result<Vec<u8>, String> {
    let mut tried: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("SSL_CERT_FILE") {
        tried.push(PathBuf::from(p));
    }
    tried.extend(CA_BUNDLES.iter().map(PathBuf::from));
    for p in &tried {
        if let Ok(bytes) = fs::read(p) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
    }
    Err(format!(
        "no CA bundle found to trust an image registry. Set SSL_CERT_FILE. Tried {}",
        tried
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Make sure the runtime's store holds the whole image, imported from its layout or pulled by digest.
fn ensure_image(rt: &Runtime, w: &Workload, out: &mut Vec<String>) -> Result<(), String> {
    let digest = w.digest();
    let store = rt.store();
    if let Ok(image) = store.resolve(&digest) {
        if image.blobs().iter().all(|b| store.has_blob(b)) {
            return Ok(());
        }
    }
    let reference = w.image_ref();
    match &w.layout {
        Some(dir) => {
            store
                .import_layout(dir, &reference)
                .map_err(|e| format!("{}: import {}: {e}", w.name, dir.display()))?;
            out.push(format!(
                "{}: imported {digest} from {}",
                w.name,
                dir.display()
            ));
        }
        None => {
            let host = reference.registry().ok_or_else(|| {
                format!(
                    "{}: {} names no registry, and the spec gives no layout",
                    w.name, w.image
                )
            })?;
            let registry = Registry::new(host, Trust::Authority(system_roots()?))
                .map_err(|e| format!("{}: registry {host}: {e}", w.name))?;
            store
                .pull(&registry, &reference)
                .map_err(|e| format!("{}: pull {}: {e}", w.name, w.image))?;
            out.push(format!("{}: pulled {digest} from {host}", w.name));
        }
    }
    store.resolve(&digest).map_err(|e| {
        format!(
            "{}: {digest} is not usable after it was fetched: {e}",
            w.name
        )
    })?;
    Ok(())
}

enum JobOutcome {
    Ran,
    /// The job's `skip_if_exists` file is there: an earlier release did the job's work.
    Skipped(PathBuf),
}

/// Run one job to the end. Success is exit code 0 within its time limit.
fn run_job(rt: &Runtime, root: &Path, job: &Workload) -> Result<JobOutcome, String> {
    job.prepare(root)?;
    if let Some(file) = job.skip_file(root) {
        if file.exists() {
            return Ok(JobOutcome::Skipped(file));
        }
    }
    let mut spec = job.service_spec(root)?;
    if let Some(v) = &job.scram_verifier {
        // Asked for only now, when the job runs: a skipped initdb never sees CCSD. The verifier goes into the job's
        // environment and nowhere else. It is not a password: nobody logs in with it.
        let verifier = release_scram_verifier(v).map_err(|e| format!("job {}: {e}", job.name))?;
        spec.env
            .push((SCRAM_VERIFIER_ENV.to_string(), verifier.to_string()));
    }
    run_to_end(rt, &spec, job.timeout_secs, &format!("job {}", job.name))?;
    Ok(JobOutcome::Ran)
}

/// A SCRAM-SHA-256 verifier of the CCSD entry `v.path`, from CCSD over its socket as this process's UID (ccsd ADR
/// 0013, step 10, wire types 68 and 69). CCSD sends the verifier only, and only to the entry's owner under a policy
/// that names the `scram-verifier` delivery mode. An error names the path, never a value.
pub(crate) fn release_scram_verifier(
    v: &ScramVerifierSpec,
) -> Result<zeroize::Zeroizing<String>, String> {
    let mut client = melt_cred::ccsd::CcsdClient::connect(&v.ccsd_socket, Duration::from_secs(10))
        .map_err(|e| format!("cannot reach CCSD at {}: {e}", v.ccsd_socket.display()))?;
    client
        .scram_verifier_release(&v.path)
        .map(|(verifier, _version)| verifier)
        .map_err(|e| format!("CCSD did not release the SCRAM verifier of {}: {e}", v.path))
}

/// Run one container to the end. Success is exit code 0 within `timeout_secs`. `what` names it in an error.
fn run_to_end(
    rt: &Runtime,
    spec: &ServiceSpec,
    timeout_secs: u64,
    what: &str,
) -> Result<(), String> {
    let container = rt
        .run(spec)
        .map_err(|e| format!("{what}: cannot start: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match container.try_wait() {
            Ok(Some(exit)) => {
                let tail = container.log_tail(2048);
                let _ = container.stop(Duration::ZERO);
                return match exit {
                    Exit::Code(0) => Ok(()),
                    other => Err(format!("{what} ended with {other:?}. Log tail:\n{tail}")),
                };
            }
            Ok(None) => {}
            Err(e) => {
                let _ = container.stop(Duration::ZERO);
                return Err(format!("{what}: {e}"));
            }
        }
        if Instant::now() > deadline {
            let tail = container.log_tail(2048);
            let _ = container.stop(Duration::ZERO);
            return Err(format!(
                "{what} did not finish in {timeout_secs} seconds. Log tail:\n{tail}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn observe(rt: &Runtime, name: &str) -> Option<Observed> {
    rt.status(name).ok().map(|s| Observed {
        current: s.current,
        health: s.health,
    })
}

/// [`observe`] for the two checks that end a container: whether a service needs a deploy, and whether it is healthy
/// after the rollout. A live service whose probe fails is probed again for its health deadline first, so one slow
/// probe on a loaded host does not restart a database (docs/design/deploy.md, "One run", step 2).
fn observe_settled(rt: &Runtime, name: &str) -> Option<Observed> {
    rt.settled_status(name).ok().map(|s| Observed {
        current: s.current,
        health: s.health,
    })
}

#[derive(Debug)]
pub struct Report {
    /// 0 when the release is running, 1 when it failed and the last release was restored.
    pub code: i32,
    pub lines: Vec<String>,
}

/// A bridge needs a veth pair and a Linux bridge, which only the root tier can make. A run on any other tier is
/// refused here, before an image is fetched, a job runs or a service is stopped, naming each workload and the tier.
/// The runtime would refuse the launch too, but only after a host-network service had been stopped for it.
pub(crate) fn refuse_bridge_off_root(spec: &Spec, tier: Tier) -> Result<(), String> {
    if tier == Tier::Root {
        return Ok(());
    }
    let bridged: Vec<&str> = spec
        .jobs
        .iter()
        .chain(&spec.services)
        .filter(|w| w.network == Network::Bridge)
        .map(|w| w.name.as_str())
        .collect();
    if bridged.is_empty() {
        return Ok(());
    }
    Err(format!(
        "network: bridge needs the root tier, and this host gives the {tier} tier, so nothing was changed (bridged: {}). Run melt deploy as root, or name network: host or private",
        bridged.join(", ")
    ))
}

/// The refusal of a `scram_verifier` job whose CCSD socket is not there, by name, before any change. Both providers
/// ask CCSD for the verifier through that socket: the legacy launcher with `ScramVerifierRelease` when the job runs,
/// the native provider with `WatcherSessionBindScramVerifier` at the job's activation. `what` names the job.
pub(crate) fn scram_verifier_socket_refusal(what: &str, v: &ScramVerifierSpec) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let is_socket = fs::symlink_metadata(&v.ccsd_socket)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false);
    (!is_socket).then(|| {
        format!(
            "{what}: scram_verifier: no CCSD socket at {}. CCSD holds the admin password, and initdb gets only its verifier from there",
            v.ccsd_socket.display()
        )
    })
}

/// Every workload's `database` checked before any change ("Database passwords" in `docs/design/deploy.md`). The
/// broker mode needs the CCSD Postgres broker to listen on the workload's endpoint already: melt deploy does not
/// start one (ccsd ADR 0013, "Not implemented"). The lower-security opt-in is named and refused, because this
/// launcher has no activation barrier: CCSD sets the variable only at a fastenv activation, through
/// `WatcherSessionBindEnv` (ccsd wire type 72, which presents type 71 to fastenv), and only the native provider sends
/// it (feature `melt-deploy-accepts-env-opt-in`, `native_deploy::EnvOptIn`). One line per refusal. Reads only.
pub(crate) fn refuse_database_credentials(spec: &Spec) -> Vec<String> {
    use std::os::unix::fs::FileTypeExt;
    let mut out = Vec::new();
    for (job, w) in spec
        .jobs
        .iter()
        .map(|w| (true, w))
        .chain(spec.services.iter().map(|w| (false, w)))
    {
        let what = format!("{} {}", if job { "job" } else { "service" }, w.name);
        if let Some(r) = w
            .scram_verifier
            .as_ref()
            .and_then(|v| scram_verifier_socket_refusal(&what, v))
        {
            out.push(r);
        }
        if let Some(Probe::PostgresBroker {
            endpoint,
            socket,
            user,
            ..
        }) = w.health.as_ref().map(|h| &h.probe)
        {
            let path = endpoint.join(format!(".s.PGSQL.{socket}"));
            let listening = fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false);
            if !listening {
                out.push(format!(
                    "{what}: health broker: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for role {user} on that endpoint first",
                    path.display()
                ));
            }
        }
        if let Some(b) = spec
            .snapshot
            .as_ref()
            .filter(|s| s.service == w.name)
            .and_then(|s| s.brokers.as_ref())
        {
            for (k, e) in [
                ("dump", b.dump.as_ref()),
                ("maintenance", Some(&b.maintenance)),
                ("staging", Some(&b.staging)),
                ("scratch", b.scratch.as_ref()),
            ] {
                let Some(e) = e else { continue };
                let listening = fs::symlink_metadata(e.path())
                    .map(|m| m.file_type().is_socket())
                    .unwrap_or(false);
                if !listening {
                    out.push(format!(
                        "snapshot: brokers {k}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for the admin role on that endpoint first",
                        e.path().display()
                    ));
                }
            }
            for d in &spec.snapshot.as_ref().expect("matched above").databases {
                let SnapshotDatabaseBroker::Endpoint(e) = &d.broker else {
                    continue;
                };
                let listening = fs::symlink_metadata(e.path())
                    .map(|m| m.file_type().is_socket())
                    .unwrap_or(false);
                if !listening {
                    out.push(format!(
                        "snapshot: databases {}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for the admin role on database {} on that endpoint first",
                        d.name,
                        e.path().display(),
                        d.name
                    ));
                }
            }
        }
        for db in &w.databases {
            match &db.credentials {
            DbCredentials::EnvLowerSecurity { .. } => out.push(format!(
                "{what}: database credentials {} is named, and the legacy launcher cannot deliver it: it has no activation barrier. CCSD sets the variable only at a fastenv activation, through its watcher bind with environment (ccsd wire type 72, ccsd ADR 0012, \"Environment delivery\"). The opt-in is development-only (ccsd ADR 0008) and runs on the native provider (provider: fastenv) against a CCSD whose applied policy is a Development profile. Use the default, {}",
                melt_pg::CredentialMode::ENVIRONMENT,
                melt_pg::CredentialMode::BROKER
            )),
            c @ DbCredentials::Broker { .. } => {
                let path = c.socket_path().expect("a broker has a socket");
                let listening = fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_socket())
                    .unwrap_or(false);
                if !listening {
                    out.push(format!(
                        "{what}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for role {} on that endpoint first",
                        path.display(),
                        db.role
                    ));
                }
            }
        }
        }
    }
    out
}

/// The hold on `<root>/deploy.lock` that keeps a `melt deploy stop` of one runtime root apart from every command that
/// starts or changes what it ends (`docs/design/deploy.md`, "Stopping a deployment"). `deploy`, `restore`, `resume`
/// and `backup` hold it shared, a stop alone. It is not the lock of [`pg_rotation::lock_state`], which a stop leaves
/// free through the drain so a dead broker is still started again. The descriptor is close-on-exec, and dropping the
/// hold unlocks it. A hold that created the lock file removes it, and the directories it created for it, when the
/// root holds nothing else by then: a command refused before it acted leaves nothing behind.
struct DeployLock {
    f: fs::File,
    root: PathBuf,
    /// `Some` when this hold created the lock file: the directories it created for it, the deepest first.
    made: Option<Vec<PathBuf>>,
}

const DEPLOY_LOCK: &str = "deploy.lock";

/// Whether `f` is still the file at `path`. A hold that removed its own lock file leaves a waiter with a lock on a
/// file no later command opens.
fn same_file(f: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (f.metadata(), fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

impl DeployLock {
    fn flock(spec: &Spec, how: libc::c_int) -> Result<Option<DeployLock>, String> {
        let path = spec.root.join(DEPLOY_LOCK);
        let fail = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut made_file = false;
        loop {
            let missing: Vec<PathBuf> = spec
                .root
                .ancestors()
                .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
                .map(Path::to_path_buf)
                .filter(|p| !dirs.contains(p))
                .collect();
            dirs.extend(missing);
            fs::create_dir_all(&spec.root).map_err(fail)?;
            let mut open = fs::OpenOptions::new();
            open.write(true).truncate(false).mode(0o600);
            let opened = match open.clone().create_new(true).open(&path) {
                Ok(f) => {
                    made_file = true;
                    Ok(f)
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    open.create(true).open(&path)
                }
                Err(e) => Err(e),
            };
            let f = match opened {
                Ok(f) => f,
                // Another command removed the root it had created, between the two calls above.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !spec.root.exists() => {
                    continue
                }
                Err(e) => return Err(fail(e)),
            };
            loop {
                // SAFETY: flock on a descriptor this function owns.
                if unsafe { libc::flock(f.as_raw_fd(), how) } == 0 {
                    break;
                }
                let e = std::io::Error::last_os_error();
                match e.kind() {
                    std::io::ErrorKind::Interrupted => {}
                    std::io::ErrorKind::WouldBlock => return Ok(None),
                    _ => return Err(fail(e)),
                }
            }
            if same_file(&f, &path) {
                return Ok(Some(DeployLock {
                    f,
                    root: spec.root.clone(),
                    made: made_file.then_some(dirs),
                }));
            }
        }
    }

    /// The hold of a command a stop excludes. `None` while a stop runs: the command is refused and never waits to
    /// start or change what the stop ended.
    fn shared(spec: &Spec) -> Result<Option<DeployLock>, String> {
        Self::flock(spec, libc::LOCK_SH | libc::LOCK_NB)
    }

    /// A stop's hold. It waits for every command that holds the lock.
    fn stopping(spec: &Spec) -> Result<Option<DeployLock>, String> {
        Self::flock(spec, libc::LOCK_EX)
    }

    /// Remove the lock file this hold created, and its directories, if the root holds nothing else and no other
    /// command holds the lock.
    fn remove_unused(&self, dirs: &[PathBuf]) {
        let path = self.root.join(DEPLOY_LOCK);
        // SAFETY: flock on the descriptor this value owns.
        let alone = unsafe { libc::flock(self.f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        let unused = fs::read_dir(&self.root)
            .is_ok_and(|mut es| es.all(|e| e.is_ok_and(|e| e.file_name() == DEPLOY_LOCK)));
        if alone && unused && same_file(&self.f, &path) && fs::remove_file(&path).is_ok() {
            for d in dirs {
                if fs::remove_dir(d).is_err() {
                    break;
                }
            }
        }
    }
}

impl Drop for DeployLock {
    fn drop(&mut self) {
        if let Some(dirs) = &self.made {
            self.remove_unused(dirs);
        }
        // SAFETY: flock on the descriptor this value owns.
        unsafe { libc::flock(self.f.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// `melt deploy forget-job`'s hold: exclusive, as a stop's. It waits for every deploy and stop of the runtime root,
/// and none starts while it rewrites the deployment record.
pub(crate) fn hold_exclusive(spec: &Spec) -> Result<impl Drop, String> {
    DeployLock::stopping(spec)?.ok_or_else(|| "the deploy lock was not taken".to_string())
}

/// The hold of a command a stop excludes, for a test that releases it while a stop waits.
#[cfg(test)]
pub(crate) fn hold_for_test(spec: &Spec) -> impl Drop {
    DeployLock::shared(spec).expect("the lock").expect("free")
}

/// Run `command` under a shared hold of the runtime root's deploy lock. While a `melt deploy stop` holds it, the
/// command is refused with exit 2, by name, and nothing is changed.
fn unless_stopping(
    spec: &Spec,
    command: &str,
    run: impl FnOnce() -> Result<Report, String>,
) -> Result<Report, String> {
    let Some(_held) = DeployLock::shared(spec)? else {
        return Ok(Report {
            code: 2,
            lines: vec![
                format!(
                    "refused: melt deploy stop is running on this runtime root and holds {}. Run {command} again once it has returned",
                    spec.root.join(DEPLOY_LOCK).display()
                ),
                "nothing was changed".into(),
            ],
        });
    };
    run()
}

/// `melt deploy <spec>`. It is refused, with nothing changed, while a `melt deploy stop` of the runtime root runs.
pub fn deploy(spec: &Spec) -> Result<Report, String> {
    unless_stopping(spec, "melt deploy", || deploy_held(spec))
}

fn deploy_held(spec: &Spec) -> Result<Report, String> {
    let owners = pg_rotation::account_refusals(spec);
    if !owners.is_empty() {
        return Ok(plan::refused(owners));
    }
    if spec.provider.is_some() {
        return crate::native_deploy::deploy(spec);
    }
    let mut lines: Vec<String> = Vec::new();
    // The broker it starts is the one the workloads' own checks look for, so it runs first. A spec with no
    // `pg_rotation:` is untouched.
    lines.extend(pg_rotation::ensure(spec)?);
    lines.extend(telemetry_readers::ensure(spec)?);
    // Every refusal that needs no runtime comes before one is opened, which writes the runtime root.
    if spec
        .jobs
        .iter()
        .chain(&spec.services)
        .any(|w| w.network == Network::Bridge)
    {
        let tier = Runtime::probe_tier()
            .map_err(|e| format!("cannot open the runtime at {}: {e}", spec.root.display()))?;
        refuse_bridge_off_root(spec, tier)?;
    }
    let mut refused = refuse_database_credentials(spec);
    // Every service's secrets are read before any job runs. A job's own are read when it runs.
    refused.extend(
        spec.services
            .iter()
            .filter_map(|w| w.secret_hashes().err())
            .flatten(),
    );
    if !refused.is_empty() {
        return Err(format!("{}, so nothing was changed", refused.join("; ")));
    }
    let hold = open_runtime(spec, true)?;
    let rt = hold.rt();
    lines.push(format!("launcher tier: {}", rt.tier()));
    lines.extend(rt.warning());
    let recorded = read_recorded(spec)?;

    for w in spec.jobs.iter().chain(&spec.services) {
        ensure_image(rt, w, &mut lines)?;
    }

    // Prepare the host directories and decide what changed.
    let mut fingerprints: BTreeMap<String, String> = BTreeMap::new();
    let mut changed: Vec<(usize, &'static str)> = Vec::new();
    for (i, w) in spec.services.iter().enumerate() {
        let hashes = w.prepare(&spec.root)?;
        let fp = w.fingerprint(&hashes);
        let before = recorded
            .as_ref()
            .and_then(|r| r.services.get(&w.name))
            .map(|(f, _)| f.as_str());
        let mut why = needs_deploy(&fp, &w.digest(), before, observe(rt, &w.name).as_ref());
        if why == Some(NOT_HEALTHY) {
            // Nothing else calls for a deploy, so a failed probe alone would end the container. Probe again first.
            why = needs_deploy(
                &fp,
                &w.digest(),
                before,
                observe_settled(rt, &w.name).as_ref(),
            );
        }
        if let Some(why) = why {
            changed.push((i, why));
        }
        fingerprints.insert(w.name.clone(), fp);
    }
    if changed.is_empty() {
        lines.push(format!(
            "release {}: nothing to change, every service runs as the release says",
            spec.release
        ));
        return Ok(Report { code: 0, lines });
    }
    for (i, why) in &changed {
        lines.push(format!("{}: will deploy ({why})", spec.services[*i].name));
    }
    let names: Vec<String> = changed
        .iter()
        .map(|(i, _)| spec.services[*i].name.clone())
        .collect();

    // The steps run in the spec's order: every job, then every service, unless `after` moves one. A job that
    // fails before any service changed leaves the last release alone. Later it rolls back what this run replaced.
    let old_entry = |name: &str| -> Option<Workload> {
        recorded
            .as_ref()
            .and_then(|r| r.services.get(name))
            .and_then(|(_, entry)| parse_workload(entry, false).ok())
    };
    // The unprivileged tier has no network namespace, so a service there holds its ports on the host, whatever
    // network its spec names, and its replacement would fight it for them.
    let on_host_network = |n: Network| n == Network::Host || rt.tier() == Tier::Unprivileged;
    let mut replaced: Vec<usize> = Vec::new();
    let mut failure: Option<String> = None;
    // The label of the snapshot this run took, once it took one.
    let mut taken: Option<String> = None;
    for step in spec.order()? {
        let i = match step {
            Step::Job(j) => {
                let job = &spec.jobs[j];
                // The first guarded job of the run is preceded by a labeled snapshot of the database. A snapshot
                // that cannot be taken stops the run like a failed job, before the job starts.
                let guarded = spec
                    .snapshot
                    .as_ref()
                    .is_some_and(|s| s.before.contains(&job.name));
                let result = if guarded && taken.is_none() {
                    snapshot::take(&snapshot::Tools::Legacy(rt), spec, &job.name).map(|label| {
                        lines.push(format!(
                            "snapshot {label}: taken before job {}. Restore it with: melt deploy restore <spec.yaml> {label}",
                            job.name
                        ));
                        taken = Some(label);
                    })
                } else {
                    Ok(())
                };
                match result.and_then(|()| run_job(rt, &spec.root, job)) {
                    Ok(JobOutcome::Ran) => lines.push(format!("job {}: done", job.name)),
                    Ok(JobOutcome::Skipped(file)) => lines.push(format!(
                        "job {}: skipped, {} exists",
                        job.name,
                        file.display()
                    )),
                    Err(e) if replaced.is_empty() => {
                        log_run_with(
                            spec,
                            rt.tier(),
                            "failed",
                            &names,
                            Some(&e),
                            taken.as_deref(),
                        );
                        lines.push(format!("error: {e}"));
                        lines.push("no service was changed".into());
                        if let Some(label) = &taken {
                            lines.push(format!("the database snapshot taken before the job is {label}. Restore it with: melt deploy restore <spec.yaml> {label}"));
                        }
                        return Ok(Report { code: 1, lines });
                    }
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
                continue;
            }
            // A service that did not change already runs healthy, so a job that follows it can go on.
            Step::Service(i) if changed.iter().any(|(c, _)| *c == i) => i,
            Step::Service(_) => continue,
        };
        let w = &spec.services[i];
        let target = w.service_spec(&spec.root)?;
        if on_host_network(w.network)
            && observe(rt, &w.name).is_some_and(|o| o.health != Health::Stopped)
        {
            // The old container holds the ports the new one needs.
            match rt.stop(&w.name) {
                Ok(_) => {}
                Err(e) => {
                    failure = Some(format!("{}: cannot stop the old container: {e}", w.name));
                    break;
                }
            }
            replaced.push(i);
        }
        match rt.deploy(&target) {
            Ok(d) => {
                if !replaced.contains(&i) {
                    replaced.push(i);
                }
                lines.push(format!("{}: running {} (pid {})", w.name, d.digest, d.pid));
            }
            Err(e) => {
                failure = Some(format!("{}: {e}", w.name));
                break;
            }
        }
    }
    if failure.is_none() {
        // Postflight: every service must still be healthy with the whole release in place.
        for w in &spec.services {
            let ok =
                observe_settled(rt, &w.name).is_some_and(|o| o.health == Health::Healthy);
            if !ok {
                failure = Some(format!("{}: unhealthy after the rollout", w.name));
                break;
            }
        }
    }

    if let Some(reason) = failure {
        lines.push(format!("error: {reason}"));
        let mut stuck = Vec::new();
        for i in replaced.iter().rev() {
            let w = &spec.services[*i];
            match old_entry(&w.name) {
                Some(old) => {
                    // A host-network container holds the ports the old one needs, so it goes first.
                    if on_host_network(w.network) || on_host_network(old.network) {
                        let _ = rt.stop(&w.name);
                    }
                    match rt.deploy(&old.service_spec(&spec.root)?) {
                        Ok(d) => lines.push(format!("{}: rolled back to {}", w.name, d.digest)),
                        Err(e) => {
                            stuck.push(w.name.clone());
                            lines.push(format!("error: {}: rollback failed: {e}", w.name));
                        }
                    }
                }
                None => {
                    let _ = rt.stop(&w.name);
                    lines.push(format!("{}: stopped, it was new in this release", w.name));
                }
            }
        }
        let outcome = if stuck.is_empty() {
            "rolled-back"
        } else {
            "failed"
        };
        log_run_with(
            spec,
            rt.tier(),
            outcome,
            &names,
            Some(&reason),
            taken.as_deref(),
        );
        if let Some(label) = &taken {
            lines.push(format!("a rollback restores images and configuration only. The database snapshot taken before the guarded job is {label}. Restore it with: melt deploy restore <spec.yaml> {label}"));
        }
        match (&recorded, stuck.is_empty()) {
            (Some(r), true) => lines.push(format!("release {} is back in place", r.release)),
            (None, true) => {
                lines.push("nothing ran before this release, so nothing runs now".into())
            }
            (_, false) => lines.push(format!(
                "the previous release could not be restored for {}",
                stuck.join(", ")
            )),
        }
        return Ok(Report { code: 1, lines });
    }

    let mut rec = recorded.unwrap_or_default();
    rec.release = spec.release.clone();
    for w in &spec.services {
        rec.services.insert(
            w.name.clone(),
            (fingerprints[&w.name].clone(), w.raw.clone()),
        );
    }
    write_recorded(spec, &rec)?;
    log_run_with(spec, rt.tier(), "deployed", &names, None, taken.as_deref());
    lines.push(format!("release {} is running", spec.release));
    Ok(Report { code: 0, lines })
}

/// `melt deploy status <spec>`: one line per service.
pub fn status(spec: &Spec) -> Result<Vec<String>, String> {
    if spec.provider.is_some() {
        return crate::native_deploy::status(spec);
    }
    let hold = open_runtime(spec, false)?;
    let rt = hold.rt();
    let recorded = read_recorded(spec)?;
    let mut lines = vec![format!(
        "release {} (launcher tier: {})",
        recorded
            .as_ref()
            .map(|r| r.release.as_str())
            .unwrap_or("(none)"),
        rt.tier()
    )];
    lines.extend(rt.warning());
    for w in &spec.services {
        lines.push(match rt.status(&w.name) {
            Ok(s) => format!(
                "{} {} tier={} pid={} current={} previous={}",
                w.name,
                format!("{:?}", s.health).to_ascii_lowercase(),
                s.tier.map(|t| t.as_str()).unwrap_or("-"),
                s.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
                s.current
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "-".into()),
                s.previous
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "-".into()),
            ),
            Err(e) => format!("{} unknown ({e})", w.name),
        });
    }
    Ok(lines)
}

/// `melt deploy stop <spec>`: end what the spec started. Volumes, secrets, and records stay. The code is 1 when a
/// process could not be ended. The native provider's stop is [`crate::native_deploy::stop`].
/// It holds the runtime root's deploy lock until it returns.
pub fn stop(spec: &Spec) -> Result<Report, String> {
    let _stopping = DeployLock::stopping(spec)?;
    if spec.provider.is_some() {
        return crate::native_deploy::stop(spec);
    }
    let mut lines = stop_workloads(spec)?;
    lines.extend(pg_rotation::stop(spec)?);
    Ok(Report { code: 0, lines })
}

fn stop_workloads(spec: &Spec) -> Result<Vec<String>, String> {
    let hold = open_runtime(spec, true)?;
    let rt = hold.rt();
    let mut lines = Vec::new();
    for w in spec.services.iter().rev() {
        lines.push(match rt.stop(&w.name) {
            Ok(exit) => format!("{} stopped ({exit:?})", w.name),
            Err(e) => format!("{} was not running ({e})", w.name),
        });
    }
    Ok(lines)
}

/// The command line after `melt deploy`. Returns the exit code and what to print.
pub fn cli(args: &[String]) -> Result<(i32, String), String> {
    if matches!(
        args.first().map(String::as_str),
        Some("import-compose" | "export-compose")
    ) {
        return crate::compose::cli(args);
    }
    let usage = "usage: melt deploy <spec.yaml> | melt deploy plan <spec.yaml> | melt deploy status <spec.yaml> | melt deploy stop <spec.yaml> | melt deploy resume <spec.yaml> | melt deploy restore <spec.yaml> <snapshot label> | melt deploy backup <spec.yaml> | melt deploy backup-worker <spec.yaml> | melt deploy scheduler <spec.yaml> | melt deploy forget-job <spec.yaml> <job>";
    if args == ["--help"] {
        return Ok((
            0,
            format!("{usage}\nresume: after a host restart, start the session supervisor and broker of each pg_rotation and telemetry_readers entry again\nforget-job: after emptying a volume a run_once job writes, remove the job from the deployment record so the next deploy runs it\n"),
        ));
    }
    if let [sub, file, role] = args {
        if sub == "pg-supervise" {
            // The detached process `melt deploy` starts for a rotation broker (feature
            // `melt-deploy-pg-broker-session-renewal`). It returns only on an error.
            let text = fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
            let spec = Spec::parse(&text)?;
            pg_session::supervise(&spec, role)?;
            return Ok((0, String::new()));
        }
    }
    if args.first().map(String::as_str) == Some(crate::native_deploy::accounts::CHILD) {
        // The native client of one workload account under `fastenv.accounts`, started by `melt deploy` as that
        // account. It reads the spec on its standard input.
        return crate::native_deploy::accounts::child(&args[1..]);
    }
    pg_session::remember_spec_file(args.get(1).or(args.first()));
    let (sub, file, label) = match args {
        [file] => ("deploy", file, None),
        [sub, file]
            if matches!(
                sub.as_str(),
                "plan" | "status" | "stop" | "resume" | "backup" | "backup-worker" | "scheduler"
            ) =>
        {
            (sub.as_str(), file, None)
        }
        [sub, file, label] if sub == "restore" || sub == "forget-job" => {
            (sub.as_str(), file, Some(label.as_str()))
        }
        _ => return Err(usage.into()),
    };
    let text = fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let spec = Spec::parse(&text)?;
    if let Some(r) = crate::native_deploy::accounts::not_built(&spec, sub) {
        return Ok((r.code, join(r.lines)));
    }
    match sub {
        "plan" => {
            let r = plan::plan(&spec)?;
            Ok((r.code, join(r.lines)))
        }
        "status" => {
            let mut lines = status(&spec)?;
            lines.extend(pg_rotation::status(&spec));
            Ok((0, join(lines)))
        }
        "stop" => {
            let r = stop(&spec)?;
            Ok((r.code, join(r.lines)))
        }
        "resume" => {
            let disabled = std::env::var_os(pg_rotation::NO_RESUME).is_some_and(|v| v == "1");
            let (code, lines) = pg_rotation::resume(&spec, disabled);
            Ok((code, join(lines)))
        }
        "restore" => {
            let r = snapshot::restore(&spec, label.unwrap_or_default())?;
            Ok((r.code, join(r.lines)))
        }
        "forget-job" => {
            let r = crate::native_deploy::forget_job(&spec, label.unwrap_or_default())?;
            Ok((r.code, join(r.lines)))
        }
        "backup" => {
            let r = backup::cli(&spec)?;
            Ok((r.code, join(r.lines)))
        }
        "backup-worker" => {
            let r = crate::native_deploy::backup_worker(&spec)?;
            Ok((r.code, join(r.lines)))
        }
        "scheduler" => {
            let r = crate::scheduler_wiring::scheduler(&spec)?;
            Ok((r.code, join(r.lines)))
        }
        _ => {
            let r = deploy(&spec)?;
            Ok((r.code, join(r.lines)))
        }
    }
}

fn join(lines: Vec<String>) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
    const OTHER: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000002";

    fn spec_text(extra_service: &str) -> String {
        format!(
            "release: r1\nruntime:\n  root: /var/lib/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n{extra_service}"
        )
    }

    fn one(extra: &str) -> Result<Workload, String> {
        Spec::parse(&spec_text(extra)).map(|s| s.services[0].clone())
    }

    /// Feature `melt-upstream-import-hardening`: the `fastenv` section may lower or raise the upstream import caps.
    #[test]
    fn the_upstream_import_caps_default_to_4_and_16_gib_and_the_spec_may_change_them() {
        let parse = |extra: &str| {
            Spec::parse(&format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop{extra}}}\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n"
            ))
        };
        let caps = |extra: &str| parse(extra).unwrap().fastenv.unwrap().import_caps();
        let d = caps("");
        assert_eq!((d.blob, d.total), (4 << 30, 16 << 30));
        let c = caps(", upstream_max_blob_bytes: 1048576, upstream_max_import_bytes: 32212254720");
        assert_eq!((c.blob, c.total), (1 << 20, 30 << 30));
        let one = caps(", upstream_max_blob_bytes: 7");
        assert_eq!((one.blob, one.total), (7, 16 << 30));
        for key in ["upstream_max_blob_bytes", "upstream_max_import_bytes"] {
            assert_eq!(
                parse(&format!(", {key}: 0")).unwrap_err(),
                format!("fastenv: {key} must be more than 0")
            );
            assert!(parse(&format!(", {key}: lots"))
                .unwrap_err()
                .contains("must be a whole number"));
        }
    }

    /// Feature `fastenv-deploy-token-from-ccsd`: the `fastenv` section names the token from exactly one source.
    #[test]
    fn a_fastenv_section_with_both_or_neither_token_source_is_refused_by_name() {
        let parse = |source: &str| {
            Spec::parse(&format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, deployment: shop{source}}}\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n"
            ))
        };
        let refused = |source: &str| parse(source).expect_err(source);
        const FILE: &str = ", token_file: /srv/fastenv.token";
        const PATH: &str = ", token_ccsd: /melt/fastenv/deploy-token";
        const SOCKET: &str = ", ccsd_socket: /srv/ccsd/core.sock";

        let both = refused(&format!("{FILE}{PATH}{SOCKET}"));
        assert_eq!(both, "fastenv: name token_file or token_ccsd, not both");
        assert_eq!(refused(&format!("{FILE}{PATH}")), both);
        assert_eq!(
            refused(""),
            "fastenv: name token_file, or token_ccsd with ccsd_socket"
        );
        assert!(refused(PATH).starts_with("fastenv: token_ccsd needs ccsd_socket"));
        for alone in [SOCKET.to_owned(), format!("{FILE}{SOCKET}")] {
            assert!(refused(&alone).starts_with("fastenv: ccsd_socket needs token_ccsd"));
        }
        assert_eq!(
            refused(&format!(", token_ccsd: melt/fastenv/deploy-token{SOCKET}")),
            "fastenv: token_ccsd must be the CCSD path of a static secret, starting with /"
        );
        assert_eq!(
            refused(&format!("{PATH}, ccsd_socket: srv/ccsd/core.sock")),
            "fastenv: ccsd_socket must be the absolute path of the CCSD daemon's socket"
        );
        assert_eq!(
            refused(", token_file: fastenv.token"),
            "fastenv token_file must be an absolute path"
        );

        // Each source alone parses, and nothing asks CCSD: no daemon is at that socket.
        let from = |source: &str| parse(source).expect(source).fastenv.unwrap().token;
        assert_eq!(from(FILE), TokenSource::File("/srv/fastenv.token".into()));
        assert_eq!(
            format!("{:?}", from(&format!("{PATH}{SOCKET}"))),
            "Ccsd { socket: \"/srv/ccsd/core.sock\", path: \"/melt/fastenv/deploy-token\", .. }"
        );
    }

    #[test]
    fn a_spec_with_an_unknown_version_is_refused_and_version_one_or_none_parses() {
        let plain = spec_text("");
        assert!(Spec::parse(&plain).is_ok(), "no version means version 1");
        let one = format!("version: 1\n{plain}");
        assert!(Spec::parse(&one).is_ok(), "version 1 parses");
        let two = format!("version: 2\n{plain}");
        let err = Spec::parse(&two).expect_err("version 2 is unknown");
        assert!(err.contains("version 2"), "{err}");
        let text = format!("version: one\n{plain}");
        assert!(
            Spec::parse(&text).is_err(),
            "a non-number version is refused"
        );
    }

    #[test]
    fn a_plain_spec_parses_with_its_defaults() {
        let s = Spec::parse(&spec_text("")).unwrap();
        assert_eq!(s.release, "r1");
        assert_eq!(s.root, PathBuf::from("/var/lib/melt"));
        let w = &s.services[0];
        assert_eq!(w.network, Network::Private);
        assert!(w.read_only_root);
        assert_eq!(w.stop_grace_secs, 10);
        assert_eq!(
            w.health.as_ref().unwrap().probe,
            Probe::Http {
                port: 8080,
                path: "/healthz".into()
            }
        );
        assert!(w.secrets.is_empty() && w.volumes.is_empty());
    }

    const TELEMETRY: &str =
        "telemetry: {collector: \"https://platform.example/v1/telemetry\", token_file: /srv/telemetry.token}\n";

    #[test]
    fn a_telemetry_section_names_a_collector_and_a_token_file_and_no_attribution() {
        let text = spec_text("").replace("release: r1\n", &format!("release: r1\n{TELEMETRY}"));
        let s = Spec::parse(&text).unwrap();
        let t = s.telemetry.unwrap();
        assert_eq!(t.collector, "https://platform.example/v1/telemetry");
        assert_eq!(t.token_file, PathBuf::from("/srv/telemetry.token"));
        assert!(Spec::parse(&spec_text("")).unwrap().telemetry.is_none());
        // A tenant, project or deployment in the spec would be a claim. The receiver decides them.
        for field in ["tenant", "project", "deployment"] {
            let text = text.replace("token_file:", &format!("{field}: acme, token_file:"));
            assert!(
                Spec::parse(&text)
                    .unwrap_err()
                    .contains(&format!("unknown field {field}")),
                "{field}"
            );
        }
    }

    #[test]
    fn a_telemetry_token_never_goes_over_plain_http_to_another_host() {
        let with = |collector: &str| {
            spec_text("").replace(
                "release: r1\n",
                &format!(
                    "release: r1\ntelemetry: {{collector: \"{collector}\", token_file: /srv/t}}\n"
                ),
            )
        };
        assert!(Spec::parse(&with("http://127.0.0.1:4318/v1/telemetry")).is_ok());
        let e = Spec::parse(&with("http://platform.example/v1/telemetry")).unwrap_err();
        assert!(e.contains("loopback"), "{e}");
        let text = spec_text("").replace(
            "release: r1\n",
            "release: r1\ntelemetry: {collector: \"https://p.example\", token_file: t}\n",
        );
        assert!(Spec::parse(&text).unwrap_err().contains("absolute"));
    }

    #[test]
    fn telemetry_with_the_native_provider_is_refused_and_not_ignored() {
        let text = spec_text("").replace(
            "release: r1\n",
            &format!("release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /s, token_file: /t, deployment: d}}\n{TELEMETRY}"),
        );
        let e = Spec::parse(&text).unwrap_err();
        assert!(
            e.contains("telemetry is not supported with provider: fastenv"),
            "{e}"
        );
    }

    #[test]
    fn an_image_without_a_digest_is_refused() {
        let text = spec_text("").replace(&format!("@{DIGEST}"), "");
        let e = Spec::parse(&text).unwrap_err();
        assert!(e.contains("digest"), "{e}");
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() {
        assert!(one("    surprise: 1\n")
            .unwrap_err()
            .contains("unknown field surprise"));
        assert!(one("    limits: {memory_mb: 64, cores: 2}\n")
            .unwrap_err()
            .contains("unknown field cores"));
        let text = spec_text("").replace("release: r1\n", "release: r1\nextra: true\n");
        assert!(Spec::parse(&text)
            .unwrap_err()
            .contains("unknown field extra"));
        let text = spec_text("").replace("cgroup:", "gid: 1\n  cgroup:");
        assert!(Spec::parse(&text)
            .unwrap_err()
            .contains("unknown field gid"));
    }

    #[test]
    fn a_secret_cannot_travel_in_the_environment() {
        for name in [
            "DB_PASSWORD",
            "PLATFORM_TOKEN",
            "api_key",
            "APP_SECRET",
            "TLS_PRIVATE_KEY",
        ] {
            let e = one(&format!("    env: {{{name}: hunter2}}\n")).unwrap_err();
            assert!(e.contains("looks like a secret"), "{name}: {e}");
        }
        // The path of a mounted secret is not a secret.
        let w = one("    env: {DB_PASSWORD_FILE: /run/secrets/db, PORT: 8080}\n").unwrap();
        assert_eq!(w.env["PORT"], "8080");
    }

    #[test]
    fn a_pg_health_check_parses() {
        let pg = spec_text("")
            .replace(
                "kind: http, port: 8080, path: /healthz",
                "kind: pg, port: 7001, user: app, database: app, password_secret: db-password",
            )
            .replace(
                "    health:",
                "    secrets: {db-password: /tmp/db-password}\n    health:",
            );
        assert_eq!(
            Spec::parse(&pg).unwrap().services[0]
                .health
                .as_ref()
                .unwrap()
                .probe,
            Probe::Postgres {
                port: 7001,
                user: "app".into(),
                database: "app".into(),
                password: String::new(),
                password_file: "db-password".into(),
            }
        );
    }

    #[test]
    fn names_services_and_health_are_checked() {
        let zero_port = spec_text("").replace(
            "kind: http, port: 8080, path: /healthz",
            "kind: tcp, port: 0",
        );
        assert!(Spec::parse(&zero_port)
            .unwrap_err()
            .contains("port from 1 to 65535"));
        let no_health = spec_text("")
            .lines()
            .filter(|l| !l.contains("health:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(Spec::parse(&no_health)
            .unwrap_err()
            .contains("needs a health check"));
        let bad_name = spec_text("").replace("name: web", "name: Web_1");
        assert!(Spec::parse(&bad_name)
            .unwrap_err()
            .contains("not a valid name"));
        let twice = format!(
            "{}{}",
            spec_text(""),
            spec_text("").split("services:\n").nth(1).unwrap()
        );
        assert!(Spec::parse(&twice).unwrap_err().contains("used twice"));
        let no_services = "release: r1\nruntime: {root: /a, cgroup: /b}\nservices: []\n";
        assert!(Spec::parse(no_services)
            .unwrap_err()
            .contains("at least one service"));
    }

    #[test]
    fn jobs_have_no_health_check_and_services_have_no_timeout() {
        let job = "jobs:\n  - name: seed\n    image: registry.example/web:1@sha256:0000000000000000000000000000000000000000000000000000000000000001\n    args: [seed]\n    timeout_secs: 5\n";
        let s = Spec::parse(&format!("{}{job}", spec_text(""))).unwrap();
        assert_eq!(s.jobs[0].timeout_secs, 5);
        assert!(s.jobs[0].health.is_none());
        let with_health = format!("{}{job}    health: {{kind: tcp, port: 1}}\n", spec_text(""));
        assert!(Spec::parse(&with_health)
            .unwrap_err()
            .contains("a job has no health check"));
        assert!(one("    timeout_secs: 5\n")
            .unwrap_err()
            .contains("is for jobs"));
    }

    #[test]
    fn a_workload_names_its_program_and_a_job_runs_once_into_a_service_volume() {
        let text = "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\n\
            jobs:\n  - name: initdb\n    image: pg@DIGEST\n    entrypoint: [/bin/initdb, -k]\n    volumes_of: db\n    volumes: {data: /data/pg}\n    skip_if_exists: /data/pg/PG_VERSION\n\
            services:\n  - name: db\n    image: pg@DIGEST\n    entrypoint: [/bin/postgres]\n    volumes: {data: /data/pg}\n    health: {kind: tcp, port: 7000}\n"
            .replace("DIGEST", DIGEST);
        let s = Spec::parse(&text).unwrap();
        let (job, db) = (&s.jobs[0], &s.services[0]);
        assert_eq!(
            job.entrypoint.as_deref(),
            Some(&["/bin/initdb".to_string(), "-k".to_string()][..])
        );
        let r = Path::new("/r");
        assert_eq!(
            job.service_spec(r).unwrap().entrypoint,
            job.entrypoint,
            "the runtime gets the program"
        );
        // The job writes into the service's volume, and its skip file is found there.
        assert_eq!(job.volume_dir(r, "data"), db.volume_dir(r, "data"));
        assert_eq!(
            job.skip_file(r),
            Some(PathBuf::from("/r/volumes/db/data/PG_VERSION"))
        );
        assert_eq!(db.skip_file(r), None);
        // Refused: a skip file outside the job's volumes, an owner that is not a service, volumes_of or
        // skip_if_exists on a service, an empty entrypoint, and an entrypoint that is not a list.
        for (from, to) in [
            (
                "skip_if_exists: /data/pg/PG_VERSION",
                "skip_if_exists: /data/pgx/PG_VERSION",
            ),
            ("volumes_of: db", "volumes_of: nobody"),
            (
                "    entrypoint: [/bin/postgres]",
                "    volumes_of: db\n    entrypoint: [/bin/postgres]",
            ),
            (
                "    entrypoint: [/bin/postgres]",
                "    skip_if_exists: /data/pg/x\n    entrypoint: [/bin/postgres]",
            ),
            ("entrypoint: [/bin/initdb, -k]", "entrypoint: []"),
            ("entrypoint: [/bin/initdb, -k]", "entrypoint: ['']"),
            ("entrypoint: [/bin/initdb, -k]", "entrypoint: /bin/initdb"),
        ] {
            assert!(Spec::parse(&text.replace(from, to)).is_err(), "{to}");
        }
        // The program is part of the fingerprint, so a changed program redeploys. A spec without one keeps the
        // fingerprint it had before the field existed.
        let none = BTreeMap::new();
        let other = text.replace("[/bin/postgres]", "[/bin/other]");
        assert_ne!(
            db.fingerprint(&none),
            Spec::parse(&other).unwrap().services[0].fingerprint(&none)
        );
        let plain = one("").unwrap();
        let mut with = plain.clone();
        with.entrypoint = Some(vec!["/x".into()]);
        assert_ne!(plain.fingerprint(&none), with.fingerprint(&none));
        assert!(!plain.fingerprint(&none).is_empty());
    }

    /// A spec with the given jobs and services, each `(name, after)`, where `after` is the YAML text of the key.
    fn ordered(jobs: &[(&str, &str)], services: &[(&str, &str)]) -> Result<Spec, String> {
        let entry = |health: &str, (name, after): &(&str, &str)| {
            let after = if after.is_empty() {
                String::new()
            } else {
                format!("    after: {after}\n")
            };
            format!("  - name: {name}\n    image: registry.example/x:1@{DIGEST}\n{health}{after}")
        };
        let jobs: String = jobs.iter().map(|w| entry("", w)).collect();
        let services: String = services
            .iter()
            .map(|w| entry("    health: {kind: tcp, port: 80}\n", w))
            .collect();
        let jobs = if jobs.is_empty() {
            String::new()
        } else {
            format!("jobs:\n{jobs}")
        };
        Spec::parse(&format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\n{jobs}services:\n{services}"
        ))
    }

    fn names(s: &Spec) -> Vec<String> {
        s.order()
            .unwrap()
            .into_iter()
            .map(|st| match st {
                Step::Job(i) => format!("job:{}", s.jobs[i].name),
                Step::Service(i) => format!("svc:{}", s.services[i].name),
            })
            .collect()
    }

    #[test]
    fn a_spec_without_after_runs_every_job_then_every_service_in_listed_order() {
        let s = ordered(&[("b", ""), ("a", "")], &[("zed", ""), ("why", "")]).unwrap();
        assert_eq!(names(&s), ["job:b", "job:a", "svc:zed", "svc:why"]);
        assert!(s.jobs.iter().chain(&s.services).all(|w| w.after.is_empty()));
        // `after` is ordering only: it is not part of what a service is, so it never redeploys one.
        let with = ordered(&[], &[("zed", ""), ("why", "zed")]).unwrap();
        let without = ordered(&[], &[("zed", ""), ("why", "")]).unwrap();
        let none = BTreeMap::new();
        assert_eq!(
            with.services[1].fingerprint(&none),
            without.services[1].fingerprint(&none)
        );
    }

    #[test]
    fn after_moves_a_job_behind_a_service_and_keeps_the_listed_order_otherwise() {
        // The seed job follows the database. The migration job has no `after`, so it still runs first.
        let s = ordered(
            &[("seed", "db"), ("migrate", "")],
            &[("db", ""), ("web", "seed")],
        )
        .unwrap();
        assert_eq!(names(&s), ["job:migrate", "svc:db", "job:seed", "svc:web"]);
        // A list, a string, and a job after a job.
        let s = ordered(
            &[("one", "[db, two]"), ("two", "db")],
            &[("db", ""), ("web", "[one]")],
        )
        .unwrap();
        assert_eq!(names(&s), ["svc:db", "job:two", "job:one", "svc:web"]);
        assert_eq!(s.jobs[0].after, ["db", "two"]);
    }

    #[test]
    fn a_cycle_an_unknown_name_a_self_reference_and_a_repeat_are_refused_by_name() {
        let e = ordered(&[("a", "b"), ("b", "a")], &[("db", "")]).unwrap_err();
        assert!(e.contains("cycle") && e.contains("a -> b -> a"), "{e}");
        let e = ordered(&[("seed", "db")], &[("db", "seed")]).unwrap_err();
        assert!(
            e.contains("seed") && e.contains("db") && e.contains("cycle"),
            "{e}"
        );
        // A cycle behind a step that is fine.
        let e = ordered(
            &[("a", "")],
            &[("ex", "zed"), ("why", "ex"), ("zed", "why")],
        )
        .unwrap_err();
        assert!(e.contains("ex -> zed -> why -> ex"), "{e}");
        let e = ordered(&[("seed", "nobody")], &[("db", "")]).unwrap_err();
        assert!(e.contains("job seed") && e.contains("nobody"), "{e}");
        let e = ordered(&[], &[("db", "db")]).unwrap_err();
        assert!(e.contains("service db") && e.contains("itself"), "{e}");
        let e = ordered(&[("seed", "[db, db]")], &[("db", "")]).unwrap_err();
        assert!(e.contains("job seed") && e.contains("db twice"), "{e}");
        let e = ordered(&[("db", "")], &[("db", "")]).unwrap_err();
        assert!(e.contains("db is used twice"), "{e}");
        let e = ordered(&[("seed", "{a: b}")], &[("db", "")]).unwrap_err();
        assert!(e.contains("after must be"), "{e}");
    }

    #[test]
    fn owning_secrets_needs_a_numeric_user() {
        let e = one("    user: app\n    secrets: {token: /etc/token}\n").unwrap_err();
        assert!(e.contains("numeric user"), "{e}");
        let w = one("    user: '10001:10002'\n    secrets: {token: /etc/token}\n").unwrap();
        assert_eq!(
            numeric_user(w.user.as_deref().unwrap()),
            Some((10001, 10002))
        );
        assert_eq!(numeric_user("7"), Some((7, 7)));
        assert_eq!(numeric_user("app"), None);
        assert!(one("    secrets: {token: relative/path}\n").is_err());
        assert!(one("    secrets: {'../x': /etc/token}\n").is_err());
        assert!(one("    volumes: {data: /run/secrets}\n")
            .unwrap_err()
            .contains("would cover"));
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("melt-deploy-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_fingerprint_follows_every_setting_and_every_secret() {
        let base = one("").unwrap();
        let none = BTreeMap::new();
        let fp = base.fingerprint(&none);
        assert_eq!(fp, one("").unwrap().fingerprint(&none));
        let variants = [
            "    args: [serve]\n",
            "    env: {A: b}\n",
            "    user: '1000'\n",
            "    network: host\n",
            "    read_only_root: false\n",
            "    limits: {memory_mb: 64}\n",
            "    limits: {pids: 64}\n",
            "    limits: {cpu_millis: 500}\n",
            "    stop_grace_secs: 3\n",
            "    volumes: {data: /data}\n",
        ];
        let mut seen = BTreeSet::from([fp.clone()]);
        for v in variants {
            let f = one(v).unwrap().fingerprint(&none);
            assert!(seen.insert(f), "{v} did not change the fingerprint");
        }
        let other_image = Spec::parse(&spec_text("").replace(DIGEST, OTHER))
            .unwrap()
            .services[0]
            .fingerprint(&none);
        assert!(seen.insert(other_image));
        let other_health = Spec::parse(&spec_text("").replace("8080", "8081"))
            .unwrap()
            .services[0]
            .fingerprint(&none);
        assert!(seen.insert(other_health));
        // A secret counts by its content, not its path.
        let a = BTreeMap::from([("token".to_string(), "aa".to_string())]);
        let b = BTreeMap::from([("token".to_string(), "bb".to_string())]);
        assert_ne!(base.fingerprint(&a), base.fingerprint(&b));
        assert_ne!(base.fingerprint(&a), fp);
        // The image reference's tag and layout path do not matter. The digest does.
        let relabeled = Spec::parse(&spec_text("").replace("web:1@", "web:2@"))
            .unwrap()
            .services[0]
            .fingerprint(&none);
        assert_eq!(relabeled, fp);
    }

    #[test]
    fn what_a_service_needs_follows_its_record_and_what_runs() {
        let d = Digest::parse(DIGEST).unwrap();
        let other = Digest::parse(OTHER).unwrap();
        let running = Observed {
            current: Some(d.clone()),
            health: Health::Healthy,
        };
        assert_eq!(needs_deploy("a", &d, Some("a"), Some(&running)), None);
        assert_eq!(
            needs_deploy("a", &d, None, Some(&running)),
            Some("new in this release")
        );
        assert_eq!(
            needs_deploy("b", &d, Some("a"), Some(&running)),
            Some("its configuration changed")
        );
        assert_eq!(
            needs_deploy("a", &d, Some("a"), None),
            Some("it has never run")
        );
        let wrong = Observed {
            current: Some(other),
            health: Health::Healthy,
        };
        assert_eq!(
            needs_deploy("a", &d, Some("a"), Some(&wrong)),
            Some("it runs another image")
        );
        for h in [Health::Unhealthy, Health::Stopped, Health::Starting] {
            let o = Observed {
                current: Some(d.clone()),
                health: h,
            };
            assert_eq!(
                needs_deploy("a", &d, Some("a"), Some(&o)),
                Some("it is not healthy")
            );
        }
    }

    fn remove(dir: PathBuf) {
        // A secrets directory is 0500, so its owner cannot unlink from it until it is opened up again.
        if let Ok(rd) = fs::read_dir(dir.join("root/secrets")) {
            for e in rd.flatten() {
                let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(0o700));
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn secrets_are_copied_owned_read_only_and_hashed_and_a_stale_one_goes() {
        let dir = scratch("secrets");
        let src = dir.join("src-token");
        fs::write(&src, "s3cret\n").unwrap();
        let root = dir.join("root");
        let w = one(&format!(
            "    secrets: {{token: {}}}\n    volumes: {{data: /data}}\n",
            src.display()
        ))
        .unwrap();
        let hashes = w.prepare(&root).unwrap();
        let copy = root.join("secrets/web/token");
        assert_eq!(fs::read_to_string(&copy).unwrap(), "s3cret\n");
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(
            fs::metadata(root.join("secrets/web"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
        assert_eq!(hashes["token"], hex(&Sha256::digest(b"s3cret\n")));
        assert!(root.join("volumes/web/data").is_dir());
        // The directory is read-only to its owner, so a stale file is removed through the directory's owner, root.
        // Rotating the source changes the hash and the copy.
        fs::set_permissions(root.join("secrets/web"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("secrets/web/old"), "x").unwrap();
        fs::write(&src, "new\n").unwrap();
        let again = w.prepare(&root).unwrap();
        assert_ne!(again["token"], hashes["token"]);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "new\n");
        assert!(!root.join("secrets/web/old").exists());
        // The mounts are the volume read-write and the secrets read-only.
        let mounts = w.mounts(&root);
        assert_eq!(mounts.len(), 2);
        assert!(!mounts[0].read_only && mounts[0].target == "/data");
        assert!(mounts[1].read_only && mounts[1].target == SECRETS_TARGET);
        remove(dir);
    }

    #[test]
    fn a_missing_a_linked_or_an_oversized_secret_is_refused() {
        let dir = scratch("bad-secrets");
        let root = dir.join("root");
        let missing = one(&format!("    secrets: {{token: {}/none}}\n", dir.display())).unwrap();
        assert!(missing.prepare(&root).unwrap_err().contains("cannot read"));
        let real = dir.join("real");
        fs::write(&real, "x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let linked = one(&format!("    secrets: {{token: {}}}\n", link.display())).unwrap();
        assert!(linked.prepare(&root).unwrap_err().contains("regular file"));
        let big = dir.join("big");
        fs::write(&big, vec![0u8; (MAX_SECRET_BYTES + 1) as usize]).unwrap();
        let huge = one(&format!("    secrets: {{token: {}}}\n", big.display())).unwrap();
        assert!(huge.prepare(&root).unwrap_err().contains("regular file"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_record_of_a_release_round_trips_and_parses_again() {
        let dir = scratch("record");
        let text = spec_text("").replace("/var/lib/melt", &dir.display().to_string());
        let spec = Spec::parse(&text).unwrap();
        assert!(read_recorded(&spec).unwrap().is_none());
        let w = &spec.services[0];
        let rec = Recorded {
            release: "r1".into(),
            services: BTreeMap::from([("web".to_string(), ("abc".to_string(), w.raw.clone()))]),
        };
        write_recorded(&spec, &rec).unwrap();
        let back = read_recorded(&spec).unwrap().unwrap();
        assert_eq!(back.release, "r1");
        let (fp, entry) = &back.services["web"];
        assert_eq!(fp, "abc");
        assert_eq!(&parse_workload(entry, false).unwrap(), w);
        assert_eq!(
            fs::metadata(dir.join("deploy/current.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        log_run(&spec, Tier::Root, "deployed", &["web".into()], None);
        log_run(&spec, Tier::Root, "failed", &["web".into()], Some("boom"));
        let log = fs::read_to_string(dir.join("deploy/deployments.jsonl")).unwrap();
        let lines: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["outcome"], "failed");
        assert_eq!(lines[1]["reason"], "boom");
        fs::write(dir.join("deploy/current.json"), "{}").unwrap();
        assert!(read_recorded(&spec)
            .unwrap_err()
            .contains("not a deploy record"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_command_line_is_checked_before_the_host_is_touched() {
        assert!(cli(&[]).unwrap_err().contains("usage"));
        assert!(cli(&["status".into()]).is_err());
        assert!(cli(&["frobnicate".into(), "x".into()])
            .unwrap_err()
            .contains("usage"));
        assert!(cli(&["/nonexistent/spec.yaml".into()])
            .unwrap_err()
            .contains("cannot read"));
    }

    /// `melt deploy forget-job <spec.yaml> <job>` reaches the command, and a missing job name prints the usage
    /// (feature `melt-deploy-forget-job-reruns-run-once-setup`).
    #[test]
    fn the_cli_parses_forget_job_with_a_spec_and_a_job_name() {
        let dir = std::env::temp_dir().join(format!("mcli-forget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("spec.yaml");
        fs::write(&file, spec_text("")).unwrap();
        let file = file.display().to_string();
        // A legacy spec reaches forget-job, which refuses it by name.
        let (code, out) = cli(&["forget-job".into(), file.clone(), "migrate".into()]).unwrap();
        assert_eq!(code, 2, "{out}");
        assert!(out.contains("forget-job needs provider: fastenv"), "{out}");
        let usage = cli(&["forget-job".into(), file]).unwrap_err();
        assert!(
            usage.starts_with("usage: ")
                && usage.contains("melt deploy forget-job <spec.yaml> <job>"),
            "{usage}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- worker scaling: `scale` and `drain_grace` (feature melt-deploy-worker-scaling) ------------------------

    const QUEUE_API: &str = "queue_api: {address: '127.0.0.1:7443', server_name: api.internal, tenant: tenant_a, ca_file: /srv/ca.pem, cert_file: /srv/ctl.pem, key_file: /srv/ctl.key, worker_ca_file: /srv/wca.pem, worker_ca_key_file: /srv/wca.key}\n";

    fn scaled_text(top: &str, service_extra: &str) -> String {
        format!(
            "release: r1\n{top}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: render\n    image: registry.example/render:1@{DIGEST}\n    entrypoint: [/worker]\n{service_extra}"
        )
    }

    fn native_top() -> String {
        format!("provider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}}\n{QUEUE_API}")
    }

    #[test]
    fn scale_and_drain_grace_parse_with_provider_fastenv_and_tier_grant() {
        let s = Spec::parse(&scaled_text(
            &native_top(),
            "    profile: native-worker\n    scale: {agent_type: render_jobs, min: 1, max: 4, slots_per_replica: 2, idle_after_secs: 90}\n    drain_grace: 45\n",
        ))
        .unwrap();
        let w = &s.services[0];
        assert_eq!(
            w.native.scale,
            Some(ScaleSpec {
                agent_type: Some("render_jobs".into()),
                min: 1,
                max: 4,
                slots_per_replica: Some(2),
                idle_after_secs: Some(90),
                ready_budget_ms: None,
                initial_task: None,
            })
        );
        assert_eq!(w.native.drain_grace_secs, Some(45));
        let q = s.queue_api.as_ref().unwrap();
        assert_eq!(q.address, "127.0.0.1:7443".parse().unwrap());
        assert_eq!(q.tenant, "tenant_a");
        assert_eq!(q.server_name, "api.internal");

        // min defaults to 0, the other keys to the scheduler's defaults.
        let s = Spec::parse(&scaled_text(
            &native_top(),
            "    profile: native-worker\n    scale: {max: 2}\n",
        ))
        .unwrap();
        let sc = s.services[0].native.scale.as_ref().unwrap();
        assert_eq!((sc.min, sc.max, sc.agent_type.as_deref()), (0, 2, None));
        assert_eq!(s.services[0].native.drain_grace_secs, None);
    }

    #[test]
    fn scale_or_drain_grace_without_provider_fastenv_is_refused_by_field_name() {
        let e = Spec::parse(&scaled_text("", "    scale: {min: 0, max: 2}\n")).unwrap_err();
        assert!(e.contains("scale needs provider: fastenv"), "{e}");
        assert!(e.contains("service render"), "{e}");
        assert!(!e.contains("drain_grace"), "{e}");

        let e = Spec::parse(&scaled_text(
            "",
            "    health: {kind: tcp, port: 8080}\n    drain_grace: 30\n",
        ))
        .unwrap_err();
        assert!(e.contains("drain_grace needs provider: fastenv"), "{e}");

        let e = Spec::parse(&scaled_text(
            QUEUE_API,
            "    scale: {min: 0, max: 2}\n    drain_grace: 30\n",
        ))
        .unwrap_err();
        assert!(e.contains("scale needs provider: fastenv"), "{e}");
    }

    #[test]
    fn unknown_scale_keys_and_impossible_bounds_are_refused() {
        for (extra, want) in [
            (
                "    scale: {min: 0, max: 2, burst: 9}\n",
                "service render scale: unknown field burst",
            ),
            ("    scale: {min: 3, max: 2}\n", "min 3 exceeds max 2"),
            ("    scale: {min: 0}\n", "max is required"),
            ("    scale: {max: 0}\n", "max must be at least 1"),
            ("    scale: {max: 2, slots_per_replica: 0}\n", "above zero"),
            ("    scale: {max: 2, agent_type: 'a b'}\n", "agent_type"),
            (
                "    scale: {max: 2}\n    drain_grace: 0\n",
                "drain_grace must be at least 1",
            ),
            (
                "    scale: {max: 2}\n    drain_grace: soon\n",
                "drain_grace must be a whole number",
            ),
            ("    scale: [1, 2]\n", "scale must be a mapping"),
        ] {
            let e = Spec::parse(&scaled_text(
                &native_top(),
                &format!("    profile: native-worker\n{extra}"),
            ))
            .unwrap_err();
            assert!(e.contains(want), "{extra:?}: {e}");
        }
    }

    // ---- scale.initial_task (feature melt-deploy-manifest-initial-task-key) ---------------------------------------

    fn initial_task_spec(scale: &str) -> Result<Spec, String> {
        Spec::parse(&scaled_text(
            &native_top(),
            &format!("    profile: native-worker\n    scale: {scale}\n"),
        ))
    }

    #[test]
    fn scale_initial_task_parses_with_a_payload_name_and_a_lease() {
        let s = initial_task_spec("{max: 2, initial_task: {payload: document.v1, lease_secs: 90}}")
            .unwrap();
        assert_eq!(
            s.services[0].native.scale.as_ref().unwrap().initial_task,
            Some(melt_runtime::scheduler_launcher::InitialTaskOption {
                payload: "document.v1".into(),
                lease_secs: 90
            })
        );
        // The bounds are inclusive and the longest name is 64.
        for scale in [
            "{max: 2, initial_task: {payload: a, lease_secs: 5}}".to_string(),
            "{max: 2, initial_task: {payload: 0_b-c.d, lease_secs: 3600}}".to_string(),
            format!(
                "{{max: 2, initial_task: {{payload: {}, lease_secs: 60}}}}",
                "a".repeat(64)
            ),
        ] {
            initial_task_spec(&scale).unwrap_or_else(|e| panic!("{scale}: {e}"));
        }
    }

    #[test]
    fn a_spec_without_initial_task_parses_to_none_and_the_scale_block_is_otherwise_unchanged() {
        let s = initial_task_spec("{agent_type: render_jobs, min: 1, max: 4}").unwrap();
        let sc = s.services[0].native.scale.as_ref().unwrap();
        assert_eq!(sc.initial_task, None);
        assert_eq!((sc.min, sc.max), (1, 4));
        // `initial_task: null` is no key, as for every other field.
        let s = initial_task_spec("{max: 2, initial_task: null}").unwrap();
        assert_eq!(
            s.services[0].native.scale.as_ref().unwrap().initial_task,
            None
        );
    }

    #[test]
    fn a_bad_initial_task_is_refused_at_load_by_a_named_refusal_one_case_each() {
        let at = "services.render.scale.initial_task";
        for (scale, want) in [
            // A payload name outside [a-z0-9][a-z0-9_.-]{0,63}.
            (
                "{max: 2, initial_task: {payload: Bad, lease_secs: 60}}",
                format!("{at}.payload: "),
            ),
            (
                "{max: 2, initial_task: {payload: '', lease_secs: 60}}",
                format!("{at}.payload: "),
            ),
            (
                "{max: 2, initial_task: {payload: '-a', lease_secs: 60}}",
                format!("{at}.payload: "),
            ),
            (
                "{max: 2, initial_task: {payload: 'a b', lease_secs: 60}}",
                format!("{at}.payload: "),
            ),
            // A lease outside 5 to 3600 seconds.
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: 4}}",
                format!("{at}.lease_secs: "),
            ),
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: 3601}}",
                format!("{at}.lease_secs: "),
            ),
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: 0}}",
                format!("{at}.lease_secs: "),
            ),
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: 99999999999}}",
                format!("{at}.lease_secs: "),
            ),
            // An unknown sub-key.
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: 60, retry: 3}}",
                format!("{at}: unknown field retry"),
            ),
            // A non-map value.
            (
                "{max: 2, initial_task: document}",
                format!("{at} must be a mapping"),
            ),
            (
                "{max: 2, initial_task: [document, 60]}",
                format!("{at} must be a mapping"),
            ),
            // Missing or mistyped parts.
            (
                "{max: 2, initial_task: {lease_secs: 60}}",
                format!("{at}: payload is required"),
            ),
            (
                "{max: 2, initial_task: {payload: doc}}",
                format!("{at}: lease_secs is required"),
            ),
            (
                "{max: 2, initial_task: {payload: 7, lease_secs: 60}}",
                format!("{at}: payload must be text"),
            ),
            (
                "{max: 2, initial_task: {payload: doc, lease_secs: soon}}",
                format!("{at}: lease_secs must be a whole number"),
            ),
        ] {
            let e = initial_task_spec(scale).unwrap_err();
            assert!(e.contains(&want), "{scale}: wanted {want:?} in {e:?}");
        }
        // The payload refusal quotes the bad name, and the lease refusal quotes the bound.
        let e = initial_task_spec("{max: 2, initial_task: {payload: Bad, lease_secs: 60}}")
            .unwrap_err();
        assert!(e.contains("[a-z0-9][a-z0-9_.-]{0,63}"), "{e}");
        let e =
            initial_task_spec("{max: 2, initial_task: {payload: doc, lease_secs: 4}}").unwrap_err();
        assert!(e.contains("5 to 3600 seconds"), "{e}");
    }

    #[test]
    fn initial_task_on_a_service_with_no_scale_or_without_the_native_provider_is_refused_by_name() {
        // A service-level key, no scale: refused, never ignored.
        let e = Spec::parse(&scaled_text(
            &native_top(),
            "    profile: native-worker\n    health: {kind: tcp, port: 8080}\n    initial_task: {payload: doc, lease_secs: 60}\n",
        ))
        .unwrap_err();
        assert!(e.contains("services.render.initial_task"), "{e}");
        assert!(e.contains("no scale"), "{e}");
        // A service-level key beside a scale: it belongs inside it.
        let e = Spec::parse(&scaled_text(
            &native_top(),
            "    profile: native-worker\n    scale: {max: 2}\n    initial_task: {payload: doc, lease_secs: 60}\n",
        ))
        .unwrap_err();
        assert!(e.contains("key of scale"), "{e}");
        // No provider: the legacy launcher has no worker scaling and no launch environment.
        let e = Spec::parse(&scaled_text(
            QUEUE_API,
            "    scale: {max: 2, initial_task: {payload: doc, lease_secs: 60}}\n",
        ))
        .unwrap_err();
        assert!(
            e.contains(
                "services.render.scale.initial_task needs provider: fastenv and tier: grant"
            ),
            "{e}"
        );
    }

    #[test]
    fn drain_grace_needs_scale_and_scale_and_queue_api_need_each_other() {
        let native_no_queue = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";
        let e = Spec::parse(&scaled_text(
            native_no_queue,
            "    profile: native-worker\n    health: {kind: tcp, port: 8080}\n    drain_grace: 30\n",
        ))
        .unwrap_err();
        assert!(e.contains("drain_grace needs scale"), "{e}");

        let e = Spec::parse(&scaled_text(
            native_no_queue,
            "    profile: native-worker\n    scale: {max: 2}\n",
        ))
        .unwrap_err();
        assert!(e.contains("needs a queue_api section"), "{e}");

        let e = Spec::parse(&scaled_text(
            &native_top(),
            "    profile: native-worker\n    health: {kind: tcp, port: 8080}\n",
        ))
        .unwrap_err();
        assert!(
            e.contains("queue_api section needs a service with scale"),
            "{e}"
        );

        let bad = native_top().replace("/srv/ca.pem", "ca.pem");
        let e = Spec::parse(&scaled_text(
            &bad,
            "    profile: native-worker\n    scale: {max: 2}\n",
        ))
        .unwrap_err();
        assert!(e.contains("absolute"), "{e}");
    }

    #[test]
    fn a_job_cannot_scale() {
        let text = format!(
            "{}jobs:\n  - name: seed\n    image: registry.example/render:1@{DIGEST}\n    scale: {{max: 2}}\n",
            native_top()
        );
        let e = Spec::parse(&scaled_text(
            &text,
            "    profile: native-worker\n    scale: {max: 2}\n",
        ))
        .unwrap_err();
        assert!(e.contains("a job has no native provider fields"), "{e}");
    }

    /// Feature `melt-scheduler-queue-api-keys-from-ccsd`: each private key of `queue_api` has exactly one source, a
    /// host file or a CCSD static secret over an absolute `ccsd_socket`.
    #[test]
    fn a_queue_api_with_both_or_neither_key_source_is_refused_by_name() {
        const SOCKET: &str = "ccsd_socket: /run/ccsd/core.sock";
        const KEY: &str = "key_file: /srv/ctl.key";
        const WCA_KEY: &str = "worker_ca_key_file: /srv/wca.key";
        const KEY_CCSD: &str = "key_ccsd: /melt/queue/controller-key";
        const WCA_KEY_CCSD: &str = "worker_ca_key_ccsd: /melt/queue/worker-ca-key";
        // The spec with the controller key's fields replaced by `key`, and the worker CA key's by `wca`.
        let parse = |key: &[&str], wca: &[&str]| {
            let text = native_top()
                .replace(&format!("{KEY}, "), &format!("{}@, ", key.join(", ")))
                .replace(&format!(", {WCA_KEY}"), &format!(", {}@", wca.join(", ")))
                // An empty list takes its separator with it.
                .replace(", @", "")
                .replace('@', "");
            Spec::parse(&scaled_text(
                &text,
                "    profile: native-worker\n    scale: {max: 2}\n",
            ))
            .map(|s| s.queue_api.unwrap())
        };
        let refused = |key: &[&str], wca: &[&str]| parse(key, wca).unwrap_err();

        assert_eq!(
            refused(&[KEY, KEY_CCSD, SOCKET], &[WCA_KEY]),
            "queue_api: name key_file or key_ccsd, not both"
        );
        assert_eq!(
            refused(&[KEY], &[WCA_KEY, WCA_KEY_CCSD, SOCKET]),
            "queue_api: name worker_ca_key_file or worker_ca_key_ccsd, not both"
        );
        assert_eq!(
            refused(&[], &[WCA_KEY]),
            "queue_api: name key_file or key_ccsd"
        );
        assert_eq!(
            refused(&[KEY], &[]),
            "queue_api: name worker_ca_key_file or worker_ca_key_ccsd"
        );
        let needs = "needs ccsd_socket, the absolute path of the CCSD daemon's socket";
        assert_eq!(
            refused(&[KEY_CCSD], &[WCA_KEY]),
            format!("queue_api: key_ccsd {needs}")
        );
        assert_eq!(
            refused(&[KEY], &[WCA_KEY_CCSD]),
            format!("queue_api: worker_ca_key_ccsd {needs}")
        );
        let relative =
            "queue_api: ccsd_socket must be the absolute path of the CCSD daemon's socket";
        assert_eq!(
            refused(&[KEY_CCSD, "ccsd_socket: core.sock"], &[WCA_KEY_CCSD]),
            relative
        );
        assert_eq!(
            refused(&["key_ccsd: melt/queue/key", SOCKET], &[WCA_KEY]),
            "queue_api: key_ccsd must be the CCSD path of a static secret, starting with /"
        );
        assert_eq!(
            refused(&[KEY, SOCKET], &["worker_ca_key_ccsd: wca"]),
            "queue_api: worker_ca_key_ccsd must be the CCSD path of a static secret, starting with /"
        );
        let host = refused(&["key_file: ctl.key"], &[WCA_KEY]);
        assert!(host.contains("must be absolute paths"), "{host}");

        // The accepted forms: both keys from files, both from CCSD, and one of each.
        let ccsd = |path: &str| KeySource::Ccsd {
            socket: "/run/ccsd/core.sock".into(),
            path: path.into(),
        };
        let q = parse(&[KEY], &[WCA_KEY]).unwrap();
        assert_eq!(q.key, KeySource::File("/srv/ctl.key".into()));
        assert_eq!(q.worker_ca_key, KeySource::File("/srv/wca.key".into()));
        let q = parse(&[KEY_CCSD, SOCKET], &[WCA_KEY_CCSD]).unwrap();
        assert_eq!(q.key, ccsd("/melt/queue/controller-key"));
        assert_eq!(q.worker_ca_key, ccsd("/melt/queue/worker-ca-key"));
        let q = parse(&[KEY], &[WCA_KEY_CCSD, SOCKET]).unwrap();
        assert_eq!(q.key, KeySource::File("/srv/ctl.key".into()));
        assert_eq!(q.worker_ca_key, ccsd("/melt/queue/worker-ca-key"));
    }

    #[test]
    fn a_spec_without_scale_parses_exactly_as_before() {
        let s = Spec::parse(&spec_text("")).unwrap();
        assert!(s.queue_api.is_none());
        assert!(s.services[0].native.scale.is_none());
        assert!(s.services[0].native.drain_grace_secs.is_none());
        assert_eq!(s.services[0].native, NativeFields::default());
    }

    /// A spec of two services, `api` and `db`, with `api_extra` and `db_extra` added to each entry.
    fn two(api_extra: &str, db_extra: &str) -> Result<Spec, String> {
        Spec::parse(&format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: db\n    image: db@{DIGEST}\n    health: {{kind: tcp, port: 7000}}\n{db_extra}  - name: api\n    image: api@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n{api_extra}"
        ))
    }

    #[test]
    fn network_bridge_with_peers_parses_and_reaches_the_runtime_spec() {
        let s = two(
            "    network: bridge\n    peers: [db]\n",
            "    network: bridge\n",
        )
        .unwrap();
        let api = &s.services[1];
        assert_eq!(api.network, Network::Bridge);
        assert_eq!(api.peers, vec!["db".to_string()]);
        assert_eq!(s.services[0].network, Network::Bridge);
        assert!(s.services[0].peers.is_empty());
        let rs = api.service_spec(Path::new("/srv/melt")).unwrap();
        assert_eq!(rs.network, Network::Bridge);
        assert_eq!(rs.peers, vec!["db".to_string()]);
        // A job may join the bridge too, so a seed job reaches the database it seeds.
        let with_job = Spec::parse(&format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: db@{DIGEST}\n    network: bridge\n    peers: [db]\nservices:\n  - name: db\n    image: db@{DIGEST}\n    network: bridge\n    health: {{kind: tcp, port: 7000}}\n"
        ))
        .unwrap();
        assert_eq!(with_job.jobs[0].peers, vec!["db".to_string()]);
    }

    #[test]
    fn peers_without_bridge_an_unknown_peer_a_self_peer_and_a_repeat_are_refused_by_name() {
        for network in ["", "    network: private\n", "    network: host\n"] {
            let e = two(&format!("{network}    peers: [db]\n"), "").unwrap_err();
            assert!(
                e.contains("service api: peers need network: bridge"),
                "{network:?}: {e}"
            );
        }
        let e = two("    network: bridge\n    peers: [cache]\n", "").unwrap_err();
        assert!(
            e.contains(
                "service api: peers names cache, which is not a job or service of this spec"
            ),
            "{e}"
        );
        let e = two("    network: bridge\n    peers: [api]\n", "").unwrap_err();
        assert!(e.contains("service api: peers names itself"), "{e}");
        let e = two("    network: bridge\n    peers: [db, db]\n", "").unwrap_err();
        assert!(e.contains("service api: peers names db twice"), "{e}");
        let e = two("    network: bridge\n    peers: db\n", "").unwrap_err();
        assert!(e.contains("peers must be a list of names"), "{e}");
        let e = one("    network: overlay\n").unwrap_err();
        assert!(e.contains("network must be private, host or bridge"), "{e}");
    }

    /// Recorded on main before `network: bridge` and `peers` existed (4 Nov 2026). A spec that does not use them
    /// must keep these, or every service on every host would redeploy after an upgrade of `melt`.
    const RECORDED_PLAIN: &str = "aad300d2de95ed4a37bf8b57b70d055dc26542b9c62eb1247b672c620ce63b8f";
    const RECORDED_FULL: &str = "2bf34bfdb225c9930fa8cf37ba5492d7233f75510fe3c2d5f12a22bd7ab3ce5f";

    #[test]
    fn a_spec_without_bridge_or_peers_keeps_its_recorded_fingerprint() {
        let none = BTreeMap::new();
        assert_eq!(one("").unwrap().fingerprint(&none), RECORDED_PLAIN);
        let full = "    args: [serve]\n    env: {A: b}\n    user: '1000'\n    volumes: {data: /data}\n    limits: {memory_mb: 64}\n    network: host\n";
        assert_eq!(one(full).unwrap().fingerprint(&none), RECORDED_FULL);
        // The new fields count when they are used.
        let bridged = two("    network: bridge\n", "").unwrap().services[1].fingerprint(&none);
        let peered = two("    network: bridge\n    peers: [db]\n", "")
            .unwrap()
            .services[1]
            .fingerprint(&none);
        let plain = two("", "").unwrap().services[1].fingerprint(&none);
        assert_ne!(bridged, plain);
        assert_ne!(peered, bridged);
    }

    #[test]
    fn a_bridge_off_the_root_tier_is_refused_naming_the_tier_and_each_bridged_workload() {
        let s = two(
            "    network: bridge\n    peers: [db]\n",
            "    network: bridge\n",
        )
        .unwrap();
        assert_eq!(refuse_bridge_off_root(&s, Tier::Root), Ok(()));
        let e = refuse_bridge_off_root(&s, Tier::Unprivileged).unwrap_err();
        assert!(
            e.contains(
                "network: bridge needs the root tier, and this host gives the unprivileged tier"
            ),
            "{e}"
        );
        assert!(e.contains("bridged: db, api"), "{e}");
        let plain = two("    network: host\n", "").unwrap();
        assert_eq!(refuse_bridge_off_root(&plain, Tier::Unprivileged), Ok(()));
    }

    /// The snapshot section through the admin role's brokers on `template1` and `melt_restore` (feature
    /// `melt-snapshot-password-secret-refused-and-grant-run`: the password path these tests used is refused).
    /// `db` runs as user 999, so the tools' dump broker is their own (ccsd ADR 0013, step 13).
    const SNAP: &str =
        "snapshot: {service: db, before: seed, pg_bin: /usr/lib/postgresql/16/bin, brokers: {dump: {endpoint: /run/ccsd/d, socket: 9}, maintenance: {endpoint: /run/ccsd/m, socket: 11}, staging: {endpoint: /run/ccsd/s, socket: 12}}}\n";

    /// The section the password path used: no brokers, so the tools would read `password_secret`.
    const SNAP_PW: &str =
        "snapshot: {service: db, before: seed, pg_bin: /usr/lib/postgresql/16/bin}\n";

    /// A database `db` (pg health check through the admin role's broker), an `api`, and a `seed` job after `db`.
    /// `db_net` is the database's network line, `top` is added at the top level.
    fn snap_text(db_net: &str, top: &str) -> String {
        format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\n{top}jobs:\n  - name: seed\n    image: db@{DIGEST}\n    after: db\nservices:\n  - name: db\n    image: db@{DIGEST}\n{db_net}    user: \"999\"\n    health: {{kind: pg, port: 5432, user: postgres, database: app, broker: {{endpoint: /run/ccsd/h, socket: 10}}}}\n  - name: api\n    image: api@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n"
        )
    }

    /// [`snap_text`] with the password path's health check: `password_secret` from a mounted secret.
    fn snap_text_pw(db_net: &str, top: &str) -> String {
        snap_text(db_net, top).replace(
            "    health: {kind: pg, port: 5432, user: postgres, database: app, broker: {endpoint: /run/ccsd/h, socket: 10}}\n",
            "    secrets: {pgpass: /srv/pgpass}\n    health: {kind: pg, port: 5432, user: postgres, database: app, password_secret: pgpass}\n",
        )
    }

    /// Feature `melt-snapshot-password-secret-refused-and-grant-run`, criterion 1 and its defeat run's spec: a
    /// legacy snapshot of a database whose `pg` health check names `password_secret` is refused by name on every
    /// network, with or without `brokers`, and the same database with no snapshot section still parses.
    #[test]
    fn a_legacy_snapshot_whose_health_check_names_password_secret_is_refused_by_name() {
        for net in ["    network: host\n", "    network: private\n", ""] {
            let e = Spec::parse(&snap_text_pw(net, SNAP_PW)).unwrap_err();
            assert!(
                e.contains(
                    "snapshot: password_secret is refused: service db's pg health check names it"
                ),
                "{e}"
            );
            assert!(
                e.contains("only through the admin role's CCSD brokers"),
                "{e}"
            );
            let e = Spec::parse(&snap_text_pw(net, SNAP)).unwrap_err();
            assert!(e.contains("snapshot: password_secret is refused"), "{e}");
            assert!(Spec::parse(&snap_text_pw(net, "")).is_ok(), "{net:?}");
        }
    }

    /// Feature `melt-snapshot-covers-several-databases`, criterion 6: `snapshot: databases:` names the other
    /// databases a snapshot covers, each with the admin role's broker on it. Every shape that would cover a database
    /// twice, cover one the tools create or rename, share a broker, or name the other provider's broker is refused by
    /// name when the spec loads, before the host is touched.
    #[test]
    fn a_snapshot_of_several_databases_is_refused_by_name_for_every_bad_list() {
        let host = "    network: host\n";
        let legacy = |list: &str| {
            snap_text(
                host,
                &SNAP.replacen("}}}\n", &format!("}}}}, databases: [{list}]}}\n"), 1),
            )
        };
        let s = Spec::parse(&legacy(
            "{name: audit, broker: {endpoint: /run/ccsd/a, socket: 20}}",
        ))
        .unwrap();
        let d = &s.snapshot.as_ref().unwrap().databases;
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "audit");
        assert_eq!(
            d[0].broker,
            SnapshotDatabaseBroker::Endpoint(BrokerEndpoint {
                endpoint: PathBuf::from("/run/ccsd/a"),
                socket: 20
            })
        );
        // A spec with no list covers the snapshot's own database alone, as before.
        assert!(Spec::parse(&snap_text(host, SNAP))
            .unwrap()
            .snapshot
            .unwrap()
            .databases
            .is_empty());
        let refused = |text: String, want: &str| {
            let e = Spec::parse(&text).unwrap_err();
            assert!(e.contains(want), "{want:?} not in: {e}");
        };
        refused(
            legacy("{name: app, broker: {endpoint: /run/ccsd/a, socket: 20}}"),
            "snapshot: databases names app, the snapshot's own database",
        );
        refused(
            legacy("{name: audit, broker: {endpoint: /run/ccsd/a, socket: 20}}, {name: audit, broker: {endpoint: /run/ccsd/b, socket: 21}}"),
            "snapshot: databases names audit twice",
        );
        for reserved in [
            "template0",
            "template1",
            "melt_restore",
            "melt_restore_2",
            "melt_verify",
        ] {
            refused(
                legacy(&format!("{{name: {reserved}, broker: {{endpoint: /run/ccsd/a, socket: 20}}}}")),
                &format!("snapshot: databases {reserved}: {reserved} is a database the snapshot's own tools create, drop or rename"),
            );
        }
        // Not reserved: a name that only starts like one.
        assert!(Spec::parse(&legacy(
            "{name: melt_restore_x, broker: {endpoint: /run/ccsd/a, socket: 20}}"
        ))
        .is_ok());
        for (shared, other) in [
            ("{endpoint: /run/ccsd/m, socket: 11}", "brokers maintenance"),
            ("{endpoint: /run/ccsd/s, socket: 12}", "brokers staging"),
            ("{endpoint: /run/ccsd/d, socket: 9}", "brokers dump"),
            (
                "{endpoint: /run/ccsd/h, socket: 10}",
                "the pg health check's broker",
            ),
        ] {
            refused(
                legacy(&format!("{{name: audit, broker: {shared}}}")),
                &format!("is also {other}. A broker serves one database"),
            );
        }
        refused(
            legacy("{name: audit, broker: {endpoint: /run/ccsd/a, socket: 20}}, {name: ledger, broker: {endpoint: /run/ccsd/a, socket: 20}}"),
            "snapshot: databases ledger broker /run/ccsd/a/.s.PGSQL.20 is also the broker of databases audit",
        );
        refused(
            legacy("{name: audit, socket: 20}"),
            "snapshot: databases audit names socket, a socket in the native broker_volume",
        );
        refused(
            legacy("{name: audit}"),
            "snapshot: databases audit needs one of broker",
        );
        refused(
            legacy("{name: a/b, broker: {endpoint: /run/ccsd/a, socket: 20}}"),
            "1 to 63 of letters",
        );

        // The native provider: each listed database names a socket in the broker volume.
        let native = |list: &str| {
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/f.sock, token_file: /srv/f.token, deployment: nr}}\nsnapshot: {{service: db, before: migrate, pg_bin: /pg/bin, volume: snaps, volume_dir: /srv/snaps, user: postgres, database: app, broker_volume: {{volume: pgb, volume_dir: /srv/pgb, main: 1, maintenance: 2, staging: 3, scratch: 4}}, databases: [{list}]}}\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/migrate]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n"
            )
        };
        let s = Spec::parse(&native("{name: audit, socket: 5}")).unwrap();
        assert_eq!(
            s.snapshot.unwrap().databases[0].broker,
            SnapshotDatabaseBroker::Socket(5)
        );
        refused(
            native("{name: audit, broker: {endpoint: /run/ccsd/a, socket: 20}}"),
            "snapshot: databases audit names broker, a host endpoint directory",
        );
        refused(
            native("{name: app, socket: 5}"),
            "snapshot: databases names app, the snapshot's own database",
        );
        refused(
            native("{name: audit, socket: 5}, {name: audit, socket: 6}"),
            "snapshot: databases names audit twice",
        );
        for reserved in [
            "template0",
            "template1",
            "melt_restore",
            "melt_restore_1",
            "melt_verify",
        ] {
            refused(
                native(&format!("{{name: {reserved}, socket: 5}}")),
                "is a database the snapshot's own tools create, drop or rename",
            );
        }
        for (socket, other) in [
            (1, "main"),
            (2, "maintenance"),
            (3, "staging"),
            (4, "scratch"),
        ] {
            refused(
                native(&format!("{{name: audit, socket: {socket}}}")),
                &format!("snapshot: databases audit socket {socket} is also broker_volume {other}"),
            );
        }
        refused(
            native("{name: audit, socket: 5}, {name: ledger, socket: 5}"),
            "snapshot: databases ledger socket 5 is also the broker of databases audit",
        );
    }

    /// ccsd ADR 0013, step 13: a broker admits only its session's principal UID. A database service that names a
    /// `user` runs the snapshot's tools as that user, and the deployer runs the health check, so the tools' dump
    /// goes through a broker of their own. A missing one, or one that is the health check's, is refused by name,
    /// and a deploy refuses a dump broker nothing serves before any change.
    #[test]
    fn a_service_user_needs_its_own_dump_broker_never_the_health_checks() {
        let host = "    network: host\n";
        let s = Spec::parse(&snap_text(host, SNAP)).unwrap();
        let b = s.snapshot.as_ref().unwrap().brokers.as_ref().unwrap();
        assert_eq!(
            b.dump.as_ref().unwrap().path(),
            PathBuf::from("/run/ccsd/d/.s.PGSQL.9")
        );
        let missing = SNAP.replace("dump: {endpoint: /run/ccsd/d, socket: 9}, ", "");
        let e = Spec::parse(&snap_text(host, &missing)).unwrap_err();
        assert!(
            e.contains("snapshot: service db runs as user 999") && e.contains("Name brokers: dump"),
            "{e}"
        );
        // Without a service user the tools run as the deployer, and the health check's broker serves the dump.
        let no_user = snap_text(host, &missing).replace("    user: \"999\"\n", "");
        let s = Spec::parse(&no_user).unwrap();
        assert!(s.snapshot.unwrap().brokers.unwrap().dump.is_none());
        let shared = SNAP.replace(
            "dump: {endpoint: /run/ccsd/d, socket: 9}",
            "dump: {endpoint: /run/ccsd/h, socket: 10}",
        );
        let e = Spec::parse(&snap_text(host, &shared)).unwrap_err();
        assert!(
            e.contains(
                "snapshot: brokers dump is /run/ccsd/h/.s.PGSQL.10, the pg health check's broker"
            ),
            "{e}"
        );
        let twice = SNAP.replace(
            "dump: {endpoint: /run/ccsd/d, socket: 9}",
            "dump: {endpoint: /run/ccsd/m, socket: 11}",
        );
        let e = Spec::parse(&snap_text(host, &twice)).unwrap_err();
        assert!(e.contains("twice. A broker serves one database"), "{e}");
        let refusals = refuse_database_credentials(&Spec::parse(&snap_text(host, SNAP)).unwrap());
        assert!(
            refusals.iter().any(|r| r.starts_with(
                "snapshot: brokers dump: no CCSD Postgres broker listens at /run/ccsd/d/.s.PGSQL.9"
            )),
            "{refusals:?}"
        );
    }

    #[test]
    fn a_snapshot_section_parses_with_its_defaults() {
        let s = Spec::parse(&snap_text("    network: host\n", SNAP)).unwrap();
        let snap = s.snapshot.as_ref().unwrap();
        assert_eq!(snap.service, "db");
        assert_eq!(snap.before, vec!["seed".to_string()]);
        assert_eq!(snap.pg_bin, "/usr/lib/postgresql/16/bin");
        assert_eq!(snap.timeout_secs, DEFAULT_JOB_TIMEOUT_SECS);
        assert_eq!(snap.tool_name(), "db-snapshot");
        assert_eq!(
            s.snapshots_dir(),
            PathBuf::from("/srv/melt/deploy/snapshots")
        );
        let list = SNAP
            .replace("before: seed", "before: [seed]")
            .replace("}\n", ", timeout_secs: 60}\n");
        let s = Spec::parse(&snap_text("    network: host\n", &list)).unwrap();
        assert_eq!(s.snapshot.unwrap().timeout_secs, 60);
        assert!(Spec::parse(&snap_text("    network: host\n", ""))
            .unwrap()
            .snapshot
            .is_none());
    }

    #[test]
    fn a_snapshot_with_an_unknown_field_a_missing_or_a_non_database_service_is_refused_by_name() {
        let host = "    network: host\n";
        let refused = |top: &str, db_net: &str| Spec::parse(&snap_text(db_net, top)).unwrap_err();
        let e = refused(&SNAP.replace("}\n", ", label: x}\n"), host);
        assert!(e.contains("snapshot: unknown field label"), "{e}");
        let e = refused(&SNAP.replace("service: db", "service: pg"), host);
        assert!(
            e.contains("snapshot: service pg is not a service of this spec"),
            "{e}"
        );
        let e = refused(&SNAP.replace("service: db", "service: api"), host);
        assert!(e.contains("snapshot: service api is not a database"), "{e}");
        // The host-network rule belonged to the password path, whose tools reached the database on 127.0.0.1. That
        // path is refused by name on every network, and through brokers the database's network is its own.
        let refused_pw =
            |top: &str, db_net: &str| Spec::parse(&snap_text_pw(db_net, top)).unwrap_err();
        let e = refused_pw(SNAP_PW, "    network: private\n");
        assert!(e.contains("snapshot: password_secret is refused"), "{e}");
        let e = refused_pw(SNAP_PW, "");
        assert!(e.contains("snapshot: password_secret is refused"), "{e}");
        assert!(Spec::parse(&snap_text("    network: private\n", SNAP)).is_ok());
        assert!(Spec::parse(&snap_text("", SNAP)).is_ok());
        let e = refused(&SNAP.replace("before: seed", "before: migrate"), host);
        assert!(
            e.contains("snapshot: before names migrate, which is not a job of this spec"),
            "{e}"
        );
        let e = refused(&SNAP.replace("before: seed", "before: [seed, seed]"), host);
        assert!(e.contains("before names seed twice"), "{e}");
        let e = refused(&SNAP.replace("before: seed, ", ""), host);
        assert!(e.contains("before must name at least one job"), "{e}");
        let e = refused(
            &SNAP.replace(", pg_bin: /usr/lib/postgresql/16/bin", ""),
            host,
        );
        assert!(e.contains("snapshot: pg_bin is required"), "{e}");
        let e = refused(&SNAP.replace("pg_bin: /usr", "pg_bin: usr"), host);
        assert!(e.contains("pg_bin must be an absolute path"), "{e}");
        // The guarded job must wait for the database, so the database is healthy when the dump runs.
        let unordered = snap_text(host, SNAP).replace("    after: db\n", "");
        let e = Spec::parse(&unordered).unwrap_err();
        assert!(e.contains("snapshot: job seed must run after db"), "{e}");
        // Through another step is enough.
        let through = snap_text(host, SNAP)
            .replace("    after: db\n", "    after: api\n")
            .replace(
                "    health: {kind: http, port: 8080, path: /healthz}\n",
                "    after: db\n    health: {kind: http, port: 8080, path: /healthz}\n",
            );
        assert!(Spec::parse(&through).is_ok());
        // The tool container's name is taken by nothing else.
        let clash = snap_text(host, SNAP).replace("  - name: api\n", "  - name: db-snapshot\n");
        let e = Spec::parse(&clash).unwrap_err();
        assert!(
            e.contains("the name db-snapshot is the snapshot's tool container"),
            "{e}"
        );
    }

    #[test]
    fn a_refused_snapshot_section_exits_2_before_the_host_is_touched() {
        // `cli` returning `Err` is what `main` turns into exit code 2 ("error: ..."), before any runtime is opened.
        let dir = scratch("snapshot-cli");
        let root = dir.join("root");
        let write = |name: &str, text: &str| {
            let p = dir.join(name);
            fs::write(&p, text.replace("/srv/melt", &root.display().to_string())).unwrap();
            p.display().to_string()
        };
        let bad = write(
            "unknown.yaml",
            &snap_text("    network: host\n", &SNAP.replace("}\n", ", label: x}\n")),
        );
        assert!(cli(&[bad]).unwrap_err().contains("unknown field label"));
        let missing = write(
            "missing.yaml",
            &snap_text(
                "    network: host\n",
                &SNAP.replace("service: db", "service: pg"),
            ),
        );
        assert!(cli(&[missing])
            .unwrap_err()
            .contains("service pg is not a service of this spec"));
        // A restore of a label with no snapshot is refused by name, and so is a restore without a snapshot section.
        let good = write("good.yaml", &snap_text("    network: host\n", SNAP));
        let e = cli(&["restore".into(), good.clone(), "r1-20260101T000000Z".into()]).unwrap_err();
        assert!(e.contains("no snapshot labeled r1-20260101T000000Z"), "{e}");
        let e = cli(&["restore".into(), good.clone(), "../etc".into()]).unwrap_err();
        assert!(e.contains("no snapshot labeled \"../etc\""), "{e}");
        let plain = write("plain.yaml", &snap_text("    network: host\n", ""));
        let e = cli(&["restore".into(), plain, "x".into()]).unwrap_err();
        assert!(e.contains("this spec has no snapshot section"), "{e}");
        assert!(cli(&["restore".into(), good])
            .unwrap_err()
            .contains("usage"));
        assert!(!root.exists(), "nothing on the host was touched");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_legacy_deploy_refused_before_it_acts_leaves_no_runtime_root_or_lock_file() {
        let dir = scratch("refused-clean");
        let root = dir.join("fresh/root");
        let deploy = |name: &str, text: &str| {
            let p = dir.join(name);
            fs::write(&p, text.replace("/srv/melt", &root.display().to_string())).unwrap();
            cli(&[p.display().to_string()])
        };
        // A health check through a CCSD broker that does not listen.
        let broker = snap_text("    network: host\n", "").replace("/run/ccsd/h", "/nonexistent/pg");
        let r = deploy("broker.yaml", &broker);
        assert!(
            r.as_ref()
                .is_err_and(|e| e.contains("no CCSD Postgres broker listens")),
            "{r:?}"
        );
        assert!(!dir.join("fresh").exists(), "the refused deploy left {r:?}");
        // A service's secret that is not there.
        let secret =
            snap_text_pw("    network: host\n", "").replace("/srv/pgpass", "/nonexistent/pgpass");
        let r = deploy("secret.yaml", &secret);
        assert!(
            r.as_ref()
                .is_err_and(|e| e.contains("secret pgpass: cannot read")),
            "{r:?}"
        );
        assert!(!dir.join("fresh").exists(), "the refused deploy left {r:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_snapshot_section_changes_no_fingerprint() {
        let with = Spec::parse(&snap_text("    network: host\n", SNAP)).unwrap();
        let without = Spec::parse(&snap_text("    network: host\n", "")).unwrap();
        let none = BTreeMap::new();
        for (a, b) in with.services.iter().zip(&without.services) {
            assert_eq!(a.fingerprint(&none), b.fingerprint(&none), "{}", a.name);
        }
    }

    #[test]
    fn the_deployments_log_names_the_snapshot_of_a_run_that_took_one() {
        let dir = scratch("snapshot-log");
        let text = spec_text("").replace("/var/lib/melt", &dir.display().to_string());
        let spec = Spec::parse(&text).unwrap();
        log_run(&spec, Tier::Root, "deployed", &["web".into()], None);
        log_run_with(
            &spec,
            Tier::Root,
            "failed",
            &["web".into()],
            Some("boom"),
            Some("r1-20260101T000000Z"),
        );
        let log = fs::read_to_string(dir.join("deploy/deployments.jsonl")).unwrap();
        let lines: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines[0].get("snapshot").is_none(), "{}", lines[0]);
        assert_eq!(lines[1]["snapshot"], "r1-20260101T000000Z");
        let _ = fs::remove_dir_all(dir);
    }

    // ---- database passwords through CCSD (melt-deploy-db-password-via-lease) ----------------------------------

    /// An endpoint path for the parse tests. Parsing touches no file.
    const EP: &str = "/srv/ccsd/pg";

    #[test]
    fn a_database_block_gives_the_workload_its_broker_endpoint_and_no_password() {
        let w = one(&format!(
            "    database: {{role: app_rw, name: superfield_app, endpoint: {EP}/web, socket: 6543}}\n"
        ))
        .unwrap();
        let db = &w.databases[0];
        assert_eq!(
            db.credentials,
            DbCredentials::Broker {
                endpoint: format!("{EP}/web").into(),
                socket: 6543,
                volume: None,
                path: None,
            }
        );
        assert_eq!(w.env["MELT_DB_CREDENTIALS"], "ccsd-broker");
        assert_eq!(w.env["MELT_DB_HOST"], format!("{EP}/web"));
        assert_eq!(w.env["MELT_DB_PORT"], "6543");
        assert_eq!(w.env["MELT_DB_USER"], "app_rw");
        assert_eq!(w.env["MELT_DB_NAME"], "superfield_app");
        assert!(!w.env.keys().any(|k| k.contains("PASSWORD")), "{:?}", w.env);
        // The settings melt-pg reads, and they need no password.
        let config = melt_core::Config::from_pairs(w.env.clone());
        let opts = melt_pg::ConnectOptions::from_config(&config).unwrap();
        assert_eq!(opts.password.expose(), "");
        assert_eq!(opts.host, format!("{EP}/web"));
        // Its one mount is the endpoint directory, read-only, at its own path.
        let mounts = w.mounts(Path::new("/var/lib/melt"));
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].source, PathBuf::from(format!("{EP}/web")));
        assert_eq!(mounts[0].target, format!("{EP}/web"));
        assert!(mounts[0].read_only);
        // The socket number is required: it is part of the socket's name, and it opens no TCP port.
        let e = one(&format!(
            "    database: {{role: app_rw, name: superfield_app, endpoint: {EP}/web}}\n"
        ))
        .unwrap_err();
        assert!(e.contains("socket is required"), "{e}");
        // The block counts in the fingerprint through its settings, so another role redeploys the service.
        let other = one(&format!(
            "    database: {{role: audit_w, name: superfield_app, endpoint: {EP}/web, socket: 6543}}\n"
        ))
        .unwrap();
        let none = BTreeMap::new();
        assert_ne!(w.fingerprint(&none), other.fingerprint(&none));
    }

    #[test]
    fn a_password_file_and_the_settings_deploy_owns_are_refused_by_name() {
        let e = one("    env: {MELT_DB_PASSWORD_FILE: /srv/secrets/db}\n").unwrap_err();
        assert!(e.contains("MELT_DB_PASSWORD_FILE is refused"), "{e}");
        assert!(e.contains("never comes from a file"), "{e}");
        for key in DB_ENV_KEYS {
            let e = one(&format!(
                "    env: {{{key}: x}}\n    database: {{role: app_rw, name: app, endpoint: {EP}/web, socket: 6543}}\n"
            ))
            .unwrap_err();
            assert!(e.contains(&format!("{key} is set by melt deploy")), "{e}");
        }
        let under_secrets = format!("{{role: app_rw, name: app, endpoint: {SECRETS_TARGET}/pg}}");
        let blocks: Vec<(String, &str)> = vec![
            ("{role: app_rw, name: app}".into(), "endpoint is required"),
            ("{role: app_rw, name: app, endpoint: srv/pg}".into(), "absolute path"),
            (under_secrets, "must not be under"),
            (format!("{{role: app_rw, name: app, endpoint: {EP}, socket: 0}}"), "socket must be from 1"),
            (format!("{{role: App, name: app, endpoint: {EP}}}"), "database role"),
            (format!("{{role: app_rw, name: 'a;b', endpoint: {EP}}}"), "database name"),
            (format!("{{role: app_rw, name: app, endpoint: {EP}, socket: 6543, password_file: /x}}"), "unknown field password_file"),
            (format!("{{role: app_rw, name: app, credentials: file, endpoint: {EP}}}"), "A password never comes from a file"),
            (format!("{{role: app_rw, name: app, endpoint: {EP}, host: 127.0.0.1}}"), "host and port are for ccsd-env-lower-security"),
            ("{role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1}".into(), "port is required"),
            (format!("{{role: app_rw, name: app, credentials: ccsd-env-lower-security, host: h, port: 1, endpoint: {EP}}}"), "endpoint and socket are for the broker"),
        ];
        for (block, want) in blocks {
            let e = one(&format!("    database: {block}\n")).unwrap_err();
            assert!(e.contains(want), "{block}: {e}");
        }
        let long = format!("/{}", "d".repeat(100));
        let e = one(&format!(
            "    database: {{role: app_rw, name: app, endpoint: {long}, socket: 6543}}\n"
        ))
        .unwrap_err();
        assert!(e.contains("longer than 107 bytes"), "{e}");
    }

    #[test]
    fn two_workloads_never_share_a_broker_endpoint_and_the_native_provider_mounts_each() {
        let text = format!(
            "release: r1\nruntime:\n  root: /var/lib/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n    database: {{role: postgres, name: app, endpoint: {EP}/x, socket: 6543}}\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n    database: {{role: app_rw, name: app, endpoint: {EP}/x, socket: 6543}}\n"
        );
        let e = Spec::parse(&text).unwrap_err();
        assert!(
            e.contains("seed and web name the same database endpoint"),
            "{e}"
        );
        let ok = Spec::parse(&text.replacen(&format!("{EP}/x"), &format!("{EP}/seed"), 1)).unwrap();
        assert_eq!(ok.jobs[0].env["MELT_DB_USER"], "postgres");
        // On the native provider the sharing refusal holds as well, with each entry's provider volume named.
        let with_volumes = |t: &str| {
            t.replacen("socket: 6543}", "socket: 6543, volume: pg-seed}", 1)
                .replacen("socket: 6543}", "socket: 6543, volume: pg-web}", 1)
        };
        let e = Spec::parse(&ok_native_text(&with_volumes(&text))).unwrap_err();
        assert!(
            e.contains("seed and web name the same database endpoint"),
            "{e}"
        );
        // Each workload's own endpoint is mapped: its provider volume read-only at the in-job path, which MELT_DB_HOST
        // names, and no password.
        let native = ok_native_text(&with_volumes(&text.replacen(
            &format!("{EP}/x"),
            &format!("{EP}/seed"),
            1,
        )))
        .replace(
            "    image: registry.example/web:1@",
            "    entrypoint: [/web]\n    profile: native-service\n    limits: {cpu_millis: 500, disk_mb: 256}\n    image: registry.example/web:1@",
        );
        let spec = Spec::parse(&native).unwrap();
        let d = crate::native_deploy::desired(&spec).unwrap();
        for (spec, volume, role) in [
            (&d.jobs[0].spec, "pg-seed", "postgres"),
            (&d.services[0].spec, "pg-web", "app_rw"),
        ] {
            let path = format!("{BROKER_MOUNT_DIR}/{volume}");
            assert_eq!(
                spec.volumes,
                vec![fastenv::backend::VolumeMount {
                    name: volume.into(),
                    path: path.clone(),
                    read_only: true,
                    before_service: None,
                }]
            );
            assert_eq!(spec.env["MELT_DB_CREDENTIALS"], "ccsd-broker");
            assert_eq!(spec.env["MELT_DB_HOST"], path);
            assert_eq!(spec.env["MELT_DB_USER"], role);
            assert!(!spec.env.keys().any(|k| k.contains("PASSWORD")));
            assert_eq!(spec.credentials.mode, "none");
        }
        // The legacy launcher mounts the directory itself and refuses a provider volume by name.
        let e = Spec::parse(&with_volumes(&text.replacen(
            &format!("{EP}/x"),
            &format!("{EP}/seed"),
            1,
        )))
        .unwrap_err();
        assert!(
            e.contains(
                "database volume pg-seed names a provider volume, which needs provider: fastenv"
            ),
            "{e}"
        );
    }

    /// The legacy spec `text` moved to the native provider.
    fn ok_native_text(text: &str) -> String {
        text.replacen(
            "runtime:",
            "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: d}\nruntime:",
            1,
        )
    }

    #[test]
    fn the_lower_security_opt_in_is_named_in_the_spec_and_refused_before_any_change_with_the_reason(
    ) {
        let dir = scratch("db-optin");
        let text = format!(
            "release: r1\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n    database: {{role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 7001}}\n",
            dir.join("root").display()
        );
        let spec = Spec::parse(&text).unwrap();
        let w = &spec.services[0];
        assert_eq!(w.env["MELT_DB_CREDENTIALS"], "ccsd-env-lower-security");
        assert_eq!(w.env["MELT_DB_HOST"], "127.0.0.1");
        assert!(
            !w.env.contains_key("MELT_DB_PASSWORD"),
            "the spec never sets it"
        );
        assert!(w.mounts(&spec.root).is_empty(), "no endpoint, no secret");
        let refused = refuse_database_credentials(&spec);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0]
                .contains("service web: database credentials ccsd-env-lower-security is named"),
            "{}",
            refused[0]
        );
        assert!(
            refused[0]
                .contains("the legacy launcher cannot deliver it: it has no activation barrier"),
            "{}",
            refused[0]
        );
        // The plan refuses it too, and writes nothing.
        let report = plan::legacy(&spec, Tier::Unprivileged, plan::Reach::ReadOnly).unwrap();
        assert_eq!(report.code, 2);
        assert!(
            report
                .lines
                .iter()
                .any(|l| l.contains("ccsd-env-lower-security is named")),
            "{:?}",
            report.lines
        );
        assert!(!dir.join("root").exists(), "the plan wrote nothing");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broker_endpoint_that_nothing_serves_is_refused_and_a_listening_one_passes() {
        let dir = scratch("db-broker");
        let endpoint = dir.join("ep");
        fs::create_dir_all(&endpoint).unwrap();
        let text = format!(
            "release: r1\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n    database: {{role: app_rw, name: app, endpoint: {}, socket: 6544}}\n",
            dir.join("root").display(),
            endpoint.display()
        );
        let spec = Spec::parse(&text).unwrap();
        let refused = refuse_database_credentials(&spec);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].contains("no CCSD Postgres broker listens at"),
            "{}",
            refused[0]
        );
        assert!(refused[0].contains(".s.PGSQL.6544"), "{}", refused[0]);
        // A plain file of that name is not a broker.
        fs::write(endpoint.join(".s.PGSQL.6544"), "x").unwrap();
        assert_eq!(refuse_database_credentials(&spec).len(), 1);
        fs::remove_file(endpoint.join(".s.PGSQL.6544")).unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(endpoint.join(".s.PGSQL.6544")).unwrap();
        assert_eq!(refuse_database_credentials(&spec), Vec::<String>::new());
        let _ = fs::remove_dir_all(dir);
    }

    // ---- one broker per role (melt-deploy-multiple-database-brokers) -------------------------------------------

    /// A service that writes as app_rw on the app database and as audit_w on the audit database.
    fn two_roles(app_ep: &str, audit_ep: &str) -> String {
        format!(
            "    databases:\n      - {{role: app_rw, name: superfield_app, endpoint: {app_ep}, socket: 6543}}\n      - {{role: audit_w, name: superfield_audit, endpoint: {audit_ep}, socket: 6543, env_prefix: AUDIT_}}\n"
        )
    }

    /// The keys under `prefix`, with the prefix taken off: what a workload hands `ConnectOptions::from_config`.
    fn under(env: &BTreeMap<String, String>, prefix: &str) -> melt_core::Config {
        melt_core::Config::from_pairs(env.iter().filter_map(|(k, v)| {
            k.strip_prefix(prefix)
                .filter(|k| melt_pg::CONFIG_KEYS.contains(k))
                .map(|k| (k.to_string(), v.clone()))
        }))
    }

    /// Criteria 1 to 3: each entry names its own broker endpoint, is mounted read-only at its own path, and sets its
    /// own keys under its `env_prefix`, which `ConnectOptions::from_config` reads with the prefix taken off. No key is
    /// a password. A `database` block is the one-entry case of `databases`: the same settings, mounts and
    /// fingerprint.
    #[test]
    fn a_databases_list_gives_each_role_its_own_broker_endpoint_and_its_own_prefixed_keys() {
        let w = one(&two_roles(&format!("{EP}/app"), &format!("{EP}/audit"))).unwrap();
        assert_eq!(w.databases.len(), 2);
        assert_eq!(w.databases[0].env_prefix, "");
        assert_eq!(w.databases[1].env_prefix, "AUDIT_");
        assert_eq!(w.env["MELT_DB_HOST"], format!("{EP}/app"));
        assert_eq!(w.env["MELT_DB_USER"], "app_rw");
        assert_eq!(w.env["AUDIT_MELT_DB_CREDENTIALS"], "ccsd-broker");
        assert_eq!(w.env["AUDIT_MELT_DB_HOST"], format!("{EP}/audit"));
        assert_eq!(w.env["AUDIT_MELT_DB_PORT"], "6543");
        assert_eq!(w.env["AUDIT_MELT_DB_USER"], "audit_w");
        assert_eq!(w.env["AUDIT_MELT_DB_NAME"], "superfield_audit");
        assert!(!w.env.keys().any(|k| k.contains("PASSWORD")), "{:?}", w.env);
        for (prefix, host, user, db) in [
            ("", "app", "app_rw", "superfield_app"),
            ("AUDIT_", "audit", "audit_w", "superfield_audit"),
        ] {
            let opts = melt_pg::ConnectOptions::from_config(&under(&w.env, prefix)).unwrap();
            assert_eq!(opts.host, format!("{EP}/{host}"));
            assert_eq!(opts.port, 6543);
            assert_eq!(opts.user, user);
            assert_eq!(opts.database, db);
            assert_eq!(opts.password.expose(), "");
        }
        let root = Path::new("/srv/melt-root");
        let got: Vec<(PathBuf, String, bool)> = w
            .mounts(root)
            .iter()
            .map(|m| (m.source.clone(), m.target.clone(), m.read_only))
            .collect();
        assert_eq!(
            got,
            vec![
                (format!("{EP}/app").into(), format!("{EP}/app"), true),
                (format!("{EP}/audit").into(), format!("{EP}/audit"), true),
            ]
        );
        // Two sockets in one directory: one mount, read-only.
        let shared_dir = one(&format!(
            "    databases:\n      - {{role: app_rw, name: superfield_app, endpoint: {EP}/s, socket: 6543}}\n      - {{role: audit_w, name: superfield_audit, endpoint: {EP}/s, socket: 6544, env_prefix: AUDIT_}}\n"
        ))
        .unwrap();
        let m = shared_dir.mounts(root);
        assert_eq!(m.len(), 1, "{m:?}");
        assert!(m[0].read_only);
        // The single block and a one-entry list are the same workload.
        let block = one(&format!(
            "    database: {{role: app_rw, name: superfield_app, endpoint: {EP}/app, socket: 6543}}\n"
        ))
        .unwrap();
        let list = one(&format!(
            "    databases:\n      - {{role: app_rw, name: superfield_app, endpoint: {EP}/app, socket: 6543}}\n"
        ))
        .unwrap();
        assert_eq!(block.databases, list.databases);
        assert_eq!(block.env, list.env);
        let none = BTreeMap::new();
        assert_eq!(block.fingerprint(&none), list.fingerprint(&none));
        // A second role redeploys the workload.
        assert_ne!(block.fingerprint(&none), w.fingerprint(&none));
        // The single block takes an env_prefix too.
        let prefixed = one(&format!(
            "    database: {{role: audit_w, name: superfield_audit, endpoint: {EP}/audit, socket: 6543, env_prefix: AUDIT_}}\n"
        ))
        .unwrap();
        assert_eq!(prefixed.env["AUDIT_MELT_DB_USER"], "audit_w");
        assert!(!prefixed.env.contains_key("MELT_DB_USER"));
    }

    #[test]
    fn a_databases_list_that_is_ambiguous_or_shares_a_broker_is_refused_by_name() {
        let entry = |role: &str, ep: &str, extra: &str| {
            format!("      - {{role: {role}, name: superfield_app, endpoint: {EP}/{ep}, socket: 6543{extra}}}\n")
        };
        let cases: Vec<(String, &str)> = vec![
            (
                format!(
                    "    database: {{role: app_rw, name: superfield_app, endpoint: {EP}/a, socket: 6543}}\n    databases:\n{}",
                    entry("audit_w", "b", ", env_prefix: AUDIT_")
                ),
                "name database or databases, not both",
            ),
            ("    databases: []\n".into(), "databases must be a list of one or more"),
            (
                format!("    databases: {{role: app_rw, name: app, endpoint: {EP}/a, socket: 6543}}\n"),
                "databases must be a list of one or more",
            ),
            (
                format!("    databases:\n{}{}", entry("app_rw", "a", ""), entry("audit_w", "b", "")),
                "two entries with no env_prefix",
            ),
            (
                format!(
                    "    databases:\n{}{}",
                    entry("app_rw", "a", ", env_prefix: X_"),
                    entry("audit_w", "b", ", env_prefix: X_")
                ),
                "names env_prefix X_ twice",
            ),
            (
                format!(
                    "    databases:\n{}{}",
                    entry("app_rw", "a", ""),
                    entry("audit_w", "a", ", env_prefix: AUDIT_")
                ),
                "names the database endpoint /srv/ccsd/pg/a/.s.PGSQL.6543 twice",
            ),
            (
                format!(
                    "    env: {{AUDIT_MELT_DB_HOST: /x}}\n    databases:\n{}{}",
                    entry("app_rw", "a", ""),
                    entry("audit_w", "b", ", env_prefix: AUDIT_")
                ),
                "AUDIT_MELT_DB_HOST is set by melt deploy",
            ),
            (
                format!("    databases:\n{}", entry("app_rw", "a", ", password_file: /x")),
                "unknown field password_file",
            ),
        ];
        for (text, want) in cases {
            let e = one(&text).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
        for bad in ["audit_", "AUDIT", "_AUDIT_", "1A_", "A-B_", "''"] {
            let e = one(&format!(
                "    databases:\n{}",
                entry("app_rw", "a", &format!(", env_prefix: {bad}"))
            ))
            .unwrap_err();
            assert!(e.contains("env_prefix"), "{bad}: {e}");
        }
        let long = format!("{}_", "A".repeat(32));
        let e = one(&format!(
            "    databases:\n{}",
            entry("app_rw", "a", &format!(", env_prefix: {long}"))
        ))
        .unwrap_err();
        assert!(e.contains("must be 1 to 32"), "{e}");
    }

    /// Criterion 2, defeat run: a second workload that names the endpoint of a service's second entry is refused by
    /// name, as for the single block. The native provider maps no list either.
    #[test]
    fn defeat_run_a_second_workload_naming_another_workloads_second_endpoint_is_refused_by_name() {
        let text = format!(
            "release: r1\nruntime:\n  root: /srv/melt-root\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n    database: {{role: audit_w, name: superfield_audit, endpoint: {EP}/x, socket: 6543}}\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n{}",
            two_roles(&format!("{EP}/app"), &format!("{EP}/x"))
        );
        let e = Spec::parse(&text).unwrap_err();
        assert!(
            e.contains("seed and web name the same database endpoint /srv/ccsd/pg/x/.s.PGSQL.6543"),
            "{e}"
        );
        // Positive control: the seed's own endpoint parses.
        let ok_text = text.replacen(&format!("{EP}/x,"), &format!("{EP}/seed,"), 1);
        let ok = Spec::parse(&ok_text).unwrap();
        assert_eq!(ok.services[0].databases.len(), 2);
        // On the native provider each broker entry needs its provider volume, and the refusal names the field.
        let native = Spec::parse(&ok_native_text(&ok_text)).unwrap();
        let e = crate::native_deploy::desired(&native).unwrap_err();
        assert!(
            e.iter()
                .any(|r| r.starts_with("services.web.database.volume:")),
            "{e:?}"
        );
    }

    /// Criterion 2, defeat run: a missing listener on the second endpoint is refused by name before any change, by
    /// the deploy's check and by the plan, which writes nothing. With both listening, nothing is refused.
    #[test]
    fn defeat_run_a_missing_listener_on_the_second_endpoint_is_refused_before_any_change() {
        let dir = scratch("db-two");
        let (app, audit) = (dir.join("app"), dir.join("audit"));
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&audit).unwrap();
        let text = format!(
            "release: r1\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n{}",
            dir.join("root").display(),
            two_roles(&app.display().to_string(), &audit.display().to_string())
        );
        let spec = Spec::parse(&text).unwrap();
        let _app = std::os::unix::net::UnixListener::bind(app.join(".s.PGSQL.6543")).unwrap();
        let refused = refuse_database_credentials(&spec);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].contains(&format!(
                "service web: no CCSD Postgres broker listens at {}",
                audit.join(".s.PGSQL.6543").display()
            )),
            "{}",
            refused[0]
        );
        assert!(refused[0].contains("for role audit_w"), "{}", refused[0]);
        let report = plan::legacy(&spec, Tier::Unprivileged, plan::Reach::ReadOnly).unwrap();
        assert_eq!(report.code, 2);
        assert!(
            report.lines.iter().any(|l| l.contains("for role audit_w")),
            "{:?}",
            report.lines
        );
        assert!(!dir.join("root").exists(), "the plan wrote nothing");
        let _audit = std::os::unix::net::UnixListener::bind(audit.join(".s.PGSQL.6543")).unwrap();
        assert_eq!(refuse_database_credentials(&spec), Vec::<String>::new());
        let _ = fs::remove_dir_all(dir);
    }

    /// Feature `melt-postgres-admin-password-via-ccsd`: the admin role's pg health check goes through its CCSD broker
    /// and names no password file, and an initdb job names the CCSD entry whose verifier it gets. Each wrong block
    /// is refused by name.
    #[test]
    fn the_admin_health_check_goes_through_its_broker_and_initdb_names_its_verifier() {
        let health = |h: &str| {
            format!("  - name: db\n    image: registry.example/db:1@{DIGEST}\n    health: {h}\n")
        };
        let w = Spec::parse(&spec_text(&health(&format!(
            "{{kind: pg, port: 6551, user: postgres, database: postgres, broker: {{endpoint: {EP}/admin, socket: 6552}}}}"
        ))))
        .unwrap()
        .services[1]
            .clone();
        let h = w.health.as_ref().unwrap();
        assert_eq!(
            h.probe,
            Probe::PostgresBroker {
                endpoint: PathBuf::from(format!("{EP}/admin")),
                socket: 6552,
                user: "postgres".into(),
                database: "postgres".into(),
            }
        );
        assert_eq!(h.password_secret, None, "no file is read");
        assert!(w.secrets.is_empty());
        // The server's own port stays open to it on the unprivileged tier: the probe does not dial it.
        let s = w.service_spec(Path::new("/srv/melt")).unwrap();
        assert_eq!(s.tcp_ports, vec![6551]);
        for (h, want) in [
            (format!("{{kind: pg, port: 1, broker: {{endpoint: {EP}, socket: 2}}, password_secret: pw}}"), "names broker or password_secret, not both"),
            ("{kind: pg, port: 1}".to_string(), "needs broker, the admin role's CCSD Postgres broker endpoint, or password_secret"),
            ("{kind: pg, port: 1, broker: {endpoint: srv/x, socket: 2}}".to_string(), "health broker endpoint must be the absolute directory"),
            (format!("{{kind: pg, port: 1, broker: {{endpoint: {EP}, socket: 0}}}}"), "health broker needs a socket number"),
            (format!("{{kind: pg, port: 1, broker: {{endpoint: {EP}}}}}"), "health broker needs a socket number"),
            (format!("{{kind: pg, port: 1, broker: {{endpoint: {EP}, socket: 2, password: x}}}}"), "unknown field password"),
            (format!("{{kind: pg, port: 1, broker: {{endpoint: /{}, socket: 2}}}}", "d".repeat(100)), "longer than 107 bytes"),
        ] {
            let e = Spec::parse(&spec_text(&health(&h))).unwrap_err();
            assert!(e.contains(want), "{h}: {e}");
        }
        let job = |extra: &str| {
            format!("release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: registry.example/db:1@{DIGEST}\n{extra}services:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    health: {{kind: http, port: 8080, path: /healthz}}\n")
        };
        let ok = Spec::parse(&job(
            "    scram_verifier: {ccsd_socket: /srv/ccsd/core.sock, path: /melt/db/postgres}\n",
        ))
        .unwrap();
        assert_eq!(
            ok.jobs[0].scram_verifier,
            Some(ScramVerifierSpec {
                ccsd_socket: PathBuf::from("/srv/ccsd/core.sock"),
                path: "/melt/db/postgres".into(),
                destination: None,
            })
        );
        let named = Spec::parse(&job(
            "    scram_verifier: {ccsd_socket: /srv/ccsd/core.sock, path: /melt/db/postgres, destination: 'db.internal:6543'}\n",
        ))
        .unwrap();
        assert_eq!(
            named.jobs[0]
                .scram_verifier
                .as_ref()
                .and_then(|v| v.destination.as_deref()),
            Some("db.internal:6543")
        );
        assert!(
            !ok.jobs[0].env.contains_key(SCRAM_VERIFIER_ENV),
            "the spec never holds it"
        );
        for (extra, want) in [
            ("    scram_verifier: {path: /melt/db/postgres}\n", "ccsd_socket is required"),
            ("    scram_verifier: {ccsd_socket: core.sock, path: /melt/db/postgres}\n", "ccsd_socket must be an absolute path"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: melt}\n", "scram_verifier path must be the CCSD path"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres, password: x}\n", "unknown field password"),
            ("    env: {MELT_PG_ADMIN_VERIFIER: x}\n", "MELT_PG_ADMIN_VERIFIER is set by melt deploy from CCSD"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres, destination: 127.0.0.1}\n", "scram_verifier destination must be HOST:PORT"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres, destination: ':6543'}\n", "scram_verifier destination must be HOST:PORT"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres, destination: 'db:70000'}\n", "scram_verifier destination must be HOST:PORT"),
            ("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres, destination: 6543}\n", "destination must be text"),
        ] {
            let e = Spec::parse(&job(extra)).unwrap_err();
            assert!(e.contains(want), "{extra}: {e}");
        }
        let e = one("    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres}\n")
            .unwrap_err();
        assert!(e.contains("scram_verifier is for jobs"), "{e}");
        // The native provider delivers it at activation (`native_deploy::bind_scram_verifier`). A native spec still
        // cannot name the variable, and a native service still cannot name `scram_verifier`.
        let native = Spec::parse(&ok_native_text(&job(
            "    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres}\n",
        )))
        .unwrap();
        assert!(native.jobs[0].scram_verifier.is_some());
        assert!(!native.jobs[0].env.contains_key(SCRAM_VERIFIER_ENV));
        let e = Spec::parse(&ok_native_text(&job(
            "    env: {MELT_PG_ADMIN_VERIFIER: x}\n",
        )))
        .unwrap_err();
        assert!(
            e.contains("MELT_PG_ADMIN_VERIFIER is set by melt deploy from CCSD"),
            "{e}"
        );
        let svc = ok_native_text(&job("")).replace(
            "    health: {kind: http, port: 8080, path: /healthz}\n",
            "    health: {kind: http, port: 8080, path: /healthz}\n    scram_verifier: {ccsd_socket: /srv/core.sock, path: /melt/db/postgres}\n",
        );
        let e = Spec::parse(&svc).unwrap_err();
        assert!(e.contains("scram_verifier is for jobs"), "{e}");
    }

    /// Before any change, a deploy refuses a broker health check that nothing serves and a verifier job whose CCSD
    /// socket is not there, by name. A snapshot of a database whose health check goes through the broker is refused:
    /// the dump through the broker is not built.
    #[test]
    fn a_missing_admin_broker_or_ccsd_socket_is_refused_before_any_change() {
        let dir = scratch("db-admin");
        let endpoint = dir.join("ep");
        fs::create_dir_all(&endpoint).unwrap();
        let sock = dir.join("core.sock");
        let text = format!(
            "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: registry.example/db:1@{DIGEST}\n    scram_verifier: {{ccsd_socket: {sock}, path: /melt/db/postgres}}\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    network: host\n    health: {{kind: pg, port: 6551, broker: {{endpoint: {ep}, socket: 6553}}}}\n",
            root = dir.join("root").display(),
            sock = sock.display(),
            ep = endpoint.display(),
        );
        let spec = Spec::parse(&text).unwrap();
        let refused = refuse_database_credentials(&spec);
        assert_eq!(refused.len(), 2, "{refused:?}");
        assert!(
            refused[0].starts_with("job initdb: scram_verifier: no CCSD socket at"),
            "{}",
            refused[0]
        );
        assert!(
            refused[1].starts_with("service db: health broker: no CCSD Postgres broker listens at"),
            "{}",
            refused[1]
        );
        let _core = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let _broker =
            std::os::unix::net::UnixListener::bind(endpoint.join(".s.PGSQL.6553")).unwrap();
        assert_eq!(refuse_database_credentials(&spec), Vec::<String>::new());
        let snap = text.replacen(
            "jobs:",
            "snapshot: {service: db, before: initdb, pg_bin: /usr/lib/postgresql/16/bin}\njobs:",
            1,
        );
        let e = Spec::parse(&snap).unwrap_err();
        assert!(
            e.contains("so the snapshot needs brokers: {maintenance, staging}"),
            "{e}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// Feature `melt-snapshot-through-ccsd-broker`: a database whose `pg` health check names `broker` is snapshot
    /// through the admin role's brokers, one per database, and `snapshot: brokers:` names the others. Every way a
    /// spec could widen a broker or fall back to a password is refused by name.
    #[test]
    fn a_brokered_snapshot_names_one_broker_per_database_and_every_other_shape_is_refused() {
        let dir = scratch("snap-brokers");
        let ep = |n: &str| dir.join(n);
        let brokers = format!(
            "brokers: {{maintenance: {{endpoint: {m}, socket: 6571}}, staging: {{endpoint: {s}, socket: 6572}}, scratch: {{endpoint: {v}, socket: 6573}}}}",
            m = ep("m").display(),
            s = ep("s").display(),
            v = ep("v").display(),
        );
        let text = |snap: &str, health: &str| {
            format!(
                "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: seed, pg_bin: /usr/lib/postgresql/16/bin{snap}}}\njobs:\n  - name: seed\n    image: db@{DIGEST}\n    after: db\nservices:\n  - name: db\n    image: db@{DIGEST}\n    secrets: {{pgpass: /srv/pgpass}}\n    health: {health}\n",
                root = dir.join("root").display(),
            )
        };
        let broker_health = format!(
            "{{kind: pg, port: 6570, user: postgres, database: app, broker: {{endpoint: {}, socket: 6570}}}}",
            ep("h").display()
        );
        let spec = Spec::parse(&text(&format!(", {brokers}"), &broker_health)).unwrap();
        let b = spec.snapshot.as_ref().unwrap().brokers.as_ref().unwrap();
        assert_eq!(b.maintenance.path(), ep("m").join(".s.PGSQL.6571"));
        assert_eq!(b.staging.path(), ep("s").join(".s.PGSQL.6572"));
        assert_eq!(
            b.scratch.as_ref().unwrap().path(),
            ep("v").join(".s.PGSQL.6573")
        );
        // A brokered database needs no host network: the tools reach it through the brokers' sockets.
        assert_ne!(spec.services[0].network, Network::Host);
        // The scratch broker is optional: only a backup's check needs it.
        let no_scratch = brokers.replace(
            &format!(
                ", scratch: {{endpoint: {}, socket: 6573}}",
                ep("v").display()
            ),
            "",
        );
        let s = Spec::parse(&text(&format!(", {no_scratch}"), &broker_health)).unwrap();
        assert!(s.snapshot.unwrap().brokers.unwrap().scratch.is_none());

        let refused = |snap: &str, health: &str| Spec::parse(&text(snap, health)).unwrap_err();
        let e = refused("", &broker_health);
        assert!(e.contains("so the snapshot needs brokers"), "{e}");
        let e = refused(
            &format!(", {}", brokers.replace("staging", "stage")),
            &broker_health,
        );
        assert!(e.contains("unknown field stage"), "{e}");
        let e = refused(
            &format!(
                ", brokers: {{maintenance: {{endpoint: {}, socket: 6571}}}}",
                ep("m").display()
            ),
            &broker_health,
        );
        assert!(
            e.contains(
                "brokers needs staging, the admin role's CCSD broker on the database melt_restore"
            ),
            "{e}"
        );
        // Two databases never share one broker: not two of the section, not one of it with the health check's.
        let pair = |m: (&str, u16), s: (&str, u16)| {
            format!(
                ", brokers: {{maintenance: {{endpoint: {}, socket: {}}}, staging: {{endpoint: {}, socket: {}}}}}",
                ep(m.0).display(),
                m.1,
                ep(s.0).display(),
                s.1
            )
        };
        let e = refused(&pair(("m", 6571), ("m", 6571)), &broker_health);
        assert!(e.contains("twice. A broker serves one database"), "{e}");
        assert!(Spec::parse(&text(&pair(("m", 6571), ("m", 6572)), &broker_health)).is_ok());
        let e = refused(&pair(("h", 6570), ("s", 6572)), &broker_health);
        assert!(e.contains("the pg health check's broker"), "{e}");
        let e = refused(
            &format!(", {}", brokers.replace("socket: 6571", "socket: 0")),
            &broker_health,
        );
        assert!(
            e.contains("snapshot: brokers maintenance needs a socket number"),
            "{e}"
        );
        let e = refused(
            &format!(
                ", {}",
                brokers.replace(&ep("m").display().to_string(), "rel")
            ),
            &broker_health,
        );
        assert!(
            e.contains("snapshot: brokers maintenance endpoint must be the absolute directory"),
            "{e}"
        );
        // Brokers with a password health check would mix the two paths, so they are refused, and so is the
        // password health check with no brokers: password_secret is refused by name either way.
        let pw = "{kind: pg, port: 6570, user: postgres, database: app, password_secret: pgpass}";
        let e = refused(&format!(", {brokers}"), pw);
        assert!(
            e.contains("snapshot: brokers needs service db's pg health check to name broker"),
            "{e}"
        );
        assert!(e.contains("snapshot: password_secret is refused"), "{e}");
        let e = refused("", pw);
        assert!(
            e.contains(
                "snapshot: password_secret is refused: service db's pg health check names it"
            ),
            "{e}"
        );

        // Before any change, a deploy refuses a snapshot broker nothing serves, by name.
        let refusals = refuse_database_credentials(&spec);
        let snap: Vec<&String> = refusals
            .iter()
            .filter(|r| r.starts_with("snapshot: brokers"))
            .collect();
        assert_eq!(snap.len(), 3, "{refusals:?}");
        assert!(
            snap[0]
                .starts_with("snapshot: brokers maintenance: no CCSD Postgres broker listens at"),
            "{}",
            snap[0]
        );
        let mut held = Vec::new();
        for (d, n) in [("h", 6570), ("m", 6571), ("s", 6572), ("v", 6573)] {
            fs::create_dir_all(ep(d)).unwrap();
            held.push(
                std::os::unix::net::UnixListener::bind(ep(d).join(format!(".s.PGSQL.{n}")))
                    .unwrap(),
            );
        }
        assert_eq!(refuse_database_credentials(&spec), Vec::<String>::new());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_node_registry_with_only_upstream_images_is_accepted() {
        let spec = |db: &str, web: &str| {
            let bounds =
                "    profile: native-service\n    limits: {cpu_millis: 500, disk_mb: 256}\n";
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop, registry: 'http://127.0.0.1:5005'}}\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: {db}@{DIGEST}\n    entrypoint: [/init]\n{bounds}services:\n  - name: web\n    image: {web}@{OTHER}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n{bounds}"
            )
        };
        let upstream = "registry-1.docker.io/library/postgres:16";
        let node = "127.0.0.1:5005/acme/web";
        for text in [spec(upstream, upstream), spec(upstream, node)] {
            let s = Spec::parse(&text).unwrap();
            assert_eq!(
                s.fastenv.unwrap().registry.as_deref(),
                Some("http://127.0.0.1:5005")
            );
        }
        // Nothing to import: every image already names the node registry and none has a layout.
        let e = Spec::parse(&spec("127.0.0.1:5005/library/postgres", node)).unwrap_err();
        assert!(
            e.starts_with("fastenv: registry is only used to import a layout or an upstream image"),
            "{e}"
        );
    }
}
