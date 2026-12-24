//! The remote operator seal's transport behaviour on one host, with no Docker
//! (feature `ccsd-operator-seal-remote-over-ssh`, profile
//! `operator-seal-remote-ssh`, ADR 0022). Runs in CI.
//!
//! REAL: the `ccsd-seal-service` binary, the `ccsd` daemon with
//! `--seal-service` and the service's pinned `--seal-service-key`, and a
//! separate relay process (this test binary in relay mode, [`relay_entry`])
//! that plays the ssh `-R` forward: it owns the socket core is pointed at and
//! opens one connection to the service socket per connection it accepts, as
//! sshd does for a forwarded Unix socket. The relay is killed (the ssh client
//! dies), started again (ssh reconnects) and stopped with SIGSTOP (the
//! network under a live tunnel stops carrying bytes).
//!
//! What it shows: a dead forward is `Unavailable` within 7 s, the next call
//! after the forward returns succeeds in the same `ccsd` process, and a
//! stalled forward is `Unavailable` within 7 s for a read and within 32 s for a
//! durable call (the client's bounds are IO_TIMEOUT 5 s and DURABLE_TIMEOUT
//! 30 s, `operator_seal.rs`, plus 2 s of margin).
//!
//! NOT PROVEN here: real OpenSSH, two hosts, a network cut. Those are the hand
//! run `remote_seal_ssh_process.rs`. ONE UID: the relay, the service and core
//! run as this test's user.
//!
//! - `a_dropped_forward_is_unavailable_recovers_in_the_same_core_and_a_stalled_one_holds_both_bounds`

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::operator_seal::{OperatorSeal, SealPeer};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::seal::SealError;
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW: &[u8] = b"SYNTHETIC-REMOTE-SEAL-RELAY-SECRET-6e2a91";
const ROLE: &str = "/db/app/role";
/// IO_TIMEOUT (5 s) and DURABLE_TIMEOUT (30 s) of `operator_seal.rs`, each
/// with 2 s of margin.
const READ_BOUND: Duration = Duration::from_secs(7);
const DURABLE_BOUND: Duration = Duration::from_secs(32);

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("rsr-{tag}-"))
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
            request_id: [3; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

// ---- the relay ---------------------------------------------------------------

fn pump(mut from: UnixStream, mut to: UnixStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(std::net::Shutdown::Write);
}

/// Relay mode of this test binary: `RSR_RELAY=LISTEN->TARGET`, two Unix socket
/// paths. Each accepted connection gets its own connection to TARGET, as sshd
/// gives each connection to a forwarded socket its own channel. With no
/// `RSR_RELAY` it does nothing.
#[test]
#[ignore = "relay mode of remote_seal_relay_process: runs only as a child with RSR_RELAY set"]
fn relay_entry() {
    let Ok(spec) = std::env::var("RSR_RELAY") else {
        return;
    };
    let (listen, target) = spec.split_once("->").expect("LISTEN->TARGET");
    let _ = std::fs::remove_file(listen);
    let l = UnixListener::bind(listen).unwrap();
    println!("relay ready {spec}");
    for c in l.incoming().flatten() {
        let target = target.to_string();
        std::thread::spawn(move || {
            // A target that does not answer drops the client, as a forward
            // whose far side is gone does.
            let Ok(up) = UnixStream::connect(&target) else {
                return;
            };
            let (c2, u2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
            std::thread::spawn(move || pump(c2, u2));
            pump(up, c);
        });
    }
}

struct Relay {
    child: Child,
    _out: BufReader<ChildStdout>,
}

impl Relay {
    fn start(listen: &Path, target: &Path) -> Relay {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "relay_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                "RSR_RELAY",
                format!("{}->{}", listen.display(), target.display()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            let n = out.read_line(&mut line).unwrap();
            assert!(n > 0, "the relay exited before it was ready");
            if line.contains("relay ready") {
                break;
            }
        }
        Relay { child, _out: out }
    }

    fn signal(&self, sig: i32) {
        // SAFETY: a signal to the pid of our own child.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, sig) }, 0);
    }

    /// The ssh client dies: SIGKILL. The socket file stays, as sshd leaves it.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // A stopped child is killed too: SIGKILL ends a stopped process.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- the service and core ------------------------------------------------------

/// Drains a child's stderr into a shared string and signals when `ready`
/// appears.
fn drain(child: &mut Child, ready: &'static str) -> Arc<Mutex<String>> {
    let log = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let sink = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            sink.lock().unwrap().push_str(&line);
            if line.contains(ready) {
                let _ = tx.send(());
            }
            line.clear();
        }
    });
    if rx.recv_timeout(LISTEN_WAIT).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("no {ready:?}: {}", log.lock().unwrap());
    }
    log
}

struct Kid {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Kid {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The seal service and its pinned public key.
fn service(dir: &Path, socket: &Path) -> (Kid, [u8; 32]) {
    let mut child = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
            .unwrap()
            .leak(),
    )
    .arg("--dir")
    .arg(dir)
    .arg("--socket")
    .arg(socket)
    .args(["--allow-uid", &me().to_string()])
    .env_clear()
    .stdin(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let log = drain(&mut child, "listening on");
    let text = log.lock().unwrap().clone();
    let k = text
        .lines()
        .find_map(|l| l.split("public key ").nth(1))
        .unwrap_or_else(|| panic!("no public key line: {text}"))
        .trim()
        .to_string();
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&k[2 * i..2 * i + 2], 16).unwrap();
    }
    (Kid { child, log }, key)
}

fn ccsd(core: &Path, store: &Path, seal: &Path, key: &[u8; 32]) -> Kid {
    let uid = me().to_string();
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(core)
        .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
        .arg(store)
        .arg("--create-store")
        .arg("--seal-service")
        .arg(seal)
        .args(["--seal-service-uid", &uid])
        .args(["--seal-service-key", &hex(key)])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = drain(&mut child, "listening on");
    Kid { child, log }
}

fn store_id(log: &str) -> [u8; 16] {
    let line = log
        .lines()
        .find(|l| l.contains("created store"))
        .unwrap_or_else(|| panic!("no created store line: {log}"));
    let h = line.rsplit(' ').next().unwrap();
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
    }
    id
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

fn released(m: &Message) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == PW)
}

/// A release, and how long it took.
fn timed_release(core: &Path) -> (Message, Duration) {
    let t = Instant::now();
    let m = call(core, Message::SecretRelease { path: ROLE.into() });
    (m, t.elapsed())
}

fn unavailable(m: &Message) -> bool {
    matches!(m, Message::RuntimeRefused { reason, .. } if reason.contains("Unavailable"))
}

#[test]
fn a_dropped_forward_is_unavailable_recovers_in_the_same_core_and_a_stalled_one_holds_both_bounds()
{
    eprintln!("evidence tier: advisory, local, one host, ONE UID, a relay process plays ssh -R");
    let root = private_dir("relay");
    let r = root.path();
    let (svc_sock, fwd, core) = (r.join("svc.sock"), r.join("fwd.sock"), r.join("core.sock"));
    let (svc, key) = service(&r.join("seal"), &svc_sock);
    let relay = Relay::start(&fwd, &svc_sock);
    let mut d = ccsd(&core, &r.join("store"), &fwd, &key);
    let id = store_id(&d.log.lock().unwrap());
    let pid = d.child.id();
    assert!(matches!(
        call(&core, Message::PolicyApply { policy: policy(id) }),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(call(&core, Message::VaultInit), Message::ControlOk);
    assert_eq!(
        call(
            &core,
            Message::SecretStore {
                owner_uid: me(),
                path: ROLE.into(),
                secret: SecretBytes::new(PW.to_vec()),
            }
        ),
        Message::VaultVersion { version: 1 }
    );
    let (m, _) = timed_release(&core);
    assert!(released(&m), "{m:?}");

    // The forward dies (the ssh client is killed): Unavailable, within the bound.
    relay.kill();
    let (m, took) = timed_release(&core);
    eprintln!("dropped forward: release refused after {took:?}: {m:?}");
    assert!(unavailable(&m), "{m:?}");
    assert!(took < READ_BOUND, "refused after {took:?}");

    // The forward returns (ssh reconnects): the next call succeeds in the same
    // core process, with no restart.
    let relay = Relay::start(&fwd, &svc_sock);
    let (m, _) = timed_release(&core);
    assert!(released(&m), "after the forward returned: {m:?}");
    assert!(d.alive() && d.child.id() == pid, "core was restarted");
    eprintln!("forward back: the next release succeeds, core pid {pid} unchanged");

    // Clients made while the forward runs, for the durable call under a stall:
    // one pinned to the service key as core is, one with no pinned key, which
    // sends its request at once and waits the full durable bound.
    let pinned = SealPeer {
        uid: me(),
        key: Some(key),
    };
    let durable_pinned = OperatorSeal::connect_peer(&fwd, [0xd1; 16], &pinned).unwrap();
    let durable_bare = OperatorSeal::connect_peer(&fwd, [0xd2; 16], &SealPeer::own()).unwrap();

    // The forward stalls (SIGSTOP: the tunnel holds its socket and carries
    // nothing). A read is Unavailable within 7 s.
    relay.signal(libc::SIGSTOP);
    let (m, took) = timed_release(&core);
    eprintln!("stalled forward: release refused after {took:?}: {m:?}");
    assert!(unavailable(&m), "{m:?}");
    assert!(took < READ_BOUND, "refused after {took:?}");
    // A durable call (register) is Unavailable within 32 s. The pinned client
    // gives up at its hello, the bare one at the durable bound.
    for (what, c) in [("pinned", &durable_pinned), ("bare", &durable_bare)] {
        let t = Instant::now();
        let got = c.register([0xee; 16], 1);
        let took = t.elapsed();
        eprintln!(
            "stalled forward: durable register ({what} client) refused after {took:?}: {got:?}"
        );
        assert_eq!(got, Err(SealError::Unavailable), "{what}");
        assert!(took < DURABLE_BOUND, "{what}: refused after {took:?}");
    }

    // The stall ends: the next release succeeds in the same core process.
    relay.signal(libc::SIGCONT);
    let (m, _) = timed_release(&core);
    assert!(released(&m), "after the stall ended: {m:?}");
    assert!(d.alive() && d.child.id() == pid, "core was restarted");
    eprintln!("stall over: the next release succeeds, core pid {pid} unchanged");
    let said = format!("{}{}", d.log.lock().unwrap(), svc.log.lock().unwrap());
    assert!(
        !said.contains(std::str::from_utf8(PW).unwrap()),
        "the secret is in a log"
    );
    drop(relay);
}
