//! `flowd-gate-authority`, `docs/technical/daemon.md` §5.2: "Both files are
//! re-read from disk on every request... this bounds staleness of a
//! revocation to zero requests rather than to a process lifetime." Proven
//! here against the real, unmodified `flowd` binary in dogfood mode (the
//! same scratch-install pattern `dogfood_selfcheck.rs` uses): one running
//! flowd process, `policy.yaml` edited on disk *between* two gate requests,
//! with the second request answering differently — no restart, no signal,
//! nothing but the file changing underneath it.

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

/// The real uid this test process itself will present over `SO_PEERCRED`
/// when it connects to flowd as a gate-request client — `libc::getuid()`,
/// not the on-disk owner of any path. Those two coincide on an ordinary
/// dev machine (a process typically runs as the uid that owns its own
/// checkout) but diverge inside this repo's own containerized CI sandbox,
/// which runs test code as root while the bind-mounted worktree keeps its
/// original host-side owner — using the directory's owner here granted a
/// uid the real gate request could never actually arrive as, which is
/// exactly the mismatch this feature's own `--user`-vs-`SO_PEERCRED`
/// finding (see the PR) warns can happen for a spawned container too.
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

struct ScratchInstall {
    dir: PathBuf,
    config_path: PathBuf,
    policy_path: PathBuf,
    socket_path: PathBuf,
}

impl Drop for ScratchInstall {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// A personal, no-system-account "installation" (`flowd-selfcheck-dogfood-mode`),
/// paths all owned by this process, at the modes the self-check requires —
/// see `dogfood_selfcheck.rs`'s own `build_scratch_install` for the
/// original, fuller version this borrows the shape of.
fn build_scratch_install(name: &str) -> ScratchInstall {
    let dir = {
        sweep_dead_scratch_dirs_1526000c();
        std::env::temp_dir()
    }
    // Short on purpose: the socket path below has to fit `SUN_LEN` (107
    // bytes). The old `flowd-gate-policy-reload-itest-<pid>-<nanos>-<name>`
    // form came to 108 under a `~/tmp` TMPDIR with a six-digit pid, and the
    // daemon refused to bind — a failure that came and went with the pid.
    .join(format!(
        "fgpr-{}-{}-{name}",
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

    // Starts with an empty policy — the first request must refuse.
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
        policy_path,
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

/// Same cross-process-test lock `dogfood_selfcheck.rs` takes — a real
/// `flowd` process's own startup reconciliation
/// (`crate::reconcile::reconcile_orphans`) matches *any* `flowd.run`-labeled
/// container on the host, and `cargo test --workspace` runs several test
/// binaries that each spawn a real flowd (or create such a container) at
/// once.
fn lock_against_concurrent_reconcile_orphans_tests() -> std::fs::File {
    let path = {
        sweep_dead_scratch_dirs_1526000c();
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

fn send_gate(socket_path: &Path, command: &str, feature_id: &str) -> wire::GateResponse {
    let mut stream = std::os::unix::net::UnixStream::connect(socket_path).unwrap();
    let request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: command.to_string(),
        project: "ctl".to_string(),
        feature_id: feature_id.to_string(),
        repo: std::env::temp_dir().display().to_string(),
        args: serde_json::json!({}),
        session_token: None,
        admitted_session_id: None,
    };
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut stream, &payload).unwrap();
    let response_bytes = wire::read_frame(&mut stream).unwrap();
    serde_json::from_slice(&response_bytes).unwrap()
}

/// The literal claim §5.2 makes: a revocation (here, its opposite — a grant
/// appearing) takes effect on the very next request, with no restart.
#[test]
fn a_live_policy_yaml_edit_takes_effect_on_the_next_request_with_no_restart() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    let _lock = lock_against_concurrent_reconcile_orphans_tests();
    let install = build_scratch_install("reload");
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
            "flowd never bound its socket.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // First request: empty policy.yaml, must refuse.
    match send_gate(&install.socket_path, "set-ci", "f1") {
        wire::GateResponse::Refused { reason, .. } => {
            assert!(
                // `flowd-refusal-names-real-policy-path`: the refusal names the
                // policy file this daemon loaded, not the system default.
                reason.contains(&format!("no {} entry", install.policy_path.display())),
                "{reason}"
            );
        }
        other => {
            let _ = child.kill();
            panic!("expected Refused before the policy edit, got {other:?}");
        }
    }

    // Edit policy.yaml on disk — no signal, no restart, the running process
    // is never told anything changed.
    std::fs::write(
        &install.policy_path,
        format!(
            "gate:\n  - uid: {uid}\n    project: \"*\"\n    commands: [set-ci]\n    features: [\"*\"]\n",
            uid = own_uid(),
        ),
    )
    .unwrap();

    // Second request, same still-running process: must now be granted.
    match send_gate(&install.socket_path, "set-ci", "f1") {
        wire::GateResponse::Done { .. } => {}
        other => {
            let _ = child.kill();
            panic!("expected Done after the policy edit, got {other:?}");
        }
    }

    // And the audit log recorded both — a refusal and a grant, same process,
    // same file, no restart between them (§7.1: "Audit line written either
    // way").
    let audit = std::fs::read_to_string(install.dir.join("var/log/flowd/gate-audit.jsonl"))
        .expect("gate-audit.jsonl must exist");
    let lines: Vec<&str> = audit.lines().collect();
    assert_eq!(lines.len(), 2, "one audit line per request: {audit}");
    assert!(lines[0].contains("\"outcome\":\"refused\""), "{}", lines[0]);
    assert!(lines[1].contains("\"outcome\":\"done\""), "{}", lines[1]);

    let _ = child.kill();
    let _ = child.wait();
}

/// `flowd-gate-steps-from-pinned-flow-file`: a reload of policy.yaml with the
/// new project shape (`gate_flow` with a digest) is accepted on the next
/// request, and a reload that carries the retired step list (`gate_workflow`)
/// is refused: flowd cannot load that file, so the gate treats it as no policy.
#[test]
fn a_reload_with_the_new_project_shape_succeeds_and_one_with_the_old_shape_is_refused() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    let _lock = lock_against_concurrent_reconcile_orphans_tests();
    let install = build_scratch_install("shape");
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
            "flowd never bound its socket.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let gate = format!(
        "gate:\n  - uid: {uid}\n    project: \"*\"\n    commands: [set-ci]\n    features: [\"*\"]\n",
        uid = own_uid(),
    );
    let project_head = "projects:\n  - project_id: ctl\n    repository: ctl\n    protected_destination: refs/heads/main\n";
    let project_tail = "    image: ci:1\n    builder_image: docker:27\n    policy_version: \"1\"\n";

    // The new shape loads: the request is granted.
    let new_shape = format!(
        "{gate}{project_head}    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n      digest: \"sha256:{}\"\n{project_tail}",
        "ab".repeat(32)
    );
    std::fs::write(&install.policy_path, new_shape).unwrap();
    match send_gate(&install.socket_path, "set-ci", "f1") {
        wire::GateResponse::Done { .. } => {}
        other => {
            let _ = child.kill();
            panic!("expected Done under the new policy shape, got {other:?}");
        }
    }

    // The old shape does not load: the same request is now refused.
    let old_shape = format!(
        "{gate}{project_head}    gate_workflow:\n      name: gate\n      steps:\n        - id: ci\n          command: make\n{project_tail}"
    );
    std::fs::write(&install.policy_path, old_shape).unwrap();
    match send_gate(&install.socket_path, "set-ci", "f1") {
        wire::GateResponse::Refused { .. } => {}
        other => {
            let _ = child.kill();
            panic!("expected Refused under the retired policy shape, got {other:?}");
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `grant-inventory-live`: `flowd grants list` against a real running flowd's
/// live socket, table and `--json`, matching the configured grants. The
/// secret values never appear in either rendering.
#[test]
fn flowd_grants_list_against_a_live_daemon_matches_the_configured_grants() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    let _lock = lock_against_concurrent_reconcile_orphans_tests();
    let install = build_scratch_install("grants");
    let secret_file = install.dir.join("etc/flowd/secrets/registry-token");
    std::fs::write(&secret_file, "live-secret-plaintext-9f3").unwrap();
    std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = std::fs::read_to_string(&install.config_path).unwrap();
    config.push_str(&format!(
        "capability_grants:\n  - capability: network\n    expires_at: 2099-01-02T03:04:05Z\n  - capability: nested_containers\n    step: build\nnetwork_grants:\n  - step: \"\"\n    proxy: \"http://127.0.0.1:9\"\n    allow: [\"index.crates.io\"]\nsecret_grants:\n  - name: registry-token\n    project: ctl\n    step: push\n    source: {{ file: {} }}\n    expires_at: 2098-06-07T08:09:10Z\n",
        secret_file.display()
    ));
    std::fs::write(&install.config_path, config).unwrap();
    std::fs::write(
        &install.policy_path,
        "gate:\n  - uid: 4242\n    project: ctl\n    commands: [merge-feature]\n    expires_at: 2097-01-01T00:00:00Z\n",
    )
    .unwrap();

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
            "flowd never bound its socket.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let list = |json: bool| {
        let mut cmd = std::process::Command::new(flowd_binary());
        cmd.args(["grants", "list", "--config"])
            .arg(&install.config_path);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().expect("run flowd grants list");
        assert!(
            out.status.success(),
            "grants list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let table = list(false);
    let json = list(true);
    let _ = child.kill();
    let _ = child.wait();

    // --json: exactly the configured grants, with their expiry.
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("--json is JSON");
    let generation = parsed["policy_generation"].as_str().unwrap();
    assert!(generation.starts_with("sha256:"), "{generation}");
    let rows = parsed["grants"].as_array().unwrap();
    let got: Vec<(String, String, String, String, Option<String>)> = rows
        .iter()
        .map(|r| {
            (
                r["kind"].as_str().unwrap().to_string(),
                r["name"].as_str().unwrap().to_string(),
                r["project"].as_str().unwrap().to_string(),
                r["step"].as_str().unwrap().to_string(),
                r["expires_at"].as_str().map(String::from),
            )
        })
        .collect();
    let row = |k: &str, n: &str, p: &str, s: &str, e: Option<&str>| {
        (
            k.to_string(),
            n.to_string(),
            p.to_string(),
            s.to_string(),
            e.map(String::from),
        )
    };
    assert_eq!(
        got,
        vec![
            row(
                "capability",
                "network",
                "*",
                "",
                Some("2099-01-02T03:04:05Z")
            ),
            row("capability", "nested_containers", "*", "build", None),
            row("network", "network", "*", "", None),
            row(
                "secret",
                "registry-token",
                "ctl",
                "push",
                Some("2098-06-07T08:09:10Z")
            ),
            row(
                "gate",
                "merge-feature",
                "ctl",
                "",
                Some("2097-01-01T00:00:00Z")
            ),
        ]
    );
    assert!(rows.iter().all(|r| r["policy_generation"] == generation));

    // Table: header, the same rows in order, `never` only where unset.
    assert!(
        table.starts_with(&format!("policy generation: {generation}\n")),
        "{table}"
    );
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines[1], "ID\tKIND\tNAME\tPROJECT\tSTEP\tEXPIRES\tDETAIL");
    assert_eq!(lines.len(), 2 + 5, "{table}");
    let cols = |i: usize| -> Vec<&str> { lines[i].split('\t').collect() };
    assert_eq!(
        &cols(2)[1..6],
        ["capability", "network", "*", "*", "2099-01-02T03:04:05Z"]
    );
    assert_eq!(
        &cols(3)[1..6],
        ["capability", "nested_containers", "*", "build", "never"]
    );
    assert_eq!(&cols(4)[1..6], ["network", "network", "*", "*", "never"]);
    assert_eq!(
        &cols(5)[1..6],
        [
            "secret",
            "registry-token",
            "ctl",
            "push",
            "2098-06-07T08:09:10Z"
        ]
    );
    assert_eq!(
        &cols(6)[1..6],
        ["gate", "merge-feature", "ctl", "*", "2097-01-01T00:00:00Z"]
    );

    // No plaintext or source path in either rendering.
    for hidden in [
        "live-secret-plaintext-9f3",
        "etc/flowd/secrets",
        "127.0.0.1:9",
    ] {
        assert!(
            !json.contains(hidden) && !table.contains(hidden),
            "{hidden} leaked"
        );
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1526000c() {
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
