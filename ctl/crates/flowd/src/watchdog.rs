//! Authority-controlled external runtime watchdog (docs/flowd-transports.md §8.3).
//!
//! Two layers live here:
//!
//! * [`AttemptWatchdog`] (`execution-watchdog`): the client of the
//!   **independent `flowd-watchdog` process** (`crates/flowd-watchdog`,
//!   `docs/technical/daemon.md` §4.2). `AttemptEngine::begin` arms the
//!   attempt (deterministic runtime name, immutable attempt deadline)
//!   and refuses to create any runtime until it holds the `Armed` ack;
//!   `submit_step` renews the lease to the step deadline; `stop` disarms
//!   with whether termination was confirmed. The watchdog bounds the
//!   attempt even when this process is stuck or dead.
//! * [`WatchdogManager`]: the older per-step record + detached
//!   `flowd watchdog --record` supervisor. Kept as a secondary bound; it
//!   runs *from this binary* and is therefore not what the spec means by
//!   independent.

pub use forge_flowd_protocol::{OperationId, WatchdogRecord, WatchdogRuntimeKind, WatchdogStatus};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use flowd_watchdog::{EntryStatus as WatchdogEntryStatus, StatusReport as WatchdogReport};

/// Default watchdog grace period between SIGTERM and SIGKILL / docker stop and rm (5s).
pub const WATCHDOG_TERMINATION_GRACE_SECS: u64 = 5;

/// The engine's view of the independent watchdog. `arm` must return the
/// `Armed` lease before any runtime is created; every error is a refusal
/// to start.
pub trait AttemptWatchdog: Send + Sync {
    fn arm(&self, attempt_id: &str, runtime_name: &str, max_deadline: u64) -> Result<u64, String>;
    fn renew(&self, attempt_id: &str, lease_until: u64) -> Result<u64, String>;
    /// `Ok(confirmed)`: whether the watchdog now considers termination
    /// confirmed (it probes itself when flowd could not confirm).
    fn disarm(&self, attempt_id: &str, termination_confirmed: bool) -> Result<bool, String>;
    fn status(&self) -> Result<WatchdogReport, String>;
}

/// The production implementation: `flowd-watchdog`'s socket.
impl AttemptWatchdog for flowd_watchdog::WatchdogClient {
    fn arm(&self, attempt_id: &str, runtime_name: &str, max_deadline: u64) -> Result<u64, String> {
        flowd_watchdog::WatchdogClient::arm(self, attempt_id, runtime_name, None, max_deadline)
    }
    fn renew(&self, attempt_id: &str, lease_until: u64) -> Result<u64, String> {
        flowd_watchdog::WatchdogClient::renew(self, attempt_id, lease_until, None)
    }
    fn disarm(&self, attempt_id: &str, termination_confirmed: bool) -> Result<bool, String> {
        flowd_watchdog::WatchdogClient::disarm(self, attempt_id, termination_confirmed)
    }
    fn status(&self) -> Result<WatchdogReport, String> {
        flowd_watchdog::WatchdogClient::status(self)
    }
}

/// An in-process [`flowd_watchdog::Core`] spoken to directly: the
/// engine's default for embedding and tests. It issues real `Armed`
/// acks against a registry but runs no enforcement ticker, so it bounds
/// nothing by itself — production wiring goes through
/// [`production_watchdog`].
pub struct LocalAttemptWatchdog {
    core: Arc<flowd_watchdog::Core>,
    token: String,
}

impl LocalAttemptWatchdog {
    pub fn new(core: Arc<flowd_watchdog::Core>, token: String) -> Self {
        LocalAttemptWatchdog { core, token }
    }

    /// A registry-less-by-default core under `storage_dir/watchdog-local`.
    pub fn in_dir(storage_dir: &Path) -> Result<Self, String> {
        let registry = flowd_watchdog::Registry::open(
            &storage_dir.join("watchdog-local").join("registry.json"),
        )?;
        let token = format!("local-{}", std::process::id());
        let core = flowd_watchdog::Core::new(
            registry,
            Arc::new(flowd_watchdog::DockerRuntime) as Arc<dyn flowd_watchdog::Runtime>,
            token.clone(),
            flowd_watchdog::Timings::default(),
        );
        Ok(Self::new(Arc::new(core), token))
    }

    pub fn core(&self) -> &Arc<flowd_watchdog::Core> {
        &self.core
    }
}

impl AttemptWatchdog for LocalAttemptWatchdog {
    fn arm(&self, attempt_id: &str, runtime_name: &str, max_deadline: u64) -> Result<u64, String> {
        match self.core.handle(flowd_watchdog::Request::Arm {
            attempt_id: attempt_id.into(),
            runtime_name: runtime_name.into(),
            runtime_identity: None,
            max_deadline,
        }) {
            flowd_watchdog::Response::Armed { lease_until } => Ok(lease_until),
            other => Err(format!("watchdog did not arm: {other:?}")),
        }
    }
    fn renew(&self, attempt_id: &str, lease_until: u64) -> Result<u64, String> {
        match self.core.handle(flowd_watchdog::Request::Renew {
            attempt_id: attempt_id.into(),
            lease_until,
            token: self.token.clone(),
            runtime_identity: None,
        }) {
            flowd_watchdog::Response::Renewed { lease_until } => Ok(lease_until),
            flowd_watchdog::Response::Refused { reason } => {
                Err(format!("watchdog refused renewal: {reason}"))
            }
            other => Err(format!("watchdog did not renew: {other:?}")),
        }
    }
    fn disarm(&self, attempt_id: &str, termination_confirmed: bool) -> Result<bool, String> {
        match self.core.handle(flowd_watchdog::Request::Disarm {
            attempt_id: attempt_id.into(),
            termination_confirmed,
        }) {
            flowd_watchdog::Response::Disarmed {
                termination_confirmed,
            } => Ok(termination_confirmed),
            other => Err(format!("watchdog did not disarm: {other:?}")),
        }
    }
    fn status(&self) -> Result<WatchdogReport, String> {
        Ok(self.core.report())
    }
}

/// What `main.rs` installs. The external `flowd-watchdog` service beside
/// `flowd_socket` is used when it answers `Status`. Otherwise flowd runs
/// the same watchdog server **inside its own process** on that socket
/// (registry under `storage_dir/watchdog`), with the enforcement ticker,
/// and says so on stderr: every attempt is still armed and bounded, but
/// the bound dies with flowd, so the node is reported `degraded` until
/// the real unit is running.
pub fn production_watchdog(
    flowd_socket: &Path,
    storage_dir: &Path,
) -> Result<(Arc<dyn AttemptWatchdog>, bool), String> {
    let (socket, token) = flowd_watchdog::WatchdogConfig::beside_flowd_socket(flowd_socket);
    let client = flowd_watchdog::WatchdogClient::new(&socket, &token);
    if client.status().is_ok() {
        return Ok((Arc::new(client), true));
    }
    let registry =
        flowd_watchdog::Registry::open(&storage_dir.join("watchdog").join("registry.json"))?;
    let secret = flowd_watchdog::server::write_token(&token)?;
    let core = Arc::new(flowd_watchdog::Core::new(
        registry,
        Arc::new(flowd_watchdog::DockerRuntime) as Arc<dyn flowd_watchdog::Runtime>,
        secret,
        flowd_watchdog::Timings::default(),
    ));
    core.reconcile_startup();
    let _server = flowd_watchdog::server::spawn(
        Arc::clone(&core),
        &socket,
        std::time::Duration::from_millis(250),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while client.status().is_err() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    eprintln!(
        "flowd: no external flowd-watchdog at {}; running the watchdog in-process \
         (bound dies with flowd; enable flowd-watchdog.service)",
        socket.display()
    );
    Ok((Arc::new(client), false))
}

/// Watchdog manager responsible for persisting watchdog records, arming external
/// supervisory processes, disarming upon clean exit, and reconciling state on restart.
#[derive(Debug, Clone)]
pub struct WatchdogManager {
    watchdogs_dir: PathBuf,
    simulated: Arc<AtomicBool>,
}

impl WatchdogManager {
    pub fn new(storage_dir: &Path) -> Self {
        let watchdogs_dir = storage_dir.join("watchdogs");
        let _ = std::fs::create_dir_all(&watchdogs_dir);
        WatchdogManager {
            watchdogs_dir,
            simulated: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_simulated(self, simulated: bool) -> Self {
        self.simulated.store(simulated, Ordering::SeqCst);
        self
    }

    pub fn watchdogs_dir(&self) -> &Path {
        &self.watchdogs_dir
    }

    /// Arm an external watchdog before execution/builder starts.
    /// The record is persisted atomically before the external supervisor is launched.
    pub fn arm(
        &self,
        execution_id: OperationId,
        runtime_kind: WatchdogRuntimeKind,
        target_identity: String,
        absolute_deadline: u64,
        now: u64,
    ) -> Result<WatchdogRecord, String> {
        let watchdog_id = format!("wd-{}", OperationId::new());
        let record = WatchdogRecord {
            watchdog_id: watchdog_id.clone(),
            execution_id,
            runtime_kind,
            target_identity,
            absolute_deadline,
            armed_at: now,
            disarmed: false,
            status: WatchdogStatus::Armed,
        };

        let path = self.watchdogs_dir.join(format!("{}.json", watchdog_id));
        let data = serde_json::to_vec_pretty(&record)
            .map_err(|e| format!("cannot serialize watchdog record: {}", e))?;
        write_atomic(&path, &data)?;

        // If not running in simulated unit test mode, spawn the external watchdog process
        if !self.simulated.load(Ordering::SeqCst) {
            // The watchdog is this same binary, found where it runs from. A
            // path that cannot be read is an error, not a guess at an
            // install location.
            let current_exe = std::env::current_exe()
                .map_err(|e| format!("cannot locate the running flowd binary: {e}"))?;
            // Spawn detached external process
            let _ = Command::new(&current_exe)
                .args(["watchdog", "--record", path.to_str().unwrap_or_default()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }

        Ok(record)
    }

    /// Disarm an active watchdog upon clean workload completion.
    pub fn disarm(&self, watchdog_id: &str) -> Result<(), String> {
        let path = self.watchdogs_dir.join(format!("{}.json", watchdog_id));
        if !path.exists() {
            return Ok(());
        }
        let data = std::fs::read(&path)
            .map_err(|e| format!("cannot read watchdog record {}: {}", path.display(), e))?;
        let mut record: WatchdogRecord = serde_json::from_slice(&data)
            .map_err(|e| format!("cannot parse watchdog record: {}", e))?;

        record.disarmed = true;
        record.status = WatchdogStatus::Disarmed;

        let updated = serde_json::to_vec_pretty(&record)
            .map_err(|e| format!("cannot serialize watchdog record: {}", e))?;
        write_atomic(&path, &updated)?;
        Ok(())
    }

    /// Load a watchdog record by ID.
    pub fn load(&self, watchdog_id: &str) -> Result<Option<WatchdogRecord>, String> {
        let path = self.watchdogs_dir.join(format!("{}.json", watchdog_id));
        if !path.exists() {
            return Ok(None);
        }
        let data = std::fs::read(&path)
            .map_err(|e| format!("cannot read watchdog record {}: {}", path.display(), e))?;
        let record: WatchdogRecord = serde_json::from_slice(&data)
            .map_err(|e| format!("cannot parse watchdog record: {}", e))?;
        Ok(Some(record))
    }

    /// Reconcile watchdogs after daemon restart or fault injection.
    /// Any watchdog remaining in `Armed` status where `now >= absolute_deadline`
    /// enforces termination of the owned workload and transitions to `Triggered`.
    pub fn reconcile_watchdogs(&self, now: u64) -> Result<Vec<WatchdogRecord>, String> {
        let mut triggered = Vec::new();
        if !self.watchdogs_dir.exists() {
            return Ok(triggered);
        }

        let entries = std::fs::read_dir(&self.watchdogs_dir)
            .map_err(|e| format!("cannot read watchdogs dir: {}", e))?;

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(data) = std::fs::read(&path) {
                    if let Ok(mut record) = serde_json::from_slice::<WatchdogRecord>(&data) {
                        if record.status == WatchdogStatus::Armed && !record.disarmed {
                            if now >= record.absolute_deadline {
                                // Deadline expired while daemon was down or unresponsive: terminate
                                execute_termination(&record);
                                record.status = WatchdogStatus::Triggered;
                                let updated =
                                    serde_json::to_vec_pretty(&record).unwrap_or_default();
                                let _ = write_atomic(&path, &updated);
                                triggered.push(record);
                            } else {
                                // Deadline has not expired yet: external watchdog or daemon startup
                                // ensures workload supervision is preserved.
                            }
                        }
                    }
                }
            }
        }
        Ok(triggered)
    }
}

/// Execute authority-controlled termination of the target runtime identity.
pub fn execute_termination(record: &WatchdogRecord) {
    match record.runtime_kind {
        WatchdogRuntimeKind::DockerContainer => {
            // Find and stop containers with matching label
            let label = &record.target_identity;
            let output = Command::new("docker")
                .args(["ps", "-q", "--filter", &format!("label={}", label)])
                .output();
            if let Ok(out) = output {
                let ids = String::from_utf8_lossy(&out.stdout);
                for id in ids.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    let _ = Command::new("docker")
                        .args(["stop", "-t", "2", id])
                        .output();
                    let _ = Command::new("docker").args(["kill", id]).output();
                    let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
                }
            }
        }
        WatchdogRuntimeKind::ProcessTree => {
            // Parse target PID or process group and send SIGTERM then SIGKILL
            if let Ok(pid) = record.target_identity.parse::<i32>() {
                unsafe {
                    // Try killing process group first, fallback to process
                    let _ = libc::kill(-pid, libc::SIGTERM);
                    let _ = libc::kill(pid, libc::SIGTERM);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let _ = libc::kill(-pid, libc::SIGKILL);
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        WatchdogRuntimeKind::Simulated => {
            // Unit testing target
        }
    }
}

/// Run external watchdog CLI monitor loop (`flowd watchdog --record <path>`).
pub fn run_watchdog_loop(record_path: &Path) -> Result<(), String> {
    loop {
        if !record_path.exists() {
            return Ok(());
        }
        let data = std::fs::read(record_path)
            .map_err(|e| format!("cannot read watchdog record: {}", e))?;
        let mut record: WatchdogRecord = serde_json::from_slice(&data)
            .map_err(|e| format!("cannot parse watchdog record: {}", e))?;

        if record.disarmed || record.status != WatchdogStatus::Armed {
            return Ok(());
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        if now >= record.absolute_deadline {
            // Deadline arrived: terminate target
            execute_termination(&record);
            record.status = WatchdogStatus::Triggered;
            let updated = serde_json::to_vec_pretty(&record)
                .map_err(|e| format!("cannot serialize watchdog record: {}", e))?;
            write_atomic(record_path, &updated)?;
            return Ok(());
        }

        let remaining = record.absolute_deadline.saturating_sub(now);
        let sleep_duration = std::time::Duration::from_secs(remaining.min(1));
        std::thread::sleep(sleep_duration);
    }
}

fn write_atomic(target: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let temp_name = format!(
        "{}.tmp.{}",
        target.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        std::process::id()
    );
    let temp_path = parent.join(temp_name);

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temp_path)
        .map_err(|e| format!("cannot create temp file {}: {}", temp_path.display(), e))?;

    file.write_all(data)
        .map_err(|e| format!("cannot write temp file: {}", e))?;
    file.flush()
        .map_err(|e| format!("cannot flush temp file: {}", e))?;
    file.sync_all()
        .map_err(|e| format!("cannot sync temp file: {}", e))?;
    drop(file);

    std::fs::rename(&temp_path, target).map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        format!(
            "cannot rename temp file {} to {}: {}",
            temp_path.display(),
            target.display(),
            e
        )
    })?;

    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flowd-watchdog-test-{}-{}-{}",
            std::process::id(),
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn arm_and_disarm_lifecycle() {
        let dir = scratch_dir("lifecycle");
        let mgr = WatchdogManager::new(&dir).with_simulated(true);

        let op_id = OperationId::new();
        let record = mgr
            .arm(
                op_id,
                WatchdogRuntimeKind::Simulated,
                "label-123".to_string(),
                2000,
                1000,
            )
            .unwrap();

        assert_eq!(record.status, WatchdogStatus::Armed);
        assert!(!record.disarmed);

        let loaded = mgr.load(&record.watchdog_id).unwrap().unwrap();
        assert_eq!(loaded.watchdog_id, record.watchdog_id);
        assert_eq!(loaded.status, WatchdogStatus::Armed);

        mgr.disarm(&record.watchdog_id).unwrap();
        let after = mgr.load(&record.watchdog_id).unwrap().unwrap();
        assert!(after.disarmed);
        assert_eq!(after.status, WatchdogStatus::Disarmed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_triggers_expired_watchdog() {
        let dir = scratch_dir("expired");
        let mgr = WatchdogManager::new(&dir).with_simulated(true);

        let op_id = OperationId::new();
        let record = mgr
            .arm(
                op_id,
                WatchdogRuntimeKind::Simulated,
                "label-exp".to_string(),
                1500, // deadline
                1000, // armed_at
            )
            .unwrap();

        // At now = 1400: not expired
        let triggered = mgr.reconcile_watchdogs(1400).unwrap();
        assert!(triggered.is_empty());

        // At now = 1600: expired!
        let triggered = mgr.reconcile_watchdogs(1600).unwrap();
        assert_eq!(triggered.len(), 1);
        assert_eq!(triggered[0].watchdog_id, record.watchdog_id);

        let after = mgr.load(&record.watchdog_id).unwrap().unwrap();
        assert_eq!(after.status, WatchdogStatus::Triggered);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
