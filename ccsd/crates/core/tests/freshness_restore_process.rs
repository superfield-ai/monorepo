//! External freshness restore through `ccsd-ctl` against real processes (ADR
//! 0033, ADR 0031, ADR 0005, feature
//! `ccsd-m5-external-freshness-restore-evidence`). Evidence tier: advisory,
//! "local two-process", ONE UID.
//!
//! REAL processes: the write-once sink (`ccsd-audit-sink`, its own 0700
//! directory), the checkpoint store (`ccsd-checkpoint-store`, its own 0700 head
//! directory and its own signing seed), the `ccsd` daemon (hardened checkpoint
//! flag) that commits and publishes, and the `ccsd-ctl` binary that runs
//! `vault import` against the daemon and `restore` against the sink. A backup
//! is a copy of the committed vault file, which is all `backup_vault` writes.
//!
//! THE RUN. Two vault commits through the daemon, with a backup and a sink
//! snapshot after the first. The old backup is refused as `StaleBackup`. The
//! newest backup restores into incarnation 2 in `ReconcileRequired` with
//! freshness proven. The sink directory is then put back to the first snapshot:
//! the old backup now equals the newest checkpoint the sink shows, so the sink
//! alone would call it fresh. The live head in the store's own directory does
//! not match, so the restore is refused. A lost sink and store are refused when
//! hardened and, in development with `--development-reset`, restore with
//! freshness reported unproven.
//!
//! DEFEAT RUN. The checkpoint store restarts with `--test-defeat-head-check`
//! (feature `test-defeat-checkpoint-head`, the head comparison skipped). The
//! same stale snapshot restore then passes, so the assertion that it is refused
//! fails, and the defeat test asserts that it does. The umbrella names a
//! verifier signature check. The snapshot is validly signed, so a signature
//! check cannot refuse it: the live head is the check that does, so that is the
//! switch used.
//!
//! OLD INCARNATION (review of 11 December 2026, finding C2). A at incarnation
//! 1 is backed up and restored as B at incarnation 2. A is not fenced out and
//! commits twice more, past B's counter. The checkpoint store refuses A's
//! publishes, a restore of A's later vault is `StaleBackup`, and B's backup
//! still restores. DEFEAT RUN: `ccsd-ctl restore --test-defeat-restore-incarnation`
//! (feature `test-defeat-restore-incarnation`) drops the incarnation comparison,
//! and A's later vault restores with freshness proven.
//!
//! ONE UID. A second user needs sudo, which is root, and was not used.
//! Processes are separated by process, 0700 directory and key only.
//!
//! NOT PROVEN: a real two-host network, a real object-lock store, a hardware
//! seal, separate machines, a second user, a writer that can change both the
//! sink and the head directory (the head file is unsigned), restore under the
//! operator seal or with writer fencing from ctl, a daemon serving the restored
//! store, a vault backup by wire message (there is none: the file is copied).

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use support::LISTEN_WAIT;

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, Runtime};

const STORE: [u8; 16] = [0x64; 16];
const SEED: [u8; 32] = [9; 32];
/// Core's publisher seed. The service pins its public key (ADR 0031).
const PUBLISHER_SEED: [u8; 32] = [0x21; 32];

fn publisher_key_hex() -> String {
    hex(
        &ccsd_core::checkpoint::CheckpointSigner::from_seed(&PUBLISHER_SEED)
            .unwrap()
            .public_key(),
    )
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p.to_path_buf()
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

fn target_dir() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().parent().unwrap().to_path_buf()
}

/// The audit crate's binaries, built once with the defeat feature so the
/// checkpoint store accepts `--test-defeat-head-check` (off unless passed).
fn audit_bin(name: &str) -> PathBuf {
    static BUILD: Once = Once::new();
    let dir = target_dir();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args([
            "build",
            "--offline",
            "-p",
            "ccsd-audit",
            "--features",
            "test-defeat-checkpoint-head",
            "--bin",
            "ccsd-audit-sink",
            "--bin",
            "ccsd-checkpoint-store",
        ]);
        if dir.file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build the audit bins");
    });
    let p = dir.join(name);
    assert!(p.is_file(), "no {name} at {}", p.display());
    p
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_ready(bin: &Path, args: &[&str]) -> (Proc, Vec<String>) {
    let mut p = Proc(
        Command::new(bin)
            .args(args)
            .env_clear()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut r = BufReader::new(p.0.stdout.take().unwrap());
    let mut lines = vec![];
    loop {
        let mut l = String::new();
        assert!(r.read_line(&mut l).unwrap() > 0, "process exited early");
        let l = l.trim().to_string();
        let done = l == "ready";
        lines.push(l);
        if done {
            // Keep the pipe open so the child never gets SIGPIPE.
            std::mem::forget(r);
            return (p, lines);
        }
    }
}

struct World {
    root: tempfile::TempDir,
    sink: Proc,
    ckpt: Proc,
    sink_dir: PathBuf,
    head_dir: PathBuf,
    seed: PathBuf,
    sink_sock: PathBuf,
    ckpt_sock: PathBuf,
    key: String,
}

impl World {
    fn p(&self, n: &str) -> PathBuf {
        self.root.path().join(n)
    }

    fn start_ckpt(&self, defeat: bool) -> (Proc, Vec<String>) {
        let mut a = vec![
            "--sink",
            self.sink_sock.to_str().unwrap(),
            "--head-dir",
            self.head_dir.to_str().unwrap(),
            "--seed-file",
            self.seed.to_str().unwrap(),
            "--socket",
            self.ckpt_sock.to_str().unwrap(),
        ];
        let (uid, pk, sid) = (me().to_string(), publisher_key_hex(), hex(&STORE));
        a.extend([
            "--hardened",
            "--core-uid",
            &uid,
            "--publisher-key",
            &pk,
            "--store-id",
            &sid,
        ]);
        if defeat {
            a.extend(["--test-defeat-head-check", "1"]);
        }
        spawn_ready(&audit_bin("ccsd-checkpoint-store"), &a)
    }
}

fn world() -> World {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::Builder::new()
        .prefix("fr-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let sink_dir = private(&root.path().join("sink"));
    let head_dir = private(&root.path().join("head"));
    let seed = head_dir.join("seed");
    std::fs::write(&seed, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let pub_seed = root.path().join("pub.seed");
    std::fs::write(&pub_seed, hex(&PUBLISHER_SEED)).unwrap();
    std::fs::set_permissions(&pub_seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sink_sock = root.path().join("s.sock");
    let ckpt_sock = root.path().join("k.sock");
    let (sink, _) = spawn_ready(
        &audit_bin("ccsd-audit-sink"),
        &[
            "--dir",
            sink_dir.to_str().unwrap(),
            "--socket",
            sink_sock.to_str().unwrap(),
        ],
    );
    let mut w = World {
        root,
        sink,
        ckpt: Proc(Command::new("true").spawn().unwrap()),
        sink_dir,
        head_dir: head_dir.join("live"),
        seed,
        sink_sock,
        ckpt_sock,
        key: String::new(),
    };
    let (ckpt, lines) = w.start_ckpt(false);
    w.key = lines[0].strip_prefix("key ").unwrap().to_string();
    w.ckpt = ckpt;
    w
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
}

impl Ccsd {
    fn start(w: &World, store: &Path) -> Ccsd {
        let socket = w.p("c.sock");
        let uid = me().to_string();
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(store)
            .arg("--store-id")
            .arg(hex(&STORE))
            .arg("--checkpoint-socket")
            .arg(&w.ckpt_sock)
            .arg("--checkpoint-key")
            .arg(&w.key)
            .arg("--checkpoint-publisher-seed-file")
            .arg(w.p("pub.seed"))
            .arg("--checkpoint-hardened")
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
        Ccsd { child, socket }
    }

    /// `vault import` through the daemon: one vault commit, so one checkpoint.
    fn import(&self, path: &str) {
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .args(["--socket", self.socket.to_str().unwrap()])
            .args(["vault", "import", "--path", path])
            .args(["--owner-uid", &me().to_string(), "--tier", "1"])
            .args(["--provider", "prov-a"])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin
            .take()
            .unwrap()
            .write_all(b"SYNTHETIC-ROOT-freshness\n")
            .unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "import {path}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `ccsd-ctl restore` into `name` under the world root: (exit ok, output).
fn ctl_restore(
    w: &World,
    primary: &Path,
    backup: &Path,
    name: &str,
    extra: &[&str],
) -> (bool, String) {
    let t = private(&w.p(name));
    private(&t.join("kek"));
    std::fs::copy(primary.join("kek/software.kek"), t.join("kek/software.kek")).unwrap();
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .arg("restore")
        .args(["--backup", backup.to_str().unwrap()])
        .args(["--store", t.to_str().unwrap()])
        .args(["--store-id", &hex(&STORE)])
        .args(["--checkpoint-socket", w.ckpt_sock.to_str().unwrap()])
        .args(["--checkpoint-key", &w.key])
        .args([
            "--checkpoint-publisher-seed-file",
            w.p("pub.seed").to_str().unwrap(),
        ])
        .arg("--development-unfenced")
        .args(extra)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn checkpoint_count(w: &World) -> usize {
    std::fs::read_dir(&w.sink_dir)
        .unwrap()
        .map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count())
        .sum()
}

fn copy_all(from: &Path, to: &Path) {
    let st = Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(st.success());
}

/// Puts `snapshot` back as the sink's directory, as a restored sink snapshot.
fn put_back_sink(w: &World, snapshot: &Path) {
    let st = Command::new("chmod")
        .args(["-R", "u+rwx"])
        .arg(&w.sink_dir)
        .status()
        .unwrap();
    assert!(st.success());
    for e in std::fs::read_dir(&w.sink_dir).unwrap() {
        std::fs::remove_dir_all(e.unwrap().path()).unwrap();
    }
    for e in std::fs::read_dir(snapshot).unwrap() {
        copy_all(&e.unwrap().path(), &w.sink_dir);
    }
}

/// A primary store with a vault and a policy, closed cleanly.
fn primary_store(w: &World) -> PathBuf {
    let primary = private(&w.p("primary"));
    let mut c = Config::new(&primary, STORE);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.shutdown_clean().unwrap();
    primary
}

struct Outcome {
    stale_refused: bool,
    stale_text: String,
}

/// The whole run. `defeat` restarts the checkpoint store with its head check
/// off before the stale snapshot restore, and nothing else differs.
fn scenario(defeat: bool) -> Outcome {
    let mut w = world();
    eprintln!("ONE UID {} (a second user needs root)", me());
    let primary = primary_store(&w);
    let d = Ccsd::start(&w, &primary);
    d.import("/db/one");
    assert_eq!(checkpoint_count(&w), 1, "one commit, one checkpoint");
    let old_backup = w.p("old.vault");
    std::fs::copy(primary.join("vault.db"), &old_backup).unwrap();
    let snapshot = w.p("sink-snapshot");
    copy_all(&w.sink_dir, &snapshot);
    d.import("/db/two");
    assert_eq!(checkpoint_count(&w), 2);
    let new_backup = w.p("new.vault");
    std::fs::copy(primary.join("vault.db"), &new_backup).unwrap();
    drop(d);

    // Criterion 1: the old backup is refused, the newest restores.
    let (ok, text) = ctl_restore(&w, &primary, &old_backup, "t1", &["--checkpoint-hardened"]);
    assert!(!ok && text.contains("StaleBackup"), "old backup: {text}");
    assert!(!w.p("t1").join("journal.log").exists(), "nothing restored");
    let (ok, text) = ctl_restore(&w, &primary, &new_backup, "t2", &["--checkpoint-hardened"]);
    assert!(ok, "newest backup: {text}");
    assert!(text.contains("restored incarnation 1 -> 2"), "{text}");
    assert!(text.contains("freshness proven"), "{text}");
    assert!(text.contains("state ReconcileRequired"), "{text}");
    assert_eq!(checkpoint_count(&w), 3, "the restore's commit published");

    // Criterion 2: the sink is put back to the snapshot taken after the first
    // commit. The old backup equals the newest checkpoint the sink now shows.
    if defeat {
        // The old store must be gone first: bind refuses a socket path that
        // a live process still answers on. Its dead socket is then replaced.
        w.ckpt.0.kill().unwrap();
        w.ckpt.0.wait().unwrap();
        let (ckpt, _) = w.start_ckpt(true);
        w.ckpt = ckpt;
    }
    put_back_sink(&w, &snapshot);
    assert_eq!(checkpoint_count(&w), 1);
    let (ok, text) = ctl_restore(&w, &primary, &old_backup, "t3", &["--checkpoint-hardened"]);
    Outcome {
        stale_refused: !ok && text.contains("CheckpointUnavailable"),
        stale_text: text,
    }
}

#[test]
fn old_backup_refused_newest_restores_and_a_stale_sink_snapshot_is_refused() {
    let o = scenario(false);
    assert!(
        o.stale_refused,
        "a stale sink snapshot must be refused: {}",
        o.stale_text
    );
}

/// The defeat run: with the head comparison off the same stale snapshot passes,
/// so the assertion of the test above fails against it.
#[test]
fn defeat_run_a_store_that_skips_the_head_check_believes_the_stale_snapshot() {
    let o = scenario(true);
    assert!(
        !o.stale_refused,
        "the defeated store must not refuse (the real test would fail): {}",
        o.stale_text
    );
    assert!(
        o.stale_text.contains("freshness proven"),
        "{}",
        o.stale_text
    );
}

#[test]
fn a_lost_sink_is_refused_hardened_and_unproven_in_development() {
    let mut w = world();
    let primary = primary_store(&w);
    let d = Ccsd::start(&w, &primary);
    d.import("/db/one");
    let backup = w.p("b.vault");
    std::fs::copy(primary.join("vault.db"), &backup).unwrap();
    drop(d);
    // The sink and the checkpoint store are lost: both processes die.
    for p in [&mut w.sink, &mut w.ckpt] {
        p.0.kill().unwrap();
        p.0.wait().unwrap();
    }
    let (ok, text) = ctl_restore(&w, &primary, &backup, "t1", &["--checkpoint-hardened"]);
    assert!(!ok && text.contains("CheckpointUnavailable"), "{text}");
    // A hardened store takes no development reset.
    let (ok, text) = ctl_restore(
        &w,
        &primary,
        &backup,
        "t2",
        &["--checkpoint-hardened", "--development-reset"],
    );
    assert!(!ok && text.contains("FreshnessRequired"), "{text}");
    // Development: the explicit reset restores and says freshness is unproven.
    let (ok, text) = ctl_restore(&w, &primary, &backup, "t3", &["--development-reset"]);
    assert!(ok, "{text}");
    assert!(text.contains("freshness unproven"), "{text}");
    assert!(text.contains("restored incarnation 1 -> 2"), "{text}");
    // Development without the reset still refuses: nothing is proven.
    let (ok, text) = ctl_restore(&w, &primary, &backup, "t4", &[]);
    assert!(!ok && text.contains("CheckpointUnavailable"), "{text}");
}

#[test]
fn a_peer_without_the_pinned_publisher_key_cannot_raise_the_counter() {
    use ccsd_core::checkpoint::{
        CheckpointBody, CheckpointError, CheckpointSigner, CheckpointStore, RemoteCheckpointStore,
    };
    let w = world();
    let body = CheckpointBody {
        store_id: STORE,
        incarnation: 1,
        vault_counter: 1,
        manifest_hash: [1; 32],
        policy_hash: [0; 32],
        roster_hash: [0; 32],
        audit_seq: 0,
        audit_head: [0; 32],
    };
    // Same UID as core, so only the signature stops these.
    let unsigned = RemoteCheckpointStore::new(&w.ckpt_sock);
    assert_eq!(unsigned.publish(&body), Err(CheckpointError::Invalid));
    let other = RemoteCheckpointStore::new(&w.ckpt_sock).with_publisher(std::sync::Arc::new(
        CheckpointSigner::from_seed(&[0x22; 32]).unwrap(),
    ));
    assert_eq!(other.publish(&body), Err(CheckpointError::Invalid));
    assert_eq!(checkpoint_count(&w), 0, "nothing was retained");
    let pinned = RemoteCheckpointStore::new(&w.ckpt_sock).with_publisher(std::sync::Arc::new(
        CheckpointSigner::from_seed(&PUBLISHER_SEED).unwrap(),
    ));
    assert_eq!(pinned.publish(&body), Ok(1));
}

/// Finding C2: A (incarnation 1) commits after B (incarnation 2) was restored
/// from A's backup. Returns the restore of A's later vault and, outside the
/// defeat run, the restore of B's backup.
fn old_incarnation(defeat: bool) -> ((bool, String), Option<(bool, String)>) {
    let w = world();
    let primary = primary_store(&w);
    let a = Ccsd::start(&w, &primary);
    a.import("/db/one");
    let a_backup = w.p("a1.vault");
    std::fs::copy(primary.join("vault.db"), &a_backup).unwrap();
    let (ok, text) = ctl_restore(&w, &primary, &a_backup, "b", &["--checkpoint-hardened"]);
    assert!(ok, "B restores from A's backup: {text}");
    assert!(text.contains("restored incarnation 1 -> 2"), "{text}");
    assert_eq!(checkpoint_count(&w), 2, "B's restore commit published");
    let b_backup = w.p("b.vault");
    std::fs::copy(w.p("b").join("vault.db"), &b_backup).unwrap();
    // A is not fenced out: it commits twice more, past B's counter.
    a.import("/db/two");
    a.import("/db/three");
    assert_eq!(
        checkpoint_count(&w),
        2,
        "the store refuses the old incarnation's publishes"
    );
    let a_late = w.p("a2.vault");
    std::fs::copy(primary.join("vault.db"), &a_late).unwrap();
    drop(a);
    let mut extra = vec!["--checkpoint-hardened"];
    if defeat {
        extra.push("--test-defeat-restore-incarnation");
    }
    let a_restore = ctl_restore(&w, &primary, &a_late, "ta", &extra);
    let b_restore =
        (!defeat).then(|| ctl_restore(&w, &primary, &b_backup, "tb", &["--checkpoint-hardened"]));
    (a_restore, b_restore)
}

#[test]
fn an_old_incarnation_that_publishes_after_a_newer_one_cannot_restore() {
    let ((ok, text), b) = old_incarnation(false);
    assert!(
        !ok && text.contains("StaleBackup"),
        "A's later vault: {text}"
    );
    let (ok, text) = b.unwrap();
    assert!(ok, "B's backup still restores: {text}");
    assert!(text.contains("restored incarnation 2 -> 3"), "{text}");
    assert!(text.contains("freshness proven"), "{text}");
}

/// The defeat run: without the incarnation comparison A's later vault passes
/// on its counter, so the refusal asserted above fails against it.
#[test]
fn defeat_run_without_the_incarnation_comparison_the_old_lineage_restores() {
    let ((ok, text), _) = old_incarnation(true);
    assert!(ok, "the defeated restore must pass: {text}");
    assert!(text.contains("restored incarnation 1 -> 2"), "{text}");
    assert!(text.contains("freshness proven"), "{text}");
}
