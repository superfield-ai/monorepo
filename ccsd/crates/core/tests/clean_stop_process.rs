//! A refused clean stop and a newer store against the real `ccsd` (ADR 0010,
//! ADR 0040, feature `ccsd-incident-block-followups`). Evidence tier:
//! advisory, local, ONE UID.
//!
//! REAL: the `ccsd` binary, SIGTERM, its exit status and the store on disk.
//! The random source fails through the test-only feature `test-fail-random`:
//! while the file `CCSD_TEST_FAIL_RANDOM` names exists, no audit record gets
//! an ID.
//!
//! - `a_refused_clean_stop_exits_non_zero_and_the_next_start_sees_the_count`
//! - `ccsd_refuses_a_store_of_a_newer_format_by_name`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord};
use ccsd_core::journal::replay_readonly;
use ccsd_protocol::{read_frame, write_frame, Frame, KeyId, Message};

/// The format file of a store one version newer than this build.
const NEWER: &str = include_str!("data/store.format.newer");
/// Refusal records one UID writes in a window (ADR 0040).
const WRITTEN: usize = 32;
/// The audit outcome of a summary record: 100 + code 127.
const SUMMARY_OUTCOME: u16 = 227;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let site = Site { dir };
        std::fs::create_dir(site.path("store")).unwrap();
        std::fs::set_permissions(site.path("store"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let policy = serde_json::json!({
            "ledger": site.path("nonces"),
            "chain_ids": [],
            "destinations": [],
            "max_fee_per_gas": 0,
            "max_value": 0,
            "budget_per_key": 0,
            "release_manifest": {"environments": ["dev"], "names": ["web"], "budget_per_key": 1}
        });
        std::fs::write(site.path("policy.json"), policy.to_string()).unwrap();
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("ccsd.log")).unwrap_or_default()
    }

    /// `ccsd` on a new store the first time, then on the same store. Dropped,
    /// it is killed.
    fn spawn(&self) -> Daemon {
        let socket = self.path("s");
        let _ = std::fs::remove_file(&socket);
        let before = self.log();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("ccsd.log"))
            .unwrap();
        let uid = me().to_string();
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        c.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(self.path("store"))
            .arg("--typed-sign")
            .arg(self.path("policy.json"));
        match before.split("with store id ").nth(1) {
            Some(rest) => c.args(["--store-id", &rest[..32]]),
            None => c.arg("--create-store"),
        };
        let child = c
            .env_clear()
            .env("CCSD_TEST_FAIL_RANDOM", self.path("fail-random"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Daemon { child, socket }
    }

    fn start(&self) -> Daemon {
        let mut daemon = self.spawn();
        let started = Instant::now();
        while UnixStream::connect(&daemon.socket).is_err() {
            if let Some(s) = daemon.child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {s}\n{}", self.log());
            }
            assert!(started.elapsed() < Duration::from_secs(300), "no bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    /// The principal and count of each summary record in the journal.
    fn summaries(&self) -> Vec<(u32, u64)> {
        let mut out = Vec::new();
        replay_readonly(&self.path("store").join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                if r.action == AuditAction::ReleaseManifestSign as u8
                    && r.outcome == SUMMARY_OUTCOME
                {
                    let count = u64::from_be_bytes(r.detail[..8].try_into().unwrap());
                    out.push((r.principal_uid, count));
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < deadline, "ccsd did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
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

    /// `n` release manifest requests core refuses: the digest is not the
    /// payload's.
    fn refused_signs(&self, n: usize) {
        for _ in 0..n {
            let reply = self.call(Message::KeySignTyped {
                key_id: KeyId::from([1; 16]),
                format: 2,
                nonce: 1,
                approved_digest: [0; 32],
                payload: b"{}".to_vec(),
            });
            assert!(
                matches!(reply, Message::RuntimeRefused { code: 111, .. }),
                "{reply:?}"
            );
        }
    }

    /// SIGTERM to the exact child, and its exit status.
    fn stop(mut self) -> ExitStatus {
        // SAFETY: SIGTERM to the pid of our own child.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) },
            0
        );
        wait(&mut self.child)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn a_refused_clean_stop_exits_non_zero_and_the_next_start_sees_the_count() {
    let site = Site::new();
    let pending = site.path("store").join("signing.pending");

    // The random source fails: the summary of two refusals cannot be written.
    let ccsd = site.start();
    ccsd.refused_signs(WRITTEN + 2);
    std::fs::write(site.path("fail-random"), "").unwrap();
    let status = ccsd.stop();
    assert_eq!(status.code(), Some(1), "{}", site.log());
    assert!(
        site.log()
            .contains("store left for reconciliation: SigningSummaryUnwritten"),
        "{}",
        site.log()
    );
    assert!(pending.exists());
    assert_eq!(site.summaries(), []);
    std::fs::remove_file(site.path("fail-random")).unwrap();

    // The next start records the count. Its own stop is refused too, because
    // the store waits for a reconcile, and it keeps its count the same way.
    let ccsd = site.start();
    assert_eq!(site.summaries(), [(me(), 2)]);
    assert!(!pending.exists());
    ccsd.refused_signs(WRITTEN + 1);
    assert_eq!(ccsd.stop().code(), Some(1), "{}", site.log());
    assert!(
        site.log()
            .contains("store left for reconciliation: State(ReconcileRequired)"),
        "{}",
        site.log()
    );

    let ccsd = site.start();
    assert_eq!(site.summaries(), [(me(), 2), (me(), 1)]);
    assert_eq!(ccsd.call(Message::ConfirmReconcile), Message::ControlOk);
    // A clean stop still exits with success and adds no summary.
    assert_eq!(ccsd.stop().code(), Some(0), "{}", site.log());
    assert!(site.log().contains("store closed cleanly"));
    assert_eq!(site.summaries().len(), 2);
}

#[test]
fn ccsd_refuses_a_store_of_a_newer_format_by_name() {
    let site = Site::new();
    assert_eq!(site.start().stop().code(), Some(0), "{}", site.log());
    let format = site.path("store").join("store.format");
    let journal = site.path("store").join("journal.log");
    let before = std::fs::read(&journal).unwrap();
    std::fs::write(&format, NEWER).unwrap();
    let mut refused = site.spawn();
    let status = wait(&mut refused.child);
    assert!(!status.success(), "{}", site.log());
    assert!(
        site.log().contains("StoreFormatUnsupported"),
        "{}",
        site.log()
    );
    assert!(!refused.socket.exists());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(std::fs::read_to_string(&format).unwrap(), NEWER);
}
