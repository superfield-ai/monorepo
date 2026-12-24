//! `ccsd-ctl reconcile confirm` finishes the recovery of a power loss, against
//! the real `ccsd` and `ccsd-ctl` binaries (feature
//! `ccsd-power-loss-recovery-completes`, ADR 0010).
//!
//! The power loss is SIMULATED: `ccsd` gets SIGKILL, so its store has no
//! clean-shutdown marker. No host loses power and no unsynced page is dropped
//! here (`journal_group_process.rs` cuts the journal for that). Evidence
//! tier: advisory, local, ONE UID. A second responder UID is only named by a
//! flag, so the test's own UID can be refused as a non-responder.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

/// A UID that is not this test's UID, and never a real login.
const OTHER: u32 = 4242;
const PATH: &str = "/melt/db/app_rw";
/// A destination string only. Nothing connects to it, and it is never 5432.
const DESTINATION: &str = "127.0.0.1:6553";
const DIGEST: &str = "sha256:0808080808080808080808080808080808080808080808080808080808080808";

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

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    assert_eq!(s.len(), 32, "{s:?}");
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

/// A fresh directory with core-only permissions, as `--store` requires.
fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// The policy authoring file: `uids` may use [`PATH`] through a broker.
fn policy_json(store_id: &[u8; 16], epoch: u64, uids: &[u32]) -> String {
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    format!(
        r#"{{
  "store_id": "{}",
  "policy_epoch": {epoch},
  "roster_epoch": 1,
  "rules": [
    {{
      "id": "melt-db",
      "kind": "allow",
      "actions": ["authorize"],
      "uids": [{}],
      "paths": ["{PATH}"],
      "tiers": [1],
      "max_local_lifetime_secs": 60,
      "scopes": ["connect"],
      "destinations": ["{DESTINATION}"],
      "delivery_modes": ["ccsd-proxy"]
    }}
  ]
}}
"#,
        hex(store_id),
        uids.join(", ")
    )
}

/// Runs `ccsd-ctl` with `args` as this test's UID.
fn ctl(args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .expect("run ccsd-ctl")
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn apply(socket: &Path, file: &Path) -> Output {
    ctl(&[
        "--socket",
        socket.to_str().unwrap(),
        "policy",
        "apply",
        file.to_str().unwrap(),
    ])
}

fn bind(socket: &Path, workload: &str, uid: u32) -> Output {
    ctl(&[
        "--socket",
        socket.to_str().unwrap(),
        "session",
        "bind",
        "--workload",
        workload,
        "--uid",
        &uid.to_string(),
        "--path",
        PATH,
        "--destination",
        DESTINATION,
        "--scope",
        "connect",
        "--digest",
        DIGEST,
    ])
}

/// The session and incarnation IDs `session bind` printed for the broker.
fn bound_ids(o: &Output) -> ([u8; 16], [u8; 16]) {
    let (out, err) = text(o);
    assert!(o.status.success(), "session bind failed: {out}{err}");
    let words: Vec<&str> = out.split_whitespace().collect();
    match words.as_slice() {
        ["--session-id", s, "--incarnation-id", i] => (unhex16(s), unhex16(i)),
        other => panic!("unexpected bind output {other:?}"),
    }
}

/// One request frame from this process, whose UID is the peer core sees.
fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    let mut request_id = [0u8; 16];
    getrandom::fill(&mut request_id).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id,
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn audit(store: &Path) -> Vec<AuditRecord> {
    let mut out = Vec::new();
    ccsd_core::journal::replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(sa) = a {
            out.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

// ---- the ccsd process -------------------------------------------------------

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(socket: &Path, args: &[String]) -> Ccsd {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(args)
            .env_clear()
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

    /// The store ID `--create-store` printed.
    fn created_store_id(&self) -> [u8; 16] {
        let err = self.stderr.lock().unwrap().clone();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        unhex16(line.rsplit(' ').next().unwrap())
    }

    /// SIGKILL: no clean-shutdown marker is written, as in a power loss.
    fn power_loss(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        std::fs::remove_file(&self.socket).unwrap();
    }

    /// Stops ccsd with SIGTERM, the pid this test started.
    fn stop(mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!self.socket.exists(), "ccsd left its socket behind");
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

fn confirm(socket: &Path) -> Output {
    ctl(&["--socket", socket.to_str().unwrap(), "reconcile", "confirm"])
}

/// A refused command: exit 1, nothing on standard output, and the reason.
fn refusal(o: &Output) -> String {
    let (out, err) = text(o);
    assert_eq!(o.status.code(), Some(1), "{out}{err}");
    assert!(out.is_empty(), "a refused command printed output: {out}");
    err
}

fn authorize(socket: &Path, (session_id, incarnation_id): ([u8; 16], [u8; 16])) -> Message {
    call(
        socket,
        Message::SessionAuthorizeUse {
            session_id,
            incarnation_id,
            observed_at: now(),
        },
    )
}

/// The principal and outcome of each audit record of a reconcile confirm.
fn confirms(store: &Path) -> Vec<(u32, u16)> {
    audit(store)
        .iter()
        .filter(|r| r.action == AuditAction::ReconcileConfirm as u8)
        .map(|r| (r.principal_uid, r.outcome))
        .collect()
}

#[test]
fn reconcile_confirm_finishes_a_power_loss_recovery_and_the_audit_shows_it() {
    let (sock_dir, dir) = (private_dir(), private_dir());
    let socket = sock_dir.path().join("core.sock");
    let store = dir.path().join("s");
    let uid = me().to_string();
    let other = OTHER.to_string();
    // The denied outcomes core records: no code of its own for a state.
    let (not_responder, not_pending) = (OUTCOME_DENIED_BASE + 41, OUTCOME_DENIED_BASE);
    let args = |extra: &[&str]| -> Vec<String> {
        let mut a = vec![
            "--test-software-seal".to_string(),
            "--store".to_string(),
            store.display().to_string(),
        ];
        a.extend(extra.iter().map(|s| s.to_string()));
        a
    };

    // A serving core with one live session.
    let ccsd = Ccsd::start(
        &socket,
        &args(&["--create-store", "--allow-uid", &uid, "--admin", &uid]),
    );
    let id = ccsd.created_store_id();
    let file = dir.path().join("policy.json");
    std::fs::write(&file, policy_json(&id, 1, &[me()])).unwrap();
    let applied = apply(&ccsd.socket, &file);
    assert!(applied.status.success(), "{:?}", text(&applied));
    let old = bound_ids(&bind(&ccsd.socket, "server", me()));
    assert!(matches!(
        authorize(&ccsd.socket, old),
        Message::SessionUses { .. }
    ));
    ccsd.power_loss();
    let id_hex = hex(&id);

    // Restart with another UID as the only responder. This UID administers
    // core and is refused by name, and core still grants nothing.
    let ccsd = Ccsd::start(
        &socket,
        &args(&[
            "--store-id",
            &id_hex,
            "--allow-uid",
            &uid,
            "--allow-uid",
            &other,
            "--admin",
            &uid,
            "--responder",
            &other,
        ]),
    );
    let err = refusal(&confirm(&ccsd.socket));
    assert!(
        err.contains(&format!("UID {uid}")) && err.contains("is not a responder"),
        "{err}"
    );
    assert!(err.contains(&format!("--responder {uid}")), "{err}");
    let err = refusal(&bind(&ccsd.socket, "server", me()));
    assert!(err.contains("ReconcileRequired"), "{err}");
    assert_eq!(confirms(&store), [(me(), not_responder)]);
    ccsd.power_loss();

    // Restart with this UID as the responder: the recovery, step by step.
    let responder = args(&[
        "--store-id",
        &id_hex,
        "--allow-uid",
        &uid,
        "--admin",
        &uid,
        "--responder",
        &uid,
    ]);
    let ccsd = Ccsd::start(&socket, &responder);
    let err = refusal(&bind(&ccsd.socket, "server", me()));
    assert!(err.contains("ReconcileRequired"), "{err}");

    // A word too many sends nothing.
    let extra = ctl(&[
        "--socket",
        ccsd.socket.to_str().unwrap(),
        "reconcile",
        "confirm",
        "now",
    ]);
    assert_eq!(extra.status.code(), Some(2), "{:?}", text(&extra));
    assert_eq!(confirms(&store), [(me(), not_responder)]);

    let done = confirm(&ccsd.socket);
    let (out, err) = text(&done);
    assert!(done.status.success(), "{out}{err}");
    assert_eq!(
        out,
        "reconcile confirmed. No session was revived and no denial was lifted.\n"
    );
    // Core grants again, and the session from before the loss stays closed.
    let new = bound_ids(&bind(&ccsd.socket, "server", me()));
    assert!(matches!(
        authorize(&ccsd.socket, new),
        Message::SessionUses { .. }
    ));
    assert!(matches!(
        authorize(&ccsd.socket, old),
        Message::RuntimeRefused { .. }
    ));

    // With nothing pending the confirm is refused by name.
    let err = refusal(&confirm(&ccsd.socket));
    assert!(
        err.contains("State(Normal): no reconcile is pending"),
        "{err}"
    );
    ccsd.stop();

    // A clean stop leaves nothing to confirm after the next start.
    let ccsd = Ccsd::start(&socket, &responder);
    let err = refusal(&confirm(&ccsd.socket));
    assert!(err.contains("no reconcile is pending"), "{err}");
    ccsd.stop();

    // The audit shows each attempt, by whom and with what result.
    assert_eq!(
        confirms(&store),
        [
            (me(), not_responder),
            (me(), OUTCOME_ALLOWED),
            (me(), not_pending),
            (me(), not_pending),
        ]
    );

    // A caller that is not even an --allow-uid is refused at the socket.
    let ccsd = Ccsd::start(&socket, &["--allow-uid".to_string(), other]);
    let err = refusal(&confirm(&ccsd.socket));
    assert!(
        err.contains("not an --allow-uid") && err.contains("--responder"),
        "{err}"
    );
    ccsd.stop();
}
