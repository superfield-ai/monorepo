//! The operator's command, `ccsd-ctl`, against a real ccsd daemon (feature
//! `ccsd-operator-cli`).
//!
//! Every test runs the real `ccsd-ctl` binary as a child process. It talks to
//! core only over core's Unix socket, as this test's UID: the development
//! host's one UID is the operator. The daemon is the shipped `ccsd` binary,
//! except in the defeat run, which needs core built with its administrator
//! check skipped and so runs the real `Daemon` and `Runtime` in this process.
//!
//! - `the_operator_applies_a_policy_and_binds_a_session_for_a_named_workload`:
//!   `policy apply` sends the compiled file, and `session bind` binds a
//!   session whose principal is the named UID, not the caller. The bound
//!   session is used over the socket, and the audit names the operator.
//! - `a_caller_that_is_not_an_administrator_is_refused_by_name`: a daemon
//!   with no `--admin` refuses both commands, the output names the caller's
//!   UID and the flag that would admit it, and nothing is prepared. A caller
//!   that is not even an `--allow-uid` is refused by name too.
//! - `defeat_run_without_the_administrator_check_a_non_administrator_binds_a_session`:
//!   the same refused caller against core with the administrator check
//!   skipped. It binds a session for another UID, so the refusal test's
//!   assertion fails.
//! - `the_scaffold_guide_policy_compiles`: the policy file in melt's
//!   `deploy-guide.md` template compiles with `ccsd-ctl policy check`, and
//!   the guide imports the admin password with `vault import`, never a file.
//!
//! `vault import` (feature `ccsd-ctl-imports-admin-password`):
//!
//! - `an_administrator_imports_the_admin_password_once_and_the_verifier_release_succeeds`:
//!   the value on standard input becomes a Tier 1 `melt-pg` entry owned by
//!   the named UID, the vault is created on the way, and the owner then gets
//!   a SCRAM verifier of it. A second import without `--replace` is refused
//!   by name and changes nothing; with `--replace` it makes version 2. No
//!   store file, audit record, daemon log line or command output holds the
//!   value.
//! - `a_terminal_prompt_reads_the_value_once_with_echo_off`: standard input
//!   is a terminal, so the command prompts with echo off, and nothing the
//!   terminal shows holds the value.
//! - `a_non_administrator_import_is_refused_by_name_and_stores_nothing` and
//!   `defeat_run_without_the_administrator_check_a_non_administrator_imports`:
//!   the refusal names the caller and the flag, and with core's administrator
//!   check skipped the same import lands, so the refusal test can fail.
//! - `a_value_given_as_an_argument_or_in_the_environment_is_refused_and_never_shown`:
//!   `--password VALUE`, `--password=VALUE`, `--password-file`, a bare value
//!   and a value in the environment are each refused, the error never holds
//!   the value, and nothing is imported.
//! - `defeat_run_the_no_value_scan_finds_a_planted_value`: the scan the tests
//!   above use finds the value when it is planted in a store file and in a
//!   log line, so it is not blind.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

/// A workload UID that is not this test's UID, and never a real login.
const OTHER: u32 = 4242;
const PATH: &str = "/melt/db/app_rw";
/// A destination string only. Nothing connects to it, and it is never 5432.
const DESTINATION: &str = "127.0.0.1:6553";
const DIGEST: &str = "sha256:0808080808080808080808080808080808080808080808080808080808080808";
/// The Postgres admin role's vault path and provider, as the scaffold guide
/// names them.
const ADMIN_PATH: &str = "/melt/db/postgres";
const PROVIDER: &str = "melt-pg";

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

/// A created store and its ccsd, with this UID as administrator or not.
fn started(sock_dir: &Path, store: &Path, admin: bool) -> Ccsd {
    let mut args = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--test-software-seal".to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
        "--create-store".to_string(),
    ];
    if admin {
        args.extend(["--admin".to_string(), me().to_string()]);
    }
    Ccsd::start(&sock_dir.join("core.sock"), &args)
}

// ---- the tests --------------------------------------------------------------

#[test]
fn the_operator_applies_a_policy_and_binds_a_session_for_a_named_workload() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let id = ccsd.created_store_id();
    let file = store.path().join("policy.json");
    std::fs::write(&file, policy_json(&id, 1, &[me(), OTHER])).unwrap();

    let applied = apply(&ccsd.socket, &file);
    let (out, err) = text(&applied);
    assert!(applied.status.success(), "policy apply: {out}{err}");
    assert!(out.starts_with("applied policy epoch 1, sha256 "), "{out}");
    // The same epoch again is a regression, refused by name.
    let again = apply(&ccsd.socket, &file);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        text(&again).1.contains("PolicyRegression"),
        "{:?}",
        text(&again)
    );

    // A session for this UID: it is bound, live and under the applied policy.
    let (session, incarnation) = bound_ids(&bind(&ccsd.socket, "server", me()));
    match call(
        &ccsd.socket,
        Message::SessionAuthorizeUse {
            session_id: session,
            incarnation_id: incarnation,
            observed_at: now(),
        },
    ) {
        Message::SessionUses {
            session_id,
            policy_epoch,
            expires_at,
        } => {
            assert_eq!(session_id, session);
            assert_eq!(policy_epoch, 1);
            assert!(expires_at > now() && expires_at <= now() + 60);
        }
        other => panic!("the bound session was not usable: {other:?}"),
    }

    // A session for another UID: its principal is that UID, not the caller,
    // so the caller cannot use it.
    let (other_session, other_inc) = bound_ids(&bind(&ccsd.socket, "seed", OTHER));
    match call(
        &ccsd.socket,
        Message::SessionAuthorizeUse {
            session_id: other_session,
            incarnation_id: other_inc,
            observed_at: now(),
        },
    ) {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "UnknownSession"),
        other => panic!("the caller used another UID's session: {other:?}"),
    }

    // Policy decides for the named UID: a UID policy does not name is refused.
    let refused = bind(&ccsd.socket, "worker", OTHER + 1);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        text(&refused).1.contains("NoApplicableAllow"),
        "{:?}",
        text(&refused)
    );
    ccsd.stop();

    let records = audit(&store.path().join("s"));
    let bound_by = |uid: u32, s: [u8; 16]| {
        records.iter().any(|r| {
            r.action == AuditAction::SessionBind as u8
                && r.outcome == OUTCOME_ALLOWED
                && r.principal_uid == uid
                && r.session_id == s
        })
    };
    // The owner's bind, and the operator's record of binding it.
    assert!(bound_by(OTHER, other_session), "no bind under the owner");
    assert!(bound_by(me(), other_session), "no bind under the operator");
    assert!(records
        .iter()
        .any(|r| r.action == AuditAction::PolicyApply as u8
            && r.principal_uid == me()
            && r.outcome == OUTCOME_ALLOWED));
}

/// The wire carries no policy signature. A frame in the old shape, a policy and
/// a signature option, is refused as malformed and no policy is applied.
#[test]
fn a_policy_apply_with_a_bad_signature_is_refused() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let mut s = UnixStream::connect(&ccsd.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    // [1, 32, request_id, [h'010203', []]]
    let mut payload = vec![0x84, 0x01, 0x18, 0x20, 0x50];
    payload.extend_from_slice(&[7u8; 16]);
    payload.extend_from_slice(&[0x82, 0x43, 1, 2, 3, 0x80]);
    let mut wire = (payload.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(&payload);
    s.write_all(&wire).unwrap();
    let reply = read_frame(&mut s).unwrap().message;
    assert!(matches!(reply, Message::Error(_)), "{reply:?}");
    assert!(
        !audit(&store.path().join("s"))
            .iter()
            .any(|r| r.action == AuditAction::PolicyApply as u8),
        "a refused frame applied a policy"
    );
}

#[test]
fn a_caller_that_is_not_an_administrator_is_refused_by_name() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), false);
    let id = ccsd.created_store_id();
    let file = store.path().join("policy.json");
    std::fs::write(&file, policy_json(&id, 1, &[OTHER])).unwrap();
    let who = format!("UID {}", me());
    let fix = format!("--admin {}", me());

    let applied = apply(&ccsd.socket, &file);
    let (out, err) = text(&applied);
    assert_eq!(applied.status.code(), Some(1), "{out}{err}");
    assert!(
        err.contains(&who) && err.contains("not an administrator"),
        "{err}"
    );
    assert!(err.contains(&fix), "{err}");

    let bound = bind(&ccsd.socket, "seed", OTHER);
    let (out, err) = text(&bound);
    assert_eq!(bound.status.code(), Some(1), "{out}{err}");
    assert!(
        out.is_empty(),
        "a refused bind printed session flags: {out}"
    );
    assert!(
        err.contains(&who) && err.contains("not an administrator"),
        "{err}"
    );
    assert!(err.contains(&fix), "{err}");
    ccsd.stop();

    // Nothing was prepared or bound, and the refusal is audited under the caller.
    let records = audit(&store.path().join("s"));
    assert!(!records.iter().any(|r| r.outcome == OUTCOME_ALLOWED
        && (r.action == AuditAction::SessionPrepare as u8
            || r.action == AuditAction::SessionBind as u8
            || r.action == AuditAction::PolicyApply as u8)));
    assert!(records
        .iter()
        .any(|r| r.action == AuditAction::SessionBind as u8
            && r.principal_uid == me()
            && r.outcome != OUTCOME_ALLOWED));

    // A caller that is not an --allow-uid is refused at the socket, by name.
    let sock_dir = private_dir();
    let ccsd = Ccsd::start(
        &sock_dir.path().join("core.sock"),
        &["--allow-uid".to_string(), OTHER.to_string()],
    );
    let bound = bind(&ccsd.socket, "seed", OTHER);
    let err = text(&bound).1;
    assert_eq!(bound.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&who) && err.contains("not an --allow-uid"),
        "{err}"
    );
    ccsd.stop();
}

/// Separate accounts (ccsd ADR 0035, item 14): the administrator renews, over core's socket, a session whose principal
/// is another UID, past the 60 seconds a bound session lasts. The owner's UID is `OTHER`, which this process is not.
#[test]
fn an_administrator_renews_the_session_of_another_uid_past_60_seconds() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let id = ccsd.created_store_id();
    let file = store.path().join("policy.json");
    std::fs::write(&file, policy_json(&id, 1, &[OTHER])).unwrap();
    assert!(apply(&ccsd.socket, &file).status.success());
    let (session, incarnation) = bound_ids(&bind(&ccsd.socket, "seed", OTHER));
    let bound_at = now();
    // `session bind` derives the service ID from the workload name. The renewal names the same binding.
    let service = ccsd_core::broker_supervisor::workload_service_id("seed");
    let renew = |observed_at: u64| {
        call(
            &ccsd.socket,
            Message::OperatorSessionRenew {
                owner_uid: OTHER,
                session_id: session,
                incarnation_id: incarnation,
                service_id: service,
                digest: [8u8; 32],
                observed_at,
            },
        )
    };
    // Three renewals, 21 seconds apart: the session is alive 63 seconds after its bind.
    let mut last = 0;
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(21));
        match renew(now()) {
            Message::SessionRenewed {
                session_id,
                expires_at,
            } => {
                assert_eq!(session_id, session);
                assert!(expires_at > last, "{expires_at} after {last}");
                last = expires_at;
            }
            other => panic!("the administrator's renewal was refused: {other:?}"),
        }
    }
    assert!(now() >= bound_at + 63);
    assert!(
        last > now() + 30,
        "the session ends at {last}, now {}",
        now()
    );
    // A renewal that names another UID as the owner finds no such session.
    match call(
        &ccsd.socket,
        Message::OperatorSessionRenew {
            owner_uid: OTHER + 1,
            session_id: session,
            incarnation_id: incarnation,
            service_id: service,
            digest: [8u8; 32],
            observed_at: now(),
        },
    ) {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "UnknownSession"),
        other => panic!("{other:?}"),
    }
    ccsd.stop();
    let renewals = audit(&store.path().join("s"))
        .into_iter()
        .filter(|r| r.action == AuditAction::SessionRenew as u8 && r.outcome == OUTCOME_ALLOWED)
        .collect::<Vec<_>>();
    assert_eq!(renewals.len(), 3);
    assert!(renewals.iter().all(|r| r.principal_uid == me()));
}

/// A peer that is not an administrator cannot renew another UID's session: the refusal is audited under that peer.
#[test]
fn a_caller_that_is_not_an_administrator_cannot_renew_for_another_uid() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), false);
    match call(
        &ccsd.socket,
        Message::OperatorSessionRenew {
            owner_uid: OTHER,
            session_id: [3u8; 16],
            incarnation_id: [4u8; 16],
            service_id: [5u8; 16],
            digest: [8u8; 32],
            observed_at: now(),
        },
    ) {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "Unauthorized"),
        other => panic!("{other:?}"),
    }
    ccsd.stop();
    assert!(audit(&store.path().join("s"))
        .iter()
        .any(|r| r.action == AuditAction::SessionRenew as u8
            && r.principal_uid == me()
            && r.outcome != OUTCOME_ALLOWED));
}

/// Core in this process: `OTHER` is its only administrator, so this test's
/// UID is not one. Binds a session for `OTHER` as this UID with `ccsd-ctl`.
fn bind_as_a_non_administrator(defeat: bool) -> Output {
    let (sock_dir, store) = (private_dir(), private_dir());
    let store_id = [7u8; 16];
    let mut cfg = RuntimeConfig::new(store.path(), store_id);
    cfg.admins = BTreeSet::from([OTHER]);
    cfg.defeat_operator_admin = defeat;
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let policy = Policy {
        store_id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "melt-db".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([OTHER]),
                paths: BTreeSet::from([PATH.to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from(["connect".to_string()])),
                destinations: Some(BTreeSet::from([DESTINATION.to_string()])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    };
    rt.apply_policy(OTHER, &policy.encode()).unwrap();
    let socket = sock_dir.path().join("core.sock");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(Arc::clone(&rt))
        .with_log_sink(Arc::new(|_| {}));
        tokio.spawn(daemon.run());
    }
    let out = bind(&socket, "seed", OTHER);
    tokio.shutdown_timeout(Duration::from_secs(5));
    out
}

#[test]
fn defeat_run_without_the_administrator_check_a_non_administrator_binds_a_session() {
    // Undefeated, the same core refuses this caller by name.
    let refused = bind_as_a_non_administrator(false);
    assert_eq!(refused.status.code(), Some(1), "{:?}", text(&refused));
    assert!(text(&refused).1.contains("not an administrator"));
    // Defeated, a non-administrator binds a session for another UID, so the
    // refusal test's assertions fail.
    let defeated = bind_as_a_non_administrator(true);
    assert!(
        defeated.status.success(),
        "the defeat did not bind: {:?}",
        text(&defeated)
    );
    let _ = bound_ids(&defeated);
}

#[test]
fn the_scaffold_guide_policy_compiles() {
    let guide_path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../../melt/crates/melt-cli/templates/deploy-guide.md");
    let guide = std::fs::read_to_string(&guide_path).unwrap();
    // The heredoc's lines, up to its `EOF`, without the list item's indent.
    let body: String = guide
        .lines()
        .skip_while(|l| !l.ends_with("<<'EOF'"))
        .skip(1)
        .take_while(|l| l.trim() != "EOF")
        .map(|l| format!("{}\n", l.trim_start()))
        .collect();
    assert!(
        !body.is_empty(),
        "the guide writes its policy file with a heredoc"
    );
    let body = body
        .replace("STORE_ID", &hex(&[9u8; 16]))
        .replace("OPERATOR_UID", "1000");
    let dir = private_dir();
    let file = dir.path().join("policy.json");
    std::fs::write(&file, body).unwrap();
    let checked = ctl(&["policy", "check", file.to_str().unwrap()]);
    let (out, err) = text(&checked);
    assert!(checked.status.success(), "{out}{err}");
    assert!(out.starts_with("policy epoch 1 compiles"), "{out}");
    // The guide uses the command for both operator steps.
    assert!(guide.contains("ccsd-ctl --socket __HOST_DIR__/ccsd/core.sock policy apply"));
    assert!(guide.contains("session keep --workload schema"));
    assert!(guide.contains("session keep --workload server"));
    // The admin password reaches CCSD through the shipped import, with the
    // flags this binary takes, and is never a host file.
    assert!(guide.contains(
        "ccsd-ctl --socket \"$sock\" vault import --path /melt/db/postgres \\\n     --owner-uid \"$(id -u)\" --tier 1 --provider melt-pg"
    ));
    assert!(!guide.contains("pgpass"));
    // The import line parses as `vault import` arguments.
    let line = "--path /melt/db/postgres --owner-uid 1000 --tier 1 --provider melt-pg";
    ccsd_core::operator_import::parse_import_args(line.split(' ').map(String::from)).unwrap();
}

// ---- vault import -----------------------------------------------------------

/// A fresh random password, printable, as an operator would paste one.
fn password() -> String {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).unwrap();
    format!("SYNTH-{}", hex(&raw))
}

/// The arguments of `vault import` for [`ADMIN_PATH`], owned by `owner`.
fn import_args(socket: &Path, owner: u32) -> Vec<String> {
    [
        "--socket",
        socket.to_str().unwrap(),
        "vault",
        "import",
        "--path",
        ADMIN_PATH,
        "--owner-uid",
        &owner.to_string(),
        "--tier",
        "1",
        "--provider",
        PROVIDER,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Runs `ccsd-ctl` with `args`, `stdin` piped in, and `env` as its whole
/// environment.
fn ctl_with(args: &[String], stdin: &[u8], env: &[(&str, &str)]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    // A refused command may exit before it reads: a broken pipe is fine.
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

/// Every place the tests look for a value: each store file, each audit
/// record's bytes, and each text (log lines and command output). Returns
/// what held it.
fn holders(store: &Path, texts: &[&str], value: &str) -> Vec<String> {
    let needle = value.as_bytes();
    let has = |b: &[u8]| b.windows(needle.len()).any(|w| w == needle);
    let mut out = Vec::new();
    let mut stack = vec![store.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| has(&b)) {
                out.push(p.display().to_string());
            }
        }
    }
    if store.join("journal.log").exists() {
        ccsd_core::journal::replay_readonly(&store.join("journal.log"), |_, a| {
            if let Some(sa) = a {
                if has(&sa.bytes) {
                    out.push("an audit record".into());
                }
            }
            Ok(())
        })
        .unwrap();
    }
    for (i, t) in texts.iter().enumerate() {
        if has(t.as_bytes()) {
            out.push(format!("text {i}"));
        }
    }
    out
}

/// `the UID's allowed VaultImport records`, by count.
fn imports_allowed(store: &Path, uid: u32) -> usize {
    audit(store)
        .iter()
        .filter(|r| {
            r.action == AuditAction::VaultImport as u8
                && r.outcome == OUTCOME_ALLOWED
                && r.principal_uid == uid
        })
        .count()
}

/// A policy that lets `uid` have a SCRAM verifier of [`ADMIN_PATH`].
fn verifier_policy_json(store_id: &[u8; 16], uid: u32) -> String {
    format!(
        r#"{{
  "store_id": "{}",
  "policy_epoch": 1,
  "roster_epoch": 1,
  "rules": [
    {{
      "id": "melt-db-bootstrap",
      "kind": "allow",
      "actions": ["release"],
      "uids": [{uid}],
      "paths": ["{ADMIN_PATH}"],
      "tiers": [1],
      "delivery_modes": ["scram-verifier"]
    }}
  ]
}}
"#,
        hex(store_id)
    )
}

/// A created store and its ccsd: this UID administrator and the Postgres
/// broker of [`PROVIDER`], so a verifier of a `melt-pg` entry can be released.
fn started_pg(sock_dir: &Path, store: &Path) -> Ccsd {
    let me = me().to_string();
    let args = vec![
        "--allow-uid".to_string(),
        me.clone(),
        "--test-software-seal".to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
        "--create-store".to_string(),
        "--admin".to_string(),
        me.clone(),
        "--pg-broker".to_string(),
        format!("{me}={PROVIDER}"),
    ];
    Ccsd::start(&sock_dir.join("core.sock"), &args)
}

#[test]
fn an_administrator_imports_the_admin_password_once_and_the_verifier_release_succeeds() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started_pg(sock_dir.path(), store.path());
    let id = ccsd.created_store_id();
    let file = store.path().join("policy.json");
    std::fs::write(&file, verifier_policy_json(&id, me())).unwrap();
    assert!(apply(&ccsd.socket, &file).status.success());
    let pw = password();
    let args = import_args(&ccsd.socket, me());

    // The first import makes the vault and version 1.
    let first = ctl_with(&args, format!("{pw}\n").as_bytes(), &[]);
    let (out1, err1) = text(&first);
    assert!(first.status.success(), "{out1}{err1}");
    assert_eq!(
        out1.trim(),
        format!(
            "imported {ADMIN_PATH} version 1 for UID {}, tier 1, provider {PROVIDER}",
            me()
        )
    );
    assert!(err1.contains("created the vault"), "{err1}");

    // The owner gets a verifier of it, never the password.
    let verifier = match call(
        &ccsd.socket,
        Message::ScramVerifierRelease {
            path: ADMIN_PATH.into(),
        },
    ) {
        Message::ScramVerifierReleased {
            path,
            version,
            verifier,
        } => {
            assert_eq!((path.as_str(), version), (ADMIN_PATH, 1));
            String::from_utf8(verifier.expose().to_vec()).unwrap()
        }
        other => panic!("no verifier after the import: {other:?}"),
    };
    assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier}");
    assert!(!verifier.contains(&pw));

    // A second import of the same path is refused by name and changes nothing.
    let other_pw = password();
    let again = ctl_with(&args, format!("{other_pw}\n").as_bytes(), &[]);
    let (out2, err2) = text(&again);
    assert_eq!(again.status.code(), Some(1), "{out2}{err2}");
    assert!(out2.is_empty(), "{out2}");
    assert!(
        err2.contains("already holds an active version") && err2.contains("--replace"),
        "{err2}"
    );
    match call(
        &ccsd.socket,
        Message::ScramVerifierRelease {
            path: ADMIN_PATH.into(),
        },
    ) {
        Message::ScramVerifierReleased { version, .. } => assert_eq!(version, 1),
        other => panic!("{other:?}"),
    }

    // `--replace` says so, and makes version 2.
    let mut replace = args.clone();
    replace.push("--replace".into());
    let replaced = ctl_with(&replace, format!("{other_pw}\n").as_bytes(), &[]);
    let (out3, err3) = text(&replaced);
    assert!(replaced.status.success(), "{out3}{err3}");
    assert!(out3.contains("version 2"), "{out3}");
    assert!(!err3.contains("created the vault"), "{err3}");

    let log = ccsd.stderr.lock().unwrap().clone();
    ccsd.stop();
    let s = store.path().join("s");
    assert_eq!(imports_allowed(&s, me()), 2);
    for value in [&pw, &other_pw] {
        let found = holders(&s, &[&log, &out1, &err1, &out2, &err2, &out3, &err3], value);
        assert!(found.is_empty(), "the value is in {found:?}");
    }
}

#[test]
fn a_non_administrator_import_is_refused_by_name_and_stores_nothing() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), false);
    let pw = password();
    let refused = ctl_with(
        &import_args(&ccsd.socket, me()),
        format!("{pw}\n").as_bytes(),
        &[],
    );
    let (out, err) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains(&format!("UID {}", me())) && err.contains("not an administrator"),
        "{err}"
    );
    assert!(err.contains(&format!("--admin {}", me())), "{err}");
    let log = ccsd.stderr.lock().unwrap().clone();
    ccsd.stop();
    let s = store.path().join("s");
    assert_eq!(imports_allowed(&s, me()), 0);
    assert!(!audit(&s)
        .iter()
        .any(|r| r.action == AuditAction::VaultInit as u8 && r.outcome == OUTCOME_ALLOWED));
    let found = holders(&s, &[&log, &out, &err], &pw);
    assert!(found.is_empty(), "the value is in {found:?}");
}

/// Core in this process with `OTHER` its only administrator and a vault
/// `OTHER` made, so this test's UID is not an administrator. Imports as this
/// UID with `ccsd-ctl`, and returns the output and whether the entry exists.
fn import_as_a_non_administrator(defeat: bool) -> (Output, bool) {
    let (sock_dir, store) = (private_dir(), private_dir());
    let mut cfg = RuntimeConfig::new(store.path(), [7u8; 16]);
    cfg.admins = BTreeSet::from([OTHER]);
    cfg.defeat_operator_admin = defeat;
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    rt.init_vault(OTHER).unwrap();
    let socket = sock_dir.path().join("core.sock");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(Arc::clone(&rt))
        .with_log_sink(Arc::new(|_| {}));
        tokio.spawn(daemon.run());
    }
    let out = ctl_with(&import_args(&socket, OTHER), b"SYNTH-defeat\n", &[]);
    let exists = rt.inspect_secret(OTHER, ADMIN_PATH).is_ok();
    tokio.shutdown_timeout(Duration::from_secs(5));
    (out, exists)
}

#[test]
fn defeat_run_without_the_administrator_check_a_non_administrator_imports() {
    // Undefeated, the same core refuses this caller by name and stores nothing.
    let (refused, exists) = import_as_a_non_administrator(false);
    assert_eq!(refused.status.code(), Some(1), "{:?}", text(&refused));
    assert!(text(&refused).1.contains("not an administrator"));
    assert!(!exists);
    // Defeated, the non-administrator's import lands, so the refusal test's
    // assertions fail.
    let (defeated, exists) = import_as_a_non_administrator(true);
    assert!(
        defeated.status.success(),
        "the defeat did not import: {:?}",
        text(&defeated)
    );
    assert!(exists);
}

#[test]
fn a_value_given_as_an_argument_or_in_the_environment_is_refused_and_never_shown() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let pw = password();
    let base = import_args(&ccsd.socket, me());
    let with = |extra: &[&str]| {
        let mut a = base.clone();
        a.extend(extra.iter().map(|s| s.to_string()));
        a
    };
    let mut texts = Vec::new();
    for (args, why) in [
        (with(&["--password", &pw]), "--password is refused"),
        (
            with(&[&format!("--password={pw}")]),
            "--password is refused",
        ),
        (
            with(&["--password-file", &pw]),
            "--password-file is refused",
        ),
        (with(&["--secret", &pw]), "--secret is refused"),
        (with(&[&pw]), "unknown argument at position"),
    ] {
        let o = ctl_with(&args, b"", &[]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{out}{err}");
        assert!(err.contains(why), "{err}");
        texts.push(out);
        texts.push(err);
    }
    // The environment is never read: with the value only there, standard
    // input is empty and the import is refused.
    for var in ["CCSD_PASSWORD", "PGPASSWORD", "CCSD_SECRET"] {
        let o = ctl_with(&base, b"", &[(var, &pw)]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{out}{err}");
        assert!(err.contains("no value on standard input"), "{err}");
        texts.push(out);
        texts.push(err);
    }
    // Two lines are refused, and neither is shown.
    let o = ctl_with(&base, format!("{pw}\n{pw}\n").as_bytes(), &[]);
    assert_eq!(o.status.code(), Some(2));
    let (out, err) = text(&o);
    assert!(err.contains("more than one line"), "{err}");
    texts.push(out);
    texts.push(err);

    let log = ccsd.stderr.lock().unwrap().clone();
    ccsd.stop();
    let s = store.path().join("s");
    assert_eq!(imports_allowed(&s, me()), 0, "a refused import landed");
    let mut all: Vec<&str> = texts.iter().map(String::as_str).collect();
    all.push(&log);
    let found = holders(&s, &all, &pw);
    assert!(found.is_empty(), "the value is in {found:?}");
}

/// A new pseudo-terminal: the controller and the path of its other end.
fn pty() -> (std::fs::File, PathBuf) {
    use std::os::fd::FromRawFd;
    // SAFETY: plain libc calls on a descriptor this function owns.
    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(fd), 0);
        assert_eq!(libc::unlockpt(fd), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
        let path = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_string_lossy()
            .into_owned();
        (std::fs::File::from_raw_fd(fd), PathBuf::from(path))
    }
}

/// Reads what the terminal shows until `until` is in it, the terminal
/// closes, or 30 seconds pass.
fn read_terminal(controller: &mut std::fs::File, seen: &mut Vec<u8>, until: &str) {
    use std::os::fd::AsRawFd;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !String::from_utf8_lossy(seen).contains(until) && Instant::now() < deadline {
        let mut p = libc::pollfd {
            fd: controller.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut p, 1, 200) } <= 0 {
            continue;
        }
        let mut buf = [0u8; 512];
        match controller.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
}

#[test]
fn a_terminal_prompt_reads_the_value_once_with_echo_off() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let pw = password();
    let (mut controller, terminal) = pty();
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&terminal)
            .unwrap()
    };
    let child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(import_args(&ccsd.socket, me()))
        .env_clear()
        .stdin(open())
        .stdout(Stdio::piped())
        .stderr(open())
        .spawn()
        .unwrap();
    let mut seen = Vec::new();
    // The prompt comes after echo is off, so the value is typed only then.
    read_terminal(&mut controller, &mut seen, "(not echoed): ");
    assert!(
        String::from_utf8_lossy(&seen).contains(&format!("value for {ADMIN_PATH}")),
        "no prompt: {}",
        String::from_utf8_lossy(&seen)
    );
    controller.write_all(format!("{pw}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    read_terminal(&mut controller, &mut seen, "\u{0}never");
    let (stdout, _) = text(&out);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&seen)
    );
    assert!(stdout.contains("version 1"), "{stdout}");
    let shown = String::from_utf8_lossy(&seen).into_owned();
    let log = ccsd.stderr.lock().unwrap().clone();
    ccsd.stop();
    let s = store.path().join("s");
    assert_eq!(imports_allowed(&s, me()), 1);
    let found = holders(&s, &[&shown, &stdout, &log], &pw);
    assert!(found.is_empty(), "the value is in {found:?}: {shown}");
}

#[test]
fn defeat_run_the_no_value_scan_finds_a_planted_value() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let pw = password();
    let o = ctl_with(
        &import_args(&ccsd.socket, me()),
        format!("{pw}\n").as_bytes(),
        &[],
    );
    assert!(o.status.success(), "{:?}", text(&o));
    ccsd.stop();
    let s = store.path().join("s");
    assert!(holders(&s, &[], &pw).is_empty());
    // Planted in a store file and in a log line, the scan finds both.
    let planted = s.join("planted");
    std::fs::write(&planted, format!("x{pw}x")).unwrap();
    let log = format!("refused request: {pw}");
    let found = holders(&s, &["clean", &log], &pw);
    assert!(found.contains(&planted.display().to_string()), "{found:?}");
    assert!(found.contains(&"text 1".to_string()), "{found:?}");
}

// ---- the scaffold guide's `secret store` command ---------------------------

/// The scaffold guide's text.
fn scaffold_guide() -> String {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../../melt/crates/melt-cli/templates/deploy-guide.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Takes the `secret store` command from the guide's text, checks that it names
/// `--socket` before the subcommand, fills its placeholders, runs it against
/// `ccsd` with the value on standard input, and checks that it stored the
/// value and exited 0. The error says which check failed.
fn guide_secret_store_runs(guide: &str, socket: &Path, store_dir: &Path) -> Result<(), String> {
    let line = guide
        .lines()
        .find(|l| l.contains("ccsd-ctl") && l.contains("secret store"))
        .ok_or("the guide has no `secret store` command")?;
    let from = line.find("ccsd-ctl").unwrap();
    let command = line[from..]
        .split('`')
        .next()
        .ok_or("the `secret store` command is not in backticks")?;
    let words: Vec<&str> = command.split_whitespace().collect();
    let at = words.iter().position(|w| *w == "secret");
    let flag = words.iter().position(|w| *w == "--socket");
    match (flag, at) {
        (Some(f), Some(s)) if f < s && f + 1 < s => {}
        _ => return Err(format!("`--socket PATH` is not before `secret`: {command}")),
    }
    let flag = flag.unwrap();
    let secret_path = "/melt/test/model-key";
    let value = "synthetic-worker-secret-value";
    let args: Vec<String> = words[1..]
        .iter()
        .enumerate()
        .map(|(i, w)| match *w {
            _ if i == flag => socket.display().to_string(),
            "SECRET_PATH" => secret_path.to_string(),
            "UID" => me().to_string(),
            other => other.to_string(),
        })
        .collect();
    let o = ctl_with(&args, format!("{value}\n").as_bytes(), &[]);
    let (out, err) = text(&o);
    if !o.status.success() {
        return Err(format!("the command failed: {out}{err}"));
    }
    let want = format!("stored {secret_path} version 1 for UID {}", me());
    if out.trim() != want {
        return Err(format!("unexpected output: {out}{err}"));
    }
    // The value is in no output and no store file.
    let held = holders(
        &store_dir.join("s"),
        &[&out, &err],
        "synthetic-worker-secret-value",
    );
    // The vault holds it encrypted, so no plain copy is expected anywhere.
    if !held.is_empty() {
        return Err(format!("the value is in {held:?}"));
    }
    Ok(())
}

#[test]
fn the_scaffold_guide_secret_store_command_names_the_socket_and_stores_the_value() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let guide = scaffold_guide();
    guide_secret_store_runs(&guide, &ccsd.socket, store.path()).unwrap();
}

#[test]
fn defeat_run_a_guide_command_without_the_socket_fails_the_secret_store_check() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = started(sock_dir.path(), store.path(), true);
    let guide = scaffold_guide();
    // Remove `--socket PATH` from the `secret store` line only.
    let socket = "--socket __HOST_DIR__/ccsd/core.sock ";
    let defeated: String = guide
        .lines()
        .map(|l| {
            if l.contains("secret store") {
                assert!(l.contains(socket), "the guide's command names its socket");
                format!("{}\n", l.replacen(socket, "", 1))
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    let e = guide_secret_store_runs(&defeated, &ccsd.socket, store.path()).unwrap_err();
    assert!(e.contains("`--socket PATH` is not before `secret`"), "{e}");
}
