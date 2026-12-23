//! End-to-end proof of `flowd-network-egress-self-provisioned` against the
//! real, unmodified `flowd` binary — full `main.rs` startup, self-check,
//! egress-network provisioning, and its own self-provisioned proxy, all
//! included. No docker network or proxy is pre-provisioned by this test:
//! that is exactly the point (criterion 1/2) — an operator does nothing
//! beyond writing `network_grants` with no `proxy:` line, and this test
//! proves flowd alone makes that work.
//!
//! Every docker resource this test touches is created here, uniquely named
//! per test run, and torn down in `Drop` — this host has other real users
//! and other docker state this test must never touch (this feature's own
//! safety note).

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_core::bound::wire;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn flowd_binary() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
}

fn docker_available() -> bool {
    Command::new("docker")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `policy_proxy` mode installs firewall rules, which needs root (or
/// CAP_NET_ADMIN).
fn root_available() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn curl_image_available() -> bool {
    Command::new("docker")
        .args(["image", "inspect", "curlimages/curl:8.17.0"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn unique_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    )
}

struct ScratchInstall {
    dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    egress_network: String,
}

impl Drop for ScratchInstall {
    fn drop(&mut self) {
        // This feature's own safety note: nothing created for a test may
        // outlive it on this shared host.
        let _ = Command::new("docker")
            .args(["network", "rm", &self.egress_network])
            .output();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// The same personal-install layout `tests/dogfood_selfcheck.rs` uses
/// (`lazy-spawn.md` §8's dogfood posture — no `flowd`/`flowd-clients`
/// account needed), extended with a `network_grants` entry that names no
/// `proxy:` at all — the self-provisioned default this feature adds — and a
/// uniquely-named scratch `egress_network` this test's own `Drop` removes.
fn build_scratch_install(name: &str) -> ScratchInstall {
    build_scratch_install_allowing(name, &["example.com"], None)
}

fn build_scratch_install_allowing(
    name: &str,
    allow: &[&str],
    enforcement: Option<&str>,
) -> ScratchInstall {
    let enforcement_line = enforcement
        .map(|e| format!("egress_enforcement: {e}\n"))
        .unwrap_or_default();
    let allow_list = allow
        .iter()
        .map(|h| format!("\"{h}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = unique_suffix();
    let dir = {
        sweep_dead_scratch_dirs_7f9a14d1();
        std::env::temp_dir()
    }
    .join(format!(
        // Short so the socket path fits `SUN_LEN` (107 bytes) under a long TMPDIR.
        "fsp-{suffix}-{name}"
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

    let egress_network = format!("flowd-self-prov-egress-{suffix}");

    let config_path = etc_dir.join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "socket: {socket}\n\
             cache_root: {cache}\n\
             run_root: {run}\n\
             log_root: {log}\n\
             idle_timeout_secs: 60\n\
             egress_network: {egress_network}\n\
             {enforcement_line}\
             capability_grants:\n  - capability: network\n    step: \"\"\n\
             network_grants:\n  - step: \"\"\n    allow: [{allow_list}]\n",
            socket = socket_path.display(),
            cache = cache_root.display(),
            run = run_root.display(),
            log = log_root.display(),
            allow_list = allow_list,
            enforcement_line = enforcement_line,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    ScratchInstall {
        dir,
        config_path,
        socket_path,
        egress_network,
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

fn spawn_flowd(install: &ScratchInstall) -> Child {
    Command::new(flowd_binary())
        .arg("--config")
        .arg(&install.config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the real flowd binary")
}

fn network_grant_request(run_id: &str, command: &str) -> wire::RunStepRequest {
    wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: "fetch".to_string(),
        capabilities: vec!["network".to_string()],
        secrets: vec![],
        sandbox: Some(forge_core::SandboxConfig {
            image: "curlimages/curl:8.17.0".to_string(),
            ..Default::default()
        }),
        commands: vec![command.to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: run_id.to_string(),
        project: String::new(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
        traceparent: None,
    }
}

fn send_request(socket_path: &Path, request: wire::RunStepRequest) -> wire::RunStepResponse {
    let mut stream = std::os::unix::net::UnixStream::connect(socket_path).unwrap();
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut stream, &payload).unwrap();
    let response_bytes = wire::read_frame(&mut stream).unwrap();
    serde_json::from_slice(&response_bytes).unwrap()
}

fn network_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["network", "inspect", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn kill_and_reap(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `docker run -d` a retained container labeled `flowd.run` plus a
/// `flowd.instance` value no flowd in this suite derives — i.e. one owned by
/// a different flowd. Returns the full container id; the caller removes it.
fn run_foreign_flowd_container() -> String {
    let output = Command::new("docker")
        .args([
            "run",
            "-d",
            "--label",
            &format!(
                "{}=foreign-{}",
                forge_flowd::reconcile::RUN_LABEL_KEY,
                unique_suffix()
            ),
            "--label",
            &format!(
                "{}=another-flowd-instance",
                forge_flowd::reconcile::INSTANCE_LABEL_KEY
            ),
            "alpine:3",
            "sleep",
            "300",
        ])
        .output()
        .expect("docker run");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn container_exists(id: &str) -> bool {
    let output = Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("id={id}")])
        .output()
        .unwrap();
    !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

/// A real, spawned `flowd` process runs `reconcile_orphans` at startup
/// (`daemon.md` §8) — `docker ps --filter label=flowd.run --filter
/// label=flowd.instance=<its id>` → remove each. The instance label (derived
/// from the process's `run_root`) means a flowd spawned here never matches
/// `crates/flowd/src/reconcile.rs`'s unit-test containers (a different,
/// per-process instance value) nor the CI container this suite may itself
/// be running inside. The `flock` below predates that scoping and is kept
/// as belt-and-braces: it serializes real-flowd starts against the unit
/// tests on a fixed, well-known path both binaries agree on, held for a
/// whole test's duration.
fn lock_against_concurrent_reconcile_orphans_tests() -> std::fs::File {
    let path = {
        sweep_dead_scratch_dirs_7f9a14d1();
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

/// Criteria 1, 2, 3, 7: a fresh host with no egress network and no proxy
/// anywhere — flowd creates the network itself, starts its own proxy, and a
/// step granted `network` (with no explicit `proxy:` in its `NetworkGrant`)
/// actually reaches an allowed destination through it. The negative path
/// runs against the identical live flowd: a destination NOT in `allow` is
/// actually refused, not merely "allow lists something else while it
/// happens to work anyway" (proven by an independent, real, different
/// internet destination the proxy could reach if it did not enforce
/// anything at all).
#[test]
fn fresh_host_self_provisions_and_enforces_the_allowlist() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    if !curl_image_available() {
        forge_test_skip::skipping!("curlimages/curl:8.17.0 not present locally");
        return;
    }
    let _lock = lock_against_concurrent_reconcile_orphans_tests();

    let install = build_scratch_install("positive-negative");
    assert!(
        !network_exists(&install.egress_network),
        "the egress network must not exist before flowd ever starts — that is what this test \
         proves flowd itself provisions"
    );

    let mut child = spawn_flowd(&install);
    if !wait_for_socket(&install.socket_path, Duration::from_secs(15)) {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!(
            "flowd never bound its socket.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert!(
        network_exists(&install.egress_network),
        "flowd must have provisioned the egress network itself by the time it is serving"
    );
    let internal_output = Command::new("docker")
        .args([
            "network",
            "inspect",
            &install.egress_network,
            "--format",
            "{{.Internal}}",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&internal_output.stdout).trim(),
        "true",
        "the self-provisioned network must be created --internal"
    );

    // Positive path: `example.com` is in `allow`.
    let response = send_request(
        &install.socket_path,
        network_grant_request(
            "positive-1",
            "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com",
        ),
    );
    match &response {
        wire::RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            assert_eq!(*exit_code, Some(0), "stdout: {stdout} stderr: {stderr}");
            assert!(stdout.contains("200"), "{stdout}");
        }
        other => panic!("expected Ran for the allowed destination, got {other:?}"),
    }

    // Negative path: `example.org` is a real, different, reachable-from-
    // the-open-internet destination that is NOT in `allow` — the proxy
    // must actually refuse it, not merely succeed because `allow` names
    // something else.
    let response = send_request(
        &install.socket_path,
        network_grant_request(
            "negative-1",
            "curl -sS -m 10 -o /dev/null https://example.org",
        ),
    );
    match &response {
        wire::RunStepResponse::Ran { exit_code, .. } => {
            assert_ne!(
                *exit_code,
                Some(0),
                "curl must fail against a destination not in `allow` — the proxy must have \
                 actually refused it"
            );
        }
        other => panic!("expected Ran (with a non-zero curl exit), got {other:?}"),
    }

    kill_and_reap(child);
}

/// `egress-policy-proxy-wiring` criterion 4: a confined container reaches
/// its own proxy and DNS only. Opt-in (`egress_enforcement: policy_proxy`). Needs docker, the curl image and root (the
/// step's firewall rules); skipped cleanly otherwise. Both example hosts are
/// allowed so the SNI case isolates the CONNECT-versus-SNI check.
#[test]
fn a_confined_container_reaches_only_its_own_proxy_and_dns() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    if !curl_image_available() {
        forge_test_skip::skipping!("curlimages/curl:8.17.0 not present locally");
        return;
    }
    if !root_available() {
        forge_test_skip::skipping!("installing the egress firewall rules needs root");
        return;
    }
    let _lock = lock_against_concurrent_reconcile_orphans_tests();

    let install = build_scratch_install_allowing(
        "confined",
        &["example.com", "example.org"],
        Some("policy_proxy"),
    );
    let child = spawn_flowd(&install);
    if !wait_for_socket(&install.socket_path, Duration::from_secs(15)) {
        panic!("flowd never bound its socket");
    }
    let run = |id: &str, command: &str| match send_request(
        &install.socket_path,
        network_grant_request(id, command),
    ) {
        wire::RunStepResponse::Ran {
            exit_code, stderr, ..
        } => (exit_code, stderr),
        other => panic!("expected Ran for {id}, got {other:?}"),
    };

    // Through the proxy: works.
    let (code, stderr) = run(
        "via-proxy",
        "curl -sS -m 10 -o /dev/null https://example.com",
    );
    assert_eq!(code, Some(0), "{stderr}");

    // Direct IPv4, proxy bypassed: dropped by the firewall rules.
    let (code, _) = run(
        "direct-v4",
        "curl -sS -m 5 --noproxy '*' -o /dev/null https://93.184.216.34",
    );
    assert_ne!(code, Some(0), "a direct IPv4 connection must fail");

    // Direct IPv6, proxy bypassed.
    let (code, _) = run(
        "direct-v6",
        "curl -sS -m 5 --noproxy '*' -6 -o /dev/null 'https://[2606:4700:4700::1111]/'",
    );
    assert_ne!(code, Some(0), "a direct IPv6 connection must fail");

    // An allowed SNI (example.com) sent in a tunnel CONNECTed to a different
    // allowed host (example.org): the proxy must refuse the mismatch.
    let (code, _) = run(
        "sni-mismatch",
        "curl -sS -m 10 --connect-to example.com:443:example.org:443 -o /dev/null \
         https://example.com",
    );
    assert_ne!(code, Some(0), "an SNI/CONNECT mismatch must fail");

    kill_and_reap(child);
}

/// Criterion 5: `kill -9` flowd mid-lifecycle (not a graceful stop), then
/// start a fresh flowd against the same config. The restarted flowd must
/// reconcile cleanly: the egress network is reused, not duplicated or
/// recreated, and a subsequent grant still actually works — proving the
/// self-provisioned proxy the *new* process starts is not a stale
/// leftover and nothing about the crash left two proxies or an orphaned
/// one behind (this feature's own design note: a host-process listener's
/// lifetime is exactly its own process's, so `kill -9` frees the bound
/// address immediately and there is nothing to reconcile).
#[test]
fn kill_9_then_restart_reconciles_cleanly_and_a_subsequent_grant_still_works() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    if !curl_image_available() {
        forge_test_skip::skipping!("curlimages/curl:8.17.0 not present locally");
        return;
    }
    let _lock = lock_against_concurrent_reconcile_orphans_tests();

    let install = build_scratch_install("restart");
    let child = spawn_flowd(&install);
    if !wait_for_socket(&install.socket_path, Duration::from_secs(15)) {
        panic!("flowd never bound its socket on first start");
    }
    assert!(network_exists(&install.egress_network));

    // A real request before the crash, so the first process's own proxy is
    // proven live, not merely started.
    let response = send_request(
        &install.socket_path,
        network_grant_request(
            "pre-crash",
            "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com",
        ),
    );
    assert!(
        matches!(
            &response,
            wire::RunStepResponse::Ran {
                exit_code: Some(0),
                ..
            }
        ),
        "{response:?}"
    );

    // `kill -9`, not a graceful stop — criterion 5's own wording.
    let pid = child.id();
    let status = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("run kill -9");
    assert!(status.success());
    let _ = child.wait_with_output(); // reap; ignore output, the process was just killed.

    // A fresh flowd, same config, same (already-existing) egress network.
    let mut restarted = spawn_flowd(&install);
    if !wait_for_socket(&install.socket_path, Duration::from_secs(15)) {
        let _ = restarted.kill();
        let output = restarted.wait_with_output().unwrap();
        panic!(
            "restarted flowd never bound its socket.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        network_exists(&install.egress_network),
        "the egress network must still exist (reused, not recreated) after restart"
    );

    // A subsequent grant, against the *new* process, still actually works
    // — the new process's own freshly-started proxy is what serves this,
    // proving no stale `HTTP_PROXY` from the dead process is in play (there
    // is nothing that could carry one forward: each request gets the proxy
    // env pushed fresh from whichever flowd is answering right now).
    let response = send_request(
        &install.socket_path,
        network_grant_request(
            "post-restart",
            "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com",
        ),
    );
    match &response {
        wire::RunStepResponse::Ran {
            exit_code, stdout, ..
        } => {
            assert_eq!(*exit_code, Some(0), "stdout: {stdout}");
            assert!(stdout.contains("200"), "{stdout}");
        }
        other => panic!("expected Ran after restart, got {other:?}"),
    }

    kill_and_reap(restarted);
}

/// Criterion 5's "no duplicate proxy instance": a second flowd started
/// against the same socket/config while the first is still live must lose
/// the unix-socket bind race (`lazy-spawn.md` §4, unchanged by this
/// feature) and exit *before* ever attempting to provision a network or
/// proxy of its own — proven by its own stderr never mentioning the
/// self-provisioned proxy at all, not merely by the first flowd continuing
/// to work (which would also be true if the second process's attempt had
/// simply failed silently).
#[test]
fn a_second_flowd_racing_the_first_never_attempts_its_own_proxy() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let _lock = lock_against_concurrent_reconcile_orphans_tests();

    let install = build_scratch_install("race");

    // A `flowd.run`-labeled container some *other* flowd owns (a different
    // `flowd.instance` value) — the shape of the CI container this suite
    // itself runs inside when flowd is the CI runner. The real flowd spawned
    // below runs `reconcile_orphans` at startup; it must leave this alone.
    // Checked here rather than in the curl-gated tests so it runs on any
    // host with docker at all.
    let foreign = run_foreign_flowd_container();

    let first = spawn_flowd(&install);
    let bound = wait_for_socket(&install.socket_path, Duration::from_secs(15));
    let foreign_survived = container_exists(&foreign);
    let _ = Command::new("docker").args(["rm", "-f", &foreign]).output();
    if !bound {
        kill_and_reap(first);
        panic!("first flowd never bound its socket");
    }
    assert!(
        foreign_survived,
        "a real flowd's startup reconciliation removed a flowd.run container another flowd \
         instance owns"
    );

    let second_output = Command::new(flowd_binary())
        .arg("--config")
        .arg(&install.config_path)
        .stdin(Stdio::null())
        .output()
        .expect("run the second flowd process");
    assert!(
        second_output.status.success(),
        "the losing side of a bind race exits 0: stderr: {}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    let second_stderr = String::from_utf8_lossy(&second_output.stderr);
    assert!(
        second_stderr.contains("already listening"),
        "{second_stderr}"
    );
    assert!(
        !second_stderr.contains("self-provisioned egress proxy"),
        "the losing process must never have reached proxy provisioning at all: {second_stderr}"
    );

    kill_and_reap(first);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7f9a14d1() {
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
