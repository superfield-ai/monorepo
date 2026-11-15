//! The daemon starts and supervises one `ccsd-monitor` process per configured
//! source (feature `ccsd-m4-monitor-process-and-incident-wire`, ADR 0006).
//!
//! The monitor is a separate OS process under the configured monitor UID. It
//! owns no durable state: it reads core's cursor over core's socket when it
//! starts, stores incidents through core, and reports health through core
//! (message types 92 to 97, `monitor_core::MonitorWire`). A monitor that dies
//! is started again, resumes from core's cursor, and finds the incidents
//! already stored deduplicated.
//!
//! **A dead monitor is a source that is unavailable.** The moment the
//! supervisor sees its process exit it calls the `on_down` hook. The shipped
//! `ccsd` binary makes that hook report the source unhealthy to core, as the
//! monitor's own UID, so a new activation or credential authorization is
//! refused (`SourcePaused`) at once. It does not wait for the 30-second health
//! age. The next healthy report from the restarted monitor lifts the pause by
//! itself. A freeze from an unattributed incident does not lift. A monitor that
//! is alive and silent is caught by the 30-second age instead.
//!
//! **Which UID.** The same least-privilege rule as the broker
//! ([`crate::broker_supervisor::launch_path`]): the daemon's own UID starts it
//! directly, another UID needs `CAP_SETUID` and `CAP_SETGID` and a configured
//! GID, and otherwise the daemon refuses to start naming both. The process is
//! started with `PR_SET_PDEATHSIG` set to `SIGTERM`, so it never outlives the
//! thread that started it.
//!
//! Restarts wait [`RESTART_BACKOFF_MIN`] at first and double to
//! [`RESTART_BACKOFF_MAX`]. A monitor that ran at least [`RESTART_BACKOFF_RESET`]
//! resets it.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::broker_supervisor::valid_workload_name;
pub use crate::broker_supervisor::{launch_path, LaunchPath, LaunchRefusal, Log};

/// First wait before a monitor that exited is started again.
pub const RESTART_BACKOFF_MIN: Duration = Duration::from_millis(250);
/// Longest wait between restarts.
pub const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// A monitor that ran this long resets the backoff.
pub const RESTART_BACKOFF_RESET: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

/// What kind of raw source the monitor reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// One configured agent log file (`file_source`).
    File,
    /// A capture spool directory (`log_source::SpoolSource`).
    Spool,
    /// The execution proxy's events over a Unix socket the monitor binds
    /// (`proxy_receiver`). `path` is the socket.
    Proxy,
    /// A container's raw json-file stdout log (`capture_source`).
    Container,
    /// One CI job's raw log file (`capture_source`).
    Ci,
    /// One terminal capture (`script(1)` typescript, `capture_source`).
    Terminal,
}

impl SourceKind {
    pub fn name(self) -> &'static str {
        match self {
            SourceKind::File => "file",
            SourceKind::Spool => "spool",
            SourceKind::Proxy => "proxy",
            SourceKind::Container => "container",
            SourceKind::Ci => "ci",
            SourceKind::Terminal => "terminal",
        }
    }
}

/// One source the daemon runs a monitor for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorSpec {
    /// The registered source id core's cursor and health are keyed by.
    pub source: String,
    /// The monitor UID core is configured with.
    pub uid: u32,
    /// Needed only when the monitor UID is not the daemon's.
    pub gid: Option<u32>,
    pub kind: SourceKind,
    /// The log file or the spool directory.
    pub path: PathBuf,
    /// A file of 64 hex digits, the key the detector's fingerprints use. It
    /// stays in the monitor process and is never sent to core.
    pub fingerprint_key_file: PathBuf,
    /// Optional operator-provisioned fixture-grade attribution: a JSON file of
    /// `[{"lease": HEX32, "secret_file": PATH}]`. Without it the detector has
    /// no known secret, and every hit is a pattern guess that freezes the
    /// source instead of denying a lease.
    pub known_secrets_file: Option<PathBuf>,
    /// Milliseconds between passes.
    pub poll_ms: u64,
}

impl MonitorSpec {
    /// The arguments of the `ccsd-monitor` process.
    pub fn monitor_args(&self, core_socket: &Path) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec![
            "--core-socket".into(),
            core_socket.into(),
            "--monitor-uid".into(),
            self.uid.to_string().into(),
            "--source".into(),
            self.source.clone().into(),
            "--kind".into(),
            self.kind.name().into(),
            "--path".into(),
            self.path.clone().into(),
            "--fingerprint-key-file".into(),
            self.fingerprint_key_file.clone().into(),
            "--poll-ms".into(),
            self.poll_ms.to_string().into(),
        ];
        if let Some(k) = &self.known_secrets_file {
            a.push("--known-secrets-file".into());
            a.push(k.clone().into());
        }
        a
    }
}

/// One `--monitor` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MonitorFile {
    source: String,
    uid: u32,
    #[serde(default)]
    gid: Option<u32>,
    kind: String,
    path: PathBuf,
    fingerprint_key_file: PathBuf,
    #[serde(default)]
    known_secrets_file: Option<PathBuf>,
    #[serde(default)]
    poll_ms: Option<u64>,
}

/// Reads and checks one `--monitor` file. A JSON document, read by the daemon
/// from the operator's own configuration, with unknown fields refused.
pub fn spec_from_file(file: &str) -> Result<MonitorSpec, String> {
    let bad = |e: String| format!("--monitor {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let f: MonitorFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if !valid_workload_name(&f.source) {
        return Err(bad(format!(
            "invalid source {:?} (1 to 128 of A-Z a-z 0-9 - _ .)",
            f.source
        )));
    }
    if f.uid == 0 {
        return Err(bad("uid is never root (0)".into()));
    }
    if f.gid == Some(0) {
        return Err(bad("gid is never root (0)".into()));
    }
    let kind = match f.kind.as_str() {
        "file" => SourceKind::File,
        "spool" => SourceKind::Spool,
        "proxy" => SourceKind::Proxy,
        "container" => SourceKind::Container,
        "ci" => SourceKind::Ci,
        "terminal" => SourceKind::Terminal,
        other => {
            return Err(bad(format!(
                "kind must be file, spool, proxy, container, ci or terminal, got {other:?}"
            )))
        }
    };
    for (name, p) in [
        ("path", Some(&f.path)),
        ("fingerprint_key_file", Some(&f.fingerprint_key_file)),
        ("known_secrets_file", f.known_secrets_file.as_ref()),
    ] {
        if p.is_some_and(|p| !p.is_absolute()) {
            return Err(bad(format!("{name} must be an absolute path")));
        }
    }
    let poll_ms = f.poll_ms.unwrap_or(500);
    if poll_ms == 0 {
        return Err(bad("poll_ms must be positive".into()));
    }
    Ok(MonitorSpec {
        source: f.source,
        uid: f.uid,
        gid: f.gid,
        kind,
        path: f.path,
        fingerprint_key_file: f.fingerprint_key_file,
        known_secrets_file: f.known_secrets_file,
        poll_ms,
    })
}

/// What one source's monitor is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// The running monitor's process ID.
    pub pid: Option<u32>,
    /// How many times a monitor was started for this source.
    pub starts: u64,
    /// How many times a running monitor was seen to exit.
    pub exits: u64,
}

/// Called each time a monitor process is seen to be gone, before it is started
/// again.
pub type OnDown = Arc<dyn Fn(&MonitorSpec) + Send + Sync>;

/// Test-only switches that skip a safeguard, to show what it prevents.
#[cfg(test)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Defeat {
    /// Do not tell anyone a monitor is gone.
    pub no_down_report: bool,
}

struct Slot {
    spec: MonitorSpec,
    path: LaunchPath,
    status: Mutex<Status>,
}

struct Inner {
    core_socket: PathBuf,
    program: PathBuf,
    backoff_min: Duration,
    on_down: OnDown,
    log: Log,
    stop: AtomicBool,
    wake: (Mutex<()>, Condvar),
    slots: Vec<Slot>,
    #[cfg(test)]
    defeat: Defeat,
    #[cfg(test)]
    prefix: Vec<OsString>,
}

/// Starts and supervises one monitor per configured source.
pub struct MonitorSupervisor {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl MonitorSupervisor {
    /// Checks that every monitor can be started under its UID and starts one
    /// supervisor thread per source, which starts the monitor at once.
    pub fn start(
        core_socket: PathBuf,
        program: PathBuf,
        specs: Vec<MonitorSpec>,
        backoff_min: Duration,
        on_down: OnDown,
        log: Log,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_inner(
            core_socket,
            program,
            specs,
            backoff_min,
            on_down,
            log,
            #[cfg(test)]
            Defeat::default(),
            #[cfg(test)]
            Vec::new(),
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_for_test(
        core_socket: PathBuf,
        program: PathBuf,
        prefix: Vec<OsString>,
        specs: Vec<MonitorSpec>,
        backoff_min: Duration,
        on_down: OnDown,
        log: Log,
        defeat: Defeat,
    ) -> Result<Self, (String, LaunchRefusal)> {
        Self::start_inner(
            core_socket,
            program,
            specs,
            backoff_min,
            on_down,
            log,
            defeat,
            prefix,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        core_socket: PathBuf,
        program: PathBuf,
        specs: Vec<MonitorSpec>,
        backoff_min: Duration,
        on_down: OnDown,
        log: Log,
        #[cfg(test)] defeat: Defeat,
        #[cfg(test)] prefix: Vec<OsString>,
    ) -> Result<Self, (String, LaunchRefusal)> {
        let mut slots = Vec::with_capacity(specs.len());
        for s in specs {
            let path = launch_path(s.uid, s.gid).map_err(|r| (s.source.clone(), r))?;
            slots.push(Slot {
                spec: s,
                path,
                status: Mutex::new(Status::default()),
            });
        }
        let inner = Arc::new(Inner {
            core_socket,
            program,
            backoff_min,
            on_down,
            log,
            stop: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
            slots,
            #[cfg(test)]
            defeat,
            #[cfg(test)]
            prefix,
        });
        let mut threads = Vec::new();
        for i in 0..inner.slots.len() {
            let inner2 = Arc::clone(&inner);
            match std::thread::Builder::new()
                .name(format!("ccsd-monitor-{i}"))
                .spawn(move || supervise(&inner2, i))
            {
                Ok(h) => threads.push(h),
                Err(e) => (inner.log)(&format!("cannot start a monitor supervisor thread: {e}")),
            }
        }
        Ok(Self {
            inner,
            threads: Mutex::new(threads),
        })
    }

    /// What the monitor of `source` is doing, if it is configured.
    pub fn status(&self, source: &str) -> Option<Status> {
        self.inner
            .slots
            .iter()
            .find(|s| s.spec.source == source)
            .map(|s| s.status.lock().unwrap().clone())
    }

    /// Stops every monitor and every supervisor thread.
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        drop(self.inner.wake.0.lock().unwrap());
        self.inner.wake.1.notify_all();
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in threads {
            let _ = h.join();
        }
    }
}

impl Drop for MonitorSupervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_monitor(inner: &Inner, slot: &Slot) -> std::io::Result<Child> {
    let mut cmd = Command::new(&inner.program);
    #[cfg(test)]
    cmd.args(&inner.prefix);
    cmd.args(slot.spec.monitor_args(&inner.core_socket))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let switch = match slot.path {
        LaunchPath::SameUid => None,
        LaunchPath::SetUid { gid } => Some((gid, slot.spec.uid)),
    };
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (setgroups, setgid, setuid, prctl).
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
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// SIGTERM to our own child, a grace period, then SIGKILL.
pub(crate) fn terminate(child: &mut Child) {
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

/// Sleeps up to `d`, returning early when the supervisor is stopped.
fn nap(inner: &Inner, d: Duration) {
    let (m, cv) = &inner.wake;
    let g = m.lock().unwrap();
    if !inner.stop.load(Ordering::SeqCst) {
        let _ = cv.wait_timeout(g, d);
    }
}

fn down(inner: &Inner, slot: &Slot) {
    #[cfg(test)]
    if inner.defeat.no_down_report {
        return;
    }
    (inner.on_down)(&slot.spec);
}

fn supervise(inner: &Inner, i: usize) {
    let slot = &inner.slots[i];
    let name = &slot.spec.source;
    let mut backoff = inner.backoff_min;
    while !inner.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        match spawn_monitor(inner, slot) {
            Ok(mut child) => {
                let pid = child.id();
                {
                    let mut st = slot.status.lock().unwrap();
                    st.pid = Some(pid);
                    st.starts += 1;
                    (inner.log)(&format!(
                        "monitor {name:?}: started pid {pid} (start {})",
                        st.starts
                    ));
                }
                loop {
                    if inner.stop.load(Ordering::SeqCst) {
                        terminate(&mut child);
                        slot.status.lock().unwrap().pid = None;
                        return;
                    }
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            (inner.log)(&format!("monitor {name:?}: pid {pid} exited ({st})"));
                            break;
                        }
                        Ok(None) => std::thread::sleep(POLL),
                        Err(e) => {
                            (inner.log)(&format!("monitor {name:?}: cannot wait: {e}"));
                            terminate(&mut child);
                            break;
                        }
                    }
                }
                let mut st = slot.status.lock().unwrap();
                st.pid = None;
                st.exits += 1;
            }
            Err(e) => (inner.log)(&format!("monitor {name:?}: cannot start: {e}")),
        }
        // The source is unavailable from this moment, not 30 seconds later.
        down(inner, slot);
        if started.elapsed() >= RESTART_BACKOFF_RESET {
            backoff = inner.backoff_min;
        }
        nap(inner, backoff);
        backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
    }
}

#[cfg(test)]
#[path = "monitor_supervisor_tests.rs"]
mod tests;
