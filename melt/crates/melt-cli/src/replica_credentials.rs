//! The credential every scaled replica starts with (feature `melt-deploy-scaled-worker-credentials`).
//!
//! Canonical: `melt/docs/design/deploy.md` ("Replica credentials") and `melt/docs/design/scheduler.md`
//! ("Replica credentials"). Decision: `melt/docs/decisions.md`, 2026-11-05, "the scheduler issues each scaled
//! replica its queue API certificate and serves it through a melt-cred lease socket".
//!
//! What it does, for one scaled service of one deployment, at the points `NativeLauncher` calls it:
//! - Before the create: the replica's environment names its own melt-cred lease socket
//!   (`MELT_CRED_SOCKET`), the scope to lease (`MELT_WORKER_CRED_SCOPE`) and its tenant. It names no secret and no
//!   secret file.
//! - After `prepare`, before `activate`: it signs a fresh certificate for the replica with the `worker_ca` the API
//!   server trusts, records the incarnation and the fingerprint (no key) in `credentials.json` before anything
//!   else, enrolls the fingerprint with the API server (`worker.enroll`) for the exact
//!   `(tenant, agent_type, worker_id, incarnation)`, and only then serves the certificate, its key and the API
//!   server's CA through the replica's lease socket. The key lives in the scheduler's memory, sealed in a
//!   `melt_cred::lease::LeaseStore`, and leaves it only as a lease read on that socket.
//! - Once the incarnation is stopped: it revokes the fingerprint (`worker.revoke`), forgets the record, and
//!   stops the socket. A revocation that fails keeps the record, and the launcher's next stop retries it.
//!
//! - Each secret the scaled service names (feature `melt-deploy-replica-leases-product-scopes`) is served on the
//!   same socket under its own scope, `secret/<name>`, and the replica's environment names that scope in
//!   `MELT_SECRET_SCOPE_<NAME>`. When the scheduler serves the replica it reads the host file
//!   (`<name>: <host file>`), or asks CCSD for the active version of a static secret as its own UID
//!   (`<name>: {ccsd, ccsd_socket}`, feature `melt-scheduler-scaled-secrets-from-ccsd`, [`release_ccsd_secret`]).
//!   The bytes never become a file, an environment value or part of the create.
//!
//! The socket serves one replica. Its file is mode 0600 and the lease policy admits only this process's uid, the
//! uid a native replica runs as (the spec's `user` is not mapped on the native provider), so the uid cannot tell
//! two replicas apart. The boundary is the peer's process (feature
//! `melt-deploy-replica-lease-sockets-not-cross-readable`): a [`ReplicaProcessBinding`] names the root process of
//! each incarnation, and the lease server admits a connection only when the kernel's `SO_PEERCRED` pid is that
//! process or one of its descendants. A provider that cannot name an incarnation's process gets no secret scope
//! served to a scaled service. When the provider refuses the call that names the process, as it does once the
//! scheduler's job token has expired, the peer is still refused and is told the provider's refusal codes.
//!
//! On the fastenv provider a job runs in its own mount namespace, so the host socket path does not exist inside it
//! (feature `melt-deploy-replica-lease-socket-on-provider-volume`). With a lease volume the sockets are bound in
//! its `volume_dir`, each create mounts the volume read-only at its `path`, and `MELT_CRED_SOCKET` names
//! `<path>/<seq>.sock`. Every replica sees the whole directory; the peer gate above keeps each off the others'.
//!
//! Every request on every replica's socket, and every peer the gate refuses, appends one line to
//! `<state_dir>/cred/lease-audit.jsonl` before the reply (feature `melt-deploy-scheduler-lease-audit-durable-sink`,
//! [`LeaseAuditLog`]). The file is mode 0600, each line is fsynced, and each names the SHA-256 of the line before
//! it, across restarts. A line names no secret. When a line cannot be written the socket fails closed.
//!
//! The scheduler's own two private keys, the controller's and the worker CA's, come each from a host file or from
//! CCSD ([`QueueKeys`], feature `melt-scheduler-queue-api-keys-from-ccsd`).

use crate::deploy::{KeySource, QueueApiConn, SecretSource};
use fastenv::backend::IncarnationId;
use fastenv::reservations::Replica;
use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeasePolicy, LeaseStore, SystemClock};
use melt_cred::socket::{AuditRecord, LeaseServer, PeerRefusal, ServerHandle, ServerOptions};
use melt_runtime::scheduler_launcher::ReplicaCredentials;
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::transport::{QuicControllerClient, WorkerScope};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

// The replica variable names and the reader live in melt-worker, so any worker binary reads its identity the same
// way (feature melt-worker-replica-identity-from-lease).
pub use melt_worker::replica_lease::{CRED_SCOPE, ENV_CRED_SCOPE, ENV_CRED_SOCKET, ENV_TENANT};
/// Names a scaled replica's template may not set: the credential's own, and the certificate file paths of the
/// file model, because a scaled replica holds no long-lived secret file.
pub const OWNED_ENV: [&str; 6] = [
    ENV_CRED_SOCKET,
    ENV_CRED_SCOPE,
    ENV_TENANT,
    "MELT_WORKER_CERT_PATH",
    "MELT_WORKER_KEY_PATH",
    "MELT_WORKER_CA_PATH",
];
/// The prefix of the variable that names one secret's scope: `MELT_SECRET_SCOPE_<NAME>`, the name upper-cased with
/// every byte other than a letter or a digit as `_`. A template may not set a name with this prefix.
pub const ENV_SECRET_SCOPE_PREFIX: &str = "MELT_SECRET_SCOPE_";
/// The prefix of a secret's scope on the replica's socket: `secret/<name>`. It never equals [`CRED_SCOPE`].
pub const SECRET_SCOPE_PREFIX: &str = "secret/";
/// The longest scope melt-lease accepts.
const MAX_SCOPE_LEN: usize = 128;

/// The scope a secret named `name` is served under.
pub fn secret_scope(name: &str) -> String {
    format!("{SECRET_SCOPE_PREFIX}{name}")
}

/// The variable that names the scope of the secret `name`.
pub fn secret_scope_env(name: &str) -> String {
    let tail: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                b.to_ascii_uppercase() as char
            } else {
                '_'
            }
        })
        .collect();
    format!("{ENV_SECRET_SCOPE_PREFIX}{tail}")
}

/// Why the secret names of one scaled service cannot be served, if they cannot: a scope longer than melt-lease
/// accepts, or two names whose variables are the same. Each refusal names the secret.
pub fn secret_name_refusals<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut vars: BTreeMap<String, &str> = BTreeMap::new();
    for n in names {
        if secret_scope(n).len() > MAX_SCOPE_LEN {
            out.push(format!(
                "secrets.{n}: its scope {SECRET_SCOPE_PREFIX}{n} is longer than {MAX_SCOPE_LEN} bytes"
            ));
        }
        let var = secret_scope_env(n);
        if let Some(other) = vars.insert(var.clone(), n) {
            out.push(format!(
                "secrets.{n}: its scope variable {var} is also the variable of secret {other}; rename one"
            ));
        }
    }
    out
}

/// How long a connect, a read or a write on CCSD's socket may take.
const CCSD_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Ask CCSD at `socket` for the active version of the static secret `path`, as this process's UID (ccsd ADR 0012,
/// socket release). The bytes are zeroized on drop. A refusal names the service, the secret, the path and CCSD's
/// reason, never a value.
fn release_ccsd_secret(
    service: &str,
    name: &str,
    path: &str,
    socket: &Path,
) -> Result<Zeroizing<Vec<u8>>, String> {
    CcsdClient::connect(socket, CCSD_CALL_TIMEOUT)
        .and_then(|mut c| c.secret_release(path))
        .map(|(secret, _version)| secret)
        .map_err(|e| {
            let why = match e {
                CcsdError::RuntimeRefused { reason, .. } => reason,
                other => other.to_string(),
            };
            format!("services.{service}.secrets.{name}: ccsd {path}: {why}")
        })
}

/// Release each CCSD secret of one scaled service once and drop it. The scheduler calls this while it wires the
/// service, so a secret CCSD will not release stops the scheduler before any replica starts.
pub fn check_ccsd_secrets(
    service: &str,
    secrets: &BTreeMap<String, SecretSource>,
) -> Result<(), String> {
    for (name, source) in secrets {
        if let SecretSource::Ccsd { path, socket } = source {
            release_ccsd_secret(service, name, path, socket)?;
        }
    }
    Ok(())
}

/// The longest lease a replica may take on its credential.
pub const MAX_LEASE: Duration = Duration::from_secs(60);
/// How long a replica certificate is valid. Enrollment is the control: it is revoked when the incarnation stops.
pub const CERT_DAYS: i64 = 30;
/// A Unix socket path longer than this cannot be bound.
const MAX_SOCKET_PATH: usize = 107;

/// The API server's enrollment calls. The production one is the controller's QUIC client.
pub trait Enroller: Send + Sync {
    fn enroll(&self, scope: &WorkerScope, fingerprint: &str) -> Result<(), String>;
    fn revoke(&self, scope: &WorkerScope, fingerprint: &str) -> Result<(), String>;
}

impl Enroller for QuicControllerClient {
    fn enroll(&self, scope: &WorkerScope, fingerprint: &str) -> Result<(), String> {
        self.enroll_worker(scope, fingerprint)
            .map_err(|e| format!("worker.enroll: {e:?}"))
    }
    fn revoke(&self, scope: &WorkerScope, fingerprint: &str) -> Result<(), String> {
        self.revoke_worker(scope, fingerprint)
            .map(|_| ())
            .map_err(|e| format!("worker.revoke: {e:?}"))
    }
}

/// How long one read or write on CCSD's socket may wait, so a daemon that takes a request and does not answer is a
/// refusal. The connect has no timeout: a daemon whose accept queue is full can block it.
const CCSD_TIMEOUT: Duration = Duration::from_secs(10);

/// Ask the CCSD daemon at `socket` to release the static secret `path` to this process (ccsd ADR 0012, socket
/// release). CCSD decides from this process's UID and its policy. A refusal reads `<field>: ccsd <path>: <why>` and
/// holds no byte of a secret.
pub fn release_secret(
    socket: &Path,
    field: &str,
    path: &str,
) -> Result<Zeroizing<Vec<u8>>, String> {
    CcsdClient::connect(socket, CCSD_TIMEOUT)
        .and_then(|mut c| c.secret_release(path))
        .map(|(secret, _version)| secret)
        .map_err(|e| {
            let why = match e {
                // CCSD's own text, which never holds a value.
                CcsdError::RuntimeRefused { reason, .. } => reason,
                other => other.to_string(),
            };
            format!("{field}: ccsd {path}: {why}")
        })
}

/// One `queue_api` private key as the scheduler holds it. It has no `Debug`, so it cannot be printed.
pub enum QueueKey {
    /// The host file of a `*_file` field, read at each use.
    File(PathBuf),
    /// The PEM CCSD released when the scheduler started. It is in this process's memory only, zeroized on drop.
    Released(Zeroizing<String>),
}

impl QueueKey {
    /// A file source stays a path. A CCSD source is released now, and refused under `field` when CCSD refuses it or
    /// `parses` says the secret is no private key. A refused CCSD key never falls back to a file.
    fn take(source: &KeySource, field: &str, parses: fn(&str) -> bool) -> Result<QueueKey, String> {
        match source {
            KeySource::File(p) => Ok(QueueKey::File(p.clone())),
            KeySource::Ccsd { socket, path } => {
                let secret = release_secret(socket, field, path)?;
                // A parser's own error can quote the bytes, so none is kept.
                std::str::from_utf8(&secret)
                    .ok()
                    .filter(|pem| parses(pem))
                    .map(|pem| QueueKey::Released(Zeroizing::new(pem.to_owned())))
                    .ok_or_else(|| {
                        format!("{field}: ccsd {path}: the secret is not a usable PEM private key")
                    })
            }
        }
    }
}

/// The two private keys of `queue_api`, as the scheduler holds them for its whole run.
pub struct QueueKeys {
    pub controller: QueueKey,
    pub worker_ca: QueueKey,
}

impl QueueKeys {
    /// Take each key from its source. Each `*_ccsd` key is released here, once, as this process's UID.
    pub fn take(q: &QueueApiConn) -> Result<QueueKeys, String> {
        Ok(QueueKeys {
            controller: QueueKey::take(&q.key, "queue_api.key_ccsd", |pem| {
                melt_quic::Identity::check_private_key(pem.as_bytes()).is_ok()
            })?,
            worker_ca: QueueKey::take(&q.worker_ca_key, "queue_api.worker_ca_key_ccsd", |pem| {
                rcgen::KeyPair::from_pem(pem).is_ok()
            })?,
        })
    }
}

/// The certificate authority the API server trusts for client certificates, as PEM.
pub struct WorkerCa {
    cert_pem: String,
    key_pem: Zeroizing<String>,
    /// The CA the replica trusts for the API server's certificate (`queue_api.ca_file`).
    server_ca_pem: String,
}

impl WorkerCa {
    /// Read the spec's `queue_api` certificate files and take the authority's key from `key`. The key is checked
    /// now, so a bad key refuses the wiring, not a start.
    pub fn from_spec(q: &QueueApiConn, key: &QueueKey) -> Result<WorkerCa, String> {
        let read = |p: &Path, what: &str| {
            std::fs::read_to_string(p)
                .map_err(|e| format!("queue_api.{what}: cannot read {}: {e}", p.display()))
        };
        let ca = WorkerCa {
            cert_pem: read(&q.worker_ca_file, "worker_ca_file")?,
            key_pem: match key {
                QueueKey::File(p) => Zeroizing::new(read(p, "worker_ca_key_file")?),
                QueueKey::Released(pem) => pem.clone(),
            },
            server_ca_pem: read(&q.ca_file, "ca_file")?,
        };
        ca.issuer()?;
        Ok(ca)
    }

    #[cfg(test)]
    pub fn from_pem(
        cert_pem: &str,
        key_pem: &str,
        server_ca_pem: &str,
    ) -> Result<WorkerCa, String> {
        let ca = WorkerCa {
            cert_pem: cert_pem.to_owned(),
            key_pem: Zeroizing::new(key_pem.to_owned()),
            server_ca_pem: server_ca_pem.to_owned(),
        };
        ca.issuer()?;
        Ok(ca)
    }

    fn issuer(&self) -> Result<rcgen::Issuer<'static, rcgen::KeyPair>, String> {
        let key = rcgen::KeyPair::from_pem(&self.key_pem)
            .map_err(|e| format!("queue_api.worker_ca_key_file: {e}"))?;
        rcgen::Issuer::from_ca_cert_pem(&self.cert_pem, key)
            .map_err(|e| format!("queue_api.worker_ca_file: {e}"))
    }

    /// A fresh key and a client certificate for `subject`, signed by this authority. Returns the certificate
    /// PEM, the key PEM and the certificate's fingerprint as the API server computes it.
    pub fn issue(&self, subject: &str) -> Result<(String, Zeroizing<String>, String), String> {
        use rcgen::{
            CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
            KeyUsagePurpose, SerialNumber,
        };
        let issuer = self.issuer()?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, subject);
        params.distinguished_name = dn;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let mut serial = [0u8; 16];
        getrandom::fill(&mut serial).map_err(|e| format!("no randomness for a serial: {e}"))?;
        serial[0] &= 0x7f;
        params.serial_number = Some(SerialNumber::from_slice(&serial));
        let today = days_since_epoch();
        let (y, m, d) = civil(today - 1);
        params.not_before = rcgen::date_time_ymd(y, m, d);
        let (y, m, d) = civil(today + CERT_DAYS);
        params.not_after = rcgen::date_time_ymd(y, m, d);
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let cert = params
            .signed_by(&key, &issuer)
            .map_err(|e| format!("cannot sign the replica certificate: {e}"))?;
        let cert_pem = cert.pem();
        let key_pem = Zeroizing::new(key.serialize_pem());
        let fp = melt_quic::Identity::from_pem(cert_pem.as_bytes(), key_pem.as_bytes())
            .map_err(|e| format!("the issued certificate does not load: {e}"))?
            .fingerprint();
        Ok((cert_pem, key_pem, fp))
    }
}

fn days_since_epoch() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (secs / 86_400) as i64
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y as i32, m as u8, d as u8)
}

/// The uid this process runs as: the owner of `/proc/self`.
fn own_uid() -> Result<u32, String> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("cannot read this process's uid: {e}"))
}

/// The codes of a provider refusal of the scheduler's own call: the refused field and the reason, such as `request`
/// and `grant-expired`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRefusal {
    pub field: String,
    pub reason: String,
}

/// What a provider tells the scheduler about the processes of one incarnation: the root of its process tree.
/// The lease socket of an incarnation admits a peer only when that peer's pid is this root or descends from it.
pub trait ReplicaProcessBinding: Send + Sync {
    /// The pid of the incarnation's root process, or `None` when it is not running or not known (the peer is then
    /// refused). `Err` when the provider refused the scheduler's call, so nobody can say: the peer is refused and
    /// told why.
    fn root_pid(&self, incarnation: &str) -> Result<Option<u32>, ProviderRefusal>;
}

/// True when `pid` is `root` or has `root` among its ancestors, read from `/proc/<pid>/stat` (the kernel's parent
/// chain, not anything the process says). A pid that cannot be read is not a descendant.
pub fn pid_descends_from(pid: u32, root: u32) -> bool {
    let mut cur = pid;
    // A chain longer than this is a loop or not a process tree of ours.
    for _ in 0..4096 {
        if cur == root {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{cur}/stat")) else {
            return false;
        };
        // `pid (comm) state ppid ...`: comm may hold spaces and parentheses, so cut after the last `)`.
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
            return false;
        };
        match rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok())
        {
            Some(ppid) => cur = ppid,
            None => return false,
        }
    }
    false
}

/// The `prev_sha256` of the first line of a lease audit file.
pub const AUDIT_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The lease audit file of one scaled service: one JSON line per lease socket request, hash-chained, fsynced.
///
/// Each line holds `time_unix_ms`, `replica`, `incarnation`, `pid`, `uid`, `op`, `scope`, `lease`, `ttl_secs`,
/// `outcome` and `prev_sha256`, the hex SHA-256 of the previous line's bytes without its newline
/// ([`AUDIT_GENESIS`] for the first). It never holds a secret, a certificate or a key: [`AuditRecord`] carries none.
pub struct LeaseAuditLog {
    /// The open file and the hash of its last line. One writer at a time keeps the chain whole.
    state: Mutex<(std::fs::File, String)>,
}

impl LeaseAuditLog {
    /// Open `path` for append, mode 0600, and continue the chain from its last line.
    pub fn open(path: &Path) -> Result<LeaseAuditLog, String> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let err = |e: std::io::Error| format!("lease audit {}: {e}", path.display());
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(path)
            .map_err(err)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(err)?;
        let text = std::fs::read(path).map_err(err)?;
        let prev = text
            .split(|b| *b == b'\n')
            .rfind(|l| !l.is_empty())
            .map_or_else(|| AUDIT_GENESIS.to_owned(), sha256_hex);
        Ok(LeaseAuditLog {
            state: Mutex::new((file, prev)),
        })
    }

    /// Append one record of `replica`'s socket and fsync it. On `Err` the file is cut back to where it was, so the
    /// chain stays whole, and the caller fails the request closed.
    pub fn append(&self, replica: &str, incarnation: &str, r: &AuditRecord) -> std::io::Result<()> {
        use std::io::Write;
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let time_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let line = json!({
            "time_unix_ms": time_unix_ms,
            "replica": replica,
            "incarnation": incarnation,
            "pid": r.pid,
            "uid": r.uid,
            "op": r.op,
            "scope": r.scope,
            "lease": r.lease,
            "ttl_secs": r.ttl_secs,
            "outcome": r.outcome,
            "prev_sha256": g.1,
        })
        .to_string();
        let (file, prev) = &mut *g;
        let before = file.metadata()?.len();
        let written = file
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|()| file.sync_data());
        if let Err(e) = written {
            let _ = file.set_len(before);
            return Err(e);
        }
        *prev = sha256_hex(line.as_bytes());
        Ok(())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One incarnation's enrollment, as kept on disk. It holds no key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enrolled {
    pub worker_id: String,
    pub fingerprint: String,
}

/// [`ReplicaCredentials`] over the API server's enrollment and one melt-cred lease socket per replica.
pub struct QueueReplicaCredentials {
    ca: WorkerCa,
    enroller: Arc<dyn Enroller>,
    tenant: String,
    agent_type: String,
    socket_dir: PathBuf,
    /// With a lease volume: the volume's name and the path each replica mounts it at, read-only.
    in_job: Option<(String, String)>,
    record: PathBuf,
    /// Every replica socket's audit lines, `<state_dir>/cred/lease-audit.jsonl`.
    audit: Arc<LeaseAuditLog>,
    uid: u32,
    /// Names the process each incarnation's socket admits. `None` on a provider that cannot, which refuses secrets.
    binding: Option<Arc<dyn ReplicaProcessBinding>>,
    /// The scaled service's name, which a refused CCSD release names. Set with `secrets`.
    service: String,
    /// The scaled service's secrets: name to host file or CCSD static secret. Read or released each time a replica
    /// is served.
    secrets: BTreeMap<String, SecretSource>,
    /// Incarnation to enrollment, mirrored in `record`.
    enrolled: Mutex<BTreeMap<String, Enrolled>>,
    /// The socket each replica is served on, by replica ID, with the incarnation it serves.
    served: Mutex<BTreeMap<String, (String, ServerHandle)>>,
    /// A defeat run's switch: issue and serve, but never enroll. Tests only.
    #[cfg(test)]
    skip_enrollment: std::sync::atomic::AtomicBool,
    /// A defeat run's switch: serve without the process gate, as the scheduler uid alone. Tests only.
    #[cfg(test)]
    skip_process_gate: std::sync::atomic::AtomicBool,
}

impl QueueReplicaCredentials {
    /// `state_dir` is the scaled service's scheduler directory. The sockets go under `<state_dir>/cred`, mode
    /// 0700, and the record is `<state_dir>/credentials.json`, read back so a restarted scheduler can still
    /// revoke what an earlier one enrolled. The lease audit file is `<state_dir>/cred/lease-audit.jsonl`, opened
    /// here so a scheduler that cannot write it does not start.
    pub fn new(
        ca: WorkerCa,
        enroller: Arc<dyn Enroller>,
        tenant: &str,
        agent_type: &str,
        state_dir: &Path,
    ) -> Result<QueueReplicaCredentials, String> {
        use std::os::unix::fs::PermissionsExt;
        let socket_dir = state_dir.join("cred");
        std::fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("cannot create {}: {e}", socket_dir.display()))?;
        std::fs::set_permissions(&socket_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot restrict {}: {e}", socket_dir.display()))?;
        let audit = Arc::new(LeaseAuditLog::open(&socket_dir.join("lease-audit.jsonl"))?);
        let record = state_dir.join("credentials.json");
        let on_disk: BTreeMap<String, (String, String)> = match std::fs::read(&record) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| format!("{} is unreadable: {e}", record.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", record.display())),
        };
        let enrolled = on_disk
            .into_iter()
            .map(|(inc, (worker_id, fingerprint))| {
                (
                    inc,
                    Enrolled {
                        worker_id,
                        fingerprint,
                    },
                )
            })
            .collect();
        Ok(QueueReplicaCredentials {
            ca,
            enroller,
            tenant: tenant.to_owned(),
            agent_type: agent_type.to_owned(),
            socket_dir,
            in_job: None,
            record,
            audit,
            uid: own_uid()?,
            binding: None,
            service: String::new(),
            secrets: BTreeMap::new(),
            enrolled: Mutex::new(enrolled),
            served: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            skip_enrollment: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            skip_process_gate: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Bind each replica's socket to its incarnation's process through `binding`. Call before `with_secrets`.
    /// Production supplies one when the provider declares `incarnation-root-pid` (`ProviderProcessBinding`).
    pub fn with_process_binding(
        mut self,
        binding: Arc<dyn ReplicaProcessBinding>,
    ) -> QueueReplicaCredentials {
        self.binding = Some(binding);
        self
    }

    /// Serve each of the secrets of the scaled service `service` on every replica's socket under its own scope.
    /// Refused by name when there are secrets and the provider gives no process binding: every native replica runs
    /// as the scheduler's uid, so without the binding a replica could lease another's secrets from its socket.
    pub fn with_secrets(
        mut self,
        service: &str,
        secrets: BTreeMap<String, SecretSource>,
    ) -> Result<QueueReplicaCredentials, String> {
        if !secrets.is_empty() && self.binding.is_none() {
            return Err(format!(
                "secrets {:?}: the provider cannot name the process of an incarnation \
                 (capability `incarnation-root-pid`, fastenv feature `fastenv-incarnation-root-pid`), so the \
                 scheduler cannot keep one replica off another's lease socket and serves no secret scope to a \
                 scaled service",
                secrets.keys().collect::<Vec<_>>()
            ));
        }
        self.service = service.to_owned();
        self.secrets = secrets;
        Ok(self)
    }

    /// Bind the sockets in the lease volume's `volume_dir`, mode 0700, and name them to each replica at
    /// `<path>/<seq>.sock` through a read-only mount of `volume` at `path`.
    pub fn with_lease_volume(
        mut self,
        lv: &crate::deploy::LeaseVolume,
    ) -> Result<QueueReplicaCredentials, String> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&lv.volume_dir)
            .and_then(|()| {
                std::fs::set_permissions(&lv.volume_dir, std::fs::Permissions::from_mode(0o700))
            })
            .map_err(|e| format!("lease_volume.volume_dir {}: {e}", lv.volume_dir.display()))?;
        self.socket_dir = lv.volume_dir.clone();
        self.in_job = Some((lv.volume.clone(), lv.path.clone()));
        Ok(self)
    }

    /// The defeat run: serve every later replica's socket without the process gate.
    #[cfg(test)]
    pub fn defeat_skip_process_gate(&self) {
        self.skip_process_gate
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The defeat run: every later replica gets its certificate and its socket, and is never enrolled.
    #[cfg(test)]
    pub fn defeat_skip_enrollment(&self) {
        self.skip_enrollment
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The lease audit file every replica socket of this service writes.
    #[cfg(test)]
    pub fn audit_path(&self) -> PathBuf {
        self.record.with_file_name("cred").join("lease-audit.jsonl")
    }

    /// The socket of one replica: `<state_dir>/cred/<seq>.sock`, from the replica ID's last part.
    pub fn socket_for(&self, replica: &Replica) -> Result<PathBuf, String> {
        let seq = replica
            .id
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| format!("replica id {:?} has no sequence", replica.id))?;
        let p = self.socket_dir.join(format!("{seq}.sock"));
        if p.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(format!(
                "the lease socket path {} is longer than {MAX_SOCKET_PATH} bytes: use a shorter runtime.root",
                p.display()
            ));
        }
        Ok(p)
    }

    fn scope(&self, worker_id: &str, inc: &str) -> WorkerScope {
        WorkerScope {
            tenant: self.tenant.clone(),
            agent_type: self.agent_type.clone(),
            worker_id: worker_id.to_owned(),
            incarnation: inc.to_owned(),
        }
    }

    /// The incarnations enrolled now, with their fingerprints.
    #[cfg(test)]
    pub fn enrolled(&self) -> BTreeMap<String, Enrolled> {
        self.enrolled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn save(&self, map: &BTreeMap<String, Enrolled>) -> Result<(), String> {
        let tmp = self.record.with_extension("tmp");
        let on_disk: BTreeMap<&str, (&str, &str)> = map
            .iter()
            .map(|(i, e)| (i.as_str(), (e.worker_id.as_str(), e.fingerprint.as_str())))
            .collect();
        let bytes = serde_json::to_vec(&on_disk).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::File::open(&tmp)?.sync_all())
            .and_then(|()| std::fs::rename(&tmp, &self.record))
            .map_err(|e| format!("cannot write {}: {e}", self.record.display()))
    }

    fn serve(&self, replica: &Replica, inc: &str, bundle: &[u8]) -> Result<(), String> {
        let path = self.socket_for(replica)?;
        let mut master = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(master.as_mut()).map_err(|e| format!("no randomness: {e}"))?;
        let kms = Kms::new(vec![(1, *master)]).map_err(|e| format!("lease store: {e:?}"))?;
        // The policy admits this uid on the credential's scope and on each named secret's scope, nothing else.
        let mut policy = LeasePolicy::new().allow(self.uid, CRED_SCOPE, MAX_LEASE);
        for name in self.secrets.keys() {
            policy = policy.allow(self.uid, &secret_scope(name), MAX_LEASE);
        }
        let store = LeaseStore::new(kms, policy, Arc::new(SystemClock));
        store
            .put(CRED_SCOPE, bundle)
            .map_err(|e| format!("lease store: {e:?}"))?;
        // Each secret is read from its host file, or released by CCSD, now and sealed in the store. The bytes stay in
        // this process and are zeroized once the store holds them.
        for (name, source) in &self.secrets {
            let bytes = match source {
                SecretSource::File(host) => {
                    Zeroizing::new(std::fs::read(host).map_err(|e| {
                        format!("secret {name}: cannot read {}: {e}", host.display())
                    })?)
                }
                SecretSource::Ccsd { path, socket } => {
                    release_ccsd_secret(&self.service, name, path, socket)?
                }
            };
            store
                .put(&secret_scope(name), &bytes)
                .map_err(|e| format!("secret {name}: lease store: {e:?}"))?;
        }
        // Every request is recorded before its reply, under this replica and incarnation.
        let (audit, replica_id, audit_inc) =
            (Arc::clone(&self.audit), replica.id.clone(), inc.to_owned());
        let mut server = LeaseServer::bind(&path, Arc::new(store), ServerOptions::default())
            .map_err(|e| format!("cannot bind {}: {e}", path.display()))?
            .with_audit(Arc::new(move |r: &AuditRecord| {
                // A replica refused because the provider refused the scheduler is said in the scheduler's log too.
                if r.outcome.starts_with("upstream-refused ") {
                    eprintln!(
                        "{replica_id}: the provider refused the scheduler's call for this replica's process: {r}"
                    );
                }
                audit.append(&replica_id, &audit_inc, r)
            }));
        #[cfg(test)]
        let gated = !self
            .skip_process_gate
            .load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let gated = true;
        if let (true, Some(binding)) = (gated, self.binding.clone()) {
            let (inc, uid) = (inc.to_owned(), self.uid);
            server = server.with_peer_gate(Arc::new(move |pid, peer_uid| {
                if peer_uid != uid {
                    return Err(PeerRefusal::NotAdmitted);
                }
                match binding.root_pid(&inc) {
                    Ok(Some(root)) if pid_descends_from(pid, root) => Ok(()),
                    Ok(_) => Err(PeerRefusal::NotAdmitted),
                    Err(ProviderRefusal { field, reason }) => {
                        Err(PeerRefusal::Upstream { field, reason })
                    }
                }
            }));
        }
        let handle = server
            .spawn()
            .map_err(|e| format!("cannot serve {}: {e}", path.display()))?;
        // Replacing an earlier handle of this replica drops it, which stops that socket first.
        self.served
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(replica.id.clone(), (inc.to_owned(), handle));
        Ok(())
    }

    fn unserve(&self, replica: &Replica, inc: &str) {
        let mut g = self.served.lock().unwrap_or_else(|p| p.into_inner());
        if g.get(&replica.id).is_some_and(|(i, _)| i == inc) {
            if let Some((_, h)) = g.remove(&replica.id) {
                h.shutdown();
            }
        }
    }
}

impl ReplicaCredentials for QueueReplicaCredentials {
    fn owned_env(&self) -> Vec<String> {
        OWNED_ENV
            .iter()
            .map(|s| s.to_string())
            .chain(self.secrets.keys().map(|n| secret_scope_env(n)))
            .collect()
    }

    fn volumes(&self) -> Vec<fastenv::backend::VolumeMount> {
        self.in_job
            .iter()
            .map(|(name, path)| fastenv::backend::VolumeMount {
                name: name.clone(),
                path: path.clone(),
                read_only: true,
                before_service: None,
            })
            .collect()
    }

    fn env(&self, replica: &Replica) -> Result<BTreeMap<String, String>, String> {
        let mut socket = self.socket_for(replica)?;
        // Inside the job the socket is under the mount, never at its host path.
        if let (Some((_, path)), Some(file)) = (&self.in_job, socket.file_name()) {
            socket = Path::new(path).join(file);
            if socket.as_os_str().len() > MAX_SOCKET_PATH {
                return Err(format!(
                    "the in-job lease socket path {} is longer than {MAX_SOCKET_PATH} bytes: use a shorter lease_volume.path",
                    socket.display()
                ));
            }
        }
        let mut env = BTreeMap::from([
            (ENV_CRED_SOCKET.to_owned(), socket.display().to_string()),
            (ENV_CRED_SCOPE.to_owned(), CRED_SCOPE.to_owned()),
            (ENV_TENANT.to_owned(), self.tenant.clone()),
        ]);
        // The scope of each secret, never its value.
        for name in self.secrets.keys() {
            env.insert(secret_scope_env(name), secret_scope(name));
        }
        Ok(env)
    }

    fn enroll(&self, replica: &Replica, incarnation: &IncarnationId) -> Result<(), String> {
        let inc = incarnation.to_string();
        let (cert_pem, key_pem, fp) = self.ca.issue(&replica.id)?;
        // Intent first: a scheduler that dies after the enrollment still finds what to revoke.
        {
            let mut g = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
            g.insert(
                inc.clone(),
                Enrolled {
                    worker_id: replica.id.clone(),
                    fingerprint: fp.clone(),
                },
            );
            self.save(&g)?;
        }
        #[cfg(test)]
        let skip = self
            .skip_enrollment
            .load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let skip = false;
        if !skip {
            self.enroller.enroll(&self.scope(&replica.id, &inc), &fp)?;
        }
        let bundle = Zeroizing::new(
            json!({
                "cert_pem": cert_pem,
                "key_pem": key_pem.as_str(),
                "ca_pem": self.ca.server_ca_pem,
            })
            .to_string(),
        );
        self.serve(replica, &inc, bundle.as_bytes())
    }

    fn revoke(&self, replica: &Replica, incarnation: &IncarnationId) -> Result<(), String> {
        let inc = incarnation.to_string();
        let held = self
            .enrolled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&inc)
            .cloned();
        if let Some(e) = held {
            self.enroller
                .revoke(&self.scope(&e.worker_id, &inc), &e.fingerprint)?;
            let mut g = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
            g.remove(&inc);
            self.save(&g)?;
        }
        self.unserve(replica, &inc);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{civil, pid_descends_from, secret_name_refusals, secret_scope, secret_scope_env};
    use super::{
        Enroller, QueueReplicaCredentials, ReplicaProcessBinding, WorkerCa, AUDIT_GENESIS,
        CRED_SCOPE,
    };
    use crate::scheduler_wiring::{ProviderProcessBinding, SeenIncarnations};
    use fastenv::backend::{
        Backend, BackendError, Capabilities, Cursor, Envelope, EventStream, LogCursor, LogStream,
        Operation, Refusal, RequestId, SessionId, Snapshot,
    };
    use fastenv::backend::{DeploymentId, Generation, IncarnationId, Scope, ServiceId};
    use fastenv::reservations::{Replica, ReplicaState};
    use melt_cred::socket::LeaseClient;
    use melt_runtime::scheduler_launcher::ReplicaCredentials;
    use melt_worker::transport::WorkerScope;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    const MODEL_KEY: &[u8] = b"sk-audit-canary-6d1f09b2e7";

    struct NoEnroll;
    impl Enroller for NoEnroll {
        fn enroll(&self, _: &WorkerScope, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn revoke(&self, _: &WorkerScope, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// Every incarnation's root is this test process, so the test is each replica's process.
    struct ThisProcess;
    impl ReplicaProcessBinding for ThisProcess {
        fn root_pid(&self, _: &str) -> Result<Option<u32>, super::ProviderRefusal> {
            Ok(Some(std::process::id()))
        }
    }

    /// A short state directory, so the socket path stays under 108 bytes.
    fn state_dir() -> crate::scheduler_wiring::tests::Dir {
        crate::scheduler_wiring::tests::tmp("mra")
    }

    fn worker_ca() -> WorkerCa {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let cert = p.self_signed(&key).unwrap();
        WorkerCa::from_pem(&cert.pem(), &key.serialize_pem(), &cert.pem()).unwrap()
    }

    /// The production credentials over `state`, with one named secret read from a host file there.
    fn creds(state: &Path) -> QueueReplicaCredentials {
        let host = state.join("model-key");
        std::fs::write(&host, MODEL_KEY).unwrap();
        QueueReplicaCredentials::new(worker_ca(), Arc::new(NoEnroll), "tenant_a", "render", state)
            .unwrap()
            .with_process_binding(Arc::new(ThisProcess))
            .with_secrets(
                "render",
                BTreeMap::from([(
                    "model-key".to_owned(),
                    crate::deploy::SecretSource::File(host),
                )]),
            )
            .unwrap()
    }

    fn replica(seq: u32) -> Replica {
        Replica {
            id: format!("shop/render/{seq}"),
            scope: Scope {
                deployment_id: DeploymentId::parse("shop").unwrap(),
                service_id: ServiceId::parse("render").unwrap(),
            },
            generation: Generation::new(1).unwrap(),
            epoch: 1,
            state: ReplicaState::Running,
            incarnation: None,
            memory_bytes: 0,
            pids: 0,
        }
    }

    fn incarnation(n: u8) -> IncarnationId {
        IncarnationId::parse(&format!("00000000-0000-4000-8000-0000000000{n:02x}")).unwrap()
    }

    /// Issue, read and revoke one lease of each scope on `socket`. Returns the bytes read.
    fn lease_each(socket: &Path) -> Vec<Vec<u8>> {
        let mut c = LeaseClient::connect(socket).unwrap();
        let mut out = Vec::new();
        for scope in [CRED_SCOPE, "secret/model-key"] {
            let g = c.issue(scope, Duration::from_secs(30)).unwrap();
            out.push(c.read(&g.id).unwrap().expose().to_vec());
            c.revoke(&g.id).unwrap();
        }
        out
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn sha256_hex(s: &str) -> String {
        super::sha256_hex(s.as_bytes())
    }

    /// A provider that answers every snapshot with `answer`. Nothing else is asked of it.
    struct RefusedSnapshot(BackendError);

    impl Backend for RefusedSnapshot {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            unreachable!()
        }
        fn submit(&self, _: &Envelope) -> Result<Operation, BackendError> {
            unreachable!()
        }
        fn operation(&self, _: &SessionId, _: &RequestId) -> Result<Operation, BackendError> {
            unreachable!()
        }
        fn snapshot(&self, _: &Scope) -> Result<Snapshot, BackendError> {
            Err(self.0.clone())
        }
        fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
            unreachable!()
        }
        fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
            unreachable!()
        }
    }

    /// The production credentials bound the production way, through [`ProviderProcessBinding`], over a provider
    /// whose snapshot fails with `answer`. Returns the credentials, serving replica 1.
    fn served_over(state: &Path, answer: BackendError) -> (QueueReplicaCredentials, Replica) {
        let inc = incarnation(1);
        let seen = state.join("incarnations.json");
        std::fs::write(
            &seen,
            serde_json::json!({ (inc.as_str()): ["shop", "render-r1"] }).to_string(),
        )
        .unwrap();
        let binding = ProviderProcessBinding {
            backend: Arc::new(RefusedSnapshot(answer)),
            seen: Arc::new(SeenIncarnations::open(&seen).unwrap()),
        };
        let c = creds(state).with_process_binding(Arc::new(binding));
        let r = replica(1);
        c.enroll(&r, &inc).unwrap();
        (c, r)
    }

    /// Feature `melt-worker-credential-refusal-reason-and-ready-wait`. The provider refuses the scheduler's
    /// snapshot because its job token expired. The lease socket passes that code on the wire, the reader a worker
    /// logs from names it, the audit line names it, and no secret is in any of them. Defeat run: with the binding
    /// answering `Ok(None)` for a refusal, the socket closes with no reply and this test fails.
    #[test]
    fn a_worker_refused_for_an_expired_grant_is_told_grant_expired_on_its_socket() {
        let dir = state_dir();
        // As the real server's token gate refuses: the wire client reads it under the field `request`.
        let expired = BackendError::Refused(Refusal::new("request", "grant-expired", None));
        let (c, r) = served_over(&dir.0, expired);
        let socket = c.socket_for(&r).unwrap();

        let mut wire = LeaseClient::connect(&socket).unwrap();
        let reply = wire
            .request_line(&format!("ISSUE scope={CRED_SCOPE} ttl=30"))
            .unwrap();
        assert_eq!(
            reply.as_str(),
            "ERR upstream-refused field=request reason=grant-expired"
        );

        // What `melt worker` and any worker binary print: the error of the one function that reads the identity.
        let logged = melt_worker::identity_from_lease(&socket, CRED_SCOPE)
            .err()
            .expect("an unchecked replica gets no identity");
        assert_eq!(
            logged,
            "lease on queue-worker: grant-expired: the provider refused the scheduler's check of this replica's process, made with the scheduler's job token (refused field: request)"
        );

        let audit = lines(&c.audit_path());
        assert_eq!(audit.len(), 2, "{audit:?}");
        for l in &audit {
            let v: Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["op"], "refused-peer", "{v}");
            assert_eq!(
                v["outcome"], "upstream-refused field=request reason=grant-expired",
                "{v}"
            );
            assert!(!l.contains(std::str::from_utf8(MODEL_KEY).unwrap()), "{l}");
            assert!(!l.contains("PRIVATE KEY"), "{l}");
        }
    }

    /// A provider that gave no refusal gives no code: the socket closes the connection as before, and says nothing.
    #[test]
    fn a_provider_failure_that_is_no_refusal_closes_the_socket_with_no_reason() {
        let dir = state_dir();
        let (c, r) = served_over(&dir.0, BackendError::Backend("the provider is away".into()));
        let socket = c.socket_for(&r).unwrap();
        let logged = melt_worker::identity_from_lease(&socket, CRED_SCOPE)
            .err()
            .expect("an unchecked replica gets no identity");
        assert!(!logged.contains("provider"), "{logged}");
        let audit = lines(&c.audit_path());
        let v: Value = serde_json::from_str(&audit[0]).unwrap();
        assert_eq!(v["outcome"], "refused", "{v}");
    }

    /// Feature `melt-deploy-scheduler-lease-audit-durable-sink`. The production credentials with a real lease
    /// socket and a real audit file under a temp state dir: each ISSUE, READ and REVOKE lands one line naming the op,
    /// the scope or lease, the kernel uid and pid, the replica and incarnation, and the outcome. No line holds the
    /// certificate bundle, its key, or the named secret's bytes. The file is mode 0600. Defeat run: the discard sink
    /// put back in `serve` leaves the file empty and this test fails on the line count.
    #[test]
    fn each_lease_request_lands_one_audit_line() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        let dir = state_dir();
        let c = creds(&dir.0);
        let (r, inc) = (replica(1), incarnation(1));
        c.enroll(&r, &inc).unwrap();
        let socket = c.socket_for(&r).unwrap();
        let read = lease_each(&socket);
        assert_eq!(read[1], MODEL_KEY);
        let path = c.audit_path();
        assert_eq!(path, dir.0.join("cred/lease-audit.jsonl"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let lines = lines(&path);
        assert_eq!(lines.len(), 6, "one line per request: {lines:?}");
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = u64::from(unsafe { libc::getuid() });
        let recs: Vec<Value> = lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ops: Vec<&str> = recs.iter().map(|v| v["op"].as_str().unwrap()).collect();
        assert_eq!(ops, ["issue", "read", "revoke", "issue", "read", "revoke"]);
        for (i, v) in recs.iter().enumerate() {
            assert_eq!(v["uid"], uid, "{v}");
            assert_eq!(v["pid"], u64::from(std::process::id()), "{v}");
            assert_eq!(v["replica"], "shop/render/1", "{v}");
            assert_eq!(v["incarnation"], inc.as_str(), "{v}");
            assert_eq!(v["outcome"], "ok", "{v}");
            assert!(v["time_unix_ms"].as_u64().unwrap() > 0, "{v}");
            // The issue names its scope and the lease it granted; the read and revoke name that lease.
            let issue = &recs[i / 3 * 3];
            assert_eq!(v["lease"], issue["lease"], "{v}");
            assert!(v["lease"].as_str().is_some_and(|l| !l.is_empty()), "{v}");
        }
        assert_eq!(recs[0]["scope"], CRED_SCOPE);
        assert_eq!(recs[0]["ttl_secs"], 30);
        assert_eq!(recs[3]["scope"], "secret/model-key");

        // No secret: the bundle, its fields, the named secret, raw or base64url.
        let bundle: Value = serde_json::from_slice(&read[0]).unwrap();
        let mut needles: Vec<Vec<u8>> = vec![read[0].clone(), MODEL_KEY.to_vec()];
        for k in ["cert_pem", "key_pem"] {
            needles.push(bundle[k].as_str().unwrap().as_bytes().to_vec());
        }
        for n in needles.clone() {
            needles.push(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(&n)
                    .into_bytes(),
            );
        }
        let hay = std::fs::read(&path).unwrap();
        for n in &needles {
            assert!(
                !hay.windows(n.len()).any(|w| w == n.as_slice()),
                "a secret is in the audit file"
            );
        }
        for word in ["PRIVATE KEY", "BEGIN"] {
            assert!(!String::from_utf8_lossy(&hay).contains(word), "{word}");
        }
    }

    /// Feature `melt-deploy-scheduler-lease-audit-durable-sink`. Each line names the SHA-256 of the line before it
    /// (the first names the genesis hash), and a restarted `QueueReplicaCredentials` over the same state dir
    /// appends to the same file and continues the chain.
    #[test]
    fn the_audit_chain_survives_a_restart() {
        let dir = state_dir();
        {
            let c = creds(&dir.0);
            c.enroll(&replica(1), &incarnation(1)).unwrap();
            lease_each(&c.socket_for(&replica(1)).unwrap());
            c.revoke(&replica(1), &incarnation(1)).unwrap();
        }
        let before = lines(&dir.0.join("cred/lease-audit.jsonl"));
        assert_eq!(before.len(), 6, "{before:?}");
        // The restart: a new process's credentials over the same state dir.
        let c = creds(&dir.0);
        c.enroll(&replica(2), &incarnation(2)).unwrap();
        lease_each(&c.socket_for(&replica(2)).unwrap());
        let all = lines(&c.audit_path());
        assert_eq!(all.len(), 12, "{all:?}");
        assert_eq!(
            &all[..6],
            &before[..],
            "the earlier lines are kept as written"
        );
        let mut prev = AUDIT_GENESIS.to_owned();
        for l in &all {
            let v: Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["prev_sha256"], prev.as_str(), "{l}");
            prev = sha256_hex(l);
        }
        let first_after: Value = serde_json::from_str(&all[6]).unwrap();
        assert_eq!(first_after["replica"], "shop/render/2");
        assert_eq!(first_after["incarnation"], incarnation(2).as_str());
        // A line edited after the fact breaks the chain at the next line.
        let mut forged = all.clone();
        forged[2] = forged[2].replace("\"op\":\"revoke\"", "\"op\":\"read\"");
        assert_ne!(forged[2], all[2]);
        let v: Value = serde_json::from_str(&forged[3]).unwrap();
        assert_ne!(v["prev_sha256"], sha256_hex(&forged[2]).as_str());
    }

    #[test]
    fn a_pid_descends_from_itself_and_its_parent_and_not_from_a_sibling() {
        let me = std::process::id();
        assert!(pid_descends_from(me, me));
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut sibling = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(pid_descends_from(child.id(), me));
        assert!(!pid_descends_from(child.id(), sibling.id()));
        assert!(!pid_descends_from(me, child.id()));
        let _ = (child.kill(), sibling.kill(), child.wait(), sibling.wait());
        assert!(!pid_descends_from(u32::MAX - 1, me));
    }

    #[test]
    fn a_secret_name_maps_to_its_scope_and_variable_and_clashes_are_refused() {
        assert_eq!(secret_scope("model-key"), "secret/model-key");
        assert_eq!(secret_scope_env("model-key"), "MELT_SECRET_SCOPE_MODEL_KEY");
        assert_eq!(secret_scope_env("src.token"), "MELT_SECRET_SCOPE_SRC_TOKEN");
        let ok = ["model-key".to_string(), "source_token".to_string()];
        assert!(secret_name_refusals(&ok).is_empty());
        let clash = ["a-b".to_string(), "a_b".to_string()];
        let r = secret_name_refusals(&clash);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(
            r[0].starts_with("secrets.a_b: its scope variable MELT_SECRET_SCOPE_A_B"),
            "{r:?}"
        );
        let long = ["k".repeat(122)];
        assert!(secret_name_refusals(&long)[0].contains("longer than 128 bytes"));
        assert!(secret_name_refusals(&["k".repeat(121)]).is_empty());
    }

    #[test]
    fn civil_dates_match_known_days() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_723), (2024, 1, 1));
        assert_eq!(civil(20_762), (2026, 11, 5));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }
}
