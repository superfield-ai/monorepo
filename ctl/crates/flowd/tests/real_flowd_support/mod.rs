//! A scratch dogfood install the real `flowd` binary serves
//! (`flowd-tenant-isolation-and-merge-lock-leak`), the shape
//! `gate_policy_reload.rs` uses: paths owned by this process, at the modes the
//! self-check requires. Shared by `lazy_spawn.rs` and `tenant_isolation.rs`.
#![allow(dead_code)]

use forge_core::bound::wire;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn flowd_binary() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
}

pub fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub struct ScratchInstall {
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub policy_path: PathBuf,
    pub socket_path: PathBuf,
}

impl Drop for ScratchInstall {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// `gate: set-ci` is granted to this uid for any project.
pub fn build_scratch_install(name: &str) -> ScratchInstall {
    // Short: the socket path has to fit `SUN_LEN` (107 bytes).
    let dir = std::env::temp_dir().join(format!(
        "fts-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let etc_dir = dir.join("etc/flowd");
    std::fs::create_dir_all(&etc_dir).unwrap();
    let run_dir = dir.join("run/flowd");
    let run_root = run_dir.join("runs");
    std::fs::create_dir_all(&run_root).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o750)).unwrap();
    let socket_path = run_dir.join("flowd.sock");
    let cache_root = dir.join("var/lib/flowd/cache");
    std::fs::create_dir_all(&cache_root).unwrap();
    std::fs::set_permissions(&cache_root, std::fs::Permissions::from_mode(0o2770)).unwrap();
    let log_root = dir.join("var/log/flowd");
    std::fs::create_dir_all(&log_root).unwrap();
    for name in ["gate-audit.jsonl", "runs.jsonl"] {
        let path = log_root.join(name);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let secrets_dir = etc_dir.join("secrets");
    std::fs::create_dir_all(&secrets_dir).unwrap();
    std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let push_key = etc_dir.join("push-key");
    std::fs::write(&push_key, b"").unwrap();
    std::fs::set_permissions(&push_key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let policy_path = etc_dir.join("policy.yaml");
    std::fs::write(
        &policy_path,
        format!(
            "gate:\n  - uid: {uid}\n    project: \"*\"\n    commands: [set-ci]\n    features: [\"*\"]\n",
            uid = own_uid()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&policy_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config_path = etc_dir.join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "socket: {socket}\ncache_root: {cache}\nrun_root: {run}\nlog_root: {log}\nidle_timeout_secs: 60\n",
            socket = socket_path.display(),
            cache = cache_root.display(),
            run = run_root.display(),
            log = log_root.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    ScratchInstall {
        dir,
        config_path,
        policy_path,
        socket_path,
    }
}

pub fn wait_for_socket(socket_path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The cross-process lock every test that starts a real flowd takes: a real
/// flowd reconciles every `flowd.run` container on the host at startup.
pub fn lock_against_concurrent_reconcile_orphans_tests() -> std::fs::File {
    let path = std::env::temp_dir().join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process test lock file");
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    assert_eq!(rc, 0, "flock({}) failed", path.display());
    file
}

pub fn send_gate(socket_path: &Path, repo: &Path, feature_id: &str) -> wire::GateResponse {
    let mut stream = std::os::unix::net::UnixStream::connect(socket_path).unwrap();
    let request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: "set-ci".to_string(),
        project: "ctl".to_string(),
        feature_id: feature_id.to_string(),
        repo: repo.display().to_string(),
        args: serde_json::json!({}),
        session_token: None,
        admitted_session_id: None,
    };
    wire::write_frame(&mut stream, &serde_json::to_vec(&request).unwrap()).unwrap();
    let bytes = wire::read_frame(&mut stream).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Take `flock(LOCK_EX)` on `path` through a descriptor that is NOT
/// close-on-exec, as `flock(1)` does for the command it runs.
pub fn hold_lock_inheritable(path: &Path) -> std::fs::File {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .unwrap();
    unsafe {
        assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0), 0);
        assert_eq!(libc::flock(file.as_raw_fd(), libc::LOCK_EX), 0);
    }
    file
}

/// Whether `path`'s lock is free right now (`LOCK_EX | LOCK_NB`).
pub fn lock_is_free(path: &Path) -> bool {
    let probe = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Descriptors of `pid` above 2 that point at `target`.
pub fn fds_pointing_at(pid: u32, target: &Path) -> Vec<i32> {
    let target = std::fs::canonicalize(target).unwrap();
    let mut hits = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        let fd: i32 = entry.file_name().to_string_lossy().parse().unwrap();
        if fd > 2 && std::fs::read_link(entry.path()).ok().as_deref() == Some(target.as_path()) {
            hits.push(fd);
        }
    }
    hits
}
