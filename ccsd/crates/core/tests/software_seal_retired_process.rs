//! The software seal is retired from every supported path (feature
//! `ccsd-software-seal-retired`, ADR 0005 "Owner decision, 12 December 2026",
//! ADR 0022). Evidence tier: advisory, local process.
//!
//! REAL: the `ccsd` binary started with `--store` and each seal flag, the
//! `ccsd-seal-service` binary, `ccsd-ctl seal migrate` and
//! `ccsd-ctl seal erase-retired`, the wire calls of an administrator (policy,
//! `VaultInit`, a store and a release), and for the build check a default
//! feature build of `ccsd` made by `cargo build`.
//!
//! NOT PROVEN: a software-sealed store of an older release moved by this
//! release. The store here is made by this build's `--test-software-seal`,
//! whose files are the same software KEK format (ADR 0005).
//!
//! - `a_plain_store_start_without_a_seal_service_refuses`
//! - `the_retired_flags_are_refused`
//! - `a_down_service_has_no_fallback`
//! - `a_software_store_leaves_through_the_one_way_exit`
//! - `the_default_build_has_no_software_seal`
//! - `defeat_run_the_implicit_default_starts_and_writes_a_kek`

// The one-way exit test makes its software store with `--test-software-seal`.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-seal-retired-5c18d3";
const ROLE: &str = "/db/app/role";
const DEFEAT: &str = "CCSD_TEST_DEFEAT_SEAL_CHOICE";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ssr-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [5; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// One test's directory: the store, core's socket and the seal service's.
struct Env {
    root: tempfile::TempDir,
}

impl Env {
    fn new(tag: &str) -> Env {
        Env {
            root: private_dir(tag),
        }
    }
    fn store(&self) -> PathBuf {
        self.root.path().join("store")
    }
    fn sock(&self) -> PathBuf {
        self.root.path().join("core.sock")
    }
    fn seal_dir(&self) -> PathBuf {
        self.root.path().join("seal")
    }
    fn seal_sock(&self) -> PathBuf {
        self.root.path().join("seal.sock")
    }

    /// `ccsd` on this env's store: created when `id` is `None`, opened
    /// otherwise, with `extra` naming the seal (or not).
    fn command(&self, id: Option<[u8; 16]>, extra: &[&str]) -> Command {
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(self.sock())
            .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
            .arg(self.store())
            .args(extra);
        match id {
            None => cmd.arg("--create-store"),
            Some(id) => cmd.arg("--store-id").arg(hex(&id)),
        };
        cmd.env_remove(DEFEAT).stdin(Stdio::null());
        cmd
    }

    /// Runs a start that should refuse. One that serves instead is killed
    /// after 20 s, so the test fails on its status rather than hanging.
    fn refused(&self, id: Option<[u8; 16]>, extra: &[&str]) -> Output {
        let mut child = self
            .command(id, extra)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        child.wait_with_output().unwrap()
    }
}

/// A `ccsd` that serves, with its stderr collected.
struct Ccsd {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(mut cmd: Command) -> Ccsd {
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start: {}", stderr.lock().unwrap());
        }
        Ccsd { child, stderr }
    }

    fn err(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn store_id(&self) -> [u8; 16] {
        let err = self.err();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        let h = line.rsplit(' ').next().unwrap();
        let mut id = [0u8; 16];
        for (i, b) in id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
        }
        id
    }

    fn stop(mut self) {
        // SAFETY: SIGTERM to the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "ccsd did not stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The operator seal service on this env's directory and socket.
struct Service(Child);

impl Service {
    fn start(e: &Env) -> Service {
        let mut child = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak(),
        )
        .arg("--dir")
        .arg(e.seal_dir())
        .arg("--socket")
        .arg(e.seal_sock())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let start = Instant::now();
        while !e.seal_sock().exists() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("the seal service exited before listening: {s}");
            }
            assert!(start.elapsed() < LISTEN_WAIT, "no seal socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        Service(child)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn policy(store: [u8; 16]) -> Vec<u8> {
    Policy {
        store_id: store,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app-role".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from([ROLE.to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
    .encode()
}

/// Policy, `VaultInit`, a store and a release, each answered as it should be.
fn use_the_vault(sock: &Path, store_id: [u8; 16]) {
    let m = call(
        sock,
        Message::PolicyApply {
            policy: policy(store_id),
        },
    );
    assert!(matches!(m, Message::PolicyApplied { .. }), "{m:?}");
    assert_eq!(call(sock, Message::VaultInit), Message::ControlOk);
    let m = call(
        sock,
        Message::SecretStore {
            owner_uid: me(),
            path: ROLE.into(),
            secret: SecretBytes::new(PW.to_vec()),
        },
    );
    assert_eq!(m, Message::VaultVersion { version: 1 });
    let m = call(sock, Message::SecretRelease { path: ROLE.into() });
    assert!(
        matches!(&m, Message::SecretReleased { secret, .. } if secret.expose() == PW),
        "{m:?}"
    );
}

fn kek(e: &Env) -> PathBuf {
    e.store().join("kek").join("software.kek")
}

/// The refusal: exit 2, `--seal-service` and ADR 0022 named, no socket bound.
fn assert_refused_naming_the_service(e: &Env, o: &Output) {
    let s = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(
        s.contains("needs --seal-service"),
        "--seal-service not named: {s}"
    );
    assert!(s.contains("ADR 0022"), "ADR 0022 not named: {s}");
    assert!(!e.sock().exists(), "the socket was bound: {s}");
}

fn private_store(e: &Env) {
    std::fs::create_dir(e.store()).unwrap();
    std::fs::set_permissions(e.store(), std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// `ccsd-ctl` against core's socket: success and its output.
fn ctl(e: &Env, args: &[&str]) -> (bool, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .arg("--socket")
        .arg(e.sock())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn released(sock: &Path) -> Message {
    call(sock, Message::SecretRelease { path: ROLE.into() })
}

fn is_secret(m: &Message) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == PW)
}

#[test]
fn a_plain_store_start_without_a_seal_service_refuses() {
    // software-seal-scan: expects a refusal
    let e = Env::new("plain");
    private_store(&e);
    let o = e.refused(None, &[]);
    assert_refused_naming_the_service(&e, &o);
    let s = String::from_utf8_lossy(&o.stderr);
    assert!(!e.store().join("kek").exists(), "a kek dir was made: {s}");
    assert!(!e.store().join("journal.log").exists(), "a journal: {s}");
    assert!(!e.store().join("vault.db").exists(), "a vault: {s}");
    let left: Vec<_> = std::fs::read_dir(e.store()).unwrap().flatten().collect();
    assert!(left.is_empty(), "the store dir holds {left:?}: {s}");
}

#[test]
fn the_retired_flags_are_refused() {
    // software-seal-scan: expects a refusal
    for (tag, flag) in [
        ("dev", &["--dev-software-seal"][..]),
        ("kekdir", &["--kek-dir", "/nonexistent-kek"][..]),
    ] {
        let e = Env::new(tag);
        private_store(&e);
        let o = e.refused(None, flag);
        let s = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{flag:?}: {s}");
        assert!(
            s.contains(&format!("unknown argument {:?}", flag[0])),
            "{flag:?} not refused as unknown: {s}"
        );
        assert!(!e.sock().exists(), "the socket was bound: {s}");
        let left: Vec<_> = std::fs::read_dir(e.store()).unwrap().flatten().collect();
        assert!(left.is_empty(), "the store dir holds {left:?}: {s}");
    }
}

#[test]
fn a_down_service_has_no_fallback() {
    let e = Env::new("down");
    let svc = Service::start(&e);
    let seal = e.seal_sock().display().to_string();
    let c = Ccsd::start(e.command(None, &["--seal-service", &seal]));
    let id = c.store_id();
    use_the_vault(&e.sock(), id);
    // The service dies under a running core: a release is Unavailable, never
    // served from a key of core's own.
    drop(svc);
    let m = released(&e.sock());
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("Unavailable")),
        "{m:?}"
    );
    c.stop();
    let _ = std::fs::remove_file(e.sock());
    // A software KEK that opens the store is planted beside it: a copy of the
    // service's own KEK. Neither a start under the service nor one without it
    // opens the store.
    let local = e.store().join("kek");
    std::fs::create_dir(&local).unwrap();
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        e.seal_dir().join("software.kek"),
        local.join("software.kek"),
    )
    .unwrap();
    let o = e.refused(Some(id), &["--seal-service", &seal]);
    let s = String::from_utf8_lossy(&o.stderr);
    assert_ne!(o.status.code(), Some(0), "{s}");
    assert!(
        o.status.code().is_some(),
        "it served with the service down: {s}"
    );
    assert!(!s.contains("listening on"), "{s}");
    let o = e.refused(Some(id), &[]);
    assert_refused_naming_the_service(&e, &o);
    // The service comes back: the store serves again, from the service.
    std::fs::remove_dir_all(&local).unwrap();
    let _svc = Service::start(&e);
    let uid = me().to_string();
    let c = Ccsd::start(e.command(Some(id), &["--seal-service", &seal, "--responder", &uid]));
    let _ = call(&e.sock(), Message::ConfirmReconcile);
    assert!(is_secret(&released(&e.sock())), "{}", c.err());
    c.stop();
}

#[test]
fn a_software_store_leaves_through_the_one_way_exit() {
    let e = Env::new("exit");
    let uid = me().to_string();
    let c = Ccsd::start(e.command(None, &["--test-software-seal"]));
    let id = c.store_id();
    use_the_vault(&e.sock(), id);
    c.stop();
    let _ = std::fs::remove_file(e.sock());
    let kek_dir = e.store().join("kek").display().to_string();

    // The way out opens the store and names itself.
    let exit = [
        "--migrate-from-software-kek",
        kek_dir.as_str(),
        "--responder",
        &uid,
    ];
    let c = Ccsd::start(e.command(Some(id), &exit));
    assert!(
        c.err()
            .contains("(--migrate-from-software-kek: serves only seal migrate"),
        "{}",
        c.err()
    );
    // A release is refused by name, and so is anything else but the move.
    let m = released(&e.sock());
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("MigrateOnly")),
        "{m:?}"
    );
    let m = call(&e.sock(), Message::VaultInit);
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("MigrateOnly")),
        "{m:?}"
    );
    let (ok, text) = ctl(&e, &["seal", "rotate-kek"]);
    assert!(!ok && text.contains("MigrateOnly"), "{text}");
    // The move to a live service, then the erase of the software KEK.
    let _svc = Service::start(&e);
    let seal = e.seal_sock().display().to_string();
    let (ok, text) = ctl(&e, &["seal", "migrate", &seal]);
    assert!(ok && text.contains("operator-seal-local"), "{text}");
    let m = released(&e.sock());
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("MigrateOnly")),
        "still the way out after the move: {m:?}"
    );
    let (ok, text) = ctl(&e, &["seal", "erase-retired"]);
    assert!(ok && text.contains("erased retired seal"), "{text}");
    assert!(!kek(&e).exists(), "the software KEK is left");
    c.stop();
    let _ = std::fs::remove_file(e.sock());

    // A restart under the service releases the secret stored before the move.
    let c = Ccsd::start(e.command(Some(id), &["--seal-service", &seal, "--responder", &uid]));
    assert!(c.err().contains("seal: operator-seal-local"), "{}", c.err());
    let _ = call(&e.sock(), Message::ConfirmReconcile);
    let m = released(&e.sock());
    assert!(is_secret(&m), "{m:?} {}", c.err());
    c.stop();
    let _ = std::fs::remove_file(e.sock());

    // The way out is one way: with the KEK erased it refuses to start.
    let o = e.refused(Some(id), &exit);
    let s = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(s.contains("holds no software KEK"), "{s}");
    assert!(!e.sock().exists(), "the socket was bound: {s}");
}

/// The default feature build: `cargo build -p ccsd-core --bin ccsd`, as the
/// release build runs it. Built once per test binary, into its own target
/// directory `<target>/default-ccsd`: built into the shared one it would
/// replace the test-feature `ccsd` every later test of this run starts.
fn default_ccsd() -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // `<target>/<profile>/deps/software_seal_retired_process-<hash>`.
    let exe = std::env::current_exe().expect("this test binary");
    let target = exe.ancestors().nth(3).expect("a target directory");
    let out = Command::new(cargo)
        .args([
            "build",
            "-q",
            "-p",
            "ccsd-core",
            "--bin",
            "ccsd",
            "--message-format=json",
            "--target-dir",
        ])
        .arg(target.join("default-ccsd"))
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .stderr(Stdio::inherit())
        .output()
        .expect("run cargo build for ccsd");
    assert!(
        out.status.success(),
        "cargo build -p ccsd-core --bin ccsd failed"
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let path = stdout
        .lines()
        .filter_map(|line| line.split("\"executable\":\"").nth(1))
        .filter_map(|rest| rest.split('"').next())
        .find(|p| p.ends_with("/ccsd"))
        .expect("cargo reported no ccsd executable");
    PathBuf::from(path)
}

#[test]
fn the_default_build_has_no_software_seal() {
    let manifest = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/Cargo.toml"
        )
        .leak(),
    )
    .unwrap();
    // The default feature set holds no test-software-seal.
    let features = manifest.split("[features]").nth(1).expect("[features]");
    let features = features.split("\n[").next().unwrap();
    if let Some(default) = features
        .lines()
        .find(|l| l.trim_start().starts_with("default"))
    {
        assert!(!default.contains("test-software-seal"), "{default}");
    }
    // Only the dev-dependency on itself turns the feature on.
    let on: Vec<_> = manifest
        .lines()
        .filter(|l| l.contains("\"test-software-seal\""))
        .collect();
    assert_eq!(on.len(), 1, "{on:?}");
    assert!(on[0].starts_with("ccsd-core = { path = \".\""), "{on:?}");
    let dev = manifest
        .split("[dev-dependencies]")
        .nth(1)
        .expect("dev-dependencies");
    assert!(
        dev.contains(on[0]),
        "the feature is turned on outside dev-dependencies"
    );
    // The release build's feature list: `repro-build.sh` builds the bins with
    // no feature at all.
    let repro = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/../../scripts/repro-build.sh"
        )
        .leak(),
    )
    .unwrap();
    let builds: Vec<_> = repro
        .lines()
        .filter(|l| l.contains("cargo build") && l.contains("--release"))
        .collect();
    assert!(
        !builds.is_empty(),
        "no release build line in repro-build.sh"
    );
    for b in builds {
        assert!(
            !b.contains("--features") && !b.contains("--all-features"),
            "{b}"
        );
        assert!(!b.contains("test-software-seal"), "{b}");
    }
    // `ccsd --help` of a default feature build names no software seal flag.
    let out = Command::new(default_ccsd())
        .arg("--help")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let help =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("usage: ccsd"), "{help}");
    assert!(help.contains("--seal-service"), "{help}");
    for flag in ["--test-software-seal", "--dev-software-seal", "--kek-dir"] {
        assert!(!help.contains(flag), "{flag} in: {help}");
    }
}

/// Defeat run. With the old implicit default restored
/// (`CCSD_TEST_DEFEAT_SEAL_CHOICE`, feature `test-defeat-seal-choice`), a
/// start that names no seal service serves and writes the software KEK in
/// `DIR/kek`: the gap this feature closes. Without the switch the same start
/// refuses, so `a_plain_store_start_without_a_seal_service_refuses` detects a
/// restored default.
#[test]
fn defeat_run_the_implicit_default_starts_and_writes_a_kek() {
    // software-seal-scan: expects a refusal
    let e = Env::new("defeat");
    let o = e.refused(None, &[]);
    assert_refused_naming_the_service(&e, &o);

    let mut cmd = e.command(None, &[]);
    cmd.env(DEFEAT, "1");
    let c = Ccsd::start(cmd);
    use_the_vault(&e.sock(), c.store_id());
    assert!(
        kek(&e).exists(),
        "no software KEK under the defeated start: {}",
        c.err()
    );
    c.stop();
}
