//! The CCSD stage of `melt dev` (feature `melt-dev-ccsd-setup`): `melt dev up`, `run` and `hold` set up the run's
//! CCSD from the spec, and their teardown removes it.
//!
//! Canonical docs: "Dev runs: `melt dev`" in `melt/docs/design/deploy.md`, ccsd ADR 0012 (a dev run applies only a
//! development policy) and ADR 0013 (the Postgres broker).
//!
//! A spec that names no CCSD socket gets nothing. Otherwise [`check`] makes every refusal before anything exists, and
//! [`setup`] starts `ccsd-seal-service` under `<root>/ccsd/seal` and `ccsd` on a new store under `<root>/ccsd`, sealed
//! by that service (ccsd ADR 0022: no software seal is left, feature `ccsd-software-seal-retired`), applies the policy [`policy_for`] derives from the
//! spec, imports a generated admin password over the daemon's socket, starts one admin broker per admin endpoint,
//! each with its session renewed, and hands `ccsd` its fastenv watcher token. The admin password is in no file,
//! argument or environment variable: it is made in memory, sent over the socket and zeroized.
//!
//! Each CCSD program the stage starts is the running `melt` program itself, as `melt cred --no-settings ROLE`
//! ([`melt_cred_role`]): `ccsd-seal-service` is the role `seal-service`, `ccsd` is `core`, `ccsd-ctl` is `ctl` and
//! `ccsd-pg-broker` is `pg-broker`. The stage looks for no program on `PATH`. A dev run's socket, store and seal are
//! under its root, so no `deploy/cred.yaml` of the project reaches it. The policy's canonical encoding stays in
//! `ccsd-ctl`'s code. [`CcsdGuard`] ends every process and removes `<root>/ccsd`, on drop too.
//!
//! With `--first-admin` the stage also imports the first administrator's password ([`FirstAdmin`]), which only the
//! caller's file holds, and the derived policy releases only its hash. With `--init-host` the guard starts the admin
//! brokers `melt init-host` reaches Postgres through ([`CcsdGuard::start_init_brokers`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastenv::socket_grant::WATCHER_OPS;
use fastenv::throwaway::ThrowawayServer;
use fastenv::watcher_token::IssueRequest;
use fastenv::wire_serve::CcsdConfig;
use melt_cred::ccsd::{judge_renewal, CcsdClient, CcsdError, RenewRefusal};
use melt_cred::policy::random_password;
use melt_data::init::default_roles;
use melt_runtime::Probe;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::cred::leading_words;
use crate::deploy::pg_session::{RENEW_EVERY, RENEW_TIMEOUT};
use crate::deploy::{DbCredentials, Spec, Workload};
#[cfg(not(test))]
use crate::dev_run::own_binary;
use crate::init_host::{
    AdminBrokers, BrokerEndpoint, CcsdTarget, Delivery, InitHost, DEFAULT_PROVIDER as PROVIDER,
};

/// The reserved provider identity of a password whose only release is its Argon2id hash (ccsd ADR 0012, "The
/// administrator's hash release").
const HASH_PROVIDER: &str = "ccsd-password-hash";
/// The longest first administrator password, as `ccsd-ctl vault import` takes at most.
const MAX_PASSWORD: usize = 4096;
/// An admin broker of the stage, and one of `melt init-host`'s, as its failures and lines name it.
const ADMIN_BROKER: &str = "admin broker";
const INIT_BROKER: &str = "init broker";
/// The admin role's own database, `melt init-host`'s default.
const ADMIN_DATABASE: &str = "postgres";
/// The socket number of each init broker. It names a file and opens no port, and the shortest one leaves a run's root
/// the most room in a unix address.
const INIT_BROKER_SOCKET: u16 = 1;
/// The line `ccsd-seal-service` prints with its public key, which core pins as `--seal-service-key`.
const SEAL_KEY_LINE: &str = "ccsd-seal-service: public key ";
/// How each of the two says it listens.
pub(crate) const SEAL_READY: &str = "ccsd-seal-service: listening on ";
pub(crate) const CCSD_READY: &str = "ccsd: listening on ";
/// The scope of every session and rule of the admin role.
const SCOPE: &str = "connect";
/// A database password is a Tier 1 vault entry (ccsd ADR 0008).
const TIER: u8 = 1;
/// A bound session lasts at most this long.
const SESSION_SECS: u64 = 60;
/// How long one call on the daemon's socket may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `ccsd` may take to listen, and a broker.
pub(crate) const START_WAIT: Duration = Duration::from_secs(60);
/// How long `ccsd` may take to adopt its watcher token.
const ADOPT_WAIT: Duration = Duration::from_secs(30);
/// How long the brokers may take to end after `SIGTERM`.
pub(crate) const BROKER_GRACE: Duration = Duration::from_secs(5);
/// How long `ccsd` may take to close its store after `SIGTERM`.
pub(crate) const CCSD_GRACE: Duration = Duration::from_secs(30);
/// How long a process may take to leave after `SIGKILL`.
pub(crate) const KILL_GRACE: Duration = Duration::from_secs(5);
pub(crate) const POLL: Duration = Duration::from_millis(50);
/// The line `ccsd` prints once it has closed its store.
const CLOSED_LINE: &str = "ccsd: store closed cleanly";

/// The fastenv watcher principal of the run's `ccsd`.
const WATCHER: &str = "ccsd";
/// The lifetime of the watcher token, the socket grant's longest, as the deploy token's.
const WATCHER_TOKEN_SECS: u64 = 3600;
/// What the run's server and its `ccsd` call each other. None is a secret.
const DOMAIN: &str = "melt-dev";
const AUDIENCE: &str = "fastenv-melt-dev";
const ISSUER_ID: &str = "6d656c742d6465762d636373642d3031";
const KEY_EPOCH: u64 = 1;

/// Why the stage did not stand.
#[derive(Debug)]
pub enum DevCcsdError {
    /// Refused by name before any process was started and before anything was written under `<root>/ccsd`.
    Refused(String),
    /// A part of the stage failed. What the stage had started is torn down.
    Failed { part: String, why: String },
}

impl fmt::Display for DevCcsdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DevCcsdError::Refused(why) => f.write_str(why),
            DevCcsdError::Failed { part, why } => write!(f, "{part}: {why}"),
        }
    }
}

fn refused(why: impl Into<String>) -> DevCcsdError {
    DevCcsdError::Refused(why.into())
}

fn failed(part: &str, why: impl fmt::Display) -> DevCcsdError {
    DevCcsdError::Failed {
        part: part.to_owned(),
        why: why.to_string(),
    }
}

/// One line on stderr, as every line of `melt dev`.
fn say(line: impl fmt::Display) {
    #[cfg(test)]
    tests::said(&line.to_string());
    crate::dev_run::say(line);
}

// ---- what the spec says --------------------------------------------------------------------------

fn workloads(spec: &Spec) -> impl Iterator<Item = &Workload> {
    spec.jobs.iter().chain(&spec.services)
}

/// Each `queue_api` private key the spec takes from CCSD: its field without the `_ccsd` suffix, and the daemon's
/// socket.
fn queue_keys(spec: &Spec) -> impl Iterator<Item = (&'static str, &Path)> {
    spec.queue_api.iter().flat_map(|q| {
        [("key", &q.key), ("worker_ca_key", &q.worker_ca_key)]
            .into_iter()
            .filter_map(|(name, source)| match source {
                crate::deploy::KeySource::Ccsd { socket, .. } => Some((name, socket.as_path())),
                crate::deploy::KeySource::File(_) => None,
            })
    })
}

/// Every CCSD daemon socket the spec names: each `scram_verifier`, each `pg_rotation` entry, each `ccsd_socket`
/// of a `database` entry, and `queue_api.ccsd_socket` when a queue API key comes from CCSD. [`check`] refuses one
/// outside the run's root, so no dev run reaches a host's CCSD, and then refuses such a key by name.
fn sockets(spec: &Spec) -> BTreeSet<&Path> {
    let verifiers = workloads(spec)
        .filter_map(|w| w.scram_verifier.as_ref())
        .map(|v| v.ccsd_socket.as_path());
    let rotations = spec.pg_rotation.iter().map(|d| d.ccsd_socket.as_path());
    let databases =
        workloads(spec)
            .flat_map(|w| &w.databases)
            .filter_map(|d| match &d.credentials {
                DbCredentials::EnvLowerSecurity { ccsd_socket, .. } => ccsd_socket.as_deref(),
                DbCredentials::Broker { .. } => None,
            });
    let queue = queue_keys(spec).map(|(_, socket)| socket);
    verifiers
        .chain(rotations)
        .chain(databases)
        .chain(queue)
        .collect()
}

/// The `(path, destination)` of the `scram_verifier` that names a destination: P and D of the policy.
fn verifier(spec: &Spec) -> Option<(&str, &str)> {
    workloads(spec)
        .filter_map(|w| w.scram_verifier.as_ref())
        .find_map(|v| Some((v.path.as_str(), v.destination.as_deref()?)))
}

/// Each service with a `pg` health check that names `broker`: the service, the endpoint, the socket number, the user
/// and the database.
fn health_brokers(spec: &Spec) -> impl Iterator<Item = (&Workload, &Path, u16, &str, &str)> {
    workloads(spec).filter_map(|w| match w.health.as_ref().map(|h| &h.probe) {
        Some(Probe::PostgresBroker {
            endpoint,
            socket,
            user,
            database,
        }) => Some((
            w,
            endpoint.as_path(),
            *socket,
            user.as_str(),
            database.as_str(),
        )),
        _ => None,
    })
}

/// A, the Postgres admin role: the user of a `pg` health check that names `broker`, else the `admin.role` of a
/// `pg_rotation` entry, else `postgres`.
fn admin_role(spec: &Spec) -> &str {
    health_brokers(spec)
        .map(|(_, _, _, user, _)| user)
        .chain(spec.pg_rotation.iter().map(|d| d.admin_role.as_str()))
        .next()
        .unwrap_or("postgres")
}

/// The policy a dev run applies, a `ccsd-ctl` policy authoring file, derived from what the spec states. `None` when
/// the spec names no CCSD socket. Every principal of a dev run is `uid`, its mode is always `development`, and no two
/// authorize rules overlap in their paths. A rule whose spec fact is absent is not emitted. `first_admin` is the CCSD
/// path of `--first-admin`, whose hash alone `uid` may have.
pub fn policy_for(
    spec: &Spec,
    store_id: &str,
    uid: u32,
    first_admin: Option<&str>,
) -> Option<Value> {
    if sockets(spec).is_empty() {
        return None;
    }
    let authorize = |id: String, uid: u32, paths: Vec<&str>, scope: &str, destination: &str| {
        json!({"id": id, "kind": "allow", "actions": ["authorize"], "uids": [uid], "paths": paths,
               "tiers": [TIER], "max_local_lifetime_secs": SESSION_SECS, "scopes": [scope],
               "destinations": [destination], "delivery_modes": ["ccsd-proxy"]})
    };
    let mut rules = Vec::new();
    if let Some((path, destination)) = verifier(spec) {
        rules.push(authorize(
            "melt-admin".into(),
            uid,
            vec![path],
            SCOPE,
            destination,
        ));
        rules.push(json!({"id": "melt-db-bootstrap", "kind": "allow", "actions": ["release"], "uids": [uid],
                          "paths": [path], "tiers": [TIER], "delivery_modes": ["scram-verifier"]}));
        let admin = admin_role(spec);
        let roles: BTreeSet<String> = workloads(spec)
            .flat_map(|w| &w.databases)
            .filter(|d| matches!(d.credentials, DbCredentials::Broker { .. }))
            .filter(|d| d.role != admin && spec.pg_rotation.iter().all(|r| r.role != d.role))
            .map(|d| format!("/melt/db/{}", d.role))
            .collect();
        if !roles.is_empty() {
            let paths = roles.iter().map(String::as_str).collect();
            rules.push(authorize("melt-db".into(), uid, paths, SCOPE, destination));
        }
    }
    for d in &spec.pg_rotation {
        rules.push(authorize(
            format!("melt-rotation-{}", d.role),
            d.owner_uid,
            vec![&d.path, &d.admin_path],
            &d.scope,
            &d.upstream,
        ));
        rules.push(
            json!({"id": format!("melt-rotate-{}", d.role), "kind": "allow", "actions": ["rotate"],
                          "uids": [uid], "paths": [d.path], "tiers": [TIER]}),
        );
    }
    if let Some(path) = first_admin {
        rules.push(
            json!({"id": "melt-first-admin", "kind": "allow", "actions": ["release"], "uids": [uid],
                          "paths": [path], "tiers": [TIER], "delivery_modes": ["argon2id-hash"]}),
        );
    }
    Some(
        json!({"mode": "development", "store_id": store_id, "policy_epoch": 1, "roster_epoch": 1,
               "rules": rules}),
    )
}

// ---- the refusals --------------------------------------------------------------------------------

/// One admin broker the stage starts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdminEndpoint {
    endpoint: PathBuf,
    socket: u16,
    database: String,
}

impl AdminEndpoint {
    fn path(&self) -> PathBuf {
        self.endpoint.join(format!(".s.PGSQL.{}", self.socket))
    }
}

/// The admin brokers of `melt init-host` under `dir`, `<root>/ccsd`: one at `<dir>/init/<database>` for each database
/// it touches, the admin's own and those of the three default roles.
fn init_endpoints(dir: &Path) -> Vec<AdminEndpoint> {
    let roles = default_roles();
    std::iter::once(ADMIN_DATABASE)
        .chain(roles.iter().map(|r| &*r.database))
        .map(|database| AdminEndpoint {
            endpoint: dir.join("init").join(database),
            socket: INIT_BROKER_SOCKET,
            database: database.to_owned(),
        })
        .collect()
}

/// The sockets the init brokers of a run in `root` bind, for the refusal of a root too long for them.
pub fn init_sockets(root: &Path) -> Vec<PathBuf> {
    let endpoints = init_endpoints(&root.join("ccsd"));
    endpoints.iter().map(AdminEndpoint::path).collect()
}

/// One admin broker per distinct admin endpoint: each `pg` health check `broker`, each `pg_rotation` `admin`
/// endpoint, and each broker `database` entry whose role is the admin role.
fn admin_endpoints(spec: &Spec) -> Result<Vec<AdminEndpoint>, String> {
    let admin = admin_role(spec);
    let health =
        health_brokers(spec).map(|(_, endpoint, socket, _, database)| (endpoint, socket, database));
    let rotations = spec.pg_rotation.iter().map(|d| {
        let broker = &d.admin_broker;
        (
            broker.endpoint.as_path(),
            broker.socket,
            d.database.as_str(),
        )
    });
    let entries = workloads(spec)
        .flat_map(|w| &w.databases)
        .filter(|d| d.role == admin)
        .filter_map(|d| match &d.credentials {
            DbCredentials::Broker {
                endpoint, socket, ..
            } => Some((endpoint.as_path(), *socket, d.name.as_str())),
            DbCredentials::EnvLowerSecurity { .. } => None,
        });
    let mut found: Vec<AdminEndpoint> = Vec::new();
    for (endpoint, socket, database) in health.chain(rotations).chain(entries) {
        let next = AdminEndpoint {
            endpoint: endpoint.components().collect(),
            socket,
            database: database.to_owned(),
        };
        match found.iter().find(|e| e.path() == next.path()) {
            None => found.push(next),
            Some(first) if first.database == next.database => {}
            Some(first) => {
                return Err(format!(
                    "ccsd: the admin endpoint {} is named for the databases {} and {}, and a broker serves one",
                    next.path().display(),
                    first.database,
                    next.database
                ))
            }
        }
    }
    Ok(found)
}

/// Whether `path` names something below `root`: it starts with it, holds no `..`, and no symlink on the way leads
/// elsewhere.
fn below(root: &Path, path: &Path) -> bool {
    let path: PathBuf = path.components().collect();
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    if rest.as_os_str().is_empty() || rest.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let mut at = root.to_path_buf();
    rest.components().all(|part| {
        at.push(part);
        !fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// The `--ccsd-policy` file's text, refused unless its `mode` is absent or `development`.
fn read_policy(file: &Path) -> Result<String, DevCcsdError> {
    let at = |why: &dyn fmt::Display| refused(format!("ccsd policy: {}: {why}", file.display()));
    let text = fs::read_to_string(file).map_err(|e| at(&e))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| at(&e))?;
    if !doc.is_object() {
        return Err(at(&"not a policy file"));
    }
    match doc.get("mode") {
        None => Ok(text),
        Some(mode) if mode == "development" => Ok(text),
        Some(mode) => {
            let mode = mode
                .as_str()
                .map_or_else(|| mode.to_string(), str::to_owned);
            Err(refused(format!(
                "ccsd policy: mode \"{mode}\" is refused; a dev run applies only a development policy (ccsd ADR 0012)"
            )))
        }
    }
}

/// What a checked spec asks of the stage.
pub struct Checked {
    root: PathBuf,
    socket: PathBuf,
    /// P, the CCSD path of the admin password.
    path: String,
    /// D, the database server every admin broker connects to.
    destination: String,
    admin: String,
    brokers: Vec<AdminEndpoint>,
    /// The image digest every admin session is bound to.
    digest: [u8; 32],
    rotation: bool,
    /// The `--ccsd-policy` file's text.
    policy: Option<String>,
}

/// Every refusal of the stage, in order, before anything is started or written. `None` when the spec names no CCSD
/// socket: the stage then starts nothing. `root` is the run's runtime root, absolute.
pub fn check(
    spec: &Spec,
    root: &Path,
    policy_file: Option<&Path>,
) -> Result<Option<Checked>, DevCcsdError> {
    let policy = policy_file.map(read_policy).transpose()?;
    // A dev run stores no CCSD secret, and its scheduler would ask whatever answers the secret's socket, a host
    // CCSD included. Refused here, before the return a spec with no other CCSD socket takes.
    if let Some((service, secret)) = spec.services.iter().find_map(|w| {
        let ccsd = w.secrets.iter().find(|(_, s)| s.host_file().is_none());
        ccsd.map(|(secret, _)| (&w.name, secret))
    }) {
        return Err(refused(format!(
            "ccsd: services.{service}.secrets.{secret}: a CCSD secret is refused in a dev run, which stores none. Name a host file in the dev spec"
        )));
    }
    let sockets = sockets(spec);
    if sockets.is_empty() {
        return Ok(None);
    }
    let root: PathBuf = root.components().collect();
    let runtime: PathBuf = spec.root.components().collect();
    if runtime != root && !below(&root, &runtime) {
        return Err(refused(format!(
            "ccsd: the spec's runtime root {} is not under the dev run's root {}",
            spec.root.display(),
            root.display()
        )));
    }
    if let Some(outside) = sockets.iter().find(|s| !below(&root, s)) {
        return Err(refused(format!(
            "ccsd: the CCSD socket {} is not under the dev run's root {}",
            outside.display(),
            root.display()
        )));
    }
    if let Some((key, _)) = queue_keys(spec).next() {
        return Err(refused(format!(
            "ccsd: queue_api.{key}_ccsd is refused in a dev run, whose new CCSD store holds no queue API key: name {key}_file"
        )));
    }
    let mut each = sockets.iter();
    let (Some(socket), None) = (each.next(), each.next()) else {
        let named: Vec<String> = sockets.iter().map(|s| s.display().to_string()).collect();
        return Err(refused(format!(
            "ccsd: the spec names more than one CCSD socket: {}",
            named.join(", ")
        )));
    };
    let socket: PathBuf = socket.components().collect();
    let Some((path, destination)) = verifier(spec) else {
        return Err(refused(
            "ccsd: the spec names a CCSD socket, but no job has scram_verifier with a destination",
        ));
    };
    if let Some(other) = workloads(spec).find(|w| {
        w.scram_verifier
            .as_ref()
            .is_some_and(|v| v.path != path || v.destination.as_deref() != Some(destination))
    }) {
        return Err(refused(format!(
            "ccsd: job {}: its scram_verifier does not name the path {path} and the destination {destination} of the others, and a dev run imports one admin password",
            other.name
        )));
    }
    if let Some(d) = spec.pg_rotation.iter().find(|d| d.upstream != destination) {
        return Err(refused(format!(
            "ccsd: pg_rotation {}: upstream {} differs from the scram_verifier destination {destination}",
            d.role, d.upstream
        )));
    }
    if let Some(w) = workloads(spec).find(|w| {
        w.databases
            .iter()
            .any(|d| matches!(d.credentials, DbCredentials::EnvLowerSecurity { .. }))
    }) {
        return Err(refused(format!(
            "ccsd: {}: database credentials {} is refused in a dev run",
            w.name,
            melt_pg::CredentialMode::ENVIRONMENT
        )));
    }
    let roles: BTreeSet<&str> = health_brokers(spec)
        .map(|(_, _, _, user, _)| user)
        .chain(spec.pg_rotation.iter().map(|d| d.admin_role.as_str()))
        .collect();
    if roles.len() > 1 {
        return Err(refused(format!(
            "ccsd: the admin role is not one name: a pg health check's broker user and a pg_rotation admin.role name {}",
            roles.into_iter().collect::<Vec<_>>().join(" and ")
        )));
    }
    let brokers = admin_endpoints(spec).map_err(refused)?;
    // The run removes its root, so a broker it starts listens nowhere else.
    if let Some(b) = brokers.iter().find(|b| !below(&root, &b.endpoint)) {
        return Err(refused(format!(
            "ccsd: the admin broker endpoint {} is not under the dev run's root {}",
            b.endpoint.display(),
            root.display()
        )));
    }
    let store = root.join("ccsd").join("store");
    if fs::symlink_metadata(&store).is_ok() {
        return Err(refused(format!(
            "ccsd: {} exists already, and a dev run makes a new store",
            store.display()
        )));
    }
    if UnixStream::connect(&socket).is_ok() {
        return Err(refused(format!(
            "ccsd: another process already answers on the CCSD socket {}",
            socket.display()
        )));
    }
    // The digest of the service that has the pg health check, else of the first scram_verifier job.
    let image = health_brokers(spec)
        .map(|(w, ..)| w)
        .chain(workloads(spec).filter(|w| w.scram_verifier.is_some()))
        .next()
        .map_or("", |w| w.image.as_str());
    let digest = image_digest(image)
        .ok_or_else(|| refused(format!("ccsd: the image {image:?} has no sha256 digest")))?;
    Ok(Some(Checked {
        path: path.to_owned(),
        destination: destination.to_owned(),
        admin: admin_role(spec).to_owned(),
        rotation: !spec.pg_rotation.is_empty(),
        root,
        socket,
        brokers,
        digest,
        policy,
    }))
}

/// The 32 bytes of an image reference's `@sha256:<hex>`.
fn image_digest(image: &str) -> Option<[u8; 32]> {
    let text = image.split_once("@sha256:")?.1;
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut digest = [0u8; 32];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(digest)
}

// ---- the first administrator ---------------------------------------------------------------------

/// The first administrator's password of `--first-admin <ccsd-path>=<file>`: the first line of the file, read once,
/// held until the stage imports it, and zeroized when dropped. No argument, environment variable, line, error or file
/// under the run's root holds it.
pub struct FirstAdmin {
    path: String,
    password: Zeroizing<Vec<u8>>,
}

impl FirstAdmin {
    /// Read `arg`. Each refusal names what is wrong and never the password.
    pub fn read(arg: &str) -> Result<FirstAdmin, DevCcsdError> {
        let Some((path, file)) = arg.split_once('=') else {
            return Err(refused(
                "ccsd: --first-admin takes <ccsd-path>=<file>, and its value holds no `=`",
            ));
        };
        if !path.starts_with('/') {
            return Err(refused(
                "ccsd: --first-admin: the CCSD path before `=` is not absolute",
            ));
        }
        let unread = |why: &dyn fmt::Display| {
            refused(format!("ccsd: --first-admin: cannot read {file}: {why}"))
        };
        // A pipe or a device could block or never end.
        if !fs::metadata(file).map_err(|e| unread(&e))?.is_file() {
            return Err(unread(&"not a regular file"));
        }
        let mut open = fs::File::open(file).map_err(|e| unread(&e))?;
        // Read straight into a buffer that is zeroized and never grows, so no copy stays behind. It has room for the
        // longest password and its line ending.
        let mut password = Zeroizing::new(vec![0u8; MAX_PASSWORD + 2]);
        let mut held = 0;
        while held < password.len() && !password[..held].contains(&b'\n') {
            match open.read(&mut password[held..]) {
                Ok(0) => break,
                Ok(n) => held += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(unread(&e)),
            }
        }
        let newline = password[..held].iter().position(|b| *b == b'\n');
        let mut end = newline.unwrap_or(held);
        if password[..end].last() == Some(&b'\r') {
            end -= 1;
        }
        let line = |why: &str| {
            refused(format!(
                "ccsd: --first-admin: the first line of {file} {why}"
            ))
        };
        if end == 0 {
            return Err(line("is empty"));
        }
        if end > MAX_PASSWORD {
            return Err(line(&format!("is longer than {MAX_PASSWORD} bytes")));
        }
        password.truncate(end);
        Ok(FirstAdmin {
            path: path.to_owned(),
            password,
        })
    }
}

// ---- the stage -----------------------------------------------------------------------------------

/// Before the server of a run with CCSD starts: make `<root>/ccsd` and `ccsd`'s receipt key in it, and return the
/// `ccsd` record the server enrolls, with the key's public half and the watcher principal.
pub fn receipt_issuer(root: &Path) -> Result<CcsdConfig, DevCcsdError> {
    let part = |why: String| failed("watcher token", why);
    let dir = root.join("ccsd");
    make_dir(&dir).map_err(part)?;
    let key = dir.join("receipt.key");
    let out = ctl(&["receipt-key".as_ref(), "create".as_ref(), key.as_os_str()]).map_err(part)?;
    let public_key = out
        .split_whitespace()
        .skip_while(|word| *word != "public_key")
        .nth(1)
        .ok_or_else(|| part(format!("ccsd-ctl printed no public key: {out}")))?
        .to_owned();
    Ok(CcsdConfig {
        issuer_id: ISSUER_ID.into(),
        key_epoch: KEY_EPOCH,
        audience: AUDIENCE.into(),
        domain: DOMAIN.into(),
        public_key,
        policy_epoch: 1,
        slots: Vec::new(),
        resources: Vec::new(),
        prepare_ttl_ms: 60_000,
        watchers: vec![WATCHER.into()],
    })
}

/// Set up the run's CCSD from `spec` under `root`, for the UID `uid`, which is the operator, the broker UID and every
/// session principal of the run. `fastenv` is the run's server, which enrolled the record [`receipt_issuer`] returned,
/// or `None` for a CCSD that watches no server. `None` back when the spec names no CCSD socket.
pub fn setup(
    spec: &Spec,
    root: &Path,
    uid: u32,
    fastenv: Option<&ThrowawayServer>,
) -> Result<Option<CcsdGuard>, DevCcsdError> {
    setup_with(spec, root, uid, fastenv, None, None)
}

/// [`setup`], applying the policy file `policy_file` (`--ccsd-policy`) in place of [`policy_for`]'s, with its
/// `"STORE_ID"` replaced, and importing the first administrator's password `first_admin` (`--first-admin`). A policy
/// file is applied as given: it gets no rule for that password.
pub fn setup_with(
    spec: &Spec,
    root: &Path,
    uid: u32,
    fastenv: Option<&ThrowawayServer>,
    policy_file: Option<&Path>,
    first_admin: Option<FirstAdmin>,
) -> Result<Option<CcsdGuard>, DevCcsdError> {
    let Some(checked) = check(spec, root, policy_file)? else {
        return Ok(None);
    };
    let checked = Arc::new(checked);
    let dir = checked.root.join("ccsd");
    // From here a failure drops the guard, which tears the stage down.
    let mut guard = CcsdGuard {
        log: dir.join("ccsd.log"),
        socket: checked.socket.clone(),
        dir,
        ccsd: None,
        seal: None,
        brokers: Vec::new(),
        down: false,
        checked: Arc::clone(&checked),
        uid,
    };
    let store_id = guard.start_ccsd(&checked, uid, fastenv)?;
    let first_path = first_admin.as_ref().map(|f| f.path.as_str());
    let policy = match &checked.policy {
        Some(text) => text.replace("\"STORE_ID\"", &format!("\"{store_id}\"")),
        None => policy_for(spec, &store_id, uid, first_path)
            .map(|p| p.to_string())
            .ok_or_else(|| failed("policy apply", "the spec names no CCSD socket"))?,
    };
    guard.apply_policy(&policy)?;
    guard.import_password(&checked, uid)?;
    if let Some(first) = first_admin {
        guard.import_first_admin(first, uid)?;
    }
    for broker in &checked.brokers {
        guard.start_broker(&checked, ADMIN_BROKER, broker, uid)?;
    }
    if let Some(server) = fastenv {
        guard.watch(server)?;
    }
    say(format_args!("ccsd ready store_id={store_id}"));
    Ok(Some(guard))
}

/// One admin broker and the renewal of its session.
struct Broker {
    child: Child,
    socket: PathBuf,
    /// [`ADMIN_BROKER`] or [`INIT_BROKER`].
    what: &'static str,
    renewer: Option<Renewer>,
}

/// The run's CCSD: the daemon, its admin brokers and `<root>/ccsd`. Dropping it tears it down.
pub struct CcsdGuard {
    dir: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    ccsd: Option<Child>,
    /// The run's `ccsd-seal-service`, which holds the store's KEK under `<root>/ccsd/seal`.
    seal: Option<Child>,
    /// In the order they started.
    brokers: Vec<Broker>,
    down: bool,
    /// What the stage was set up from, for the brokers of `melt init-host`.
    checked: Arc<Checked>,
    uid: u32,
}

impl CcsdGuard {
    /// Start `ccsd-seal-service` under `<root>/ccsd/seal`, with its socket at `<root>/ccsd/seal.sock`, and return the
    /// flags that make `ccsd` keep no KEK and ask it, pinned to `uid` and the service's public key.
    fn start_seal(&mut self, uid: u32) -> Result<Vec<OsString>, DevCcsdError> {
        let part = |why: String| failed("ccsd-seal-service start", why);
        let (dir, socket, log) = (
            self.dir.join("seal"),
            self.dir.join("seal.sock"),
            self.dir.join("seal.log"),
        );
        let args = [
            OsStr::new("--dir"),
            dir.as_os_str(),
            OsStr::new("--socket"),
            socket.as_os_str(),
        ];
        let child = melt_cred_role("seal-service")
            .and_then(|melt| daemon(melt, &args, &log, Some(libc::SIGTERM)))
            .map_err(part)?;
        say(format_args!(
            "started ccsd-seal-service (pid {})",
            child.id()
        ));
        let child = self.seal.insert(child);
        let text = wait_line(child, &log, SEAL_READY, START_WAIT).map_err(part)?;
        let key = printed_seal_key(&text)
            .ok_or_else(|| part(format!("it printed no public key: {}", tail(&log))))?;
        Ok(vec![
            "--seal-service".into(),
            socket.into(),
            "--seal-service-uid".into(),
            uid.to_string().into(),
            "--seal-service-key".into(),
            key.into(),
        ])
    }

    /// Start `ccsd` on a new store, sealed by the run's `ccsd-seal-service`, and return the store's id.
    fn start_ccsd(
        &mut self,
        c: &Checked,
        uid: u32,
        fastenv: Option<&ThrowawayServer>,
    ) -> Result<String, DevCcsdError> {
        let part = |why: String| failed("ccsd start", why);
        make_dir(&self.dir).map_err(part)?;
        if let Some(parent) = self.socket.parent() {
            make_dir(parent).map_err(part)?;
        }
        // No software seal is left (ccsd ADR 0022, feature `ccsd-software-seal-retired`): the store is thrown away at
        // teardown, and its KEK lives in the run's own seal service.
        let seal = self.start_seal(uid)?;
        let uid_text = uid.to_string();
        let broker = format!("{uid}={PROVIDER}");
        let store = self.dir.join("store");
        let mut args: Vec<&OsStr> = vec![
            "--socket".as_ref(),
            self.socket.as_os_str(),
            "--allow-uid".as_ref(),
            uid_text.as_ref(),
            "--store".as_ref(),
            store.as_os_str(),
            "--create-store".as_ref(),
            "--admin".as_ref(),
            uid_text.as_ref(),
            "--pg-broker".as_ref(),
            broker.as_ref(),
        ];
        args.extend(seal.iter().map(OsString::as_os_str));
        if c.rotation {
            args.extend(["--rotation-provider", PROVIDER].map(OsStr::new));
        }
        let enrollment = self.dir.join("fastenv.json");
        if let Some(server) = fastenv {
            // The token is issued to `ccsd`'s own process, so it exists only once `ccsd` runs.
            let token = self.dir.join("fastenv.token");
            write_private(&token, "pending\n").map_err(part)?;
            let file = json!({
                "socket": server.socket(), "peer_uid": uid, "token_file": token,
                "receipt_key_file": self.dir.join("receipt.key"), "domain": DOMAIN, "audience": AUDIENCE,
                "issuer_id": ISSUER_ID, "key_epoch": KEY_EPOCH,
            });
            write_private(&enrollment, &file.to_string()).map_err(part)?;
            args.extend([OsStr::new("--fastenv"), enrollment.as_os_str()]);
        }
        let child = melt_cred_role("core")
            .and_then(|melt| daemon(melt, &args, &self.log, Some(libc::SIGTERM)))
            .map_err(part)?;
        say(format_args!("started ccsd (pid {})", child.id()));
        let child = self.ccsd.insert(child);
        let log = wait_line(child, &self.log, CCSD_READY, START_WAIT).map_err(part)?;
        let id = printed_store_id(&log)
            .ok_or_else(|| part(format!("ccsd printed no store id: {}", tail(&self.log))))?;
        Ok(id.to_owned())
    }

    /// Write the policy, which holds no secret, and apply it with `ccsd-ctl`'s code.
    fn apply_policy(&self, policy: &str) -> Result<(), DevCcsdError> {
        let part = |why: String| failed("policy apply", why);
        let file = self.dir.join("policy.json");
        write_private(&file, policy).map_err(part)?;
        let args = [
            OsStr::new("--socket"),
            self.socket.as_os_str(),
            OsStr::new("policy"),
            OsStr::new("apply"),
            file.as_os_str(),
        ];
        let out = ctl(&args).map_err(part)?;
        let applied = out
            .lines()
            .find(|l| l.starts_with("applied policy epoch 1,"))
            .ok_or_else(|| part(format!("ccsd-ctl did not apply policy epoch 1: {out}")))?;
        say(applied);
        Ok(())
    }

    /// Make the admin password in memory and import it over the daemon's socket. Nothing else ever holds it.
    fn import_password(&self, c: &Checked, uid: u32) -> Result<(), DevCcsdError> {
        let part = |why: String| failed("vault import", why);
        let password = Zeroizing::new(random_password().map_err(part)?);
        #[cfg(test)]
        tests::password_made(&c.root, password.as_bytes());
        let connect =
            || CcsdClient::connect(&self.socket, CALL_TIMEOUT).map_err(|e| part(e.to_string()));
        let mut client = connect()?;
        match client.vault_init() {
            Ok(()) => {}
            // The client drops its connection after a refusal, so the import goes on a new one.
            Err(e) if e.is_vault_exists() => client = connect()?,
            Err(e) => return Err(part(format!("vault init: {e}"))),
        }
        client
            .vault_import(uid, &c.path, TIER, PROVIDER, password.as_bytes())
            .map_err(|e| part(format!("{}: {e}", c.path)))?;
        say(format_args!("imported the admin password to {}", c.path));
        Ok(())
    }

    /// Import the first administrator's password over the daemon's socket, on a new connection, for `uid`, under the
    /// provider whose only release is its hash. `first` is dropped, and so zeroized, on return.
    fn import_first_admin(&self, first: FirstAdmin, uid: u32) -> Result<(), DevCcsdError> {
        let part = |why: String| failed("first admin import", why);
        #[cfg(test)]
        tests::first_admin_held(&self.checked.root, &first.password);
        CcsdClient::connect(&self.socket, CALL_TIMEOUT)
            .and_then(|mut client| {
                client.vault_import(uid, &first.path, TIER, HASH_PROVIDER, &first.password)
            })
            .map_err(|e| part(format!("{}: {e}", first.path)))?;
        say(format_args!(
            "imported the first administrator's password to {}",
            first.path
        ));
        Ok(())
    }

    /// Start one admin broker for each database `melt init-host` touches, under `<root>/ccsd/init/<database>`, each
    /// with a session bound as the stage binds its admin sessions. Returns how [`crate::init_host::run`] reaches
    /// Postgres through them and CCSD, to make the three default roles and write its key file under `out`.
    /// [`CcsdGuard::stop_init_brokers`] ends them.
    pub fn start_init_brokers(&mut self, out: &Path) -> Result<InitHost, DevCcsdError> {
        let c = Arc::clone(&self.checked);
        let mut brokers = BTreeMap::new();
        for at in init_endpoints(&self.dir) {
            self.start_broker(&c, INIT_BROKER, &at, self.uid)?;
            let broker = BrokerEndpoint {
                endpoint: at.endpoint,
                socket: at.socket,
            };
            brokers.insert(at.database, broker);
        }
        Ok(InitHost {
            admin: AdminBrokers {
                user: c.admin.clone(),
                database: ADMIN_DATABASE.into(),
                brokers,
                timeout: CALL_TIMEOUT,
            },
            out_dir: out.to_path_buf(),
            epoch: 1,
            ccsd: CcsdTarget {
                socket: self.socket.clone(),
                owner_uid: self.uid,
                delivery: Delivery::Broker {
                    provider: PROVIDER.into(),
                },
                timeout: CALL_TIMEOUT,
            },
            roles: None,
            previous_keys: None,
            // melt dev keeps the file form.
            kms_target: None,
            recover_failed_generate: false,
            generated_phrase: true,
        })
    }

    /// Stop the brokers [`CcsdGuard::start_init_brokers`] started. One that stays alive is the error, and the teardown
    /// tries it again.
    pub fn stop_init_brokers(&mut self) -> Result<(), DevCcsdError> {
        let Some(first) = self.brokers.iter().position(|b| b.what == INIT_BROKER) else {
            return Ok(());
        };
        if let Some(what) = self.stop_brokers(first).first() {
            return Err(failed(INIT_BROKER, format!("{what} is still alive")));
        }
        self.brokers.truncate(first);
        Ok(())
    }

    /// Bind a session for the operator, start the admin role's broker on `at` under it, and renew the session.
    fn start_broker(
        &mut self,
        c: &Checked,
        what: &'static str,
        at: &AdminEndpoint,
        uid: u32,
    ) -> Result<(), DevCcsdError> {
        let socket = at.path();
        let name = format!("{what} {}", socket.display());
        let part = |why: String| failed(&name, why);
        let mut incarnation = [0u8; 16];
        getrandom::fill(&mut incarnation).map_err(|e| part(format!("no randomness: {e}")))?;
        let mut service = [0u8; 16];
        service.copy_from_slice(&Sha256::digest(name.as_bytes())[..16]);
        let session = CcsdClient::connect(&self.socket, CALL_TIMEOUT)
            .and_then(|mut client| {
                client.operator_session_bind(
                    uid,
                    service,
                    incarnation,
                    c.digest,
                    &c.path,
                    TIER,
                    SESSION_SECS,
                    &[SCOPE.to_owned()],
                    &c.destination,
                )
            })
            .map_err(|e| part(format!("the session bind: {e}")))?;
        let bound = Instant::now();
        make_dir(&at.endpoint).map_err(part)?;
        let values = [
            uid.to_string(),
            hex(&session),
            hex(&incarnation),
            at.socket.to_string(),
        ];
        let [uid_text, session_text, incarnation_text, number] = &values;
        let args: [&OsStr; 22] = [
            "--core-socket".as_ref(),
            self.socket.as_os_str(),
            "--broker-uid".as_ref(),
            uid_text.as_ref(),
            "--session-id".as_ref(),
            session_text.as_ref(),
            "--incarnation-id".as_ref(),
            incarnation_text.as_ref(),
            "--socket-dir".as_ref(),
            at.endpoint.as_os_str(),
            "--socket-number".as_ref(),
            number.as_ref(),
            "--upstream".as_ref(),
            c.destination.as_ref(),
            "--path".as_ref(),
            c.path.as_ref(),
            "--database".as_ref(),
            at.database.as_ref(),
            "--role".as_ref(),
            c.admin.as_ref(),
            "--scope".as_ref(),
            SCOPE.as_ref(),
        ];
        let log = self.dir.join(format!(
            "{}-{}.log",
            what.replace(' ', "-"),
            self.brokers.len() + 1
        ));
        let child = melt_cred_role("pg-broker")
            .and_then(|melt| daemon(melt, &args, &log, Some(libc::SIGTERM)))
            .map_err(part)?;
        let pid = child.id();
        self.brokers.push(Broker {
            child,
            socket: socket.clone(),
            what,
            renewer: None,
        });
        let broker = self.brokers.last_mut().ok_or_else(|| part("lost".into()))?;
        wait_line(
            &mut broker.child,
            &log,
            "ccsd-pg-broker: listening on ",
            START_WAIT,
        )
        .map_err(part)?;
        broker.renewer = Some(Renewer::start(Renewal {
            socket: self.socket.clone(),
            session,
            incarnation,
            service,
            digest: c.digest,
            bound,
            name: name.clone(),
        }));
        say(format_args!(
            "started the {name} for role {} on database {} (pid {pid})",
            c.admin, at.database
        ));
        Ok(())
    }

    /// Issue `ccsd`'s watcher token on the run's server, bound to `ccsd`'s process, and wait until `ccsd` adopts it.
    fn watch(&mut self, server: &ThrowawayServer) -> Result<(), DevCcsdError> {
        let part = |why: String| failed("watcher token", why);
        let ccsd = self.ccsd.as_mut().ok_or_else(|| part("no ccsd".into()))?;
        let issued = server
            .issue_watcher_token(&IssueRequest {
                principal: WATCHER.into(),
                pid: ccsd.id(),
                ops: WATCHER_OPS.iter().map(|op| (*op).to_owned()).collect(),
                ttl_secs: Some(WATCHER_TOKEN_SECS),
            })
            .map_err(|e| part(e.to_string()))?;
        let line = Zeroizing::new(format!("{}\n", issued.token.expose()));
        write_private(&self.dir.join("fastenv.token"), &line).map_err(part)?;
        wait_line(
            ccsd,
            &self.log,
            "--fastenv: adopted the new watcher token",
            ADOPT_WAIT,
        )
        .map_err(part)?;
        say("ccsd adopted its watcher token");
        Ok(())
    }

    /// Stop the renewals and the brokers, newest first, then `ccsd`, then `ccsd-seal-service`, and remove `<root>/ccsd`. Returns the names of
    /// the processes still alive after it.
    pub fn teardown(mut self) -> Vec<String> {
        self.stop()
    }

    /// Stop the renewals of the brokers from the `first` on, then the brokers, newest first. Returns the names of
    /// those still alive.
    fn stop_brokers(&mut self, first: usize) -> Vec<String> {
        let brokers = &mut self.brokers[first..];
        for broker in brokers.iter_mut().rev() {
            drop(broker.renewer.take());
        }
        for broker in brokers.iter_mut().rev() {
            if ended(&mut broker.child).is_none() {
                signal(&broker.child, libc::SIGTERM);
            }
        }
        let mut left = Vec::new();
        let deadline = Instant::now() + BROKER_GRACE;
        for broker in brokers.iter_mut().rev() {
            let pid = broker.child.id();
            if end(&mut broker.child, deadline) {
                say(format_args!(
                    "stopped the {} {} (pid {pid})",
                    broker.what,
                    broker.socket.display()
                ));
            } else {
                left.push(format!(
                    "ccsd-pg-broker {} (pid {pid})",
                    broker.socket.display()
                ));
            }
        }
        left
    }

    fn stop(&mut self) -> Vec<String> {
        if std::mem::replace(&mut self.down, true) {
            return Vec::new();
        }
        let mut left = self.stop_brokers(0);
        if let Some(mut ccsd) = self.ccsd.take() {
            let pid = ccsd.id();
            if ended(&mut ccsd).is_none() {
                signal(&ccsd, libc::SIGTERM);
            }
            // It prints the line once its store is closed, and then exits.
            if end(&mut ccsd, Instant::now() + CCSD_GRACE) {
                let closed = read(&self.log).lines().any(|l| l == CLOSED_LINE);
                say(format_args!(
                    "stopped ccsd (pid {pid}), {}",
                    if closed {
                        "its store closed cleanly"
                    } else {
                        "but it did not close its store cleanly"
                    }
                ));
            } else {
                left.push(format!("ccsd (pid {pid})"));
            }
        }
        // The seal service ends after `ccsd`, which needed it to close its store.
        if let Some(mut seal) = self.seal.take() {
            let pid = seal.id();
            if ended(&mut seal).is_none() {
                signal(&seal, libc::SIGTERM);
            }
            if end(&mut seal, Instant::now() + BROKER_GRACE) {
                say(format_args!("stopped ccsd-seal-service (pid {pid})"));
            } else {
                left.push(format!("ccsd-seal-service (pid {pid})"));
            }
        }
        // A process that was killed leaves its socket file.
        let sockets = self.brokers.iter().map(|b| &b.socket);
        for socket in sockets.chain(std::iter::once(&self.socket)) {
            let stale = fs::symlink_metadata(socket).is_ok_and(|m| m.file_type().is_socket())
                && UnixStream::connect(socket).is_err();
            if stale {
                let _ = fs::remove_file(socket);
            }
        }
        match fs::remove_dir_all(&self.dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => say(format_args!(
                "error: cannot remove {}: {e}",
                self.dir.display()
            )),
            _ => say(format_args!("removed {}", self.dir.display())),
        }
        left
    }
}

impl Drop for CcsdGuard {
    fn drop(&mut self) {
        for what in self.stop() {
            say(format_args!("error: {what} is still alive"));
        }
    }
}

// ---- the renewal ---------------------------------------------------------------------------------

/// The session one admin broker serves under.
struct Renewal {
    socket: PathBuf,
    session: [u8; 16],
    incarnation: [u8; 16],
    service: [u8; 16],
    digest: [u8; 32],
    bound: Instant,
    name: String,
}

impl Renewal {
    /// Renew every [`RENEW_EVERY`] until `stop` is set. A renewal core says is early, and one that fails, is tried
    /// again a second later. Each new failure is said once.
    fn run(self, stop: &AtomicBool) {
        let soon = Duration::from_secs(1);
        let mut due = self.bound + RENEW_EVERY;
        let mut said = String::new();
        while !stop.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now < due {
                std::thread::park_timeout(due - now);
                continue;
            }
            let observed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let renewed =
                CcsdClient::connect(&self.socket, RENEW_TIMEOUT).and_then(|mut client| {
                    client.session_renew(
                        self.session,
                        self.incarnation,
                        self.service,
                        self.digest,
                        observed,
                    )
                });
            due = Instant::now()
                + match renewed {
                    Ok(_) => {
                        said.clear();
                        RENEW_EVERY
                    }
                    Err(CcsdError::RuntimeRefused { code, .. })
                        if judge_renewal(code) == RenewRefusal::TooEarly =>
                    {
                        soon
                    }
                    Err(e) => {
                        let why = e.to_string();
                        if why != said {
                            say(format_args!(
                                "error: {}: the session was not renewed: {why}",
                                self.name
                            ));
                            said = why;
                        }
                        soon
                    }
                };
        }
    }
}

/// The thread that renews one session. Dropping it ends it.
struct Renewer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Renewer {
    fn start(renewal: Renewal) -> Renewer {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        Renewer {
            stop,
            thread: Some(std::thread::spawn(move || renewal.run(&flag))),
        }
    }
}

impl Drop for Renewer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

// ---- files and processes -------------------------------------------------------------------------

/// The public key `ccsd-seal-service` printed in `text`.
pub(crate) fn printed_seal_key(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|l| l.strip_prefix(SEAL_KEY_LINE))
        .map(str::trim)
        .filter(|key| is_hex(key, 64))
}

/// The id of the store `ccsd` last said in `text` it created.
pub(crate) fn printed_store_id(text: &str) -> Option<&str> {
    text.lines()
        .rfind(|l| l.starts_with("ccsd: created store "))
        .and_then(|l| l.split_whitespace().next_back())
        .filter(|id| is_hex(id, 32))
}

pub(crate) fn is_hex(text: &str, digits: usize) -> bool {
    text.len() == digits && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Make `dir` and each missing parent, mode 0700. A directory that exists stays as it is.
pub(crate) fn make_dir(dir: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// Write `text` to `path`, mode 0600, replacing an earlier file in one rename.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("new");
    let _ = fs::remove_file(&tmp);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn read(log: &Path) -> String {
    String::from_utf8_lossy(&fs::read(log).unwrap_or_default()).into_owned()
}

/// The last lines of a log, for an error that would otherwise go with `<root>/ccsd`.
pub(crate) fn tail(log: &Path) -> String {
    let text = read(log);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

/// The running `melt` program as CCSD's program of `role`: its path and the leading words. The arguments of that
/// program follow them.
fn melt_cred_role(role: &'static str) -> Result<Command, String> {
    #[cfg(test)]
    let melt = tests::melt_program().to_path_buf();
    #[cfg(not(test))]
    let melt = own_binary()?;
    let mut cmd = Command::new(melt);
    cmd.args(leading_words(role));
    Ok(cmd)
}

/// Start `cmd`, a long-running CCSD program, on `args` with an empty environment and its output in `log`. It runs in a
/// process group of its own, so a terminal's signal reaches the starter alone. It gets `death`, if any, when its starter
/// is gone.
pub(crate) fn daemon(
    mut cmd: Command,
    args: &[&OsStr],
    log: &Path,
    death: Option<libc::c_int>,
) -> Result<Child, String> {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("{}: {e}", log.display()))?;
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
    if let Some(death) = death {
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, death);
                Ok(())
            });
        }
    }
    spawn(&mut cmd)
}

/// Start `cmd`. A failure names its program.
fn spawn(cmd: &mut Command) -> Result<Child, String> {
    let child = cmd
        .spawn()
        .map_err(|e| format!("start {}: {e}", Path::new(cmd.get_program()).display()))?;
    #[cfg(test)]
    tests::spawned(cmd, child.id());
    Ok(child)
}

/// Run `ccsd-ctl`'s code with an empty environment and return what it printed.
fn ctl(args: &[&OsStr]) -> Result<String, String> {
    let mut cmd = melt_cred_role("ctl")?;
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let out = spawn(&mut cmd)?
        .wait_with_output()
        .map_err(|e| format!("ccsd-ctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ccsd-ctl ended {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Wait until `child` has written `wanted` to `log`, and return the log.
fn wait_line(
    child: &mut Child,
    log: &Path,
    wanted: &str,
    within: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + within;
    loop {
        let gone = ended(child);
        let text = read(log);
        if let Some(status) = gone {
            return Err(format!("it ended ({status}): {}", tail(log)));
        }
        if text.contains(wanted) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "no line `{}` within {} s: {}",
                wanted.trim_end(),
                within.as_secs(),
                tail(log)
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// The exit status of a child that has ended.
fn ended(child: &mut Child) -> Option<std::process::ExitStatus> {
    child.try_wait().ok().flatten()
}

fn signal(child: &Child, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill on the pid of a child this process holds and has not reaped.
        unsafe { libc::kill(pid, signal) };
    }
}

/// Wait for a child until `deadline`, then `SIGKILL` it. False when it is still alive after that.
fn end(child: &mut Child, deadline: Instant) -> bool {
    while ended(child).is_none() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    if ended(child).is_some() {
        return true;
    }
    let _ = child.kill();
    let deadline = Instant::now() + KILL_GRACE;
    while ended(child).is_none() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    ended(child).is_some()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
pub(crate) mod tests;
