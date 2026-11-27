//! `ccsd-ctl incidents clear` against a running `ccsd` (ADR 0010, feature
//! `ccsd-incident-block-clear-and-remaining-owed-records`). Evidence tier:
//! advisory, local, ONE UID.
//!
//! REAL: the `ccsd` and `ccsd-ctl` binaries and the store on disk. The saved
//! block is made by a library runtime on that store before any daemon starts:
//! it fills the incident store to its bound through the monitor entry point
//! and then sends one more report, which core refuses as `TooManyIncidents`.
//! No monitor process runs, so no source is healthy: the test observes the
//! freeze through the frozen-sources read, never through a grant.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ccsd_core::audit::{Action as AuditAction, AuditRecord};
use ccsd_core::journal::replay_readonly;
use ccsd_core::log_source::Position;
use ccsd_core::policy::{Mode, Policy, SourceMode};
use ccsd_core::runtime::{Config, Incident, MonitorFault, Refusal, Runtime, MAX_INCIDENTS};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const STORE: [u8; 16] = [0x5c; 16];
const SOURCE: &str = "clear-spool";
const LEASE: [u8; 16] = [0x1e; 16];

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn incident(offset: u64, lease: Option<[u8; 16]>) -> Incident {
    Incident {
        source: SOURCE.into(),
        generation: 1,
        at: Position { segment: 0, offset },
        length: 1,
        fingerprint: [7; 32],
        lease,
        detector_version: 1,
    }
}

/// A store whose latch holds the saved block of one refused report: a lease
/// and a source.
fn store_with_a_saved_block(dir: &Path) {
    let mut cfg = Config::new(dir, STORE);
    cfg.admins = BTreeSet::from([me()]);
    cfg.monitors = BTreeSet::from([me()]);
    let rt = Runtime::bootstrap(cfg).unwrap();
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![],
        sources: BTreeMap::from([(SOURCE.to_string(), SourceMode::Mandatory)]),
    };
    rt.apply_policy(me(), &policy.encode()).unwrap();
    // The stored hits all name one other lease: none of them freezes a source,
    // so the block alone freezes it.
    let fill: Vec<Incident> = (0..MAX_INCIDENTS as u64)
        .map(|n| incident(n, Some([0x33; 16])))
        .collect();
    rt.record_incidents(me(), &fill).unwrap();
    assert!(rt.frozen_sources().unwrap().is_empty());
    assert_eq!(
        rt.record_incidents(
            me(),
            &[
                incident(1 << 40, Some(LEASE)),
                incident((1 << 40) + 1, None),
            ],
        )
        .err(),
        Some(Refusal::Monitor(MonitorFault::TooManyIncidents))
    );
    rt.shutdown_clean().unwrap();
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
}

impl Ccsd {
    /// A daemon on `store`. This UID responds always, and administers only
    /// when `admin` says so.
    fn start(socket: &Path, store: &Path, admin: bool) -> Ccsd {
        let _ = std::fs::remove_file(socket);
        let uid = me().to_string();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd"));
        cmd.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--responder", &uid])
            .arg("--store")
            .arg(store)
            .arg("--store-id")
            .arg(hex(&STORE));
        if admin {
            cmd.args(["--admin", &uid]);
        }
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&log);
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
        let mut ccsd = Ccsd {
            child,
            socket: socket.to_path_buf(),
        };
        if rx.recv_timeout(Duration::from_secs(60)).is_err() {
            ccsd.kill();
            panic!("ccsd did not start: {}", log.lock().unwrap());
        }
        ccsd
    }

    /// SIGKILL, as a crash.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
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

    fn frozen(&self) -> Vec<String> {
        match self.call(Message::FrozenSourcesRequest) {
            Message::FrozenSources { sources } => sources,
            other => panic!("{other:?}"),
        }
    }

    /// `ccsd-ctl incidents clear`: success and its output.
    fn clear(&self) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"))
            .arg("--socket")
            .arg(&self.socket)
            .args(["incidents", "clear"])
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The principal and outcome of each audit record of a clear.
fn clears(store: &Path) -> Vec<(u32, u16)> {
    let mut out = Vec::new();
    replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            if r.action == AuditAction::IncidentBlockClear as u8 {
                out.push((r.principal_uid, r.outcome));
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn incidents_clear_lifts_a_saved_block_for_an_administrator_alone_and_is_audited() {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix("ic-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = d.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    store_with_a_saved_block(&store);
    let socket = d.path().join("c.sock");

    // The saved block holds after a restart, and a responder who is no
    // administrator cannot lift it.
    let mut ccsd = Ccsd::start(&socket, &store, false);
    assert_eq!(ccsd.frozen(), [SOURCE]);
    let (ok, text) = ccsd.clear();
    assert!(!ok && text.contains("is not an administrator"), "{text}");
    assert_eq!(ccsd.frozen(), [SOURCE]);
    assert_eq!(clears(&store), [(me(), 141)]);
    ccsd.kill();

    let mut ccsd = Ccsd::start(&socket, &store, true);
    // The kill left an unclean stop: a responder confirms before any clear.
    let (ok, text) = ccsd.clear();
    assert!(!ok && text.contains("ReconcileRequired"), "{text}");
    assert_eq!(ccsd.call(Message::ConfirmReconcile), Message::ControlOk);
    let (ok, text) = ccsd.clear();
    assert!(ok, "{text}");
    assert_eq!(
        text,
        format!("cleared 2\nlease {}\nsource {SOURCE}\n", hex(&LEASE))
    );
    assert!(ccsd.frozen().is_empty());
    // With nothing saved the clear is refused by name.
    let (ok, text) = ccsd.clear();
    assert!(!ok && text.contains("NoIncidentBlock"), "{text}");
    let records = clears(&store);
    assert_eq!(
        records[records.len() - 2..],
        [(me(), 0), (me(), 126)],
        "{records:?}"
    );
    // The clear survives a kill.
    ccsd.kill();
    let ccsd = Ccsd::start(&socket, &store, true);
    assert_eq!(ccsd.call(Message::ConfirmReconcile), Message::ControlOk);
    assert!(ccsd.frozen().is_empty());
    let (ok, text) = ccsd.clear();
    assert!(!ok && text.contains("NoIncidentBlock"), "{text}");
}
