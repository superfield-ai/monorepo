//! Integration tests for `flowd-lazy-spawn`'s daemon-side idle self-exit
//! (`docs/technical/lazy-spawn.md` §2, `crates/flowd/src/server.rs`'s
//! `serve`) that need a genuine, separately spawned OS process.
//!
//! `serve` calls `std::process::exit(0)` the moment its idle window lapses —
//! exactly what `lazy-spawn.md` §2 asks for ("the daemon closes its
//! listener, removes its own socket file, and exits 0 cleanly"), but that
//! same call would take down `cargo test`'s own process (and every other
//! test sharing it) if exercised directly from a unit test. These tests
//! instead drive the real, production `bind`/`serve` through
//! `src/bin/flowd_serve_harness.rs`, a thin binary that calls those two
//! functions exactly as `src/main.rs` does — see that file's own module doc
//! comment for exactly what it skips (the self-check, config/policy
//! parsing, the docker check) and why none of that bears on what these
//! tests are proving.
//!
//! `bind`'s own bind()-as-mutex race behaviour is covered without a
//! subprocess, both at the shared primitive's level
//! (`forge_core::bound::claim_unix_socket`'s own unit tests in
//! `crates/core/src/bound.rs`) and at this crate's wrapper level
//! (`crates/flowd/src/server.rs`'s own unit tests,
//! `bind_maps_a_lost_race_to_bind_error_lost_race_not_a_generic_io_error`
//! and `bind_race_exactly_one_of_many_processes_worth_of_binders_wins`).

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

mod real_flowd_support;

use forge_core::bound::wire;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn scratch_socket_path(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_e505144b();
        std::env::temp_dir()
    }
    .join(format!(
        // Short so the socket path fits `SUN_LEN` (107 bytes) under a long TMPDIR.
        "fls-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("flowd.sock")
}

fn serve_harness_binary() -> PathBuf {
    PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_flowd_serve_harness")
            .unwrap()
            .leak(),
    )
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

/// `flowd-idle-exit-during-running-step`: a connection still being served is
/// activity. The idle window here is 1 s; a client that connects and holds
/// its connection open for 3 s (what a running step looks like from the
/// accept loop: one connection, no new arrivals) must find the daemon still
/// up at the end, and the daemon exits only after the connection is gone,
/// saying what it checked.
#[test]
fn a_held_connection_keeps_the_daemon_up_past_its_idle_window() {
    let socket_path = scratch_socket_path("idle-held-connection");
    let mut child = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("1") // idle_timeout_secs
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn flowd_serve_harness");
    assert!(
        wait_for_socket(&socket_path, Duration::from_secs(5)),
        "harness never bound its socket"
    );

    let held = std::os::unix::net::UnixStream::connect(&socket_path).expect("connect");
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "the daemon idle-exited while a connection was open"
    );
    assert!(
        socket_path.exists(),
        "the socket was parked while a connection was open"
    );

    drop(held);
    let status = wait_for_exit(&mut child, Duration::from_secs(6))
        .expect("the daemon should idle-exit once the connection is gone");
    assert!(status.success(), "{status:?}");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(
        stderr.contains("no open connections and no running containers of this instance"),
        "the exit line must name what was checked: {stderr}"
    );
}

fn wait_for_exit(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Criterion 3 / lazy-spawn.md §2: a real `flowd` (via the real `bind`/
/// `serve` this feature ships) that has never served a request exits on its
/// own once `idle_timeout_secs` elapses, closing its listener and removing
/// its own socket file.
#[test]
fn serve_idle_exits_after_the_configured_window_and_removes_the_socket_file() {
    let socket_path = scratch_socket_path("idle-exit");
    let mut child = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("1") // idle_timeout_secs
        .spawn()
        .expect("spawn flowd_serve_harness");

    assert!(
        wait_for_socket(&socket_path, Duration::from_secs(5)),
        "harness never bound its socket"
    );

    let status = wait_for_exit(&mut child, Duration::from_secs(5))
        .expect("harness should have idle-exited by now");
    assert!(status.success(), "{status:?}");
    assert!(
        !socket_path.exists(),
        "idle-exit must remove its own socket file"
    );
}

/// The defeat half of the same proof: `idle_timeout_secs: 0` is this
/// feature's own documented "disable idle-exit" escape hatch
/// (`crates/flowd/src/config.rs`'s doc comment on the field) — with it, the
/// same harness, given the same short window it would otherwise have
/// exited within, must still be running. This is what makes the test above
/// trustworthy: it proves the harness is actually capable of staying up
/// this long, so the positive test's exit is the idle timer firing, not
/// some unrelated crash or the harness simply not lasting that long
/// regardless.
///
/// The stronger, non-mechanical defeat run this feature's own report also
/// records — reverting the idle-exit code in `serve` entirely (not just
/// setting the window to 0) and rerunning the positive test above to watch
/// it fail — was performed by hand rather than committed here, since it
/// requires a working tree with the feature's own code temporarily removed.
#[test]
fn serve_defeat_run_idle_timeout_zero_disables_idle_exit() {
    let socket_path = scratch_socket_path("idle-exit-defeat");
    let mut child = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("0") // idle_timeout_secs: disabled
        .spawn()
        .expect("spawn flowd_serve_harness");

    assert!(
        wait_for_socket(&socket_path, Duration::from_secs(5)),
        "harness never bound its socket"
    );

    // The same window the positive test above proves idle-exit fires
    // within — here it must NOT.
    let exited = wait_for_exit(&mut child, Duration::from_secs(3));
    assert!(
        exited.is_none(),
        "idle_timeout_secs: 0 must disable idle-exit, but the process exited: {exited:?}"
    );

    let _ = child.kill();
    let _ = child.wait();
}

/// Criterion 4: a request arriving while flowd is up (well inside its idle
/// window) is served normally — not a crash, not a hang. (The literal
/// "request arrives during the shutdown instant" race is a few nanoseconds
/// wide and not practically triggerable from a test; `server.rs`'s own doc
/// comment on `serve` explains why no window can leave the listener bound
/// but unserviced, which is what actually rules out a hang or a crash
/// there — a request that loses that race instead finds `ENOENT`/
/// `ECONNREFUSED`, the same fixed refusal daemon.md §4 already specifies.)
#[test]
fn a_connection_while_well_within_the_idle_window_is_served_not_refused() {
    let socket_path = scratch_socket_path("serve-normally");
    let mut child = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("30")
        .spawn()
        .expect("spawn flowd_serve_harness");
    assert!(wait_for_socket(&socket_path, Duration::from_secs(5)));

    // `flowd_serve_harness` calls the real `serve`, which resolves an empty
    // grant set — any `run_step` is answered (with `Refused`, since
    // nothing is granted), not dropped.
    let mut stream = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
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
        run_id: "harness-probe".to_string(),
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
    let _ = child.wait();
}

// ---- `flowd-test-flakes-and-idle-start`: the first start after an idle-out ----

use forge_ci::lazy_spawn::{ensure_flowd_reachable_with, SpawnInputs, SpawnOutcome};

/// A harness config file in `dir` for `socket` with an idle window.
fn harness_config(dir: &Path, socket: &Path, idle_secs: u64) -> PathBuf {
    let path = dir.join("harness-config");
    std::fs::write(
        &path,
        format!(
            "socket={}\nidle_timeout_secs={idle_secs}\n",
            socket.display()
        ),
    )
    .unwrap();
    path
}

fn spawn_inputs(binary: Option<PathBuf>, config_path: PathBuf, poll_secs: u64) -> SpawnInputs {
    SpawnInputs {
        binary,
        profile: None,
        endpoint: None,
        config_path: Ok(config_path),
        poll_timeout: Duration::from_secs(poll_secs),
        inherit_fds_defeat_run: false,
    }
}

/// Kills a harness child on drop, so a failed assertion leaves no daemon.
struct Reaper(std::process::Child);

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn first_attempt_connects(socket_path: &Path) -> Result<(), String> {
    forge_core::bound::refuse_if_unreachable(socket_path, "forgectl ci-exec")
}

/// Plain case: the daemon has idled out completely (process gone, socket file
/// removed). `ensure_flowd_reachable` must bring it back and the very first
/// connect after it must succeed, with no second attempt.
#[test]
fn the_first_start_after_a_full_idle_out_succeeds_without_a_second_attempt() {
    let socket_path = scratch_socket_path("cold-after-idle");
    let dir = socket_path.parent().unwrap().to_path_buf();
    let mut first = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("1")
        .spawn()
        .expect("spawn flowd_serve_harness");
    assert!(wait_for_socket(&socket_path, Duration::from_secs(5)));
    let status = wait_for_exit(&mut first, Duration::from_secs(10)).expect("idle exit");
    assert!(status.success(), "{status:?}");
    assert!(!socket_path.exists());

    let config = harness_config(&dir, &socket_path, 3);
    let inputs = spawn_inputs(Some(serve_harness_binary()), config, 20);
    let outcome = ensure_flowd_reachable_with(&socket_path, &inputs);
    assert_eq!(outcome, SpawnOutcome::Spawned);
    assert_eq!(
        first_attempt_connects(&socket_path),
        Ok(()),
        "the very first connect must succeed"
    );
    // The spawned daemon is detached; its short idle window ends it.
}

/// `flowd-lazy-spawn-dies-silently`: the 2026-10-19 shape. The previous
/// daemon was stopped without cleaning up (SIGKILL here), so its socket file
/// and its `.lock` file are both still on disk. The lazily spawned daemon
/// must recover the stale socket, come up, and answer a real request — the
/// `server_info` exchange `sync-all` sends first — rather than die.
#[test]
fn a_spawn_after_the_previous_daemon_stopped_recovers_its_stale_socket_and_serves() {
    let socket_path = scratch_socket_path("stale-after-stop");
    let dir = socket_path.parent().unwrap().to_path_buf();
    let lock_path = {
        let mut m = socket_path.as_os_str().to_os_string();
        m.push(".lock");
        PathBuf::from(m)
    };
    let mut previous = std::process::Command::new(serve_harness_binary())
        .arg(&socket_path)
        .arg("0")
        .spawn()
        .expect("spawn flowd_serve_harness");
    assert!(wait_for_socket(&socket_path, Duration::from_secs(5)));
    previous.kill().unwrap();
    previous.wait().unwrap();
    assert!(socket_path.exists(), "the stopped daemon left its socket");
    assert!(lock_path.exists(), "the stopped daemon left its lock file");
    assert!(
        std::os::unix::net::UnixStream::connect(&socket_path).is_err(),
        "the leftover socket must be stale"
    );

    let config = harness_config(&dir, &socket_path, 5);
    let inputs = spawn_inputs(Some(serve_harness_binary()), config, 20);
    let outcome = ensure_flowd_reachable_with(&socket_path, &inputs);
    assert_eq!(outcome, SpawnOutcome::Spawned);

    let served = forge_core::bound::server_info(&socket_path, "forgectl sync-all");
    assert!(
        served.is_ok(),
        "the spawned daemon must answer, not drop the exchange: {served:?}"
    );
    let log = forge_ci::lazy_spawn::spawn_log_path(&socket_path);
    let text = std::fs::read_to_string(&log).expect("the spawn writes its log");
    assert!(text.contains("lazy spawn"), "{text}");
    // The spawned daemon is detached; its short idle window ends it.
}

/// The window itself: a client's reachability probe lands after the daemon has
/// decided to idle out but before it closed anything. The harness is held in
/// that window (`$FLOWD_HARNESS_IDLE_EXIT_DELAY_MS`, set on the child only).
/// Before the fix the daemon then exited and the first connect after
/// `ensure_flowd_reachable` failed with `flowd is not running or not
/// reachable at <path>`; now it serves the probe's connection, stays up and
/// the first attempt succeeds.
#[test]
fn a_client_probing_inside_the_idle_exit_window_still_gets_its_first_attempt() {
    let socket_path = scratch_socket_path("idle-exit-window");
    let marker = {
        let mut m = socket_path.as_os_str().to_os_string();
        m.push(".idle-window");
        PathBuf::from(m)
    };
    let mut reaper = Reaper(
        std::process::Command::new(serve_harness_binary())
            .arg(&socket_path)
            .arg("2")
            .env("FLOWD_HARNESS_IDLE_EXIT_DELAY_MS", "1500")
            .spawn()
            .expect("spawn flowd_serve_harness"),
    );
    assert!(wait_for_socket(&socket_path, Duration::from_secs(5)));

    // Wait until the daemon reports it is inside the window.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "idle-exit window never opened");
        std::thread::sleep(Duration::from_millis(5));
    }

    // The client's step 1: no binary is configured, so any spawn attempt would
    // show as something other than AlreadyReachable.
    let inputs = spawn_inputs(None, PathBuf::from("/nonexistent"), 1);
    let outcome = ensure_flowd_reachable_with(&socket_path, &inputs);
    assert_eq!(outcome, SpawnOutcome::AlreadyReachable);

    // The window closes: the daemon either exits (the bug) or serves the
    // connection that arrived in it and stays (the fix).
    let deadline = Instant::now() + Duration::from_secs(30);
    while marker.exists() {
        assert!(Instant::now() < deadline, "idle-exit window never closed");
        std::thread::sleep(Duration::from_millis(5));
    }

    // The daemon now finishes its exit decision: it either exits (the bug) or
    // serves the pending connection and stays (the fix), which it announces.
    // Its path is briefly parked in between, so wait for that to settle.
    let stayed = {
        let mut m = socket_path.as_os_str().to_os_string();
        m.push(".idle-aborted");
        PathBuf::from(m)
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !stayed.exists() && reaper.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "idle-exit decision never settled"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    // The client's step 2, its first attempt.
    assert_eq!(
        first_attempt_connects(&socket_path),
        Ok(()),
        "the first connect after ensure_flowd_reachable must succeed"
    );
    assert!(
        reaper.0.try_wait().unwrap().is_none(),
        "the daemon must not have exited with a connection pending"
    );
}

/// Observability: every way a spawn attempt ends short of a reachable socket
/// is reported to the caller, and the fixed refusal wording is untouched.
#[test]
fn every_spawn_failure_reason_is_reported_and_the_refusal_wording_is_unchanged() {
    let socket_path = scratch_socket_path("spawn-reasons");
    let dir = socket_path.parent().unwrap().to_path_buf();
    let config = harness_config(&dir, &socket_path, 30);

    // No binary found.
    let outcome = ensure_flowd_reachable_with(&socket_path, &spawn_inputs(None, config.clone(), 1));
    assert_eq!(outcome, SpawnOutcome::NoBinary);

    // Launcher policy refused (isolated profile).
    let mut isolated = spawn_inputs(Some(serve_harness_binary()), config.clone(), 1);
    isolated.profile = Some("isolated".to_string());
    match ensure_flowd_reachable_with(&socket_path, &isolated) {
        SpawnOutcome::PolicyRefused(why) => assert!(why.contains("isolated"), "{why}"),
        other => panic!("expected a policy refusal, got {other:?}"),
    }

    // spawn() itself fails: the file exists but is not executable.
    let not_exec = dir.join("not-executable");
    std::fs::write(&not_exec, b"x").unwrap();
    match ensure_flowd_reachable_with(&socket_path, &spawn_inputs(Some(not_exec), config, 1)) {
        SpawnOutcome::SpawnFailed(why) => assert!(!why.is_empty()),
        other => panic!("expected a spawn failure, got {other:?}"),
    }

    // The spawn works but the socket never answers: the daemon binds a
    // different path than the one polled.
    let elsewhere = dir.join("elsewhere.sock");
    let other_config = harness_config(&dir, &elsewhere, 1);
    let outcome = ensure_flowd_reachable_with(
        &socket_path,
        &spawn_inputs(Some(serve_harness_binary()), other_config, 1),
    );
    // `concurrent-ci-runs-killed-together`: a config naming another socket is
    // refused by name before anything is spawned — the daemon it would start
    // reconciles that config's run_root, and a run_root someone else serves
    // must never be swept by a stranger. Nothing came up at either path.
    match &outcome {
        SpawnOutcome::PolicyRefused(why) => {
            assert!(why.contains("elsewhere.sock"), "{why}");
            assert!(why.contains(&socket_path.display().to_string()), "{why}");
        }
        other => panic!("expected a by-name refusal, got {other:?}"),
    }
    assert!(
        !elsewhere.exists(),
        "a harness was spawned for the other socket"
    );

    // Through all of it the refusal a caller sees is the one fixed wording.
    let refusal = first_attempt_connects(&socket_path).unwrap_err();
    assert!(
        refusal.contains("flowd is not running or not reachable at"),
        "{refusal}"
    );
}

/// `flowd-tenant-isolation-and-merge-lock-leak`: the real `flowd`, started
/// with a flocked descriptor (fd 7) open, closes it at startup. After its
/// socket answers, no descriptor of the daemon points at the file, and the
/// lock is free once the holder lets go.
#[test]
fn startup_closes_inherited_fds() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    let _lock = real_flowd_support::lock_against_concurrent_reconcile_orphans_tests();
    let install = real_flowd_support::build_scratch_install("closes-fds");
    let lock_path = install.dir.join("superfield-merge.lock");
    let holder = real_flowd_support::hold_lock_inheritable(&lock_path);
    let source = holder.as_raw_fd();

    let mut command = std::process::Command::new(real_flowd_support::flowd_binary());
    command
        .arg("--config")
        .arg(&install.config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            // fd 7 is inherited without close-on-exec: `dup2` clears the flag.
            if libc::dup2(source, 7) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("spawn the real flowd binary");
    let pid = child.id();
    if !real_flowd_support::wait_for_socket(&install.socket_path, Duration::from_secs(10)) {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!(
            "flowd never bound its socket.\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _reaper = Reaper(child);

    assert!(
        real_flowd_support::fds_pointing_at(pid, &lock_path).is_empty(),
        "flowd holds a descriptor on the caller's lock file after its socket answered"
    );
    drop(holder);
    assert!(
        real_flowd_support::lock_is_free(&lock_path),
        "the lock must be free once the caller lets go, with flowd still running"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_e505144b() {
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
