//! The throwaway rootless server for tests (feature `fastenv-throwaway-rootless-server-for-tests`).
//!
//! What runs here. The refusals run everywhere: a named fastenv-ns that lacks `relay` or `pinned-root` is
//! refused by name and never replaced by the installed launcher, a missing named path is refused by
//! name, and a file that is not an ELF launcher is not read as one. The live test starts the helper with
//! fastenv-ns built from this workspace where the host allows (a delegated cgroup and a host grant for
//! the built path), asks the server for its capabilities through its own socket, and checks that drop
//! removes the root and the cgroup. Where the host does not allow it, it prints `not run:` with the
//! refusal's name. Evidence tier: developer-host, advisory.
//!
//! The live tests of the controllers record (feature `melt-dev-run`) register a volume for a recorded controller
//! and are refused for an unrecorded one, and keep a command's short token fresh until it ends. Where this host
//! cannot start a server they print `not run:`. With `FASTENV_HOST_GRANT=1` they fail instead.
//!
//! CCSD's watcher (feature `melt-dev-ccsd-setup`). An integrations file without `watchers` parses as before, which runs
//! everywhere. The live test issues a watcher token for a recorded watcher and is refused for an unrecorded one.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "support/launcher.rs"]
mod launcher_rule;

use fastenv::backend::{Backend, UnixTransport, WireBackend, PROTOCOL_VERSION};
use fastenv::grant::GRANT_PATH;
use fastenv::socket_grant::{Grant, GRANT_EXPIRED, NOT_ENROLLED};
use fastenv::throwaway::{
    has_interpreter, resolve_launcher, Integrations, Launcher, Options, Refusal, ThrowawayServer,
};
use fastenv::watcher_token::{
    IssueRequest, RegisterVolumeRequest, CONTROLLER_NOT_RECORDED, NO_RECEIPT_ISSUER,
    REGISTER_VOLUME, WATCHER_NOT_RECORDED,
};
use fastenv::wire_serve::{CcsdConfig, ControllerGrant, VolumesConfig};

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("throwaway")
    .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A stand-in fastenv-ns that answers `features` with `listed`. A child `sh` writes it, so this process
/// never holds a write descriptor on it. A test that writes it in-process races every other test thread's
/// fork: the forked child inherits the open descriptor until its own exec, and running the stand-in then
/// fails `ETXTBSY` (seen in a full `cargo test -p fastenv` run on a loaded host).
fn fake_launcher(dir: &Path, listed: &str) -> PathBuf {
    let p = dir.join("fastenv-ns");
    let body = format!("#!/bin/sh\n[ \"$1\" = features ] && echo '{listed}' && exit 0\nexit 2\n");
    let st = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh", &body])
        .arg(&p)
        .status()
        .unwrap();
    assert!(st.success(), "write {}: {st}", p.display());
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn opts(launcher: Launcher, parent: &Path) -> Options {
    Options {
        launcher,
        parent: parent.to_path_buf(),
        integrations: Integrations::default(),
    }
}

#[test]
fn throwaway_refuses_a_named_launcher_that_lacks_relay_by_name_and_never_falls_back() {
    let dir = scratch("lacks-relay");
    // What the installed launcher on the developer host lists today.
    let ns = fake_launcher(&dir, "barrier map-user nest-scope");
    let err = ThrowawayServer::start(&opts(Launcher::Named(ns.clone()), &dir))
        .expect_err("a launcher without relay is refused");
    match &err {
        Refusal::LacksFeatures {
            path,
            missing,
            listed,
        } => {
            assert_eq!(path, &ns, "the refusal names the launcher it was given");
            assert_eq!(missing, &vec!["relay", "pinned-root"]);
            assert_eq!(listed.join(" "), "barrier map-user nest-scope");
        }
        other => panic!("expected launcher-lacks-features, got {other}"),
    }
    let text = err.to_string();
    assert!(text.contains("launcher-lacks-features"), "{text}");
    assert!(text.contains("relay"), "{text}");
    assert!(text.contains(&ns.display().to_string()), "{text}");
    assert!(
        !text.contains(GRANT_PATH),
        "the installed launcher is never consulted: {text}"
    );
    // Nothing was made under the parent.
    let made: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != "fastenv-ns")
        .collect();
    assert!(made.is_empty(), "a refused start leaves nothing behind");
}

#[test]
fn throwaway_refuses_a_named_launcher_that_lacks_only_pinned_root() {
    let dir = scratch("lacks-pinned-root");
    let ns = fake_launcher(&dir, "barrier map-user nest-scope nest-narrow relay");
    let err = resolve_launcher(&Launcher::Named(ns)).expect_err("refused");
    assert_eq!(err.name(), "launcher-lacks-features");
    assert!(err.to_string().contains("pinned-root"), "{err}");
}

#[test]
fn throwaway_refuses_a_missing_named_launcher_by_its_own_path() {
    let dir = scratch("missing");
    let ns = dir.join("no-such-fastenv-ns");
    let err = ThrowawayServer::start(&opts(Launcher::Named(ns.clone()), &dir))
        .expect_err("a missing launcher is refused");
    assert_eq!(err.name(), "launcher-unreadable");
    let text = err.to_string();
    assert!(text.contains(&ns.display().to_string()), "{text}");
    assert!(!text.contains(GRANT_PATH), "{text}");
}

#[test]
fn throwaway_does_not_read_a_script_as_a_static_launcher() {
    let dir = scratch("not-elf");
    let ns = fake_launcher(&dir, "barrier relay pinned-root");
    assert!(
        has_interpreter(&ns).is_err(),
        "a script is not an ELF launcher"
    );
    let err = resolve_launcher(&Launcher::Named(ns)).expect_err("refused");
    assert_eq!(err.name(), "launcher-unreadable");
}

#[test]
fn throwaway_refuses_a_socket_path_too_long_for_a_unix_address() {
    let dir = scratch("long");
    let parent = dir.join("x".repeat(120));
    // A workspace launcher is built only after the socket path is known to fit, so nothing is built here.
    let launcher = Launcher::Workspace {
        workspace: dir.join("no-workspace"),
        target_dir: dir.join("no-target"),
    };
    let err = ThrowawayServer::start(&opts(launcher, &parent)).expect_err("refused");
    assert_eq!(err.name(), "socket-path-too-long");
}

/// The process group of `pid`, from `/proc/<pid>/stat`.
fn process_group(pid: u32) -> u32 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("a live process");
    let after = stat.rsplit_once(')').expect("a command name").1;
    // After the name: state, parent, process group.
    after
        .split_whitespace()
        .nth(2)
        .and_then(|g| g.parse().ok())
        .expect("a process group")
}

#[test]
fn throwaway_starts_answers_capabilities_and_tears_down_where_the_host_allows() {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    let dir = match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    };
    let launcher = launcher_rule::launcher();
    let server = match ThrowawayServer::start(&opts(launcher, &dir)) {
        Ok(s) => s,
        Err(e) => {
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("throwaway server: {e}"),
            );
            return;
        }
    };
    let (root, cgroup) = (server.root().to_path_buf(), server.cgroup().to_path_buf());
    assert!(server.socket().exists());
    assert!(cgroup.exists());
    // A terminal's interrupt goes to this process's group. The watchdog is not in it.
    let watchdog = server.watchdog_pid().expect("a watchdog");
    assert_eq!(process_group(watchdog), watchdog);
    assert_ne!(process_group(watchdog), process_group(std::process::id()));
    let grant = Grant {
        ops: ["capabilities".to_string()].into_iter().collect(),
        ..Grant::default()
    };
    let token = server
        .enroll_self("throwaway-test", &grant)
        .expect("enroll this process");
    let backend = WireBackend::connect_with_token(
        UnixTransport::connect(server.socket()).expect("connect"),
        &[PROTOCOL_VERSION],
        &token,
    )
    .expect("version 1 handshake");
    let caps = backend.capabilities().expect("capabilities");
    println!(
        "ran: throwaway server on {}: {caps:?}",
        server.launcher().display()
    );
    drop(backend);
    drop(server);
    assert!(!root.exists(), "drop removes the private root");
    assert!(!cgroup.exists(), "drop removes the private cgroup root");
}

// ---- the controllers record and the renewing enrolled spawn -------------------------------------

/// A live server with `integrations`, under the short parent the live tests use. `None` where this host cannot start
/// one, said by name on stderr. With `FASTENV_HOST_GRANT=1` the host is expected to, so a refusal fails the test.
fn live(test: &str, integrations: Integrations) -> Option<ThrowawayServer> {
    let parent = match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    };
    let mut options = opts(launcher_rule::launcher(), &parent);
    options.integrations = integrations;
    match ThrowawayServer::start(&options) {
        Ok(server) => Some(server),
        Err(e) => {
            assert!(
                std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1"),
                "FASTENV_HOST_GRANT=1, yet {test} cannot start a server: {e}"
            );
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {e}"));
            None
        }
    }
}

fn capabilities_grant() -> Grant {
    Grant {
        ops: ["capabilities".to_string()].into_iter().collect(),
        ..Grant::default()
    }
}

fn volume(principal: &str, id: &str) -> RegisterVolumeRequest {
    RegisterVolumeRequest {
        verb: REGISTER_VOLUME.into(),
        principal: principal.into(),
        id: id.into(),
        scope: "app/db".into(),
        shared_readonly: false,
        byte_budget: 1 << 20,
        inode_budget: 100,
    }
}

#[test]
fn throwaway_registers_a_volume_for_a_recorded_controller_and_refuses_an_unrecorded_principal() {
    let scratch = scratch("volumes");
    let record = ControllerGrant {
        ops: capabilities_grant().ops,
        volume_prefixes: vec!["data".to_owned()],
        volume_max_bytes: Some(1 << 30),
        volume_max_inodes: Some(1000),
        ..ControllerGrant::default()
    };
    let integrations = Integrations {
        volumes: Some(VolumesConfig {
            dir: scratch.join("volumes"),
        }),
        controllers: [("deployer".to_owned(), record)].into_iter().collect(),
        ..Integrations::default()
    };
    let Some(server) = live("throwaway_registers_a_volume", integrations) else {
        return;
    };
    // A recorded principal registers only once it is enrolled, as `fastenv register-volume` requires.
    let early = server
        .register_volume(&volume("deployer", "data"))
        .expect_err("an enrollment is required");
    assert_eq!(early.reason, NOT_ENROLLED, "{early}");
    server
        .enroll_self("deployer", &capabilities_grant())
        .expect("enroll this process");
    let registered = server
        .register_volume(&volume("deployer", "data"))
        .expect("a recorded controller registers its volume");
    assert!(registered.created);
    assert_eq!(registered.id, "data");
    assert!(registered.data_dir.is_dir(), "{:?}", registered.data_dir);

    let refused = server
        .register_volume(&volume("stranger", "data-2"))
        .expect_err("an unrecorded principal is refused");
    assert_eq!(refused.field, "principal", "{refused}");
    assert_eq!(refused.reason, CONTROLLER_NOT_RECORDED, "{refused}");
    assert!(
        !registered
            .data_dir
            .parent()
            .unwrap()
            .with_file_name("data-2")
            .exists(),
        "a refused registration makes nothing"
    );
}

// ---- CCSD's watcher ------------------------------------------------------------------------------

/// A `ccsd` record whose receipt key is a point of the curve, the generator, and whose one watcher is `ccsd`.
fn ccsd_record() -> CcsdConfig {
    CcsdConfig {
        issuer_id: "07".repeat(16),
        key_epoch: 1,
        audience: "fastenv-test".into(),
        domain: "test".into(),
        public_key: "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296\
                     4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"
            .into(),
        policy_epoch: 1,
        slots: Vec::new(),
        resources: Vec::new(),
        prepare_ttl_ms: 60_000,
        watchers: vec!["ccsd".into()],
    }
}

#[test]
fn throwaway_integrations_without_watchers_parse_to_the_same_value_as_before() {
    let dir = scratch("integrations");
    let file = dir.join("integrations.json");
    // An integrations file written before the server took a watcher record.
    std::fs::write(
        &file,
        r#"{"volumes":{"dir":"/srv/volumes"},"worker_max":{"worker":2},
            "controllers":{"deployer":{"ops":["create"]}}}"#,
    )
    .unwrap();
    let read = Integrations::read(&file).expect("a file without watchers parses");
    assert_eq!(
        read,
        Integrations {
            volumes: Some(VolumesConfig {
                dir: PathBuf::from("/srv/volumes"),
            }),
            worker_max: [("worker".to_owned(), 2)].into_iter().collect(),
            controllers: [(
                "deployer".to_owned(),
                ControllerGrant {
                    ops: ["create".to_owned()].into_iter().collect(),
                    ..ControllerGrant::default()
                }
            )]
            .into_iter()
            .collect(),
            ..Integrations::default()
        }
    );
    assert_eq!(read.ccsd, None);
    // With the operator file's `ccsd` section, the file names the watchers.
    std::fs::write(
        &file,
        format!(
            r#"{{"ccsd":{{"issuer_id":"{}","key_epoch":1,"audience":"fastenv-test","domain":"test",
                "public_key":"{}","policy_epoch":1,"prepare_ttl_ms":60000,"watchers":["ccsd"]}}}}"#,
            ccsd_record().issuer_id,
            ccsd_record().public_key
        ),
    )
    .unwrap();
    let read = Integrations::read(&file).expect("a file with watchers parses");
    assert_eq!(read.ccsd, Some(ccsd_record()));
}

#[test]
fn throwaway_issues_a_watcher_token_for_a_recorded_watcher_and_refuses_an_unrecorded_principal() {
    let integrations = Integrations {
        ccsd: Some(ccsd_record()),
        ..Integrations::default()
    };
    let Some(server) = live("throwaway_issues_a_watcher_token", integrations) else {
        return;
    };
    let request = |principal: &str| IssueRequest {
        principal: principal.into(),
        pid: std::process::id(),
        ops: vec![
            "attest".into(),
            "attest_snapshot".into(),
            "present_receipt".into(),
        ],
        ttl_secs: None,
    };
    let refused = server
        .issue_watcher_token(&request("stranger"))
        .expect_err("an unrecorded principal is refused");
    assert_eq!(refused.field, "principal", "{refused}");
    assert_eq!(refused.reason, WATCHER_NOT_RECORDED, "{refused}");
    let issued = server
        .issue_watcher_token(&request("ccsd"))
        .expect("a recorded watcher gets its token");
    assert!(!issued.token_id.is_empty());
    assert!(issued.token.expose().starts_with("fgt1."));
    drop(server);

    // A server with no `ccsd` record issues nothing.
    let Some(server) = live("throwaway_issues_a_watcher_token", Integrations::default()) else {
        return;
    };
    let refused = server
        .issue_watcher_token(&request("ccsd"))
        .expect_err("no receipt issuer");
    assert_eq!(refused.reason, NO_RECEIPT_ISSUER, "{refused}");
}

/// The lifetime of the renewed tokens of the test below.
const SHORT_TTL: Duration = Duration::from_secs(6);
const CHILD_SOCKET: &str = "FASTENV_TEST_RENEWING_SOCKET";
const CHILD_TOKEN: &str = "FASTENV_TEST_RENEWING_TOKEN";

fn connect(socket: &Path, token: &str) -> Result<(), String> {
    let transport = UnixTransport::connect(socket).map_err(|e| e.to_string())?;
    let backend = WireBackend::connect_with_token(transport, &[PROTOCOL_VERSION], token.trim())
        .map_err(|e| e.to_string())?;
    backend
        .capabilities()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The command the renewing spawn runs: this test binary, filtered to this test. A token is pinned to the process
/// that sends it, so only the command itself can show which of its tokens the server admits. Without the variables
/// of the test below it does nothing.
#[test]
fn throwaway_renewing_child_role() {
    let (Some(socket), Some(token_file)) = (
        std::env::var_os(CHILD_SOCKET).map(PathBuf::from),
        std::env::var_os(CHILD_TOKEN).map(PathBuf::from),
    ) else {
        return;
    };
    let first = std::fs::read_to_string(&token_file).expect("the first token");
    connect(&socket, &first).expect("the first token is admitted");
    // Past the first token's whole life.
    std::thread::sleep(SHORT_TTL + Duration::from_secs(1));
    let expired = connect(&socket, &first).expect_err("the first token has expired");
    assert!(expired.contains(GRANT_EXPIRED), "{expired}");
    let now = std::fs::read_to_string(&token_file).expect("the renewed token");
    connect(&socket, &now).expect("the renewed token is admitted");
    println!("ran: a renewed token was admitted after the first expired");
}

#[test]
fn throwaway_spawn_enrolled_renewing_replaces_the_token_before_it_expires() {
    let Some(server) = live("throwaway_spawn_enrolled_renewing", Integrations::default()) else {
        return;
    };
    let token_file = scratch("renewing").join("token");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "throwaway_renewing_child_role",
        "--nocapture",
        "--test-threads",
        "1",
    ])
    .env(CHILD_SOCKET, server.socket())
    .env(CHILD_TOKEN, &token_file);
    let started = Instant::now();
    let (mut child, renewal) = server
        .spawn_enrolled_renewing(
            &cmd,
            "renewed",
            &capabilities_grant(),
            &token_file,
            SHORT_TTL,
        )
        .expect("spawn the command");
    let first = std::fs::read_to_string(&token_file).expect("the first token");
    let replaced = loop {
        let now = std::fs::read_to_string(&token_file).expect("a token file at every moment");
        if now != first {
            break started.elapsed();
        }
        assert!(
            started.elapsed() < SHORT_TTL,
            "the token was not replaced before it expired"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(replaced < SHORT_TTL, "{replaced:?}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().expect("the command ends");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the command failed: {text}");
    assert!(
        text.contains("ran: a renewed token was admitted after the first expired"),
        "{text}"
    );
    // Nothing is renewed once the command has ended.
    let last = std::fs::read_to_string(&token_file).unwrap();
    std::thread::sleep(SHORT_TTL);
    assert_eq!(std::fs::read_to_string(&token_file).unwrap(), last);
    drop(renewal);
}
