//! The real `ccsd` publishes a checkpoint after every vault commit (ADR 0031,
//! feature `ccsd-m5-external-checkpoint-store`).
//!
//! The test plays the checkpoint store: it listens on the socket the daemon
//! names with `--checkpoint-socket`, speaks core's framing, and records each
//! body the daemon publishes. The real store and sink processes, and the
//! restore against them, are in `crates/audit/tests/checkpoint_process.rs`.
//! One UID runs everything here. Local, advisory.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use support::LISTEN_WAIT;

use ccsd_core::checkpoint::{
    read_request, write_reply, CheckpointBody, OP_PUBLISH, ST_OK, ST_UNAVAILABLE,
};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, Runtime};

const STORE: [u8; 16] = [0x62; 16];

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    std::fs::create_dir(&p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn policy() -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/db/x".to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
}

fn stocked_store(dir: &Path) {
    let mut c = Config::new(dir, STORE);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.shutdown_clean().unwrap();
}

/// A checkpoint store that records bodies and answers `answer`.
fn stub_store(socket: &Path, answer: u8) -> Arc<Mutex<Vec<CheckpointBody>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = UnixListener::bind(socket).unwrap();
    let s2 = Arc::clone(&seen);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { return };
            if let Ok((op, payload)) = read_request(&mut c) {
                if op == OP_PUBLISH {
                    let mut v = s2.lock().unwrap();
                    v.push(CheckpointBody::decode(&payload).unwrap());
                    let _ = write_reply(&mut c, answer, &(v.len() as u64).to_le_bytes());
                } else {
                    let _ = write_reply(&mut c, ST_UNAVAILABLE, &[]);
                }
            }
        }
    });
    seen
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
}

impl Ccsd {
    fn start(socket: &Path, store: &Path, extra: &[&str]) -> Ccsd {
        let uid = me().to_string();
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(store)
            .arg("--store-id")
            .arg(hex(&STORE))
            .args(extra)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start");
        }
        Ccsd {
            child,
            socket: socket.to_path_buf(),
        }
    }

    fn ctl(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .args(["--socket", self.socket.to_str().unwrap()])
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut t = String::from_utf8_lossy(&out.stdout).into_owned();
        t.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), t)
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn root() -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix("ck-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

#[test]
fn the_daemon_publishes_a_checkpoint_for_each_vault_commit() {
    let r = root();
    let store = private(r.path(), "s");
    stocked_store(&store);
    let sock = r.path().join("c.sock");
    let ck = r.path().join("ck.sock");
    let seen = stub_store(&ck, ST_OK);
    let d = Ccsd::start(
        &sock,
        &store,
        &[
            "--checkpoint-socket",
            ck.to_str().unwrap(),
            "--checkpoint-key",
            &hex(&[7; 32]),
        ],
    );
    assert!(seen.lock().unwrap().is_empty(), "start publishes nothing");
    let (ok, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(ok, "{text}");
    let v = seen.lock().unwrap().clone();
    assert!(!v.is_empty(), "a vault commit published nothing");
    assert_eq!(v[0].store_id, STORE);
    assert_eq!(v[0].incarnation, 1);
    assert_ne!(v[0].manifest_hash, [0; 32]);
    assert_ne!(v[0].audit_head, [0; 32]);
}

#[test]
fn a_store_that_cannot_be_reached_does_not_undo_the_commit() {
    let r = root();
    let store = private(r.path(), "s");
    stocked_store(&store);
    let sock = r.path().join("c.sock");
    // Nothing listens on this socket.
    let ck = r.path().join("nobody.sock");
    let d = Ccsd::start(
        &sock,
        &store,
        &[
            "--checkpoint-socket",
            ck.to_str().unwrap(),
            "--checkpoint-key",
            &hex(&[7; 32]),
        ],
    );
    let (ok, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(ok, "the commit stands: {text}");
}

#[test]
fn the_checkpoint_flags_go_together() {
    let r = root();
    let store = private(r.path(), "s");
    stocked_store(&store);
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(r.path().join("c.sock"))
        .args(["--allow-uid", &me().to_string()])
        .args(["--test-software-seal", "--store"])
        .arg(&store)
        .arg("--store-id")
        .arg(hex(&STORE))
        .arg("--checkpoint-hardened")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--checkpoint-socket"));
}

#[test]
fn a_hardened_checkpoint_config_needs_the_publisher_seed() {
    let r = root();
    let store = private(r.path(), "s");
    stocked_store(&store);
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(r.path().join("c.sock"))
        .args(["--allow-uid", &me().to_string()])
        .args(["--test-software-seal", "--store"])
        .arg(&store)
        .arg("--store-id")
        .arg(hex(&STORE))
        .args(["--checkpoint-socket", "/nonexistent.sock"])
        .args(["--checkpoint-key", &hex(&[7; 32])])
        .arg("--checkpoint-hardened")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--checkpoint-publisher-seed-file"));
}
