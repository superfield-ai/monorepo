//! End-to-end proof of `flowd-selfcheck-dogfood-mode` (criterion 5,
//! `docs/technical/lazy-spawn.md` §8): the real, unmodified `flowd` binary
//! — full `main.rs` startup, self-check included — started directly against
//! a scratch `config.yaml` whose paths are owned by the current process,
//! with no `flowd`/`flowd-clients` account anywhere on this host, actually
//! binds its socket and serves a request.
//!
//! Before this feature, this test could not exist: `src/bin/flowd_serve_harness.rs`
//! (used by `tests/lazy_spawn.rs`) exists specifically because the self-check
//! "needs a real `flowd` system user and root-owned paths this sandbox may or
//! may not have" (its own module doc comment) — so those tests bypass
//! `main.rs` entirely and call `server::bind`/`server::serve` directly. This
//! file instead spawns the real binary, self-check and all, because that gap
//! is exactly what this feature closes.
//!
//! This does not go through `forge_ci::lazy_spawn::ensure_flowd_reachable`
//! (the actual client-side auto-spawn orchestration) — that mechanism is
//! already covered end-to-end by `crates/ci/tests/lazy_spawn.rs` against a
//! fixture binary, independent of what self-check does. What was never
//! provable before this feature, and is what these tests actually prove, is
//! that the real self-check *passes* for a personal, no-system-account
//! config — the one thing standing between "auto-spawn mechanism works" and
//! "dogfooding this repo's own flowd actually works".

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_core::bound::wire;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn flowd_binary() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
}

struct ScratchInstall {
    dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
}

impl Drop for ScratchInstall {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Lays out a full personal "installation" — every path `daemon.md` §3
/// lists that this feature's self-check checks — owned by the current
/// process, at exactly the required mode, matching `lazy-spawn.md` §8's
/// dogfood posture: no `flowd`/`flowd-clients` account, config pointed at
/// scratch paths under the invoking user's own control.
fn build_scratch_install(name: &str) -> ScratchInstall {
    let dir = {
        sweep_dead_scratch_dirs_cb2945db();
        std::env::temp_dir()
    }
    .join(format!(
        // Short so the socket path fits `SUN_LEN` (107 bytes) under a long TMPDIR.
        "fds-{}-{}-{name}",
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
    std::fs::write(&policy_path, "gate: []\n").unwrap();
    std::fs::set_permissions(&policy_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let config_path = etc_dir.join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "socket: {socket}\ncache_root: {cache}\nrun_root: {run}\nlog_root: {log}\nidle_timeout_secs: 30\n",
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
        socket_path,
    }
}

fn wait_for_socket(socket_path: &Path, timeout: Duration) -> bool {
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

/// A real `flowd` process runs `reconcile::reconcile_orphans` at its own
/// startup (`main.rs`, `daemon.md` §8), matching *any* `flowd.run`-labeled
/// container on the host — deliberately unscoped, since a real host only
/// ever runs one `flowd` at a time. `cargo test --workspace` is not one
/// `flowd`, though: this file and `crates/flowd/tests/
/// network_egress_self_provisioning.rs` both spawn the real compiled
/// binary, and `crates/flowd/src/reconcile.rs`'s own unit test creates a
/// `flowd.run`-labeled container of its own — any of these racing a real
/// flowd's startup reconciliation on a shared, heavily-loaded nested
/// `dockerd` (this repo's own containerized CI gate) can have its
/// container removed out from under it. An in-process `Mutex` cannot reach
/// across the process boundary between these separate test binaries;
/// `flock` on a fixed path all of them agree on can — duplicated per
/// binary (each is a separate compilation target) rather than shared.
fn lock_against_concurrent_reconcile_orphans_tests() -> std::fs::File {
    let path = {
        sweep_dead_scratch_dirs_cb2945db();
        std::env::temp_dir()
    }
    .join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process test lock file");
    let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
    assert_eq!(
        rc,
        0,
        "flock({}) failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    file
}

/// Criteria 2 and 5: a config whose paths are all owned by the current
/// process, at the required modes, with no `flowd`/`flowd-clients` account
/// on this host, passes the real self-check and serves a real request —
/// through the real, unmodified `flowd` binary, not a harness.
#[test]
fn real_flowd_binary_starts_and_serves_in_dogfood_mode() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    let _lock = lock_against_concurrent_reconcile_orphans_tests();
    let install = build_scratch_install("pass");
    let mut child = std::process::Command::new(flowd_binary())
        .arg("--config")
        .arg(&install.config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the real flowd binary");

    if !wait_for_socket(&install.socket_path, Duration::from_secs(10)) {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!(
            "flowd never bound its socket in dogfood mode.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // A real request over the real wire protocol -- confirms flowd is
    // actually serving, not merely that something is listening.
    let mut stream = std::os::unix::net::UnixStream::connect(&install.socket_path).unwrap();
    let request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: "probe".to_string(),
        capabilities: vec![],
        secrets: vec![],
        sandbox: None,
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: "dogfood-e2e-probe".to_string(),
        project: String::new(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
        traceparent: None,
    };
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut stream, &payload).unwrap();
    let response_bytes = wire::read_frame(&mut stream).unwrap();
    let _response: wire::RunStepResponse = serde_json::from_slice(&response_bytes).unwrap();

    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    // `protected-install-profile`: a same-user install qualifies as the
    // developer profile, and startup says so on one line, naming the
    // checks that keep it from being protected.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let profile_line = stderr
        .lines()
        .find(|line| line.starts_with("flowd: install profile: "))
        .unwrap_or_else(|| panic!("no install profile line in stderr: {stderr}"));
    assert!(
        profile_line
            .starts_with("flowd: install profile: developer (protected qualification failed: "),
        "{profile_line}"
    );
    assert!(profile_line.contains("separate_uid: "), "{profile_line}");
}

/// Criterion 3, end to end: a path looser than daemon.md §3's required mode
/// still refuses the real binary's startup by name, in dogfood mode, exactly
/// as it does when running as a real `flowd` account.
#[test]
fn real_flowd_binary_refuses_a_loosened_path_by_name_in_dogfood_mode() {
    let install = build_scratch_install("loose");
    // Loosen config.yaml below its required 0600.
    std::fs::set_permissions(&install.config_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let output = std::process::Command::new(flowd_binary())
        .arg("--config")
        .arg(&install.config_path)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run the real flowd binary");

    assert!(
        !output.status.success(),
        "flowd must refuse to start over a loosened path"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&install.config_path.display().to_string()),
        "refusal must name the loosened path: {stderr}"
    );
    assert!(
        !wait_for_socket(&install.socket_path, Duration::from_millis(200)),
        "a refused self-check must never bind the socket"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_cb2945db() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
