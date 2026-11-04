//! `bound`'s unit tests, kept beside it so `bound.rs` stays navigable.

use super::*;
use forge_uds::test_socket::SocketDir;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};
use std::path::PathBuf;

/// A minimal fake flowd: accepts exactly one connection, reads one
/// frame, replies with the given response, then closes — enough to
/// exercise [`run_step`]'s framing and response handling without
/// depending on `crates/flowd` (this crate cannot depend on a binary
/// crate; `crates/flowd`'s own tests separately prove the real server
/// speaks the same shapes).
fn serve_once(
    socket_path: &Path,
    respond: impl FnOnce(wire::RunStepRequest) -> wire::RunStepResponse + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).unwrap();
    std::thread::spawn(move || {
        let (mut conn, _addr) = listener.accept().unwrap();
        let bytes = wire::read_frame(&mut conn).unwrap();
        let request: wire::RunStepRequest = serde_json::from_slice(&bytes).unwrap();
        let response = respond(request);
        let payload = serde_json::to_vec(&response).unwrap();
        wire::write_frame(&mut conn, &payload).unwrap();
    })
}

/// Returns the socket directory alongside the socket path so the
/// caller can bind the latter to a local variable for the rest of the
/// test — dropping the former (removing the directory, per
/// [`SocketDir`]'s own `Drop`) deletes the socket file too, so it must
/// outlive every use of the path this function returns. The directory is
/// short whatever the worktree or `$TMPDIR` path
/// (`unix-socket-path-too-long-in-worktrees`).
fn scratch_socket() -> (SocketDir, PathBuf) {
    let dir = socket_dir();
    let socket_path = dir.socket("flowd.sock");
    (dir, socket_path)
}

/// A short per-test directory for a socket the test binds with `std`.
fn socket_dir() -> SocketDir {
    SocketDir::new("flowd.sock").unwrap_or_else(|e| panic!("{e}"))
}

fn args<'a>(
    sandbox: &'a SandboxConfig,
    commands: &'a [String],
    workdir: &'a Path,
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
        run_id: "run-1",
        project: "",
        sha: "",
        workflow_hash: "",
        workflow_source: "",
        group: "",
        traceparent: None,
    }
}

#[test]
fn run_step_turns_a_refused_response_into_a_refusal_error() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Refused {
        reason: "step 'fetch' declares capability 'network', which is not granted".to_string(),
        fix: Some("add to /etc/flowd/config.yaml: ...".to_string()),
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let err = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Refused(r) => {
            assert!(r.reason.contains("network"), "{}", r.reason);
            assert!(r.fix.is_some());
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    handle.join().unwrap();
}

#[test]
fn run_step_turns_a_ran_response_into_a_ran_step() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |req| {
        assert_eq!(req.step_id, "fetch");
        assert_eq!(req.commands, vec!["true".to_string()]);
        wire::RunStepResponse::Ran {
            exit_code: Some(0),
            stdout: "hi".to_string(),
            stderr: String::new(),
            duration_ms: 42,
            container_bytes: Some(1024),
            failed_command: None,
            cache_partitions: Vec::new(),
            sandbox: Some(crate::ci_backend::SandboxRecord {
                backend: "docker".to_string(),
                uid: 1003,
                gid: 1003,
            }),
        }
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let ran = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap();
    assert_eq!(ran.exit_code, Some(0));
    assert_eq!(ran.stdout, "hi");
    assert_eq!(ran.duration_ms, 42);
    assert_eq!(ran.container_bytes, Some(1024));
    let tier = ran.sandbox.expect("flowd's tier reaches the caller");
    assert_eq!(
        (tier.backend.as_str(), tier.uid, tier.gid),
        ("docker", 1003, 1003)
    );
    handle.join().unwrap();
}

#[test]
fn run_step_turns_an_error_response_into_a_flowd_error() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Error {
        error_kind: "docker".to_string(),
        message: "docker daemon unreachable".to_string(),
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let err = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Flowd {
            error_kind,
            message,
        } => {
            assert_eq!(error_kind, "docker");
            assert!(message.contains("docker"));
        }
        other => panic!("expected Flowd, got {other:?}"),
    }
    handle.join().unwrap();
}

#[test]
fn run_step_refuses_by_name_when_the_socket_does_not_exist() {
    let socket_path = {
        sweep_dead_scratch_dirs_800cfc7a();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-bound-test-{}-nonexistent.sock",
        std::process::id()
    ));
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let err = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Unreachable(msg) => {
            assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
            assert!(msg.contains("forgectl ci-exec"), "{}", msg);
            assert!(msg.contains(crate::flowd_unit::status_command()), "{}", msg);
            assert!(msg.contains("per-user development daemon"), "{}", msg);
            assert!(msg.contains("--profile developer"), "{}", msg);
        }
        other => panic!("expected Unreachable, got {other:?}"),
    }
}

// ---- dry_run (`workctl-flow-show-dry-run`) ----

fn dry_run_args<'a>(sandbox: &'a SandboxConfig) -> DryRunArgs<'a> {
    DryRunArgs {
        step_id: "fetch",
        capabilities: &[],
        secrets: &[],
        sandbox,
        project: "",
    }
}

#[test]
fn dry_run_sends_the_flag_true_and_never_sends_run_step_with_it_unset() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |req| {
        assert!(req.dry_run, "dry_run must ask for dry_run: true");
        assert!(
            req.commands.is_empty(),
            "a dry_run request has nothing to run: {:?}",
            req.commands
        );
        wire::RunStepResponse::WouldRun {
            sandbox: SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            },
            secrets: vec![],
            network: false,
        }
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let would_run = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap();
    assert_eq!(would_run.sandbox.image, "ci:1");
    assert!(!would_run.network);
    assert!(would_run.secrets.is_empty());
    handle.join().unwrap();
}

#[test]
fn dry_run_turns_a_would_run_response_into_a_would_run_outcome() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::WouldRun {
        sandbox: SandboxConfig {
            image: "ci:1".to_string(),
            network: "forgectl-egress".to_string(),
            ..Default::default()
        },
        secrets: vec!["registry-token".to_string()],
        network: true,
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let would_run = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap();
    assert_eq!(would_run.sandbox.network, "forgectl-egress");
    assert!(would_run.network);
    assert_eq!(would_run.secrets, vec!["registry-token".to_string()]);
    handle.join().unwrap();
}

#[test]
fn dry_run_turns_a_refused_response_into_a_refusal_error_with_flowds_own_reason() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Refused {
        reason: "step 'fetch' declares capability 'network', which is not granted".to_string(),
        fix: Some("add to /etc/flowd/config.yaml: ...".to_string()),
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
    match err {
        BoundError::Refused(r) => {
            assert!(r.reason.contains("network"), "{}", r.reason);
            assert!(r.fix.is_some());
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    handle.join().unwrap();
}

#[test]
fn dry_run_never_causes_a_ran_response_and_refuses_one_as_a_protocol_error() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Ran {
        exit_code: Some(0),
        stdout: String::new(),
        stderr: String::new(),
        duration_ms: 1,
        container_bytes: None,
        failed_command: None,
        cache_partitions: Vec::new(),
        sandbox: None,
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
    assert!(matches!(err, BoundError::Protocol(_)), "{err:?}");
    handle.join().unwrap();
}

#[test]
fn dry_run_refuses_by_name_when_the_socket_does_not_exist() {
    let socket_path = {
        sweep_dead_scratch_dirs_800cfc7a();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-bound-test-{}-dry-run-nonexistent.sock",
        std::process::id()
    ));
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
    match err {
        BoundError::Unreachable(msg) => {
            assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
            assert!(msg.contains("workctl flow show"), "{}", msg);
        }
        other => panic!("expected Unreachable, got {other:?}"),
    }
}

// ---- gate (`flowd-gate-authority`) ----

fn serve_gate_once(
    socket_path: &Path,
    respond: impl FnOnce(wire::GateRequest) -> wire::GateResponse + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).unwrap();
    std::thread::spawn(move || {
        let (mut conn, _addr) = listener.accept().unwrap();
        let bytes = wire::read_frame(&mut conn).unwrap();
        let request: wire::GateRequest = serde_json::from_slice(&bytes).unwrap();
        let response = respond(request);
        let payload = serde_json::to_vec(&response).unwrap();
        wire::write_frame(&mut conn, &payload).unwrap();
    })
}

#[test]
fn gate_turns_a_done_response_into_a_gate_outcome() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_gate_once(&socket_path, |req| {
        assert_eq!(req.command, "merge-feature");
        assert_eq!(req.project, "ctl");
        assert_eq!(req.feature_id, "flowd-gate-authority");
        wire::GateResponse::Done {
            output: "pushed arbiter/main 6926e54..c4927b5".to_string(),
        }
    });
    let outcome = gate(
        GateArgs {
            command: "merge-feature",
            project: "ctl",
            feature_id: "flowd-gate-authority",
            repo: Path::new("/tmp/repo"),
            args: serde_json::json!({"head_sha": "6926e54"}),
        },
        &socket_path,
        "forgectl merge-feature",
    )
    .unwrap();
    assert!(outcome.output.contains("c4927b5"));
    handle.join().unwrap();
}

#[test]
fn gate_turns_a_refused_response_into_a_refusal_error() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_gate_once(&socket_path, |_req| wire::GateResponse::Refused {
        reason: "no policy entry for uid 1000".to_string(),
        fix: Some("add to /etc/flowd/policy.yaml: ...".to_string()),
    });
    let err = gate(
        GateArgs {
            command: "merge-feature",
            project: "ctl",
            feature_id: "f1",
            repo: Path::new("/tmp/repo"),
            args: serde_json::json!({}),
        },
        &socket_path,
        "forgectl merge-feature",
    )
    .unwrap_err();
    match err {
        BoundError::Refused(r) => {
            assert!(r.reason.contains("policy"), "{}", r.reason);
            assert!(r.fix.is_some());
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    handle.join().unwrap();
}

#[test]
fn gate_turns_an_error_response_into_a_flowd_error() {
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_gate_once(&socket_path, |_req| wire::GateResponse::Error {
        error_kind: "internal".to_string(),
        message: "trunk moved: rejected".to_string(),
    });
    let err = gate(
        GateArgs {
            command: "merge-feature",
            project: "ctl",
            feature_id: "f1",
            repo: Path::new("/tmp/repo"),
            args: serde_json::json!({}),
        },
        &socket_path,
        "forgectl merge-feature",
    )
    .unwrap_err();
    match err {
        BoundError::Flowd {
            error_kind,
            message,
        } => {
            assert_eq!(error_kind, "internal");
            assert!(message.contains("trunk moved"));
        }
        other => panic!("expected Flowd, got {other:?}"),
    }
    handle.join().unwrap();
}

#[test]
fn gate_refuses_by_name_when_the_socket_does_not_exist() {
    let socket_path = {
        sweep_dead_scratch_dirs_800cfc7a();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-bound-test-{}-gate-nonexistent.sock",
        std::process::id()
    ));
    let err = gate(
        GateArgs {
            command: "merge-feature",
            project: "ctl",
            feature_id: "f1",
            repo: Path::new("/tmp/repo"),
            args: serde_json::json!({}),
        },
        &socket_path,
        "forgectl merge-feature",
    )
    .unwrap_err();
    match err {
        BoundError::Unreachable(msg) => {
            assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
            assert!(msg.contains("forgectl merge-feature"), "{}", msg);
        }
        other => panic!("expected Unreachable, got {other:?}"),
    }
}

#[test]
fn refuse_if_unreachable_matches_run_steps_own_detection() {
    let socket_path = {
        sweep_dead_scratch_dirs_800cfc7a();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-bound-test-{}-preflight-nonexistent.sock",
        std::process::id()
    ));
    let err = refuse_if_unreachable(&socket_path, "forgectl ci-exec").unwrap_err();
    assert!(err.contains(&socket_path.display().to_string()), "{}", err);
    assert!(err.contains("forgectl ci-exec"), "{}", err);
}

#[test]
fn write_frame_then_read_frame_round_trips() {
    let (mut a, mut b) = StdUnixStream::pair().unwrap();
    wire::write_frame(&mut a, b"hello").unwrap();
    let got = wire::read_frame(&mut b).unwrap();
    assert_eq!(got, b"hello");
}

#[test]
fn read_frame_rejects_a_length_over_the_16mib_cap() {
    let (mut a, mut b) = StdUnixStream::pair().unwrap();
    // Claim a 32 MiB frame without sending one — read_frame must refuse
    // before trying to allocate/read that much.
    a.write_all(&(32u32 * 1024 * 1024).to_be_bytes()).unwrap();
    let err = wire::read_frame(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

// ---- lazy spawn (`docs/technical/lazy-spawn.md`) ----

/// A scratch directory scoped to one test invocation, for fixtures
/// (binaries to resolve, sockets to bind) that must not be visible to
/// any other test.
///
/// `bound-stale-socket-test-flaky-under-parallel-suite`: this file's own
/// `claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process`
/// was seen once to fail with `Err(AlreadyServing)` under a full `cargo
/// test --workspace` run, immediately after a prior run had left real
/// fixture processes (`crates/ci/tests/lazy_spawn.rs`'s
/// `fake-flowd-fixture-copy`, a *different* crate's tests, sharing this
/// same host's `/tmp`) still alive in the background. The name+pid+nanos
/// path below was already effectively unique per invocation (confirmed:
/// 200k back-to-back `SystemTime::now()` calls on this host never
/// repeated a nanosecond), so a same-name collision was never the literal
/// mechanism — but the fix `lazy-spawn.md`'s reviewers asked for either
/// way is to stop *trusting* a path is empty and start *making* it empty:
/// clearing on the way in, exactly as `workctl`'s own `TempStore` fixture
/// already does for the identical reason (see its doc comment in
/// `workctl/src/tests/flow.rs`) — "a run killed mid-test would otherwise
/// leave [something] behind, and the next run ... would load somebody
/// else's" — plus clearing again on the way out via `Drop`, so a test
/// never leaves a scratch directory, a socket file, or (had one been
/// created here) a process's mount point behind on a host shared with
/// other users, panic or no.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> ScratchDir {
        let dir = {
            sweep_dead_scratch_dirs_800cfc7a();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-lazy-spawn-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // Cleared on the way in as well as the way out: whatever this
        // test's own assertions assume about this path (empty, or
        // containing exactly the fixture the test itself just wrote)
        // must be true because this call just made it true, not because
        // nothing else was ever expected to touch it.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        ScratchDir(dir)
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes an executable file at `path` (any content — resolution only
/// checks "exists and executable", per §3) and returns it.
fn touch_executable(path: &Path) -> PathBuf {
    std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_path_buf()
}

fn touch_nonexecutable(path: &Path) -> PathBuf {
    std::fs::write(path, b"not executable").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    path.to_path_buf()
}

// -- binary resolution: pure, no ambient env, no ENV_LOCK needed --

#[test]
fn flowd_bin_override_wins_over_path() {
    let dir = ScratchDir::new("flowd-bin-wins");
    let explicit = touch_executable(&dir.join("my-flowd"));
    let path_dir = dir.join("path-bin");
    std::fs::create_dir_all(&path_dir).unwrap();
    let on_path = touch_executable(&path_dir.join("flowd"));
    let path_var = std::ffi::OsString::from(path_dir.as_os_str());

    let resolved = resolve_flowd_binary(Some(&explicit), Some(&path_var));
    assert_eq!(resolved, Some(explicit));
    assert_ne!(resolved, Some(on_path));
}

#[test]
fn unset_flowd_bin_uses_path() {
    let dir = ScratchDir::new("path-fallback");
    let path_dir = dir.join("path-bin");
    std::fs::create_dir_all(&path_dir).unwrap();
    let on_path = touch_executable(&path_dir.join("flowd"));
    let path_var = std::ffi::OsString::from(path_dir.as_os_str());

    assert_eq!(resolve_flowd_binary(None, Some(&path_var)), Some(on_path));
}

#[test]
fn an_explicit_flowd_bin_that_is_unusable_disables_every_fallback() {
    let dir = ScratchDir::new("flowd-bin-explicit-missing");
    let path_dir = dir.join("path-bin");
    std::fs::create_dir_all(&path_dir).unwrap();
    let on_path = touch_executable(&path_dir.join("flowd"));
    let missing = dir.join("nowhere").join("flowd");
    let path_var = std::ffi::OsString::from(path_dir.as_os_str());
    assert_eq!(
        resolve_flowd_binary(Some(&missing), Some(&path_var)),
        None,
        "a set FLOWD_BIN that does not exist must not fall through to {}",
        on_path.display()
    );
}

/// `path-binaries-only-code`: on 2026-10-18 a daemon was auto-spawned from
/// a repo-root `target/release/flowd` nobody had installed. Neither cargo
/// build is a candidate at any position, whichever way it is reached.
#[test]
fn cargo_builds_are_excluded_at_every_position() {
    let dir = ScratchDir::new("cargo-builds-excluded");
    let repo_root = dir.join("repo");
    for profile in ["debug", "release"] {
        let build_dir = repo_root.join("target").join(profile);
        std::fs::create_dir_all(&build_dir).unwrap();
        let built = touch_executable(&build_dir.join("flowd"));

        // An explicit $FLOWD_BIN pointed at the build.
        assert_eq!(resolve_flowd_binary(Some(&built), None), None, "{profile}");

        // $PATH resolving only into the build directory.
        let path_var = std::ffi::OsString::from(build_dir.as_os_str());
        assert_eq!(
            resolve_flowd_binary(None, Some(&path_var)),
            None,
            "{profile}"
        );
    }
}

/// The repo-root release build is no longer a tier: with it present and an
/// installed flowd on `PATH`, the installed one is chosen.
#[test]
fn an_installed_flowd_wins_over_a_repo_release_build() {
    let dir = ScratchDir::new("installed-over-release");
    let release_dir = dir.join("repo").join("target").join("release");
    std::fs::create_dir_all(&release_dir).unwrap();
    let release = touch_executable(&release_dir.join("flowd"));
    let installed_dir = dir.join("local-bin");
    std::fs::create_dir_all(&installed_dir).unwrap();
    let installed = touch_executable(&installed_dir.join("flowd"));
    let path_var = std::env::join_paths([&release_dir, &installed_dir]).unwrap();

    let resolved = resolve_flowd_binary(None, Some(&path_var));
    assert_eq!(resolved, Some(installed));
    assert_ne!(resolved, Some(release));
}

#[test]
fn a_nonexecutable_file_at_flowd_bin_is_not_used() {
    let dir = ScratchDir::new("nonexec");
    let not_exec = touch_nonexecutable(&dir.join("flowd"));
    assert_eq!(resolve_flowd_binary(Some(&not_exec), None), None);
}

#[test]
fn no_binary_anywhere_resolves_to_none() {
    let dir = ScratchDir::new("nothing-anywhere");
    let empty_path_dir = dir.join("empty-path");
    std::fs::create_dir_all(&empty_path_dir).unwrap();
    let path_var = std::ffi::OsString::from(empty_path_dir.as_os_str());

    assert_eq!(resolve_flowd_binary(None, Some(&path_var)), None);
}

// -- claim_unix_socket: the bind()-as-mutex primitive (§4) --

#[test]
fn claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process() {
    let dir = socket_dir();
    let socket_path = dir.socket("flowd.sock");
    {
        // Bind once, then drop without unlinking — `UnixListener`'s
        // `Drop` does not remove the path, which is exactly what
        // simulates a crashed process leaving a socket file behind
        // (`daemon.md` §8).
        let _listener = UnixListener::bind(&socket_path).unwrap();
    }
    assert!(socket_path.exists());
    // A test elsewhere in this binary that spawns a process forks while the
    // listener is open; the child holds a copy of its descriptor until `exec`
    // closes it, so for that moment the dropped socket still answers and
    // reads as `AlreadyServing`. Retry for that window only.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let claimed = loop {
        match claim_unix_socket(&socket_path) {
            Err(ClaimError::AlreadyServing) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            other => break other,
        }
    };
    assert!(claimed.is_ok(), "{claimed:?}");
}

#[test]
fn claim_unix_socket_does_not_clobber_a_live_socket() {
    let dir = socket_dir();
    let socket_path = dir.socket("flowd.sock");
    let live = UnixListener::bind(&socket_path).unwrap();

    let result = claim_unix_socket(&socket_path);
    assert!(
        matches!(result, Err(ClaimError::AlreadyServing)),
        "{result:?}"
    );

    // The original listener must still be the one actually bound — not
    // deleted-then-replaced by the loser's own attempt.
    let mut client = StdUnixStream::connect(&socket_path).unwrap();
    client.write_all(b"probe").unwrap();
    // `claim_unix_socket`'s own liveness probe (the `connect()` it made
    // to decide `AlreadyServing`) is itself a queued, empty connection
    // in `live`'s own backlog — `accept()` may hand that one back
    // first, so skip anything that is not our own "probe" write rather
    // than assuming accept order.
    loop {
        let (mut server_side, _addr) = live.accept().unwrap();
        let mut buf = [0u8; 5];
        if server_side.read_exact(&mut buf).is_ok() {
            assert_eq!(&buf, b"probe");
            break;
        }
    }
}

#[test]
fn claim_unix_socket_race_exactly_one_of_many_wins() {
    let dir = socket_dir();
    let socket_path = std::sync::Arc::new(dir.socket("flowd.sock"));

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let socket_path = std::sync::Arc::clone(&socket_path);
            std::thread::spawn(move || claim_unix_socket(&socket_path))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    let winners = results.iter().filter(|r| r.is_ok()).count();
    let losers = results
        .iter()
        .filter(|r| matches!(r, Err(ClaimError::AlreadyServing)))
        .count();
    assert_eq!(winners, 1, "{results:?}");
    assert_eq!(losers, 7, "{results:?}");
}

// `forge_ci::lazy_spawn`'s own tests (`crates/ci/tests/lazy_spawn.rs`)
// cover the auto-spawn orchestration end to end, including "no binary
// anywhere still gets the unchanged fixed refusal" — that behavior lives
// one crate up now (see this module's own doc comment on why), so there
// is nothing left to test at that level here beyond what the pure
// `resolve_flowd_binary` and `claim_unix_socket` tests above already
// cover.

// ---- `flowd-v1-boundary-repairs` criterion 4: honest frame limits ----

/// The write side of the 16 MiB frame cap: a payload at or under
/// `MAX_FRAME_BYTES` goes through untouched, a payload one byte over is
/// refused by name **before** a single byte reaches the wire. This is the
/// fixed, bounded failure mode criterion 4 requires — an oversized
/// serialized result is not emitted as a half-written frame whose length
/// prefix claims more than the reader is allowed to take.
#[test]
fn write_frame_refuses_a_payload_over_max_frame_bytes_before_writing() {
    let mut sink = Vec::new();

    let at_limit = vec![0u8; wire::MAX_FRAME_BYTES as usize];
    wire::write_frame(&mut sink, &at_limit).unwrap();
    assert_eq!(sink.len(), 4 + wire::MAX_FRAME_BYTES as usize);

    let mut ground = Vec::new();
    let over_limit = vec![0u8; wire::MAX_FRAME_BYTES as usize + 1];
    let err = wire::write_frame(&mut ground, &over_limit).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("16777216-byte limit"),
        "the refusal must name the cap, got: {err}"
    );
    assert!(
        ground.is_empty(),
        "an oversized frame must be refused before writing a single byte"
    );
}

/// Criterion 4's client-side half: a request whose serialized frame
/// would exceed the cap is refused **before execution** — `run_step`
/// fails locally at the write, nothing is delivered to the socket, and
/// the classification is `Protocol` (this end refused it), never
/// `Unreachable`.
#[test]
fn an_oversized_request_is_refused_client_side_before_any_execution() {
    let (_scratch, socket_path) = scratch_socket();
    // A real listener exists — so connect() succeeds and the only way
    // `run_step` can fail is its own pre-write size refusal, not an
    // unreachable socket.
    let listener = UnixListener::bind(&socket_path).unwrap();

    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["x".repeat(wire::MAX_FRAME_BYTES as usize + 1)];
    let workdir = PathBuf::from("/tmp");
    let err = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Protocol(msg) => {
            assert!(msg.contains("exceeds the 16777216-byte limit"), "{msg}");
            assert!(msg.contains("before any execution"), "{msg}");
            assert!(msg.contains("not an 'unreachable' condition"), "{msg}");
        }
        BoundError::Unreachable(_) => panic!(
            "an oversized request refused locally is Protocol (this end refused it), \
             never Unreachable"
        ),
        other => panic!("expected Protocol, got {other:?}"),
    }

    // Nothing reached the server side: the queued connection (Linux keeps
    // the connected-but-unaccepted peer in the backlog) carries no bytes —
    // an EOF read before a single frame byte. (Reader side is that
    // connection; writer side is the client stream `run_step` just
    // dropped.)
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match listener.accept() {
            Ok((mut conn, _addr)) => {
                let mut buf = [0u8; 16];
                let n = conn.read(&mut buf).unwrap();
                assert_eq!(
                    n, 0,
                    "no frame byte may reach the server for an oversized request"
                );
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the client connection never reached the backlog"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

/// Criterion 4's other half: a read failure inside an *established*
/// exchange — flowd demonstrably answered (it accepted the connection
/// and read the request), then the connection closed without a response —
/// is `Protocol`, never `Unreachable` ("flowd is not running"). The
/// socket-unreachable diagnosis is exactly wrong for this case, and the
/// test pins that the classification no longer collapses the two.
#[test]
fn run_step_read_failure_after_a_successful_write_is_protocol_not_unreachable() {
    let (_scratch, socket_path) = scratch_socket();
    let listener = UnixListener::bind(&socket_path).unwrap();
    std::thread::spawn(move || {
        let (mut conn, _addr) = listener.accept().unwrap();
        // Read the request, then die without answering — flowd accepted
        // the exchange and disappeared mid-way.
        let _ = wire::read_frame(&mut conn);
        drop(conn);
    });

    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let err = run_step(
        args(&sandbox, &commands, &workdir),
        &socket_path,
        "forgectl ci-exec",
    )
    .unwrap_err();
    match err {
        BoundError::Protocol(msg) => {
            assert!(msg.contains("not an 'unreachable' condition"), "{msg}");
            assert!(msg.contains("response"), "{msg}");
        }
        BoundError::Unreachable(_) => panic!(
            "a read failure on an exchange flowd already acknowledged must be Protocol, \
             not Unreachable"
        ),
        other => panic!("expected Protocol, got {other:?}"),
    }
}

/// `docker-api-job-carries-trace-context`: the caller's `traceparent` is what
/// reaches flowd on the wire, an untraced run sends no such field, and a
/// frame from a client that predates the field still parses as a run with no
/// trace context.
///
/// The value is a [`RunStepArgs`] field precisely so this test can name one
/// without setting an environment variable — see `clippy.toml`
/// (`tests-never-mutate-process-env`). `crates/ci/src/exec.rs` is where the
/// real caller reads its own `TRACEPARENT` into it.
#[test]
fn a_run_carries_the_callers_traceparent_to_flowd_and_an_old_frame_still_parses() {
    let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (_scratch, socket_path) = scratch_socket();
    let handle = serve_once(&socket_path, move |req| {
        assert_eq!(
            req.traceparent.as_deref(),
            Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
            "flowd must receive the caller's traceparent verbatim"
        );
        wire::RunStepResponse::Ran {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            container_bytes: None,
            failed_command: None,
            cache_partitions: Vec::new(),
            sandbox: None,
        }
    });
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    let workdir = PathBuf::from("/tmp");
    let traced = RunStepArgs {
        traceparent: Some(valid),
        ..args(&sandbox, &commands, &workdir)
    };
    run_step(traced, &socket_path, "forgectl ci-exec").expect("the run itself must succeed");
    handle.join().unwrap();

    // And an untraced run — the default this crate's other tests all use —
    // sends no traceparent at all, so flowd cannot mistake one run's trace
    // for another's.
    let (_scratch, untraced_socket) = scratch_socket();
    let untraced_handle = serve_once(&untraced_socket, |req| {
        assert_eq!(
            req.traceparent, None,
            "a run with no trace context must send no traceparent"
        );
        wire::RunStepResponse::Ran {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            container_bytes: None,
            failed_command: None,
            cache_partitions: Vec::new(),
            sandbox: None,
        }
    });
    run_step(
        args(&sandbox, &commands, &workdir),
        &untraced_socket,
        "forgectl ci-exec",
    )
    .expect("the untraced run must succeed too");
    untraced_handle.join().unwrap();

    // A request with no trace context leaves the key out of the frame
    // entirely, and a frame without it — every frame an older client sends —
    // parses as `None` rather than failing to parse at all.
    let mut untraced: wire::RunStepRequest =
        serde_json::from_str(r#"{"protocol":1,"kind":"run_step","step_id":"s","capabilities":[],"sandbox":null,"commands":[],"workdir":"/tmp","env":[],"run_id":"r"}"#)
            .expect("a pre-this-change frame must still parse");
    assert_eq!(untraced.traceparent, None);
    let json = serde_json::to_string(&untraced).expect("encode");
    assert!(
        !json.contains("traceparent"),
        "an untraced request must not carry the key at all: {json}"
    );
    untraced.traceparent = Some(valid.to_string());
    let round_tripped: wire::RunStepRequest =
        serde_json::from_str(&serde_json::to_string(&untraced).expect("encode")).expect("decode");
    assert_eq!(round_tripped.traceparent.as_deref(), Some(valid));
}
