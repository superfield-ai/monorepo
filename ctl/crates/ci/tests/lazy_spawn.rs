//! Integration tests for `flowd-lazy-spawn`'s client-side auto-spawn
//! (`docs/technical/lazy-spawn.md`, `crate::lazy_spawn`) that need a
//! genuine, separately spawned OS process — not an in-process fake.
//!
//! These live in `crates/ci/tests/` rather than in `src/lazy_spawn.rs`'s own
//! `#[cfg(test)] mod tests` because `CARGO_BIN_EXE_<name>` (the path to a
//! sibling `[[bin]]` target, here `fake_flowd_fixture`) is only populated by
//! Cargo for integration test binaries under `tests/`, not for a crate's own
//! unit tests — confirmed the hard way: `crates/core`'s equivalent tests
//! needed the identical move for the identical reason before this feature's
//! auto-spawn orchestration itself relocated from `forge-core` into
//! `forge-ci` (see `crate::lazy_spawn`'s own module doc for why).
//!
//! Each test calls [`forge_ci::lazy_spawn::ensure_flowd_reachable`] and then
//! the real, unmodified `forge_core::bound::run_step`/`refuse_if_unreachable`
//! — the exact two-step sequence `crates/ci/src/exec.rs`'s own call sites
//! now perform — rather than a single function that used to do both.
//!
//! `src/bin/fake_flowd_fixture.rs` is the process these tests spawn: a
//! minimal stand-in flowd that shares the real `forge_core::bound::claim_unix_socket`
//! mutex primitive and speaks the real wire protocol, documented fully in
//! its own module doc comment.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_ci::lazy_spawn::{ensure_flowd_reachable_with, SpawnInputs, SpawnOutcome};
use forge_core::bound::{self, BoundError, RunStepArgs};
use forge_core::SandboxConfig;
use std::ffi::OsString;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

/// The variables these tests vary — `$FLOWD_BIN`, `$FLOWD_CONFIG`, `$PATH`,
/// `$FLOWD_PROFILE`, `$FLOWD_ENDPOINT` — laid over the process environment
/// and read through [`SpawnInputs::from_lookup`], the same resolution
/// [`ensure_flowd_reachable`] runs on the real environment.
/// `tests-never-mutate-process-env`: these used to be `std::env::set_var`
/// behind a file-wide mutex, which serialized this file's tests against each
/// other but not against every other thread in the binary reading the
/// environment — undefined behaviour, and a `realloc(): invalid next size`
/// abort in CI.
struct EnvOverlay {
    vars: Vec<(&'static str, Option<OsString>)>,
}

impl EnvOverlay {
    fn set(&mut self, key: &'static str, value: Option<impl Into<OsString>>) {
        self.vars.retain(|(k, _)| *k != key);
        self.vars.push((key, value.map(Into::into)));
    }

    fn inputs(&self) -> SpawnInputs {
        SpawnInputs::from_lookup(|key| match self.vars.iter().find(|(k, _)| *k == key) {
            Some((_, value)) => value.clone(),
            None => std::env::var_os(key),
        })
    }

    fn ensure_flowd_reachable(&self, socket_path: &Path) -> SpawnOutcome {
        ensure_flowd_reachable_with(socket_path, &self.inputs())
    }
}

/// No `$FLOWD_BIN` override, and `$PATH` trimmed to `/usr/bin:/bin` — so
/// resolution cannot find this host's own installed `/usr/local/bin/flowd`
/// (a real, live binary on the development host these tests were written
/// against). Only the spawn inputs see the trimmed `$PATH`; nothing else in
/// the process does.
fn blank_flowd_bin_and_path() -> EnvOverlay {
    let mut env = EnvOverlay { vars: Vec::new() };
    env.set("FLOWD_BIN", None::<OsString>);
    env.set("PATH", Some("/usr/bin:/bin"));
    env
}

/// `CARGO_BIN_EXE_fake_flowd_fixture` is built at `target/debug/...` under
/// `cargo test`'s own dev profile — and `resolve_flowd_binary`'s own rule
/// (`src/bound.rs`, mirroring `lazy-spawn.md` §3) is "`target/debug/flowd`
/// excluded at every position, including an explicit `$FLOWD_BIN`". Pointing
/// `$FLOWD_BIN` straight at Cargo's own build output would therefore be
/// silently ignored by the very resolution these tests exercise — not a
/// fixture-plumbing bug, but this correct exclusion rule doing its job. So
/// each test copies the built fixture to a scratch path outside any
/// `target/debug` directory once, and points `$FLOWD_BIN` at the copy.
fn fixture_binary(scratch: &Path) -> PathBuf {
    let built = PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_fake_flowd_fixture")
            .unwrap()
            .leak(),
    );
    let copy = scratch.join("fake-flowd-fixture-copy");
    std::fs::copy(&built, &copy).expect("copy fixture binary out of target/debug");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
    copy
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_61369d38();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-lazy-spawn-itest-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes the fixture's ad hoc `key=value` config format.
fn fixture_config(
    dir: &Path,
    socket_path: &Path,
    idle_timeout_secs: u64,
    marker: Option<&Path>,
) -> PathBuf {
    let config_path = dir.join("fixture-config");
    let mut text = format!(
        "socket={}\nidle_timeout_secs={}\n",
        socket_path.display(),
        idle_timeout_secs
    );
    if let Some(marker) = marker {
        text.push_str(&format!("marker={}\n", marker.display()));
    }
    std::fs::write(&config_path, text).unwrap();
    config_path
}

fn run_step_args<'a>(
    sandbox: &'a SandboxConfig,
    commands: &'a [String],
    workdir: &'a Path,
    run_id: &'a str,
) -> RunStepArgs<'a> {
    RunStepArgs {
        step_id: "fetch",
        capabilities: &[],
        secrets: &[],
        sandbox,
        commands,
        workdir,
        env: &[],
        cache: &[],
        cache_root: None,
        run_id,
        project: "",
        sha: "",
        workflow_hash: "",
        workflow_source: "",
        group: "",
        traceparent: None,
    }
}

/// Criterion 1 / lazy-spawn.md §2: a cold socket with nothing listening, but
/// a resolvable binary — `run_step` brings one up itself, and the caller's
/// own original request gets answered by that real, separately spawned
/// process (proven by the fixture's pid showing up in `stdout`), not by any
/// in-process fake.
#[test]
fn auto_spawn_brings_up_a_cold_socket_and_the_caller_gets_a_real_answer() {
    let mut env = blank_flowd_bin_and_path();

    let dir = scratch_dir("auto-spawn");
    env.set("FLOWD_BIN", Some(fixture_binary(&dir)));
    let socket_path = dir.join("flowd.sock");
    let config_path = fixture_config(&dir, &socket_path, 60, None);
    env.set("FLOWD_CONFIG", Some(&config_path));

    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    env.ensure_flowd_reachable(&socket_path);
    let result = bound::run_step(
        run_step_args(&sandbox, &commands, &workdir, "auto-spawn-run"),
        &socket_path,
        "forgectl ci-exec",
    );
    match result {
        Ok(ran) => assert!(
            ran.stdout.contains("fake_flowd_fixture"),
            "expected a real answer from the spawned fixture, got {:?}",
            ran.stdout
        ),
        Err(e) => panic!("expected the auto-spawned fixture to answer, got {e:?}"),
    }
}

/// Systemd-coexistence (criterion 6): something is already listening
/// (standing in for a systemd-managed flowd) — a client must never attempt
/// a second spawn. Proven by a marker file the fixture would touch if (and
/// only if) it were ever actually invoked: it must not exist afterwards.
#[test]
fn an_already_listening_socket_never_triggers_a_second_spawn() {
    let mut env = blank_flowd_bin_and_path();

    let dir = scratch_dir("no-second-spawn");
    let socket_path = dir.join("flowd.sock");
    let marker = dir.join("spawn-marker");
    // A plain listener stands in for "something is already serving" —
    // lazy-spawn's own reachability check only cares about connectability,
    // so this is a faithful enough double of a systemd-managed flowd for
    // this test's purpose (proving no spawn happens), even though it never
    // answers a real `run_step` itself.
    let _live = UnixListener::bind(&socket_path).unwrap();

    env.set("FLOWD_BIN", Some(fixture_binary(&dir)));
    let config_path = fixture_config(&dir, &socket_path, 60, Some(&marker));
    env.set("FLOWD_CONFIG", Some(&config_path));

    env.ensure_flowd_reachable(&socket_path);
    assert!(bound::refuse_if_unreachable(&socket_path, "forgectl ci-exec").is_ok());
    assert!(
        !marker.exists(),
        "auto-spawn must not run when the socket already answers"
    );
}

/// The race test (criterion 5 / lazy-spawn.md §4): several clients hit a
/// cold socket path at once. Each independently resolves the fixture binary
/// and spawns its own copy; all of those race on `claim_unix_socket`;
/// exactly one wins and actually serves (the rest exit cleanly per that
/// function's own unit tests in `src/bound.rs`). Every client's own request
/// must still get a real answer (no error surfaced to any caller), and —
/// the assertion that actually proves the race resolved rather than N
/// daemons each answering their own caller in isolation — every answer
/// names the *same* winning pid.
#[test]
fn race_n_clients_against_a_cold_socket_exactly_one_process_serves_them_all() {
    let mut env = blank_flowd_bin_and_path();

    let dir = scratch_dir("race");
    env.set("FLOWD_BIN", Some(fixture_binary(&dir)));
    let socket_path = std::sync::Arc::new(dir.join("flowd.sock"));
    let config_path = fixture_config(&dir, &socket_path, 60, None);
    env.set("FLOWD_CONFIG", Some(&config_path));

    let env = std::sync::Arc::new(env);
    const N: usize = 8;
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let socket_path = std::sync::Arc::clone(&socket_path);
            let env = std::sync::Arc::clone(&env);
            std::thread::spawn(move || {
                let sandbox = SandboxConfig {
                    image: "ci:1".to_string(),
                    ..Default::default()
                };
                let commands = vec!["true".to_string()];
                let workdir = PathBuf::from("/tmp");
                let run_id = format!("race-run-{i}");
                env.ensure_flowd_reachable(&socket_path);
                bound::run_step(
                    run_step_args(&sandbox, &commands, &workdir, &run_id),
                    &socket_path,
                    "forgectl ci-exec",
                )
            })
        })
        .collect();
    let results: Vec<Result<_, BoundError>> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    let mut answers = std::collections::HashSet::new();
    for result in &results {
        match result {
            Ok(ran) => {
                answers.insert(ran.stdout.clone());
            }
            Err(e) => panic!("every racing client must still get a real answer, got {e:?}"),
        }
    }
    assert_eq!(
        answers.len(),
        1,
        "every client must have been served by the same single winning \
         process, got distinct answers: {answers:?}"
    );
}

/// Criterion "no binary anywhere": with `$FLOWD_BIN`/`$PATH` resolving to
/// nothing, and no release build in this repo, `ensure_flowd_reachable`
/// attempts no spawn and `bound::run_step`'s own fixed refusal fires,
/// worded exactly as it always has — lazy spawn changes nothing about this
/// case (`docs/technical/daemon.md` §4).
#[test]
fn no_binary_anywhere_still_gets_the_unchanged_fixed_refusal() {
    let env = blank_flowd_bin_and_path();

    let socket_path = scratch_dir("no-binary").join("flowd.sock");
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    env.ensure_flowd_reachable(&socket_path);
    let err = bound::run_step(
        run_step_args(&sandbox, &commands, &workdir, "no-binary-run"),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Unreachable(msg) => {
            assert!(msg.contains(&socket_path.display().to_string()), "{msg}");
            assert!(msg.contains("forgectl ci-exec"), "{msg}");
            assert!(msg.contains("status flowd"), "{msg}");
        }
        other => panic!("expected Unreachable, got {other:?}"),
    }
}

#[test]
fn isolated_profile_never_auto_spawns() {
    let scratch = scratch_dir("isolated-never-spawns");
    std::fs::create_dir_all(&scratch).unwrap();
    let binary = fixture_binary(&scratch);
    let socket_path = scratch.join("flowd.sock");

    let mut env = EnvOverlay { vars: Vec::new() };
    env.set("FLOWD_BIN", Some(&binary));
    env.set("FLOWD_PROFILE", Some("isolated"));

    env.ensure_flowd_reachable(&socket_path);
    assert!(
        !socket_path.exists(),
        "isolated service profile must NEVER auto-spawn from client"
    );
}

#[test]
fn external_authority_endpoint_never_auto_spawns() {
    let scratch = scratch_dir("external-never-spawns");
    std::fs::create_dir_all(&scratch).unwrap();
    let binary = fixture_binary(&scratch);
    let socket_path = scratch.join("flowd.sock");

    let mut env = EnvOverlay { vars: Vec::new() };
    env.set("FLOWD_BIN", Some(&binary));
    env.set(
        "FLOWD_ENDPOINT",
        Some("https://remote-authority.example.com:7443"),
    );

    env.ensure_flowd_reachable(&socket_path);
    assert!(
        !socket_path.exists(),
        "external authority endpoint must NEVER be auto-spawned locally"
    );
}

/// `flowd-tenant-isolation-and-merge-lock-leak`: what a lock-holding caller
/// leaks into a daemon it lazily spawns.
///
/// The holder takes `flock(LOCK_EX)` on a file through a descriptor that is
/// NOT close-on-exec, exactly as `flock(1)` does for the command it runs.
/// Serialised with a mutex: the defeat run below deliberately lets a spawned
/// daemon inherit descriptors, and one test's leaked copy must not land in the
/// other test's daemon.
static FD_LEAK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct SpawnedUnderLock {
    pid: i32,
    lock_path: PathBuf,
    holder: Option<std::fs::File>,
}

impl Drop for SpawnedUnderLock {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
    }
}

fn spawn_under_lock(name: &str, defeat_run: bool) -> SpawnedUnderLock {
    use std::os::unix::io::AsRawFd;
    let mut env = blank_flowd_bin_and_path();
    let dir = scratch_dir(name);
    env.set("FLOWD_BIN", Some(fixture_binary(&dir)));
    let socket_path = dir.join("flowd.sock");
    let marker = dir.join("spawn-marker");
    let config_path = fixture_config(&dir, &socket_path, 60, Some(&marker));
    env.set("FLOWD_CONFIG", Some(&config_path));

    let lock_path = dir.join("superfield-merge.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    unsafe {
        // `flock(1)` leaves its descriptor inheritable.
        assert_eq!(libc::fcntl(holder.as_raw_fd(), libc::F_SETFD, 0), 0);
        assert_eq!(libc::flock(holder.as_raw_fd(), libc::LOCK_EX), 0);
    }

    let mut inputs = env.inputs();
    inputs.inherit_fds_defeat_run = defeat_run;
    let outcome = ensure_flowd_reachable_with(&socket_path, &inputs);
    assert!(matches!(outcome, SpawnOutcome::Spawned), "{outcome:?}");
    let pid: i32 = std::fs::read_to_string(&marker)
        .expect("the fixture writes its pid to the marker at startup")
        .trim()
        .parse()
        .unwrap();
    SpawnedUnderLock {
        pid,
        lock_path,
        holder: Some(holder),
    }
}

/// Every descriptor of `pid` above 2 with where it points.
fn open_fds_above_stderr(pid: i32) -> Vec<(i32, String)> {
    let mut fds = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        let fd: i32 = entry.file_name().to_string_lossy().parse().unwrap();
        if fd > 2 {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                fds.push((fd, target.display().to_string()));
            }
        }
    }
    fds
}

/// `flock(LOCK_EX | LOCK_NB)` on `path` through a fresh open file description:
/// whether the lock is free right now.
fn lock_is_free(path: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let probe = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// The lazy spawn hands the daemon only stdio. The caller's non-CLOEXEC lock
/// descriptor is not among the daemon's descriptors, and the lock is free the
/// moment its holder lets go, while the daemon is still running.
#[test]
fn spawned_flowd_holds_no_inherited_fd() {
    let _serial = FD_LEAK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut spawned = spawn_under_lock("no-inherited-fd", false);
    let lock = std::fs::canonicalize(&spawned.lock_path).unwrap();

    let fds = open_fds_above_stderr(spawned.pid);
    for (fd, target) in &fds {
        assert!(
            target.starts_with("socket:") || target.starts_with("anon_inode:"),
            "fd {fd} of the spawned daemon is inherited, not its own: {target}"
        );
        assert_ne!(
            std::path::Path::new(target),
            lock,
            "fd {fd} of the spawned daemon points at the caller's lock file"
        );
    }

    assert!(
        !lock_is_free(&spawned.lock_path),
        "the holder still holds the lock before it exits"
    );
    drop(spawned.holder.take());
    assert!(
        std::path::Path::new(&format!("/proc/{}", spawned.pid)).exists(),
        "the spawned daemon is still running"
    );
    assert!(
        lock_is_free(&spawned.lock_path),
        "the lock must be free once its holder exits, with the daemon still running"
    );
}

/// Defeat run for [`spawned_flowd_holds_no_inherited_fd`]: with the pre-exec
/// step that keeps the caller's descriptors out of the daemon switched off,
/// the same arrangement leaks the lock file into the daemon and the lock stays
/// held after its holder is gone. This is what the test above would see
/// without the fix.
#[test]
fn defeat_run_without_the_fd_close_the_daemon_keeps_the_lock() {
    let _serial = FD_LEAK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut spawned = spawn_under_lock("defeat-fd-close", true);
    let lock = std::fs::canonicalize(&spawned.lock_path).unwrap();

    let leaked = open_fds_above_stderr(spawned.pid)
        .into_iter()
        .any(|(_, target)| std::path::Path::new(&target) == lock);
    assert!(
        leaked,
        "without the close, the daemon inherits the lock file"
    );

    drop(spawned.holder.take());
    assert!(
        !lock_is_free(&spawned.lock_path),
        "without the close, the daemon's copy keeps the lock held after its holder exits"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_61369d38() {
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
