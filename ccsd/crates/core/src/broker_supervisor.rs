//! The daemon starts and supervises one `ccsd-pg-broker` or `ccsd-proxy` per configured
//! workload (feature `ccsd-daemon-supervises-pg-broker`, ADR 0013 "Broker
//! supervision").
//!
//! A broker instance serves one session (ADR 0013 step 1), and a session
//! exists only once it is bound. So a configured workload's broker starts when
//! core binds a session for that workload: the workload's own `SessionBind`,
//! the administrator's `OperatorSessionBind` (`ccsd-ctl session bind`), or a
//! `WatcherSessionBind` the daemon's enrolled fastenv watcher verified. The
//! daemon tells the supervisor through [`Supervisor::bound`].
//!
//! Which service ID names the workload. Without `fastenv_service` it is
//! [`workload_service_id`] of the workload's name, the ID `ccsd-ctl session
//! bind --workload` binds with. With `fastenv_service` it is
//! [`fastenv_service_id`] of that fastenv service label, the ID fastenv's
//! prepared record carries, and only that: a session bound on an
//! administrator's stated digest then starts no broker for the workload
//! (feature `ccsd-daemon-renews-from-fastenv`, the most conservative reading). A session bound
//! for the same workload later replaces the running broker: the old one is
//! stopped and a new one started with the new session.
//!
//! The supervisor restarts a broker that exits, after a backoff that starts
//! at [`RESTART_BACKOFF_MIN`] and doubles to [`RESTART_BACKOFF_MAX`]. A broker
//! that ran at least [`RESTART_BACKOFF_RESET`] resets the backoff. Core
//! still decides every connection, so a restarted broker of a closed session
//! gets nothing.
//!
//! **Which UID.** The broker runs as the configured broker UID and refuses any
//! other UID or root (`programs/ccsd_pg_broker.rs`). The daemon never uses sudo,
//! setuid binaries or a helper. Decided from canon, least privilege
//! ([`launch_path`]):
//!
//! * The daemon's own UID is the broker UID: it starts the broker directly
//!   ([`LaunchPath::SameUid`]). Core and broker then share a UID, as in the
//!   development evidence of ADR 0013.
//! * Otherwise the daemon starts it under the broker UID only when its
//!   effective capability set holds `CAP_SETUID` and `CAP_SETGID`
//!   ([`LaunchPath::SetUid`]). The child drops every supplementary group,
//!   sets the configured broker GID and then the broker UID before it runs
//!   the broker, so the broker holds no capability.
//! * Otherwise the daemon refuses to start, naming the broker UID, its own UID
//!   and the two capabilities ([`LaunchRefusal::NoSetUidCapability`]). The
//!   operator provisions them (for example a systemd unit's
//!   `AmbientCapabilities=CAP_SETUID CAP_SETGID`) or runs the broker by hand.
//!
//! Every broker is started with `PR_SET_PDEATHSIG` set to `SIGTERM`, so a
//! broker never outlives the supervisor thread that started it.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::proxy_workload::ProxyWorkload;

/// Domain of the service ID derived from a workload name. `ccsd-ctl session
/// bind --workload NAME` binds a session with this service ID.
pub const SERVICE_DOMAIN: &[u8] = b"ccsd-operator-workload-v1\0";
/// Longest workload name.
pub const MAX_WORKLOAD_NAME_LEN: usize = 128;
/// First wait before a broker that exited is started again.
pub const RESTART_BACKOFF_MIN: Duration = Duration::from_millis(250);
/// Longest wait between restarts.
pub const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// A broker that ran this long resets the backoff.
pub const RESTART_BACKOFF_RESET: Duration = Duration::from_secs(30);
/// How long a stopped broker gets after `SIGTERM` before `SIGKILL`.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often a supervisor thread looks at its broker.
const POLL: Duration = Duration::from_millis(100);

const CAP_SETGID: u32 = 6;
const CAP_SETUID: u32 = 7;

/// Whether `name` is a valid workload name: 1 to 128 of `A-Z a-z 0-9 - _ .`.
pub fn valid_workload_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_WORKLOAD_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The service ID of a named workload: the first 16 bytes of SHA-256 over
/// [`SERVICE_DOMAIN`] and the name.
pub fn workload_service_id(name: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(SERVICE_DOMAIN);
    h.update(name.as_bytes());
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

/// Domain of the service ID fastenv puts in a prepared record and a receipt
/// for a fastenv service label (`crates/fastenv/src/activation.rs`,
/// `service_id_bytes`, recorded in `crates/fastenv/docs/service-seam.md`).
/// ccsd does not link fastenv, so the derivation is repeated here and a unit
/// test compares the two.
pub const FASTENV_SERVICE_DOMAIN: &[u8] = b"fastenv-service-id-v1\0";

/// The service ID fastenv gives the service labeled `label`: the first 16
/// bytes of SHA-256 over [`FASTENV_SERVICE_DOMAIN`] and the label.
pub fn fastenv_service_id(label: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(FASTENV_SERVICE_DOMAIN);
    h.update(label.as_bytes());
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

/// One configured workload and the broker the daemon runs for it. The fields
/// are the `ccsd-pg-broker` flags, less the session, which comes from the
/// bind, and the core socket, which is the daemon's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadBroker {
    pub workload: String,
    /// The session's principal: a bind for another UID starts nothing.
    pub workload_uid: u32,
    pub broker_uid: u32,
    /// Needed only when the daemon starts the broker under another UID.
    pub broker_gid: Option<u32>,
    pub socket_dir: PathBuf,
    pub socket_number: u16,
    pub upstream: String,
    pub path: String,
    pub database: String,
    pub role: String,
    pub scopes: BTreeSet<String>,
    pub upstream_tls_ca: Option<PathBuf>,
    pub upstream_tls_name: Option<String>,
    pub channel_binding: Option<String>,
    /// The fastenv service label this workload runs as. When set, only a
    /// session bound to that fastenv service starts the broker.
    pub fastenv_service: Option<String>,
}

impl WorkloadBroker {
    /// The service ID a bind must carry to start this workload's broker.
    pub fn service_id(&self) -> [u8; 16] {
        match &self.fastenv_service {
            Some(label) => fastenv_service_id(label),
            None => workload_service_id(&self.workload),
        }
    }

    /// The broker's argv after the program name.
    pub fn broker_args(
        &self,
        core_socket: &Path,
        session: &[u8; 16],
        incarnation: &[u8; 16],
    ) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec![
            "--core-socket".into(),
            core_socket.into(),
            "--broker-uid".into(),
            self.broker_uid.to_string().into(),
            "--session-id".into(),
            hex::encode(session).into(),
            "--incarnation-id".into(),
            hex::encode(incarnation).into(),
            "--socket-dir".into(),
            self.socket_dir.clone().into(),
            "--socket-number".into(),
            self.socket_number.to_string().into(),
            "--upstream".into(),
            self.upstream.clone().into(),
            "--path".into(),
            self.path.clone().into(),
            "--database".into(),
            self.database.clone().into(),
            "--role".into(),
            self.role.clone().into(),
        ];
        for s in &self.scopes {
            a.push("--scope".into());
            a.push(s.into());
        }
        if let Some(ca) = &self.upstream_tls_ca {
            a.push("--upstream-tls-ca".into());
            a.push(ca.into());
        }
        if let Some(n) = &self.upstream_tls_name {
            a.push("--upstream-tls-name".into());
            a.push(n.into());
        }
        if let Some(b) = &self.channel_binding {
            a.push("--channel-binding".into());
            a.push(b.into());
        }
        a
    }
}

/// What the supervisor runs for one workload: a Postgres broker or an
/// execution proxy (feature `ccsd-m2-installer-starts-proxy-per-session`).
/// Both are started the same way, as the broker UID, one per bound session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Pg(WorkloadBroker),
    Proxy(ProxyWorkload),
}

impl Target {
    pub fn workload(&self) -> &str {
        match self {
            Self::Pg(w) => &w.workload,
            Self::Proxy(w) => &w.workload,
        }
    }

    pub fn workload_uid(&self) -> u32 {
        match self {
            Self::Pg(w) => w.workload_uid,
            Self::Proxy(w) => w.workload_uid,
        }
    }

    pub fn broker_uid(&self) -> u32 {
        match self {
            Self::Pg(w) => w.broker_uid,
            Self::Proxy(w) => w.broker_uid,
        }
    }

    pub fn broker_gid(&self) -> Option<u32> {
        match self {
            Self::Pg(w) => w.broker_gid,
            Self::Proxy(w) => w.broker_gid,
        }
    }

    pub fn service_id(&self) -> [u8; 16] {
        match self {
            Self::Pg(w) => w.service_id(),
            Self::Proxy(w) => w.service_id(),
        }
    }

    /// The program's name, for the log.
    pub fn program_name(&self) -> &'static str {
        match self {
            Self::Pg(_) => "ccsd-pg-broker",
            Self::Proxy(_) => "ccsd-proxy",
        }
    }

    fn args(&self, core: &Path, session: &[u8; 16], inc: &[u8; 16]) -> Vec<OsString> {
        match self {
            Self::Pg(w) => w.broker_args(core, session, inc),
            Self::Proxy(w) => w.proxy_args(core, session, inc),
        }
    }
}

/// How a child role is started: a program, and the fixed arguments put before
/// the role's own. A role built into another program is that program plus
/// leading words, such as `melt cred pg-broker` (feature
/// `ccsd-core-starts-child-roles-from-a-command`). The program is run by its
/// path. Each leading argument is passed as written, and no shell reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildCommand {
    pub program: PathBuf,
    pub leading: Vec<OsString>,
}

/// A program with no leading argument.
impl From<PathBuf> for ChildCommand {
    fn from(program: PathBuf) -> Self {
        Self {
            program,
            leading: Vec::new(),
        }
    }
}

/// The commands the supervisor starts.
#[derive(Debug, Clone, Default)]
pub struct Programs {
    pub pg_broker: ChildCommand,
    pub proxy: ChildCommand,
}

/// How the daemon starts a broker under its broker UID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPath {
    /// The daemon runs as the broker UID.
    SameUid,
    /// The daemon holds `CAP_SETUID` and `CAP_SETGID` and the child switches
    /// to this GID and UID before it runs the broker.
    SetUid { gid: u32 },
}

/// Why the daemon cannot start a broker under its broker UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchRefusal {
    /// A broker UID is never root.
    RootBroker,
    /// The daemon is another UID and lacks the capabilities to switch.
    NoSetUidCapability { broker_uid: u32, daemon_uid: u32 },
    /// The daemon could switch, but no broker GID is configured.
    NoBrokerGid { broker_uid: u32 },
}

impl std::fmt::Display for LaunchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RootBroker => write!(f, "a broker UID is never root (0)"),
            Self::NoSetUidCapability {
                broker_uid,
                daemon_uid,
            } => write!(
                f,
                "cannot start a broker as UID {broker_uid}: ccsd runs as UID {daemon_uid} \
                 without CAP_SETUID and CAP_SETGID; grant both to ccsd, run ccsd as UID \
                 {broker_uid}, or start the broker by hand as UID {broker_uid}"
            ),
            Self::NoBrokerGid { broker_uid } => write!(
                f,
                "broker_gid is required to start a broker as UID {broker_uid}, \
                 another UID than ccsd's"
            ),
        }
    }
}

/// Whether this process's effective capability set holds `cap`, from
/// `/proc/self/status`. Unreadable reads as not held.
fn has_capability(cap: u32) -> bool {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    s.lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|bits| bits & (1u64 << cap) != 0)
}

/// The least-privilege way to start a broker as `broker_uid`, or the reason
/// there is none.
pub fn launch_path(broker_uid: u32, broker_gid: Option<u32>) -> Result<LaunchPath, LaunchRefusal> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    launch_path_for(
        broker_uid,
        broker_gid,
        me,
        has_capability(CAP_SETUID) && has_capability(CAP_SETGID),
    )
}

fn launch_path_for(
    broker_uid: u32,
    broker_gid: Option<u32>,
    daemon_uid: u32,
    can_switch: bool,
) -> Result<LaunchPath, LaunchRefusal> {
    if broker_uid == 0 {
        return Err(LaunchRefusal::RootBroker);
    }
    if daemon_uid == broker_uid {
        return Ok(LaunchPath::SameUid);
    }
    if !can_switch {
        return Err(LaunchRefusal::NoSetUidCapability {
            broker_uid,
            daemon_uid,
        });
    }
    match broker_gid {
        Some(gid) if gid != 0 => Ok(LaunchPath::SetUid { gid }),
        _ => Err(LaunchRefusal::NoBrokerGid { broker_uid }),
    }
}

/// Where the supervisor writes its log lines.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Test-only switches that skip a safeguard, to show what it prevents.
#[cfg(test)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Defeat {
    /// Leave a broker that exited stopped.
    pub no_restart: bool,
}

/// What one workload's broker is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// The running broker's process ID.
    pub pid: Option<u32>,
    /// How many times a broker was started for this workload.
    pub starts: u64,
    /// The session the broker serves, once one is bound.
    pub session: Option<[u8; 16]>,
}

#[derive(Default)]
struct SlotState {
    assigned: Option<([u8; 16], [u8; 16])>,
    /// Raised by every bind, so the thread knows to replace its broker.
    generation: u64,
    status: Status,
}

struct Slot {
    cfg: Target,
    path: LaunchPath,
    state: Mutex<SlotState>,
    cv: Condvar,
}

struct Inner {
    core_socket: PathBuf,
    programs: Programs,
    log: Log,
    stop: AtomicBool,
    slots: Vec<Slot>,
    #[cfg(test)]
    defeat: Defeat,
}

/// Starts and supervises one broker per configured workload.
pub struct Supervisor {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Supervisor {
    /// Checks that every workload's broker can be started under its broker
    /// UID and starts one supervisor thread per workload. No broker runs until
    /// a session is bound for its workload.
    pub fn start(
        core_socket: PathBuf,
        program: ChildCommand,
        workloads: Vec<WorkloadBroker>,
        log: Log,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_targets(
            core_socket,
            Programs {
                pg_broker: program,
                proxy: ChildCommand::default(),
            },
            workloads.into_iter().map(Target::Pg).collect(),
            log,
        )
    }

    /// As [`Supervisor::start`], for Postgres brokers and execution proxies.
    pub fn start_targets(
        core_socket: PathBuf,
        programs: Programs,
        targets: Vec<Target>,
        log: Log,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_inner(
            core_socket,
            programs,
            targets,
            log,
            #[cfg(test)]
            Defeat::default(),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_for_test(
        core_socket: PathBuf,
        program: ChildCommand,
        workloads: Vec<WorkloadBroker>,
        log: Log,
        defeat: Defeat,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_inner(
            core_socket,
            Programs {
                pg_broker: program.clone(),
                proxy: program,
            },
            workloads.into_iter().map(Target::Pg).collect(),
            log,
            defeat,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_targets_for_test(
        core_socket: PathBuf,
        program: ChildCommand,
        targets: Vec<Target>,
        log: Log,
        defeat: Defeat,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_inner(
            core_socket,
            Programs {
                pg_broker: program.clone(),
                proxy: program,
            },
            targets,
            log,
            defeat,
        )
    }

    fn start_inner(
        core_socket: PathBuf,
        programs: Programs,
        workloads: Vec<Target>,
        log: Log,
        #[cfg(test)] defeat: Defeat,
    ) -> Result<Self, (String, LaunchRefusal)> {
        let mut slots = Vec::with_capacity(workloads.len());
        for w in workloads {
            let path = launch_path(w.broker_uid(), w.broker_gid())
                .map_err(|r| (w.workload().to_string(), r))?;
            slots.push(Slot {
                cfg: w,
                path,
                state: Mutex::new(SlotState::default()),
                cv: Condvar::new(),
            });
        }
        let inner = Arc::new(Inner {
            core_socket,
            programs,
            log,
            stop: AtomicBool::new(false),
            slots,
            #[cfg(test)]
            defeat,
        });
        let mut threads = Vec::new();
        for i in 0..inner.slots.len() {
            let inner2 = Arc::clone(&inner);
            let h = std::thread::Builder::new()
                .name(format!("ccsd-broker-{i}"))
                .spawn(move || supervise(&inner2, i));
            match h {
                Ok(h) => threads.push(h),
                Err(e) => {
                    (inner.log)(&format!("cannot start a supervisor thread: {e}"));
                }
            }
        }
        Ok(Self {
            inner,
            threads: Mutex::new(threads),
        })
    }

    /// Core bound `session_id` for `owner_uid`'s `service_id`. Starts the
    /// broker of the configured workload with that service and principal, or
    /// replaces its running broker. Returns whether a workload matched.
    pub fn bound(
        &self,
        owner_uid: u32,
        service_id: [u8; 16],
        session_id: [u8; 16],
        incarnation_id: [u8; 16],
    ) -> bool {
        let mut hit = false;
        for s in &self.inner.slots {
            if s.cfg.workload_uid() != owner_uid || s.cfg.service_id() != service_id {
                continue;
            }
            let mut st = s.state.lock().unwrap();
            st.assigned = Some((session_id, incarnation_id));
            st.generation += 1;
            drop(st);
            s.cv.notify_all();
            hit = true;
        }
        hit
    }

    /// What the broker of `workload` is doing, if it is configured.
    pub fn status(&self, workload: &str) -> Option<Status> {
        self.inner
            .slots
            .iter()
            .find(|s| s.cfg.workload() == workload)
            .map(|s| s.state.lock().unwrap().status.clone())
    }

    /// Stops every broker and every supervisor thread. Later binds start
    /// nothing.
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        for s in &self.inner.slots {
            // Take the lock so a thread between its check and its wait sees it.
            drop(s.state.lock().unwrap());
            s.cv.notify_all();
        }
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in threads {
            let _ = h.join();
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_broker(
    inner: &Inner,
    slot: &Slot,
    session: &[u8; 16],
    inc: &[u8; 16],
) -> std::io::Result<Child> {
    let command = match &slot.cfg {
        Target::Pg(_) => &inner.programs.pg_broker,
        Target::Proxy(_) => &inner.programs.proxy,
    };
    let mut cmd = Command::new(&command.program);
    cmd.args(&command.leading)
        .args(slot.cfg.args(&inner.core_socket, session, inc))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let switch = match slot.path {
        LaunchPath::SameUid => None,
        LaunchPath::SetUid { gid } => Some((gid, slot.cfg.broker_uid())),
    };
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (setgroups, setgid, setuid, prctl, getppid).
    unsafe {
        cmd.pre_exec(move || {
            if let Some((gid, uid)) = switch {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            // After the UID change, which clears it.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// Sends SIGTERM to our own child, waits [`STOP_GRACE`], then kills it.
fn terminate(child: &mut Child) {
    // SAFETY: kill on the pid of our own child, which we have not reaped.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

enum End {
    Exited(String),
    Replaced,
}

fn supervise(inner: &Inner, i: usize) {
    let slot = &inner.slots[i];
    let name = slot.cfg.workload();
    let prog = slot.cfg.program_name();
    let mut backoff = RESTART_BACKOFF_MIN;
    loop {
        // Wait for a bound session.
        let (generation, session, inc) = {
            let mut st = slot.state.lock().unwrap();
            loop {
                if inner.stop.load(Ordering::SeqCst) {
                    return;
                }
                if let Some((s, n)) = st.assigned {
                    break (st.generation, s, n);
                }
                st = slot.cv.wait(st).unwrap();
            }
        };
        let started = Instant::now();
        let mut child = match spawn_broker(inner, slot, &session, &inc) {
            Ok(c) => c,
            Err(e) => {
                (inner.log)(&format!(
                    "cannot start {prog} for workload {name}: {e}; retrying in {} ms",
                    backoff.as_millis()
                ));
                if wait_or_stop(inner, slot, backoff, generation) {
                    return;
                }
                backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
                continue;
            }
        };
        let pid = child.id();
        let starts = {
            let mut st = slot.state.lock().unwrap();
            st.status.pid = Some(pid);
            st.status.starts += 1;
            st.status.session = Some(session);
            st.status.starts
        };
        (inner.log)(&format!(
            "started {prog} for workload {name} as UID {} pid {pid} start {starts} session {}",
            slot.cfg.broker_uid(),
            hex::encode(session)
        ));
        // Watch it until it exits, a new session replaces it, or we stop.
        let end = loop {
            if inner.stop.load(Ordering::SeqCst) {
                terminate(&mut child);
                slot.state.lock().unwrap().status.pid = None;
                return;
            }
            match child.try_wait() {
                Ok(Some(status)) => break End::Exited(status.to_string()),
                Ok(None) => {}
                Err(e) => {
                    terminate(&mut child);
                    break End::Exited(format!("unobservable: {e}"));
                }
            }
            let st = slot.state.lock().unwrap();
            if st.generation != generation {
                drop(st);
                (inner.log)(&format!(
                    "a new session was bound for workload {name}; replacing broker pid {pid}"
                ));
                terminate(&mut child);
                break End::Replaced;
            }
            drop(slot.cv.wait_timeout(st, POLL).unwrap());
        };
        slot.state.lock().unwrap().status.pid = None;
        let End::Exited(status) = end else {
            backoff = RESTART_BACKOFF_MIN;
            continue;
        };
        if started.elapsed() >= RESTART_BACKOFF_RESET {
            backoff = RESTART_BACKOFF_MIN;
        }
        #[cfg(test)]
        if inner.defeat.no_restart {
            (inner.log)(&format!(
                "broker pid {pid} for workload {name} exited ({status}); not restarted"
            ));
            return;
        }
        (inner.log)(&format!(
            "{prog} pid {pid} for workload {name} exited ({status}); restarting in {} ms",
            backoff.as_millis()
        ));
        if wait_or_stop(inner, slot, backoff, generation) {
            return;
        }
        backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
    }
}

/// Waits `d`, ending early on a new bind. Returns whether to stop.
fn wait_or_stop(inner: &Inner, slot: &Slot, d: Duration, generation: u64) -> bool {
    let deadline = Instant::now() + d;
    let mut st = slot.state.lock().unwrap();
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            return true;
        }
        if st.generation != generation {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        st = slot.cv.wait_timeout(st, deadline - now).unwrap().0;
    }
}

#[cfg(test)]
#[path = "broker_supervisor_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "proxy_supervisor_tests.rs"]
mod proxy_tests;
