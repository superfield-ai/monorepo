//! The writer fencing state machine as two processes (ADR 0010, ADR 0025,
//! feature `ccsd-m5-writer-fencing-state-machine`). Evidence tier: advisory,
//! "local two-process".
//!
//! REAL: the `ccsd-seal-service` binary with its own 0700 directory and KEK,
//! host A as a real `ccsd` process on its own 0700 store directory with a
//! vault and a secret, host B's fencing machine on its own 0700 directory with
//! its own instance identity, item 1 performed through the service's socket,
//! and the machine reopened from its log between steps. After item 1 the old
//! writer A, still running, can no longer read its vault.
//!
//! ONE UID: the processes share this test's UID. The second-user probe below
//! records whether `sudo -n` could run a command as another user. It was not
//! used: the run is separated by process, directory and key only.
//!
//! NOT PROVEN: a real two-host network, a real hardware or host seal,
//! separate machines, protection from a host root, or a partitioned (rather
//! than stopped) host A on a real network.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::fencing::{
    Admit, Blocker, Carrier, EvidenceKind, Fence, FenceConfig, FenceError, FenceSigner, FenceState,
    FencingMode, LocalItem1, Request, Roster, Subject, Termination,
};
use ccsd_core::operator_seal::{load_instance, OperatorSeal};
use ccsd_core::platform::Profile;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-fencing-9b2e71";
const ROLE: &str = "/db/app/role";
const T0: u64 = 2_000_000;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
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
        assert!(start.elapsed() < Duration::from_secs(30), "no socket");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Service {
    child: Child,
}

impl Service {
    fn start(dir: &Path, socket: &Path, defeat: bool) -> Service {
        // A killed service leaves its socket file: wait for the new one.
        let _ = std::fs::remove_file(socket);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-seal-service"));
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
        let uid = me().to_string();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd"));
        cmd.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
            .arg(store)
            .arg("--seal-service")
            .arg(seal_socket);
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
        if rx.recv_timeout(Duration::from_secs(30)).is_err() {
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

fn private(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    std::fs::create_dir(&p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn second_user_probe() -> bool {
    Command::new("sudo")
        .args(["-n", "-u", "nobody", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn a_running_old_writer_is_fenced_out_and_the_new_store_activates_only_with_evidence() {
    let usable = second_user_probe();
    eprintln!(
        "evidence tier: advisory, local two-process, ONE UID (second-user probe via sudo -n: {})",
        if usable {
            "possible, not used"
        } else {
            "not possible without root"
        }
    );
    let root = {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let d = tempfile::Builder::new()
            .prefix("fnp-")
            .tempdir_in(&base)
            .unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    };
    let r = root.path();
    let svc_dir = r.join("seal");
    let svc_sock = r.join("seal.sock");
    let _svc = Service::start(&svc_dir, &svc_sock, false);

    // Host A: a real core on its own store directory, bound to incarnation 1.
    let a_dir = private(r, "hostA");
    let a_store = a_dir.join("store");
    let a = Ccsd::start(&a_dir.join("c.sock"), &a_store, &svc_sock, None);
    let store_id = a.store_id();
    assert!(matches!(
        call(
            &a.socket,
            Message::PolicyApply {
                policy: policy(store_id)
            }
        ),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(call(&a.socket, Message::VaultInit), Message::ControlOk);
    assert_eq!(
        call(
            &a.socket,
            Message::SecretStore {
                owner_uid: me(),
                path: ROLE.into(),
                secret: SecretBytes::new(PW.to_vec()),
            }
        ),
        Message::VaultVersion { version: 1 }
    );
    assert!(released(&release(&a.socket)), "A serves before the fence");
    let old_instance = load_instance(&a_store, false).unwrap();

    // Host B: its own directory, its own instance identity, its own log.
    let b_dir = private(r, "hostB");
    let new_instance = load_instance(&b_dir, true).unwrap();
    assert_ne!(old_instance, new_instance);
    let req = Request {
        store_id,
        old_instance,
        new_instance,
        new_incarnation: 2,
        nonce: [42; 16],
    };
    let infra = FenceSigner::from_seed(&[31; 32], [31; 16]).unwrap();
    let ops: Vec<FenceSigner> = (0..2u8)
        .map(|i| FenceSigner::from_seed(&[40 + i; 32], [40 + i; 16]).unwrap())
        .collect();
    let cfg = || {
        FenceConfig::new(
            Profile::Hardened,
            FencingMode::Infrastructure,
            vec![infra.pinned()],
            Roster {
                keys: ops.iter().map(FenceSigner::pinned).collect(),
                threshold: 2,
            },
            900,
        )
    };
    let local = LocalItem1 {
        seal_peer: ccsd_core::operator_seal::SealPeer::own(),
        seal_socket: svc_sock.clone(),
        provider_dir: private(r, "providers"),
        gateway_dir: private(r, "gateway"),
    };

    let mut f = Fence::request(&b_dir, cfg(), req, T0).unwrap();
    f.fence(T0).unwrap();
    // A is partitioned, not stopped: it still serves, and B is still fenced.
    assert!(released(&release(&a.socket)));
    assert!(
        matches!(f.activate(T0 + 1), Err(FenceError::Blocked(b)) if b.contains(&Blocker::Item2))
    );
    assert_eq!(f.admit(Carrier::Connection, 2), Err(Admit::StillFenced));
    drop(f);

    // Item 1 through the seal service, then B restarts from its log.
    let mut f = Fence::open(&b_dir, cfg()).unwrap().unwrap();
    assert_eq!(f.state(), FenceState::Fenced);
    f.run_item1(&local, T0 + 2).unwrap();
    drop(f);
    let mut f = Fence::open(&b_dir, cfg()).unwrap().unwrap();
    assert_eq!(
        f.report().blocked,
        vec![Blocker::Item2],
        "item 1 alone is not enough"
    );
    assert_eq!(
        f.verify(T0 + 3),
        Err(FenceError::Blocked(vec![Blocker::Item2]))
    );

    // A, still running with cached authority, can no longer issue.
    let m = release(&a.socket);
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("AuthorizationDenied")),
        "{m:?}"
    );

    // A forged record for another instance is refused. The genuine one is taken.
    let wrong = Subject {
        old_instance: new_instance,
        ..Subject::of(&req)
    };
    let forged = infra.sign_termination(Termination {
        subject: wrong,
        terminated_at: T0,
        not_after: T0 + 600,
        key_id: [0; 16],
    });
    assert!(f.record_infrastructure(&forged, T0 + 4).is_err());
    assert_eq!(f.report().item2, None);
    let genuine = infra.sign_termination(Termination {
        subject: Subject::of(&req),
        terminated_at: T0,
        not_after: T0 + 600,
        key_id: [0; 16],
    });
    f.record_infrastructure(&genuine, T0 + 5).unwrap();
    assert_eq!(f.report().item2, Some(EvidenceKind::InfrastructureRecord));
    drop(f);

    let mut f = Fence::open(&b_dir, cfg()).unwrap().unwrap();
    f.verify(T0 + 6).unwrap();
    assert_eq!(f.activate(T0 + 7), Ok(2));
    assert_eq!(f.admit(Carrier::Approval, 1), Err(Admit::OldIncarnation));
    assert_eq!(f.admit(Carrier::Lease, 2), Ok(()));

    // B's instance is bound at incarnation 2 in the service's registry.
    let b_seal =
        OperatorSeal::connect_unix(&svc_sock, new_instance, unsafe { libc::getuid() }).unwrap();
    assert!(
        b_seal.register(store_id, 2).is_ok(),
        "registration is recorded and idempotent"
    );
    assert!(b_seal.register(store_id, 3).is_err());
    assert_eq!(
        std::fs::metadata(&b_dir).unwrap().permissions().mode() & 0o077,
        0
    );
    assert_ne!(a_dir, b_dir);
    eprintln!("tier: local two-process; not proven: a real two-host network, a real hardware seal, separate machines");
}
