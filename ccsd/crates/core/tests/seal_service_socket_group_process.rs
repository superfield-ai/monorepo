//! `ccsd-seal-service --socket-gid` as a real process (ADR 0038, feature
//! `ccsd-m5-second-uid-evidence-optional`). Evidence tier: advisory, "local
//! two-process".
//!
//! REAL: the `ccsd-seal-service` binary, the `ccsd` binary with
//! `--seal-service`, and the socket's mode and group as `stat` reports them.
//! chown(2) lets an owner give a file any group it belongs to, so a
//! supplementary group of this process needs no privilege.
//!
//! One host UID by design: the service and core run as this test's UID. NOT
//! TESTED, by design: the kernel's DAC rule against another account.
//!
//! - `the_socket_gid_path_binds_0660_to_a_supplementary_group`
//! - `a_socket_gid_the_service_cannot_set_leaves_no_socket`

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-seal-gid-8a21c7";
const ROLE: &str = "/db/app/role";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn egid() -> u32 {
    // SAFETY: getegid cannot fail.
    unsafe { libc::getegid() }
}

/// The supplementary groups of this process.
fn groups() -> Vec<u32> {
    // SAFETY: a size of 0 only asks for the count.
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    assert!(n >= 0, "getgroups: {}", std::io::Error::last_os_error());
    let mut v = vec![0; n as usize];
    // SAFETY: `v` is valid for writes of `n` group IDs.
    let n = unsafe { libc::getgroups(n, v.as_mut_ptr()) };
    assert!(n >= 0, "getgroups: {}", std::io::Error::last_os_error());
    v.truncate(n as usize);
    v
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ssg-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// A child of this test, killed by its own PID when dropped.
struct Proc {
    child: Child,
    stderr: String,
}

impl Proc {
    /// Starts `cmd` and returns once it prints "listening on".
    fn listening(mut cmd: Command) -> Proc {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            // Reads to the end, so the child never blocks on stderr.
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(std::mem::take(&mut line));
            }
        });
        let mut stderr = String::new();
        while !stderr.contains("listening on") {
            match rx.recv_timeout(LISTEN_WAIT) {
                Ok(line) => stderr.push_str(&line),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the process did not listen ({e}): {stderr}");
                }
            }
        }
        Proc { child, stderr }
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn service(dir: &Path, socket: &Path, gid: u32) -> Command {
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
            .unwrap()
            .leak(),
    );
    c.arg("--dir")
        .arg(dir)
        .arg("--socket")
        .arg(socket)
        .args(["--socket-gid", &gid.to_string()]);
    c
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

fn created_store_id(stderr: &str) -> [u8; 16] {
    let line = stderr
        .lines()
        .find(|l| l.contains("created store"))
        .unwrap_or_else(|| panic!("no created store line: {stderr}"));
    let h = line.rsplit(' ').next().unwrap();
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
    }
    id
}

#[test]
fn the_socket_gid_path_binds_0660_to_a_supplementary_group() {
    // A group other than the effective one, so the chown changes something. An
    // account with no other group (the CI image's user) uses the effective one.
    let gid = groups()
        .into_iter()
        .find(|g| *g != egid())
        .unwrap_or_else(egid);
    eprintln!(
        "socket gid {gid}, effective gid {}, groups {:?}",
        egid(),
        groups()
    );
    let root = private_dir("ok");
    let sock = root.path().join("seal.sock");
    let svc = Proc::listening(service(&root.path().join("seal"), &sock, gid));
    let m = std::fs::symlink_metadata(&sock).unwrap();
    assert!(m.file_type().is_socket());
    assert_eq!(
        (m.permissions().mode() & 0o7777, m.gid()),
        (0o660, gid),
        "(mode, gid) of the service socket"
    );

    let core_sock = root.path().join("core.sock");
    let uid = me().to_string();
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
    cmd.arg("--socket")
        .arg(&core_sock)
        .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
        .arg(root.path().join("store"))
        .arg("--create-store")
        .arg("--seal-service")
        .arg(&sock)
        .args(["--seal-service-uid", &uid])
        .env_clear();
    let core = Proc::listening(cmd);
    let store = created_store_id(&core.stderr);
    assert!(matches!(
        call(
            &core_sock,
            Message::PolicyApply {
                policy: policy(store)
            }
        ),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(call(&core_sock, Message::VaultInit), Message::ControlOk);
    assert_eq!(
        call(
            &core_sock,
            Message::SecretStore {
                owner_uid: me(),
                path: ROLE.into(),
                secret: SecretBytes::new(PW.to_vec()),
            }
        ),
        Message::VaultVersion { version: 1 }
    );
    let release = || call(&core_sock, Message::SecretRelease { path: ROLE.into() });
    let got = release();
    assert!(
        matches!(&got, Message::SecretReleased { secret, .. } if secret.expose() == PW),
        "{got:?}"
    );
    // The unseal went through the service: without it core releases nothing.
    svc.kill();
    let got = release();
    assert!(!matches!(got, Message::SecretReleased { .. }), "{got:?}");
}

#[test]
fn a_socket_gid_the_service_cannot_set_leaves_no_socket() {
    let mine = groups();
    // u32::MAX means "leave the group" to chown, so it is never picked.
    let foreign = (60_000..u32::MAX)
        .find(|g| *g != egid() && !mine.contains(g))
        .unwrap();
    let root = private_dir("no");
    let sock = root.path().join("seal.sock");
    let mut child = service(&root.path().join("seal"), &sock, foreign)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the service kept running with gid {foreign}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.code(), Some(2), "{err}");
    assert!(
        err.contains(&format!("--socket-gid {foreign}")),
        "the message does not name the gid: {err}"
    );
    assert!(
        std::fs::symlink_metadata(&sock).is_err(),
        "a socket is left at {sock:?}: {err}"
    );
}
