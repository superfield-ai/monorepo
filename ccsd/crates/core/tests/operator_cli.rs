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
//!   `deploy-guide.md` template compiles with `ccsd-ctl policy check`.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"))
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
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_ccsd"))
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
    let guide_path = Path::new(env!("CARGO_MANIFEST_DIR"))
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
    let body = body.replace("STORE_ID", &hex(&[9u8; 16]));
    let dir = private_dir();
    let file = dir.path().join("policy.json");
    std::fs::write(&file, body).unwrap();
    let checked = ctl(&["policy", "check", file.to_str().unwrap()]);
    let (out, err) = text(&checked);
    assert!(checked.status.success(), "{out}{err}");
    assert!(out.starts_with("policy epoch 1 compiles"), "{out}");
    // The guide uses the command for both operator steps.
    assert!(guide.contains("ccsd-ctl --socket /var/lib/ccsd/__NAME__/core.sock policy apply"));
    assert!(guide.contains("session bind --workload seed"));
    assert!(guide.contains("session bind --workload server"));
}
