//! The seal choice of a `ccsd` store start, as real processes (feature
//! `ccsd-software-seal-refuses-non-dev-host`, ADR 0005 "Implementation
//! status", ADR 0022). Evidence tier: advisory, local process.
//!
//! REAL: the `ccsd` binary started with `--store` and each seal choice, the
//! `ccsd-seal-service` binary for the service start, and the wire calls of an
//! administrator (policy, `VaultInit`, a store and a release).
//!
//! NOT PROVEN: a host that is development by construction. The flag is the
//! operator's statement that the store is thrown away. Nothing checks it.
//!
//! - `a_store_start_without_a_seal_choice_refuses`
//! - `dev_software_seal_starts_and_names_the_seal`
//! - `a_seal_service_start_names_the_operator_seal`
//! - `a_software_store_reopened_without_the_flag_refuses`
//! - `defeat_run_the_implicit_default_starts_and_writes_a_kek`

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

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-seal-choice-7a2e91";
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
        .prefix(&format!("scp-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd"));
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_ccsd-seal-service"))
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

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn kek(e: &Env) -> PathBuf {
    e.store().join("kek").join("software.kek")
}

/// The refusal: exit 2, both flags named, and the store directory untouched.
fn assert_refused_naming_both(e: &Env, o: &Output) {
    let s = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(
        s.contains("--seal-service"),
        "--seal-service not named: {s}"
    );
    assert!(
        s.contains("--dev-software-seal"),
        "--dev-software-seal not named: {s}"
    );
    assert!(!e.sock().exists(), "the socket was bound: {s}");
}

#[test]
fn a_store_start_without_a_seal_choice_refuses() {
    let e = Env::new("none");
    std::fs::create_dir(e.store()).unwrap();
    std::fs::set_permissions(e.store(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let o = e.refused(None, &[]);
    assert_refused_naming_both(&e, &o);
    let s = String::from_utf8_lossy(&o.stderr);
    assert!(!e.store().join("kek").exists(), "a kek dir was made: {s}");
    assert!(!e.store().join("journal.log").exists(), "a journal: {s}");
    let left: Vec<_> = std::fs::read_dir(e.store()).unwrap().flatten().collect();
    assert!(left.is_empty(), "the store dir holds {left:?}: {s}");
}

#[test]
fn dev_software_seal_starts_and_names_the_seal() {
    let e = Env::new("dev");
    let c = Ccsd::start(e.command(None, &["--dev-software-seal"]));
    assert!(
        c.err().contains("seal: software-sealed-development"),
        "{}",
        c.err()
    );
    use_the_vault(&e.sock(), c.store_id());
    assert!(kek(&e).exists(), "no software KEK: {}", c.err());
    c.stop();
}

#[test]
fn a_seal_service_start_names_the_operator_seal() {
    let e = Env::new("svc");
    let _svc = Service::start(&e);
    let seal = e.seal_sock().display().to_string();
    let c = Ccsd::start(e.command(None, &["--seal-service", &seal]));
    assert!(c.err().contains("seal: operator-seal-local"), "{}", c.err());
    assert!(
        !c.err().contains("software-sealed-development"),
        "{}",
        c.err()
    );
    use_the_vault(&e.sock(), c.store_id());
    assert!(!e.store().join("kek").exists(), "a kek dir: {}", c.err());
    let local: Vec<_> = files(&e.store())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("kek"))
        .collect();
    assert!(local.is_empty(), "KEK files under the store: {local:?}");
    c.stop();
}

#[test]
fn a_software_store_reopened_without_the_flag_refuses() {
    let e = Env::new("reopen");
    let c = Ccsd::start(e.command(None, &["--dev-software-seal"]));
    let id = c.store_id();
    use_the_vault(&e.sock(), id);
    c.stop();
    let before = std::fs::read(kek(&e)).unwrap();
    let _ = std::fs::remove_file(e.sock());

    let o = e.refused(Some(id), &[]);
    assert_refused_naming_both(&e, &o);
    assert_eq!(std::fs::read(kek(&e)).unwrap(), before, "the KEK changed");

    // The flag opens it again, and the start line names the seal.
    let c = Ccsd::start(e.command(Some(id), &["--dev-software-seal"]));
    assert!(
        c.err().contains("seal: software-sealed-development"),
        "{}",
        c.err()
    );
    let m = call(&e.sock(), Message::SecretRelease { path: ROLE.into() });
    assert!(
        matches!(&m, Message::SecretReleased { secret, .. } if secret.expose() == PW),
        "{m:?}"
    );
    c.stop();
}

/// Defeat run. With the old implicit default restored
/// (`CCSD_TEST_DEFEAT_SEAL_CHOICE`, feature `test-defeat-seal-choice`), a
/// start that names no seal serves and writes the software KEK in `DIR/kek`:
/// the gap this feature closes. Without the switch the same start refuses, so
/// `a_store_start_without_a_seal_choice_refuses` detects a missing guard.
#[test]
fn defeat_run_the_implicit_default_starts_and_writes_a_kek() {
    let e = Env::new("defeat");
    let o = e.refused(None, &[]);
    assert_refused_naming_both(&e, &o);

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
