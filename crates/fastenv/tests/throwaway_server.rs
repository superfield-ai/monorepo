//! The throwaway rootless server for tests (feature `fastenv-throwaway-rootless-server-for-tests`).
//!
//! What runs here. The refusals run everywhere: a named fastenv-ns that lacks `relay` or `pinned-root` is
//! refused by name and never replaced by the installed launcher, a missing named path is refused by
//! name, and a file that is not an ELF launcher is not read as one. The live test starts the helper with
//! fastenv-ns built from this workspace where the host allows (a delegated cgroup and a host grant for
//! the built path), asks the server for its capabilities through its own socket, and checks that drop
//! removes the root and the cgroup. Where the host does not allow it, it prints `not run:` with the
//! refusal's name. Evidence tier: developer-host, advisory.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use fastenv::backend::{Backend, UnixTransport, WireBackend, PROTOCOL_VERSION};
use fastenv::grant::GRANT_PATH;
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{
    has_interpreter, resolve_launcher, Integrations, Launcher, Options, Refusal, ThrowawayServer,
};

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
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

/// The repository root: `crates/fastenv` is two levels below it.
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

#[test]
fn throwaway_starts_answers_capabilities_and_tears_down_where_the_host_allows() {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    let dir = match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    };
    let launcher = match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: workspace(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    };
    let server = match ThrowawayServer::start(&opts(launcher, &dir)) {
        Ok(s) => s,
        Err(e) => {
            println!("not run: throwaway server: {e}");
            return;
        }
    };
    let (root, cgroup) = (server.root().to_path_buf(), server.cgroup().to_path_buf());
    assert!(server.socket().exists());
    assert!(cgroup.exists());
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
