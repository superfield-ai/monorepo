//! The operator seal service as a real second process (ADR 0022, feature
//! `ccsd-m5-operator-seal-backend`). Evidence tier: advisory, "local
//! two-process".
//!
//! REAL: the `ccsd-seal-service` binary with its own 0700 directory and KEK,
//! the `ccsd` binary with `--seal-service`, a vault initialized, a secret
//! stored and released through the service, the service killed and restarted,
//! the instance revoked. Both processes run as ONE UID (this test's): a second
//! user cannot be used without root, so the service and core are separated by
//! process and by directory only, not by user.
//!
//! NOT PROVEN: a real two-host network, a real host or hardware seal, separate
//! machines, or protection from a host root. The profile is
//! `operator-seal-local`, not hardened.
//!
//! - `the_vault_works_through_the_service_and_core_fails_closed_when_it_dies`
//! - `a_revoked_instance_cannot_read_the_vault`
//! - `defeat_run_with_the_binding_check_skipped_a_revoked_instance_still_reads`

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::operator_seal::{load_instance, OperatorSeal};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-seal-svc-4d1f0c";
const ROLE: &str = "/db/app/role";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("osp-{tag}-"))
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

fn wait_for(path: &Path, child: &mut Child) {
    let start = Instant::now();
    while !path.exists() {
        if let Some(s) = child.try_wait().unwrap() {
            panic!("process exited before listening: {s}");
        }
        assert!(start.elapsed() < LISTEN_WAIT, "no socket");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Service {
    child: Child,
}

impl Service {
    /// Starts the service and reads its public key from its stderr.
    fn start_keyed(dir: &Path, socket: &Path) -> (Service, String) {
        let _ = std::fs::remove_file(socket);
        let mut child = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak(),
        )
        .arg("--dir")
        .arg(dir)
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let mut key = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            if let Some(k) = line.trim().strip_prefix("ccsd-seal-service: public key ") {
                key = k.to_string();
            }
            if line.contains("listening on") {
                break;
            }
            line.clear();
        }
        assert_eq!(key.len(), 64, "no public key line");
        // The reader stays open in a thread so the service never blocks on stderr.
        std::thread::spawn(move || while reader.read_line(&mut line).unwrap_or(0) > 0 {});
        (Service { child }, key)
    }

    fn start(dir: &Path, socket: &Path, defeat: bool) -> Service {
        // A killed service leaves its socket file: wait for the new one.
        let _ = std::fs::remove_file(socket);
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak(),
        );
        cmd.arg("--dir").arg(dir).arg("--socket").arg(socket);
        if defeat {
            cmd.arg("--test-defeat-binding-check");
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(socket, &mut child);
        Service { child }
    }

    /// Kills the pid this test started.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(socket: &Path, store: &Path, seal_socket: &Path, id: Option<[u8; 16]>) -> Ccsd {
        Ccsd::start_with(socket, store, seal_socket, id, &[])
    }

    fn start_with(
        socket: &Path,
        store: &Path,
        seal_socket: &Path,
        id: Option<[u8; 16]>,
        extra: &[&str],
    ) -> Ccsd {
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
            .arg(store)
            .arg("--seal-service")
            .arg(seal_socket)
            .args(extra);
        match id {
            None => cmd.arg("--create-store"),
            Some(id) => cmd
                .arg("--store-id")
                .arg(id.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        };
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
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
        Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        }
    }

    fn store_id(&self) -> [u8; 16] {
        let err = self.stderr.lock().unwrap().clone();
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

fn release(socket: &Path) -> Message {
    call(socket, Message::SecretRelease { path: ROLE.into() })
}

fn released(m: &Message) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == PW)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// A running pair: the service, then core on a created store with a stored secret.
struct Pair {
    root: tempfile::TempDir,
    svc: Option<Service>,
    ccsd: Option<Ccsd>,
    store_id: [u8; 16],
}

impl Pair {
    fn svc_dir(&self) -> PathBuf {
        self.root.path().join("seal")
    }
    fn svc_sock(&self) -> PathBuf {
        self.root.path().join("seal.sock")
    }
    fn store(&self) -> PathBuf {
        self.root.path().join("store")
    }
    fn core_sock(&self) -> PathBuf {
        self.root.path().join("core.sock")
    }

    fn new(defeat: bool) -> Pair {
        let root = private_dir("p");
        let mut p = Pair {
            root,
            svc: None,
            ccsd: None,
            store_id: [0; 16],
        };
        p.svc = Some(Service::start(&p.svc_dir(), &p.svc_sock(), defeat));
        let ccsd = Ccsd::start(&p.core_sock(), &p.store(), &p.svc_sock(), None);
        p.store_id = ccsd.store_id();
        let sock = ccsd.socket.clone();
        p.ccsd = Some(ccsd);
        assert!(matches!(
            call(
                &sock,
                Message::PolicyApply {
                    policy: policy(p.store_id)
                }
            ),
            Message::PolicyApplied { .. }
        ));
        assert_eq!(call(&sock, Message::VaultInit), Message::ControlOk);
        assert_eq!(
            call(
                &sock,
                Message::SecretStore {
                    owner_uid: me(),
                    path: ROLE.into(),
                    secret: SecretBytes::new(PW.to_vec()),
                }
            ),
            Message::VaultVersion { version: 1 }
        );
        p
    }

    fn core(&self) -> &Path {
        &self.ccsd.as_ref().unwrap().socket
    }
}

#[test]
fn the_vault_works_through_the_service_and_core_fails_closed_when_it_dies() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut p = Pair::new(false);
    assert!(released(&release(p.core())));

    // Core holds no KEK: the KEK is in the service's directory only.
    assert!(!p.store().join("kek").exists());
    assert!(p.svc_dir().join("software.kek").exists());
    assert_eq!(
        std::fs::metadata(p.svc_dir()).unwrap().permissions().mode() & 0o077,
        0
    );
    assert!(p.store().join("seal-instance").exists());
    for f in files(&p.store()).into_iter().chain(files(&p.svc_dir())) {
        assert!(!contains(&std::fs::read(&f).unwrap(), &PW[..16]), "{f:?}");
    }

    // Kill the service: core refuses to unseal and falls back to nothing.
    p.svc.take().unwrap().kill();
    let m = release(p.core());
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("Unavailable")),
        "{m:?}"
    );
    // A failed vault call poisons the vault until a restart (core's existing
    // fail-closed rule), so a restart with the service back up reads again.
    p.svc = Some(Service::start(&p.svc_dir(), &p.svc_sock(), false));
    p.ccsd.take().unwrap().stop();
    let c = Ccsd::start(&p.core_sock(), &p.store(), &p.svc_sock(), Some(p.store_id));
    let m = release(&c.socket);
    assert!(released(&m), "{m:?}");
    p.ccsd = Some(c);

    // A write while the service is down is refused too.
    p.svc.take().unwrap().kill();
    let m = call(
        p.core(),
        Message::SecretStore {
            owner_uid: me(),
            path: "/db/app/other".into(),
            secret: SecretBytes::new(b"another synthetic value".to_vec()),
        },
    );
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("Unavailable")),
        "{m:?}"
    );
    assert!(!p.store().join("kek").exists(), "no local key was created");

    p.svc = Some(Service::start(&p.svc_dir(), &p.svc_sock(), false));
    p.ccsd.take().unwrap().stop();
    let c = Ccsd::start(&p.core_sock(), &p.store(), &p.svc_sock(), Some(p.store_id));
    assert!(released(&release(&c.socket)));
    p.ccsd = Some(c);

    // A restart of core with the service down does not start: fail closed.
    p.svc.take().unwrap().kill();
    p.ccsd.take().unwrap().stop();
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(p.core_sock())
        .args(["--allow-uid", &me().to_string(), "--store"])
        .arg(p.store())
        .arg("--store-id")
        .arg(
            p.store_id
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
        .arg("--seal-service")
        .arg(p.svc_sock())
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "ccsd kept running"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert!(!p.store().join("kek").exists());
}

fn revoke_and_read(defeat: bool) -> Message {
    let p = Pair::new(defeat);
    assert!(released(&release(p.core())));
    let instance = load_instance(&p.store(), false).unwrap();
    OperatorSeal::connect_unix(&p.svc_sock(), instance, unsafe { libc::getuid() })
        .unwrap()
        .revoke()
        .unwrap();
    release(p.core())
}

#[test]
fn a_revoked_instance_cannot_read_the_vault() {
    let m = revoke_and_read(false);
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("AuthorizationDenied")),
        "{m:?}"
    );
}

#[test]
fn defeat_run_with_the_binding_check_skipped_a_revoked_instance_still_reads() {
    assert!(released(&revoke_and_read(true)));
}

/// A fake service of the same UID takes the socket path: core, pinned to the
/// real service's key, refuses by name and sends it nothing but a nonce.
#[test]
fn core_pinned_to_the_service_key_refuses_a_same_uid_impostor_by_name() {
    use ccsd_core::operator_seal::{spawn, SealService};
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let root = private_dir("pin");
    let (svc_dir, sock) = (root.path().join("seal"), root.path().join("seal.sock"));
    let (store, core) = (root.path().join("store"), root.path().join("core.sock"));
    let (svc, key) = Service::start_keyed(&svc_dir, &sock);
    let ccsd = Ccsd::start_with(&core, &store, &sock, None, &["--seal-service-key", &key]);
    let id = ccsd.store_id();
    assert!(matches!(
        call(&core, Message::PolicyApply { policy: policy(id) }),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(call(&core, Message::VaultInit), Message::ControlOk);
    let store_secret = |path: &str| {
        call(
            &core,
            Message::SecretStore {
                owner_uid: me(),
                path: path.into(),
                secret: SecretBytes::new(PW.to_vec()),
            },
        )
    };
    assert_eq!(store_secret(ROLE), Message::VaultVersion { version: 1 });
    assert!(released(&release(&core)));

    // The real service dies. A fake of the same UID, with its own key, binds.
    svc.kill();
    let _ = std::fs::remove_file(&sock);
    let fake = SealService::open_or_create(&root.path().join("fake")).unwrap();
    let handle = spawn(Arc::new(fake), &sock, me()).unwrap();
    let m = store_secret("/db/app/other");
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("ServiceNotAuthenticated")),
        "{m:?}"
    );
    // A restart of core under the fake does not start, and says why.
    ccsd.stop();
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(&core)
        .args(["--allow-uid", &me().to_string(), "--store"])
        .arg(&store)
        .arg("--store-id")
        .arg(id.iter().map(|b| format!("{b:02x}")).collect::<String>())
        .arg("--seal-service")
        .arg(&sock)
        .args(["--seal-service-key", &key])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ServiceNotAuthenticated"), "{err}");
    handle.stop();
}

/// The hardened profile will not start a seal service client that does not pin
/// the service key, and a socket the wrong UID holds is not reachable.
#[test]
fn hardened_needs_the_pinned_service_key() {
    let root = private_dir("hard");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(root.path().join("core.sock"))
        .args(["--allow-uid", &me().to_string(), "--profile", "hardened"])
        .args(["--service-uid", "65534", "--store"])
        .arg(root.path().join("store"))
        .arg("--create-store")
        .arg("--seal-service")
        .arg(root.path().join("seal.sock"))
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--seal-service-key"), "{err}");
    assert!(err.contains("hardened startup aborted"), "{err}");
}
