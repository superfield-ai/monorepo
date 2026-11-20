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
//! - Each secret the scaled service names (`secrets: {<name>: <host file>}`, feature
//!   `melt-deploy-replica-leases-product-scopes`) is served on the same socket under its own scope,
//!   `secret/<name>`, and the replica's environment names that scope in `MELT_SECRET_SCOPE_<NAME>`. The scheduler
//!   reads the host file when it serves the replica. The bytes never become a file, an environment value or part
//!   of the create.
//!
//! The socket serves one replica. Its file is mode 0600 and the lease policy admits only this process's uid, the
//! uid a native replica runs as (the spec's `user` is not mapped on the native provider), so the uid cannot tell
//! two replicas apart. The boundary is the peer's process (feature
//! `melt-deploy-replica-lease-sockets-not-cross-readable`): a [`ReplicaProcessBinding`] names the root process of
//! each incarnation, and the lease server admits a connection only when the kernel's `SO_PEERCRED` pid is that
//! process or one of its descendants. A provider that cannot name an incarnation's process gets no secret scope
//! served to a scaled service.
//!
//! On the fastenv provider a job runs in its own mount namespace, so the host socket path does not exist inside it
//! (feature `melt-deploy-replica-lease-socket-on-provider-volume`). With a lease volume the sockets are bound in
//! its `volume_dir`, each create mounts the volume read-only at its `path`, and `MELT_CRED_SOCKET` names
//! `<path>/<seq>.sock`. Every replica sees the whole directory; the peer gate above keeps each off the others'.

use fastenv::backend::IncarnationId;
use fastenv::reservations::Replica;
use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeasePolicy, LeaseStore, SystemClock};
use melt_cred::socket::{LeaseServer, ServerHandle, ServerOptions};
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

/// The certificate authority the API server trusts for client certificates, as PEM.
pub struct WorkerCa {
    cert_pem: String,
    key_pem: Zeroizing<String>,
    /// The CA the replica trusts for the API server's certificate (`queue_api.ca_file`).
    server_ca_pem: String,
}

impl WorkerCa {
    /// Read the spec's `queue_api` files. The key is checked now, so a bad key refuses the wiring, not a start.
    pub fn from_files(q: &crate::deploy::QueueApiConn) -> Result<WorkerCa, String> {
        let read = |p: &Path, what: &str| {
            std::fs::read_to_string(p)
                .map_err(|e| format!("queue_api.{what}: cannot read {}: {e}", p.display()))
        };
        let ca = WorkerCa {
            cert_pem: read(&q.worker_ca_file, "worker_ca_file")?,
            key_pem: Zeroizing::new(read(&q.worker_ca_key_file, "worker_ca_key_file")?),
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

/// What a provider tells the scheduler about the processes of one incarnation: the root of its process tree.
/// The lease socket of an incarnation admits a peer only when that peer's pid is this root or descends from it.
pub trait ReplicaProcessBinding: Send + Sync {
    /// The pid of the incarnation's root process, or `None` when it is not running or not known (the peer is then
    /// refused).
    fn root_pid(&self, incarnation: &str) -> Option<u32>;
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
    uid: u32,
    /// Names the process each incarnation's socket admits. `None` on a provider that cannot, which refuses secrets.
    binding: Option<Arc<dyn ReplicaProcessBinding>>,
    /// The scaled service's secrets: name to host file. Read each time a replica is served.
    secrets: BTreeMap<String, PathBuf>,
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
    /// revoke what an earlier one enrolled.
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
            uid: own_uid()?,
            binding: None,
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

    /// Serve each of `secrets` (name to host file) on every replica's socket under its own scope. Refused by name
    /// when there are secrets and the provider gives no process binding: every native replica runs as the
    /// scheduler's uid, so without the binding a replica could lease another's secrets from its socket.
    pub fn with_secrets(
        mut self,
        secrets: BTreeMap<String, PathBuf>,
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
        // Each secret is read from its host file now and sealed in the store. The bytes stay in this process.
        for (name, host) in &self.secrets {
            let bytes = Zeroizing::new(
                std::fs::read(host)
                    .map_err(|e| format!("secret {name}: cannot read {}: {e}", host.display()))?,
            );
            store
                .put(&secret_scope(name), &bytes)
                .map_err(|e| format!("secret {name}: lease store: {e:?}"))?;
        }
        let mut server = LeaseServer::bind(&path, Arc::new(store), ServerOptions::default())
            .map_err(|e| format!("cannot bind {}: {e}", path.display()))?
            .with_log(Arc::new(|_: &str| {}));
        #[cfg(test)]
        let gated = !self
            .skip_process_gate
            .load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let gated = true;
        if let (true, Some(binding)) = (gated, self.binding.clone()) {
            let (inc, uid) = (inc.to_owned(), self.uid);
            server = server.with_peer_gate(Arc::new(move |pid, peer_uid| {
                peer_uid == uid
                    && binding
                        .root_pid(&inc)
                        .is_some_and(|root| pid_descends_from(pid, root))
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
