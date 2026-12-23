//! The kill test of core's group commit (feature
//! `ccsd-core-journal-group-commit`): the real `ccsd` is killed after it wrote
//! a group of records and before that group's fsync.
//!
//! Tier: one process under one UID on one host, local disk. A killed process
//! leaves the page cache, so every written record would still be read back and
//! an answer sent before its fsync would look durable. The test therefore
//! simulates the power loss: `ccsd` records the journal offset each successful
//! fsync made durable (`CCSD_TEST_JOURNAL_DURABLE_FILE`, written before any
//! caller learns of the fsync), and after the kill the journal is cut there.
//! It does not prove that the filesystem or the disk keeps what `fsync` reports.
//!
//! Eight clients prepare, bind and use sessions over core's socket. Then the
//! next group's fsync is held back (`CCSD_TEST_JOURNAL_STALL_FILE`) and the
//! process is killed while records are written and not fsynced.
//!
//! * `a_core_killed_between_a_groups_write_and_its_fsync_acknowledges_nothing_undurable`:
//!   every operation any client was answered is in the journal cut at the
//!   durable offset, and both that journal and the uncut one restart, go on
//!   granting after a reconcile and verify as one contiguous audit chain.
//! * `defeat_run_answering_before_the_fsync_the_kill_test_finds_a_lost_acknowledgement`:
//!   the same kill with `CCSD_TEST_JOURNAL_ACK_FIRST` finds answered
//!   operations that the cut journal does not hold.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::journal::{replay_readonly, Event};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::verify_audit_trail;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const CLIENTS: u8 = 8;
/// Answers collected before the fsync is held back.
const BEFORE_STALL: usize = 120;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Ends a hung test. No assertion depends on its length, so it is far past
/// what a busy host needs. A child that exits ends the start wait at once.
const HANG: Duration = Duration::from_secs(600);

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + HANG;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A running `ccsd` child, killed on drop.
struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Ccsd {
    fn start(socket: &Path, store: &Path, how: &[String], env: &[(&str, &Path)]) -> Ccsd {
        let uid = me().to_string();
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(store)
            .args(how)
            .env_clear()
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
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
        let ccsd = Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        };
        assert!(
            rx.recv_timeout(HANG).is_ok(),
            "ccsd did not start: {}",
            ccsd.stderr.lock().unwrap()
        );
        ccsd
    }

    fn connect(&self) -> UnixStream {
        let c = UnixStream::connect(&self.socket).unwrap();
        c.set_read_timeout(Some(HANG)).unwrap();
        c
    }
}

/// One request and its reply, or `None` once core is gone.
fn exchange(c: &mut UnixStream, message: Message) -> Option<Message> {
    write_frame(
        c,
        &Frame {
            request_id: [3; 16],
            message,
        },
    )
    .ok()?;
    read_frame(c).ok().map(|f| f.message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Prepared,
    Bound,
    Used,
}

type Acked = Arc<Mutex<BTreeSet<(Op, [u8; 16])>>>;

/// Prepare, bind and use session `n`, noting each answer core gave. `None`
/// once core is gone.
fn lifecycle(c: &mut UnixStream, n: u64, acked: &Acked) -> Option<()> {
    let mut nonce = [0u8; 16];
    nonce[..8].copy_from_slice(&n.to_le_bytes());
    let (service_id, incarnation_id, digest) = ([1; 16], [2; 16], [4; 32]);
    let id = match exchange(
        c,
        Message::SessionPrepare {
            service_id,
            incarnation_id,
            nonce,
            digest,
            job_deadline: None,
            path: "/app/db".into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec!["connect".into()],
            destination: None,
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        },
    )? {
        Message::SessionPrepared { session_id } => session_id,
        other => panic!("prepare: {other:?}"),
    };
    acked.lock().unwrap().insert((Op::Prepared, id));
    match exchange(
        c,
        Message::SessionBind {
            session_id: id,
            service_id,
            incarnation_id,
            nonce,
            digest,
            observed_at: now(),
        },
    )? {
        Message::ControlOk => {}
        other => panic!("bind: {other:?}"),
    }
    acked.lock().unwrap().insert((Op::Bound, id));
    match exchange(
        c,
        Message::SessionAuthorizeUse {
            session_id: id,
            incarnation_id,
            observed_at: now(),
        },
    )? {
        Message::SessionUses { .. } => {}
        other => panic!("use: {other:?}"),
    }
    acked.lock().unwrap().insert((Op::Used, id));
    Some(())
}

/// The operations the journal holds.
fn journaled(journal: &Path) -> (BTreeSet<(Op, [u8; 16])>, usize) {
    let mut out = BTreeSet::new();
    let mut records = 0;
    replay_readonly(journal, |e, a| {
        records += 1;
        match e {
            Event::SessionPrepared(r) => {
                out.insert((Op::Prepared, r.id));
            }
            Event::SessionBound { id, .. } => {
                out.insert((Op::Bound, *id));
            }
            _ => {}
        }
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            if r.action == AuditAction::SessionUse as u8 && r.outcome == OUTCOME_ALLOWED {
                out.insert((Op::Used, r.session_id));
            }
        }
        Ok(())
    })
    .unwrap();
    (out, records)
}

/// What the kill left behind.
struct Killed {
    store: tempfile::TempDir,
    store_id: String,
    /// The journal as the page cache holds it after the kill.
    full: Vec<u8>,
    /// The end of the bytes the last successful fsync covered.
    durable: u64,
    /// Every operation a client was answered.
    acked: BTreeSet<(Op, [u8; 16])>,
}

/// Loads core, holds back one group's fsync and kills core there.
fn kill_between_write_and_fsync(ack_first: bool) -> Killed {
    let store = private_dir();
    let run = private_dir();
    let durable_file = run.path().join("durable");
    let stall = run.path().join("stall");
    let stalled = run.path().join("stall.stalled");
    let mut env: Vec<(&str, &Path)> = vec![
        ("CCSD_TEST_JOURNAL_DURABLE_FILE", &durable_file),
        ("CCSD_TEST_JOURNAL_STALL_FILE", &stall),
    ];
    if ack_first {
        env.push(("CCSD_TEST_JOURNAL_ACK_FIRST", Path::new("1")));
    }
    let mut ccsd = Ccsd::start(
        &run.path().join("c.sock"),
        store.path(),
        &["--create-store".into()],
        &env,
    );
    let store_id = {
        let err = ccsd.stderr.lock().unwrap();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .expect("the store id");
        line.rsplit(' ').next().unwrap().to_string()
    };
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&store_id[2 * i..2 * i + 2], 16).unwrap();
    }
    let policy = Policy {
        store_id: id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from(["connect".to_string()])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    };
    let applied = exchange(
        &mut ccsd.connect(),
        Message::PolicyApply {
            policy: policy.encode(),
        },
    );
    assert!(
        matches!(applied, Some(Message::PolicyApplied { .. })),
        "{applied:?}"
    );

    let acked: Acked = Default::default();
    let journal = store.path().join("journal.log");
    let clients: Vec<_> = (0..CLIENTS)
        .map(|client| {
            let mut c = ccsd.connect();
            let acked = Arc::clone(&acked);
            std::thread::spawn(move || {
                // Bounded, so the journal stays far below its own bounds even
                // when nothing waits for an fsync.
                for n in 0..2_000u64 {
                    if lifecycle(&mut c, (u64::from(client) << 32) | n, &acked).is_none() {
                        return;
                    }
                }
            })
        })
        .collect();
    wait_until("answers before the stall", || {
        acked.lock().unwrap().len() >= BEFORE_STALL
    });
    std::fs::write(&stall, "").unwrap();
    wait_until("a group written and held before its fsync", || {
        stalled.exists()
    });
    // Time for an answer that does not wait for the fsync to arrive.
    std::thread::sleep(Duration::from_millis(500));
    ccsd.child.kill().expect("SIGKILL");
    ccsd.child.wait().unwrap();
    for c in clients {
        c.join().expect("a client");
    }

    let offset = |p: &Path| std::fs::read_to_string(p).unwrap().parse::<u64>().unwrap();
    let (durable, written) = (offset(&durable_file), offset(&stalled));
    let full = std::fs::read(&journal).unwrap();
    assert!(
        durable < written && written <= full.len() as u64,
        "the kill was not between a write and its fsync: durable {durable}, \
         the held group ends at {written}, the file at {}",
        full.len()
    );
    let acked = acked.lock().unwrap().clone();
    assert!(acked.len() >= BEFORE_STALL);
    Killed {
        store,
        store_id,
        full,
        durable,
        acked,
    }
}

/// Puts `bytes` in the journal, restarts core on it, reconciles, makes one
/// more session and verifies the whole audit chain.
fn restarts_contiguous(k: &Killed, bytes: &[u8]) {
    let store = private_dir();
    for entry in std::fs::read_dir(k.store.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), store.path().join(entry.file_name())).unwrap();
        }
    }
    let journal = store.path().join("journal.log");
    std::fs::write(&journal, bytes).unwrap();
    let before = journaled(&journal);
    let run = private_dir();
    let ccsd = Ccsd::start(
        &run.path().join("c.sock"),
        store.path(),
        &["--store-id".into(), k.store_id.clone()],
        &[],
    );
    assert!(
        ccsd.stderr.lock().unwrap().contains("ReconcileRequired"),
        "an unclean store"
    );
    let mut c = ccsd.connect();
    let reply = exchange(&mut c, Message::ConfirmReconcile);
    assert!(matches!(reply, Some(Message::ControlOk)), "{reply:?}");
    let new: Acked = Default::default();
    lifecycle(&mut c, u64::MAX, &new).expect("core grants after the restart");
    drop(ccsd);
    let (after, records) = journaled(&journal);
    assert!(after.is_superset(&before.0) && records > before.1);
    assert!(after.is_superset(&new.lock().unwrap()));
    verify_audit_trail(&journal).expect("one contiguous audit chain");
}

/// The answered operations the journal cut at the durable offset does not hold.
fn lost_in_a_power_loss(k: &Killed) -> Vec<(Op, [u8; 16])> {
    let dir = private_dir();
    let cut = dir.path().join("journal.log");
    std::fs::write(&cut, &k.full[..k.durable as usize]).unwrap();
    let held = journaled(&cut).0;
    k.acked.difference(&held).copied().collect()
}

#[test]
fn a_core_killed_between_a_groups_write_and_its_fsync_acknowledges_nothing_undurable() {
    let k = kill_between_write_and_fsync(false);
    let lost = lost_in_a_power_loss(&k);
    println!(
        "journal group kill: answered={} durable_bytes={} file_bytes={} lost={}",
        k.acked.len(),
        k.durable,
        k.full.len(),
        lost.len()
    );
    assert!(
        lost.is_empty(),
        "{} acknowledged operations are not durable, among them {:?}",
        lost.len(),
        &lost[..lost.len().min(4)]
    );
    // After a power loss, and after a process kill that kept the page cache.
    restarts_contiguous(&k, &k.full[..k.durable as usize]);
    restarts_contiguous(&k, &k.full);
}

#[test]
fn defeat_run_answering_before_the_fsync_the_kill_test_finds_a_lost_acknowledgement() {
    let k = kill_between_write_and_fsync(true);
    let lost = lost_in_a_power_loss(&k);
    println!(
        "journal group kill, defeat: answered={} durable_bytes={} file_bytes={} lost={}",
        k.acked.len(),
        k.durable,
        k.full.len(),
        lost.len()
    );
    assert!(
        !lost.is_empty(),
        "every answer was durable although core answered before its fsync"
    );
}
