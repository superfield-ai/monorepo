//! The seal service's own KEK rotation, with real processes (ADR 0037, ADR
//! 0026, ADR 0029, feature `ccsd-m5-seal-service-kek-rotation`).
//! Evidence tier: advisory, "local two-process", ONE UID.
//!
//! REAL: the `ccsd-seal-service` binary, two `ccsd` daemons (shards A and B,
//! one store directory, one store ID and one seal instance each) on ONE
//! service, and `ccsd-ctl` for every step: `seal-service stage|status|promote|
//! erase-retired` for the operator's service steps and `seal rotate-kek` for
//! each core's rewrap. The test process creates the two stores through core's
//! library and reads the service's directory.
//!
//! ONE UID: this host offers no second user without root (no `newuidmap`, user
//! namespaces refused, probed on 15 November 2026). Every process runs as the
//! test's UID. The shards and the service are separated by process, directory
//! and seal identity only, never by user. An instance identity is not a
//! secret, so a process on the allowed UID can stage, mark or promote.
//!
//! The kills are exact steps. The binaries are built with the test-only
//! feature `test-kill-at-step`: when `CCSD_TEST_KILL_AT` names a step, the
//! process SIGKILLs itself there. Service steps: `svc_stage_before`,
//! `svc_stage_after_create`, `svc_mark_before_save`, `svc_mark_after_save`,
//! `svc_promote_before_rename`, `svc_promote_between_renames`,
//! `svc_promote_after_rename`, `svc_erase_before`, `svc_erase_after`. Core
//! steps: `core_new_key`, `core_rewrap_half`, `core_before_activation`,
//! `core_after_activation`, `core_after_install`, `core_after_mark`.
//!
//! NOT PROVEN: a real two-host network, a real hardware or host seal, a second
//! UID, a power cut (a SIGKILL leaves the page cache, so a lost unsynced write
//! is not shown), a core backup taken before the promote restoring after it
//! (the service does not open the retired epoch, so it does not), a rotation
//! under team mode in a process (the quorum path is the unchanged ADR 0026
//! code, `seal_migration_tests.rs`).
//!
//! - `two_shards_rotate_the_service_kek_and_both_open`
//! - `a_kill_at_each_service_step_recovers_to_one_valid_state`
//! - `a_kill_at_each_core_step_recovers_to_one_valid_state`
//! - `defeat_run_promote_without_the_mark_wait_locks_out_the_unmarked_shard`

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use zeroize::Zeroizing;

const ROLE: &str = "/db/app/role";
const KILL: &str = "CCSD_TEST_KILL_AT";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn call(socket: &Path, message: Message) -> Option<Message> {
    // Each failure names its step on stderr, so a flake shows the I/O error.
    let mut s = UnixStream::connect(socket)
        .map_err(|e| eprintln!("seal call: connect {}: {e}", socket.display()))
        .ok()?;
    s.set_read_timeout(Some(Duration::from_secs(300))).ok()?;
    write_frame(
        &mut s,
        &Frame {
            request_id: [3; 16],
            message,
        },
    )
    .map_err(|e| eprintln!("seal call: write: {e:?}"))
    .ok()?;
    read_frame(&mut s)
        .map_err(|e| eprintln!("seal call: read: {e:?}"))
        .ok()
        .map(|f| f.message)
}

fn private(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    std::fs::create_dir(&p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn run(bin: &str, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .expect("run")
}

fn text(o: &Output) -> String {
    let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
    t.push_str(&String::from_utf8_lossy(&o.stderr));
    t
}

/// The service, killed by the test or by its own kill point.
struct Service {
    child: Child,
    socket: PathBuf,
}

impl Service {
    fn start(dir: &Path, socket: &Path, kill_at: Option<&str>, defeat: bool) -> Service {
        let _ = std::fs::remove_file(socket);
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak(),
        );
        cmd.arg("--dir").arg(dir).arg("--socket").arg(socket);
        if defeat {
            cmd.arg("--test-defeat-rotation-wait");
        }
        cmd.env_clear();
        if let Some(k) = kill_at {
            cmd.env(KILL, k);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !socket.exists() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("service exited before listening: {s}");
            }
            assert!(start.elapsed() < LISTEN_WAIT, "no socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        Service {
            child,
            socket: socket.to_path_buf(),
        }
    }

    /// Whether the process is gone (a kill point fired).
    fn dead(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// `ccsd-ctl seal-service ...`: success and its output.
    fn ctl(&self, verb: &str) -> (bool, String) {
        let o = run(
            &*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak(),
            &["seal-service", self.socket.to_str().unwrap(), verb],
        );
        (o.status.success(), text(&o))
    }

    fn status(&self) -> Status {
        let (ok, t) = self.ctl("status");
        assert!(ok, "{t}");
        let n = |name: &str| -> u64 {
            t.lines()
                .find_map(|l| l.strip_prefix(name))
                .unwrap_or_else(|| panic!("no {name} in {t}"))
                .trim()
                .parse()
                .unwrap()
        };
        Status {
            current: n("current_epoch "),
            staged: n("staged_epoch "),
            waiting: n("waiting_instances "),
            retired: t.contains("retired_waiting true"),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Status {
    current: u64,
    staged: u64,
    waiting: u64,
    retired: bool,
}

fn policy(store: [u8; 16]) -> Policy {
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
}

/// One shard: its own store directory, store ID, socket, secret and instance.
struct Shard {
    store_id: [u8; 16],
    store: PathBuf,
    sock: PathBuf,
    secret: Vec<u8>,
    child: Option<Child>,
}

impl Shard {
    /// Creates the store under the service through core's library.
    fn create(root: &Path, name: &str, id: u8, svc_sock: &Path) -> Shard {
        let store_id = [id; 16];
        let store = private(root, name);
        let secret = format!("SYNTHETIC-SVCKEK-{name}-{id:02x}").into_bytes();
        let mut c = Config::new(&store, store_id);
        c.admins = BTreeSet::from([me()]);
        c.responders = BTreeSet::from([me()]);
        c.seal_service = Some(svc_sock.to_path_buf());
        let rt = Runtime::bootstrap(c).unwrap();
        rt.apply_policy(me(), &policy(store_id).encode()).unwrap();
        rt.init_vault(me()).unwrap();
        rt.store_static_secret(me(), me(), ROLE, Zeroizing::new(secret.clone()))
            .unwrap();
        rt.shutdown_clean().unwrap();
        Shard {
            store_id,
            store,
            sock: root.join(format!("{name}.sock")),
            secret,
            child: None,
        }
    }

    /// Starts the daemon. `Err` carries what it said when it refused to start.
    fn try_start(&mut self, svc_sock: &Path, kill_at: Option<&str>) -> Result<(), String> {
        let _ = std::fs::remove_file(&self.sock);
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&self.sock)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(&self.store)
            .arg("--store-id")
            .arg(hex(&self.store_id))
            .arg("--seal-service")
            .arg(svc_sock)
            .env_clear();
        if let Some(k) = kill_at {
            cmd.env(KILL, k);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut said = String::new();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                said.push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(Ok(()));
                }
                line.clear();
            }
            let _ = tx.send(Err(said));
        });
        match rx.recv_timeout(LISTEN_WAIT) {
            Ok(Ok(())) => {
                self.child = Some(child);
                // A killed daemon leaves an unclean store: a responder confirms it.
                let _ = call(&self.sock, Message::ConfirmReconcile);
                Ok(())
            }
            Ok(Err(said)) => {
                let _ = child.wait();
                Err(said)
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("no start in 30 s".into())
            }
        }
    }

    fn start(&mut self, svc_sock: &Path) {
        self.try_start(svc_sock, None)
            .unwrap_or_else(|e| panic!("shard did not start: {e}"));
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("running").id()
    }

    /// The daemon is gone (killed by its own kill point or by the test).
    fn dead(&mut self) -> bool {
        let Some(c) = self.child.as_mut() else {
            return true;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if c.try_wait().unwrap().is_some() {
                self.child = None;
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn serves(&self) -> bool {
        matches!(
            call(&self.sock, Message::SecretRelease { path: ROLE.into() }),
            Some(Message::SecretReleased { secret, .. }) if secret.expose() == self.secret.as_slice()
        )
    }

    /// `ccsd-ctl seal rotate-kek` on this shard: success and its output.
    fn rotate(&self) -> (bool, String) {
        let o = run(
            &*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak(),
            &[
                "--socket",
                self.sock.to_str().unwrap(),
                "seal",
                "rotate-kek",
            ],
        );
        (o.status.success(), text(&o))
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    svc_dir: PathBuf,
    svc_sock: PathBuf,
    svc: Option<Service>,
}

impl World {
    fn new(tag: &str, svc_kill: Option<&str>, defeat: bool) -> World {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let d = tempfile::Builder::new()
            .prefix(&format!("sk{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = d.path().to_path_buf();
        let svc_dir = private(&root, "seal");
        let svc_sock = root.join("seal.sock");
        let svc = Service::start(&svc_dir, &svc_sock, svc_kill, defeat);
        World {
            _tmp: d,
            root,
            svc_dir,
            svc_sock,
            svc: Some(svc),
        }
    }

    fn svc(&mut self) -> &mut Service {
        self.svc.as_mut().unwrap()
    }

    /// A fresh service process over the same directory, no kill point.
    fn restart_service(&mut self, defeat: bool) {
        if let Some(mut s) = self.svc.take() {
            let _ = s.child.kill();
            let _ = s.child.wait();
        }
        self.svc = Some(Service::start(&self.svc_dir, &self.svc_sock, None, defeat));
    }

    fn shards(&self) -> (Shard, Shard) {
        (
            Shard::create(&self.root, "a", 0x61, &self.svc_sock),
            Shard::create(&self.root, "b", 0x62, &self.svc_sock),
        )
    }

    fn kek_epoch_on_disk(&self) -> u64 {
        let raw = std::fs::read(self.svc_dir.join("software.kek")).unwrap();
        u64::from_le_bytes(raw[8..16].try_into().unwrap())
    }
}

/// Runs the whole procedure to the end from whatever state it is in. Each step
/// is safe to repeat. Returns after the erase of the retired KEK.
fn drive_to_the_end(w: &mut World, a: &mut Shard, b: &mut Shard, target: u64) {
    let st = w.svc().status();
    if st.staged == 0 && st.current >= target {
        // Promoted already: nothing to stage or rewrap.
    } else {
        let (ok, t) = w.svc().ctl("stage");
        assert!(ok, "{t}");
        for s in [&mut *a, &mut *b] {
            if s.child.is_none() {
                s.start(&w.svc_sock);
            }
            let (ok, t) = s.rotate();
            assert!(ok, "rotate: {t}");
            assert!(s.serves());
        }
        let (ok, t) = w.svc().ctl("promote");
        assert!(ok, "promote: {t}");
    }
    let (ok, t) = w.svc().ctl("erase-retired");
    assert!(ok, "erase: {t}");
}

/// After a kill and a restart, the service and both shards are in one valid
/// state: every shard serves its secret, and the service is not half moved.
fn assert_one_valid_state(w: &World, a: &Shard, b: &Shard) {
    let st = w.svc.as_ref().unwrap().status();
    assert!(
        (st.staged == 0 && (st.current == 1 || st.current == 2)) || (st.staged == st.current + 1),
        "a half-moved service: {st:?}"
    );
    assert_eq!(w.kek_epoch_on_disk(), st.current);
    assert!(a.serves(), "A does not open its vault");
    assert!(b.serves(), "B does not open its vault");
}

#[test]
fn two_shards_rotate_the_service_kek_and_both_open() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut w = World::new("m", None, false);
    let (mut a, mut b) = w.shards();
    a.start(&w.svc_sock);
    b.start(&w.svc_sock);
    let (a_pid, b_pid) = (a.pid(), b.pid());
    assert!(a.serves() && b.serves());
    assert_eq!(
        w.svc().status(),
        Status {
            current: 1,
            staged: 0,
            waiting: 0,
            retired: false
        }
    );

    // With nothing staged a rewrap is refused by name and changes nothing.
    let (ok, t) = a.rotate();
    assert!(!ok && t.contains("RotationState"), "{t}");
    assert!(a.serves());
    // A promote with nothing staged is refused too.
    let (ok, t) = w.svc().ctl("promote");
    assert!(!ok && t.contains("RotationState"), "{t}");

    // Stage: the service opens both KEKs. The shards keep serving, and a
    // restart of each still opens its vault under the current KEK.
    let (ok, t) = w.svc().ctl("stage");
    assert!(ok && t.contains("staged epoch 2"), "{t}");
    let (ok, t) = w.svc().ctl("stage");
    assert!(
        ok && t.contains("staged epoch 2"),
        "stage is idempotent: {t}"
    );
    assert_eq!(w.svc().status().waiting, 2);
    assert!(a.serves() && b.serves());
    a.kill();
    a.start(&w.svc_sock);
    assert!(a.serves());

    // Shard A rewraps. The promote waits for B.
    let (ok, t) = a.rotate();
    assert!(ok && t.contains("epoch 2"), "{t}");
    assert!(a.serves());
    assert_eq!(w.svc().status().waiting, 1);
    let (ok, t) = w.svc().ctl("promote");
    assert!(!ok && t.contains("RotationIncomplete"), "{t}");
    assert_eq!(
        w.svc().status().current,
        1,
        "a refused promote moved the KEK"
    );
    // A restart of A opens its rewrapped vault under the staged KEK.
    a.kill();
    a.start(&w.svc_sock);
    assert!(a.serves());
    assert!(b.serves());
    assert_eq!(b.pid(), b_pid, "B's process changed");

    // Shard B rewraps. The promote now runs.
    let (ok, t) = b.rotate();
    assert!(ok && t.contains("epoch 2"), "{t}");
    let (ok, t) = w.svc().ctl("promote");
    assert!(ok && t.contains("promoted epoch 2"), "{t}");
    assert_eq!(w.kek_epoch_on_disk(), 2);
    assert!(w.svc_dir.join("software.kek.retired").exists());
    assert!(a.serves() && b.serves());
    assert_ne!(a.pid(), a_pid);

    // Both restart and open the vault. A second stage waits for the erase.
    a.kill();
    b.kill();
    a.start(&w.svc_sock);
    b.start(&w.svc_sock);
    assert!(a.serves() && b.serves());
    let (ok, t) = w.svc().ctl("stage");
    assert!(!ok && t.contains("RotationState"), "{t}");

    // The retired KEK is erased by its own step. It is the only copy of
    // epoch one, and no vault needs it.
    let (ok, t) = w.svc().ctl("erase-retired");
    assert!(ok && t.contains("erased retired service KEK"), "{t}");
    assert!(!w.svc_dir.join("software.kek.retired").exists());
    let (ok, t) = w.svc().ctl("erase-retired");
    assert!(ok && t.contains("no retired service KEK"), "{t}");
    assert_eq!(
        w.svc().status(),
        Status {
            current: 2,
            staged: 0,
            waiting: 0,
            retired: false
        }
    );
    // The service restarts and both shards still open their vault.
    w.restart_service(false);
    a.kill();
    b.kill();
    a.start(&w.svc_sock);
    b.start(&w.svc_sock);
    assert!(a.serves() && b.serves());
    // A second rotation runs on the new KEK.
    drive_to_the_end(&mut w, &mut a, &mut b, 3);
    assert_eq!(w.kek_epoch_on_disk(), 3);
    assert!(a.serves() && b.serves());
}

const SERVICE_STEPS: [&str; 9] = [
    "svc_stage_before",
    "svc_stage_after_create",
    "svc_mark_before_save",
    "svc_mark_after_save",
    "svc_promote_before_rename",
    "svc_promote_between_renames",
    "svc_promote_after_rename",
    "svc_erase_before",
    "svc_erase_after",
];

#[test]
fn a_kill_at_each_service_step_recovers_to_one_valid_state() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    for step in SERVICE_STEPS {
        let mut w = World::new("s", Some(step), false);
        let (mut a, mut b) = w.shards();
        a.start(&w.svc_sock);
        b.start(&w.svc_sock);
        let b_pid = b.pid();
        // Run the procedure until the service kills itself at `step`. The
        // service dies inside the step it names, so the step's command fails.
        let mut died = false;
        let mut fired_at = String::new();
        'run: {
            for (name, ok_run) in [("stage", true), ("rotate a", false)] {
                let (ok, t) = if ok_run {
                    w.svc().ctl(name)
                } else {
                    a.rotate()
                };
                if !ok {
                    died = w.svc().dead();
                    fired_at = format!("{name}: {t}");
                    break 'run;
                }
            }
            let (ok, t) = b.rotate();
            if !ok {
                died = w.svc().dead();
                fired_at = format!("rotate b: {t}");
                break 'run;
            }
            for verb in ["promote", "erase-retired"] {
                let (ok, t) = w.svc().ctl(verb);
                if !ok {
                    died = w.svc().dead();
                    fired_at = format!("{verb}: {t}");
                    break 'run;
                }
            }
        }
        assert!(
            died,
            "{step}: the service never reached its kill point: {fired_at}"
        );
        eprintln!("{step}: killed during {fired_at}");
        // A restart of the service recovers. A daemon that was in the middle
        // of a rewrap is poisoned until it restarts (its journal is ahead).
        w.restart_service(false);
        for s in [&mut a, &mut b] {
            s.kill();
            s.start(&w.svc_sock);
        }
        assert_one_valid_state(&w, &a, &b);
        // The procedure then runs to the end from that state.
        drive_to_the_end(&mut w, &mut a, &mut b, 2);
        assert_eq!(w.kek_epoch_on_disk(), 2, "{step}");
        assert!(!w.svc_dir.join("software.kek.retired").exists(), "{step}");
        assert!(!w.svc_dir.join("software.kek.next").exists(), "{step}");
        for s in [&mut a, &mut b] {
            s.kill();
            s.start(&w.svc_sock);
            assert!(s.serves(), "{step}: a shard does not open its vault");
        }
        let _ = b_pid;
    }
}

const CORE_STEPS: [(&str, u64); 6] = [
    // The step and how many instances the service still waits for after the
    // killed daemon restarted: A is marked only once its vault committed.
    ("core_new_key", 2),
    ("core_rewrap_half", 2),
    ("core_before_activation", 2),
    ("core_after_activation", 1),
    ("core_after_install", 1),
    ("core_after_mark", 1),
];

#[test]
fn a_kill_at_each_core_step_recovers_to_one_valid_state() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    for (step, waiting_after) in CORE_STEPS {
        let mut w = World::new("c", None, false);
        let (mut a, mut b) = w.shards();
        b.start(&w.svc_sock);
        let b_pid = b.pid();
        let (ok, t) = w.svc().ctl("stage");
        assert!(ok, "{t}");
        // A's daemon kills itself at the step during its rewrap.
        a.try_start(&w.svc_sock, Some(step)).unwrap();
        let (ok, _) = a.rotate();
        assert!(!ok, "{step}: the rewrap ran through its kill point");
        assert!(a.dead(), "{step}: the daemon survived its kill point");
        // The other shard is untouched.
        assert!(b.serves(), "{step}: B was affected");
        assert_eq!(b.pid(), b_pid);
        // A restarts and opens one vault, the old or the new, and the service
        // has the mark of a committed rewrap and none of an uncommitted one.
        a.start(&w.svc_sock);
        assert!(a.serves(), "{step}: A does not open its vault");
        assert_eq!(
            w.svc().status().waiting,
            waiting_after,
            "{step}: the mark does not match the committed vault"
        );
        assert!(
            !a.store.join("vault.db.new").exists(),
            "{step}: a leftover new vault file"
        );
        // The procedure runs to the end. Both open after another restart.
        drive_to_the_end(&mut w, &mut a, &mut b, 2);
        for s in [&mut a, &mut b] {
            s.kill();
            s.start(&w.svc_sock);
            assert!(s.serves(), "{step}: a shard does not open its vault");
        }
        assert_eq!(w.kek_epoch_on_disk(), 2);
    }
}

#[test]
fn defeat_run_promote_without_the_mark_wait_locks_out_the_unmarked_shard() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    // The honest service refuses the promote while B is unmarked.
    {
        let mut w = World::new("d", None, false);
        let (mut a, mut b) = w.shards();
        a.start(&w.svc_sock);
        b.start(&w.svc_sock);
        assert!(w.svc().ctl("stage").0);
        assert!(a.rotate().0);
        let (ok, t) = w.svc().ctl("promote");
        assert!(!ok && t.contains("RotationIncomplete"), "{t}");
        assert!(a.serves() && b.serves());
    }
    // The defeat: the service skips the wait. B, never rewrapped, is wrapped
    // under epoch one, which the service no longer opens.
    let mut w = World::new("d", None, true);
    let (mut a, mut b) = w.shards();
    a.start(&w.svc_sock);
    b.start(&w.svc_sock);
    assert!(w.svc().ctl("stage").0);
    assert!(a.rotate().0);
    let (ok, t) = w.svc().ctl("promote");
    assert!(ok, "the defeat run did not promote: {t}");
    assert!(a.serves(), "A, which rewrapped, still opens");
    // B's running daemon cannot unwrap a new key. A restart refuses.
    b.kill();
    let refused = b.try_start(&w.svc_sock, None);
    assert!(
        refused.is_err(),
        "the unmarked shard still opens its vault after the promote"
    );
    a.kill();
    a.start(&w.svc_sock);
    assert!(a.serves());
}
