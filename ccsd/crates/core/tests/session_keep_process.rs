//! `ccsd-ctl session keep` keeps a hand-bound broker session alive (feature
//! `ccsd-hand-bound-db-session-renewal`, ADR 0035, items 11 and 12).
//!
//! REAL: the shipped `ccsd`, `ccsd-ctl` and `ccsd-pg-broker` as processes, the system clock, and a Postgres from melt
//! testpg. The host is set up with the commands of melt `docs/design/deploy.md`, "Operator order for a new host":
//! `ccsd`, `vault import`, `policy apply`, then `session keep` with the broker command. The job is a passwordless
//! login through the broker's socket, and the audit is read from core's signed journal. The waits are real: a
//! session lasts 60 seconds.
//!
//! NOT PROVEN (evidence tier: advisory, local): one UID is administrator, session owner, broker, workload and
//! responder. A crash of core is simulated with SIGKILL. No host is rebooted.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
use ccsd_core::journal::{CloseReason, Event};
use ccsd_core::runtime::verify_audit_trail;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use fallible_iterator::FallibleIterator;
use melt_runtime::testpg::{TestPg, USER};
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;

const PATH: &str = "/melt/db/postgres";
const PROVIDER: &str = "melt-pg";
const SCOPE: &str = "connect";
/// The number in the broker's socket name. No TCP port is opened.
const NUMBER: &str = "6577";
const WORKLOAD: &str = "pg-admin";
const DIGEST: [u8; 32] = [8; 32];
/// The session window core grants, the longest there is.
const WINDOW: u64 = 60;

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

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn pg() -> &'static TestPg {
    static PG: OnceLock<TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn upstream() -> String {
    format!("{}:{}", pg().host, pg().port)
}

fn wait_for(what: &str, secs: u64, log: impl Fn() -> String, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}:\n{}", log());
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether `pid` runs. A reaped process has no /proc entry, and a zombie has an empty command line.
fn running(pid: i32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
}

// ---- processes ---------------------------------------------------------------

/// A child with its standard error kept as text. Killed and reaped on drop. A broker that `session keep` started ends
/// with it.
struct Proc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(mut cmd: Command, ready: &str) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let p = Proc { child, stderr };
        wait_for(
            &format!("printed {ready:?}"),
            60,
            || p.log(),
            || p.log().contains(ready),
        );
        p
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// SIGTERM, then the exit status.
    fn stop(mut self) -> std::process::ExitStatus {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(Instant::now() < deadline, "a child did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ctl(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"))
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

fn ok(o: Output) -> String {
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

// ---- the host ----------------------------------------------------------------

/// A new host after steps 1 to 3 of the operator order: `ccsd` with a new store, the Postgres administrator's
/// password imported, and the policy applied.
struct Host {
    sock_dir: tempfile::TempDir,
    store: tempfile::TempDir,
    endpoint: tempfile::TempDir,
    store_id: [u8; 16],
    ccsd: Option<Proc>,
}

impl Host {
    fn new() -> Host {
        let (sock_dir, store, endpoint) = (private_dir(), private_dir(), private_dir());
        let mut h = Host {
            sock_dir,
            store,
            endpoint,
            store_id: [0; 16],
            ccsd: None,
        };
        h.start_ccsd(&["--create-store"]);
        let log = h.ccsd.as_ref().unwrap().log();
        let created = log
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {log}"));
        h.store_id = unhex16(created.rsplit(' ').next().unwrap());
        let socket = h.socket();
        let s = socket.to_str().unwrap();
        ok(ctl(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                "1",
                "--provider",
                PROVIDER,
            ],
            format!("{}\n", pg().password).as_bytes(),
        ));
        h.apply_policy(1, PATH);
        h
    }

    /// Step 3 of the operator order: this UID may reach `path` through a broker, from policy epoch `epoch`.
    fn apply_policy(&self, epoch: u64, path: &str) {
        let policy = format!(
            r#"{{"store_id":"{}","policy_epoch":{epoch},"roster_epoch":1,"rules":[{{"id":"admin","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["{path}"],"tiers":[1],"max_local_lifetime_secs":{WINDOW},"scopes":["{SCOPE}"],"destinations":["{}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
            hex(&self.store_id),
            me(),
            upstream()
        );
        let file = self.store.path().join("policy.json");
        std::fs::write(&file, policy).unwrap();
        let socket = self.socket();
        ok(ctl(
            &[
                "--socket",
                socket.to_str().unwrap(),
                "policy",
                "apply",
                file.to_str().unwrap(),
            ],
            b"",
        ));
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.path().join("core.sock")
    }

    fn journal(&self) -> PathBuf {
        self.store.path().join("s/journal.log")
    }

    /// Starts `ccsd` on the store. This UID is the administrator, the broker and the responder.
    fn start_ccsd(&mut self, extra: &[&str]) {
        let uid = me().to_string();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd"));
        cmd.arg("--socket")
            .arg(self.socket())
            .arg("--store")
            .arg(self.store.path().join("s"))
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--pg-broker", &format!("{uid}={PROVIDER}")])
            .args(extra);
        self.ccsd = Some(Proc::spawn(cmd, "listening on"));
    }

    fn start_ccsd_again(&mut self) {
        let _ = std::fs::remove_file(self.socket());
        let id = hex(&self.store_id);
        self.start_ccsd(&["--store-id", &id]);
    }

    /// A clean stop: core writes its marker and keeps its sessions.
    fn stop_ccsd(&mut self) {
        let status = self.ccsd.take().expect("core runs").stop();
        assert!(status.success(), "core did not stop cleanly: {status}");
    }

    /// SIGKILL: no clean-shutdown marker, so the next start needs a reconcile.
    fn crash_ccsd(&mut self) {
        let mut p = self.ccsd.take().expect("core runs");
        p.child.kill().unwrap();
        p.child.wait().unwrap();
    }

    fn confirm_reconcile(&self) {
        let s = self.socket();
        ok(ctl(
            &["--socket", s.to_str().unwrap(), "reconcile", "confirm"],
            b"",
        ));
    }

    fn broker_socket(&self) -> PathBuf {
        self.endpoint.path().join(format!(".s.PGSQL.{NUMBER}"))
    }

    /// The flags of `ccsd-pg-broker` without the two session flags.
    fn broker_args(&self) -> Vec<String> {
        [
            "--core-socket",
            self.socket().to_str().unwrap(),
            "--broker-uid",
            &me().to_string(),
            "--socket-dir",
            self.endpoint.path().to_str().unwrap(),
            "--socket-number",
            NUMBER,
            "--upstream",
            &upstream(),
            "--path",
            PATH,
            "--database",
            "postgres",
            "--role",
            USER,
            "--scope",
            SCOPE,
        ]
        .map(String::from)
        .to_vec()
    }

    /// The flags `session bind` and `session keep` share.
    fn session_flags(&self) -> Vec<String> {
        [
            "--workload",
            WORKLOAD,
            "--uid",
            &me().to_string(),
            "--path",
            PATH,
            "--destination",
            &upstream(),
            "--digest",
            &format!("sha256:{}", hex(&DIGEST)),
            "--scope",
            SCOPE,
        ]
        .map(String::from)
        .to_vec()
    }

    /// Step 4 of the operator order: `session keep` with the broker command.
    fn keep_command(&self) -> Command {
        self.keep_command_on(&self.socket())
    }

    /// [`Host::keep_command`] with the command's own calls on `socket`. The broker still asks core.
    fn keep_command_on(&self, socket: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"));
        cmd.arg("--socket")
            .arg(socket)
            .args(["session", "keep"])
            .args(self.session_flags())
            .arg("--")
            .arg(env!("CARGO_BIN_EXE_ccsd-pg-broker"))
            .args(self.broker_args());
        cmd
    }

    fn keep(&self) -> Proc {
        let p = Proc::spawn(self.keep_command(), "ccsd-pg-broker: listening on");
        assert_eq!(self.login(), Ok(USER.to_string()), "{}", p.log());
        p
    }

    /// `session bind`, which nothing renews: the session and incarnation it printed.
    fn bind(&self, extra: &[&str]) -> ([u8; 16], [u8; 16]) {
        let s = self.socket();
        let mut args = vec!["--socket", s.to_str().unwrap(), "session", "bind"];
        let flags = self.session_flags();
        args.extend(flags.iter().map(String::as_str));
        args.extend_from_slice(extra);
        let out = ok(ctl(&args, b""));
        match out.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["--session-id", s, "--incarnation-id", i] => (unhex16(s), unhex16(i)),
            other => panic!("unexpected bind output {other:?}"),
        }
    }

    /// The job: a login through the broker with no password, which asks Postgres who it is.
    fn login(&self) -> Result<String, String> {
        login(&self.broker_socket())
    }

    /// One request from this process, whose UID is the peer core sees.
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(self.socket()).unwrap();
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

    /// A renewal as the session's owner: `Ok(new expiry)` or core's refusal code.
    fn renew(&self, (session_id, incarnation_id): ([u8; 16], [u8; 16])) -> Result<u64, u16> {
        let service_id = ccsd_core::broker_supervisor::workload_service_id(WORKLOAD);
        match self.call(Message::SessionRenew {
            session_id,
            incarnation_id,
            service_id,
            digest: DIGEST,
            observed_at: now(),
        }) {
            Message::SessionRenewed { expires_at, .. } => Ok(expires_at),
            Message::RuntimeRefused { code, .. } => Err(code),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    /// A responder denies one session.
    fn deny(&self, session: [u8; 16]) {
        let reply = self.call(Message::SessionDeny {
            scope_kind: 2,
            scope_id: session.to_vec(),
        });
        assert!(matches!(reply, Message::ControlOk), "{reply:?}");
    }

    /// Every journaled event and audit record, in order.
    fn replay(&self) -> (Vec<Event>, Vec<AuditRecord>) {
        let (mut events, mut audit) = (Vec::new(), Vec::new());
        ccsd_core::journal::replay_readonly(&self.journal(), |e, a| {
            events.push(e.clone());
            if let Some(sa) = a {
                audit.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        (events, audit)
    }

    /// The `(new expiry, time)` of every renewal core journaled for `session`.
    fn renewals(&self, session: [u8; 16]) -> Vec<(u64, u64)> {
        let (events, _) = self.replay();
        events
            .iter()
            .filter_map(|e| match e {
                Event::SessionRenewed { id, expiry, time } if *id == session => {
                    Some((*expiry, *time))
                }
                _ => None,
            })
            .collect()
    }

    /// The `(principal, outcome)` of every audit record of `action` on `session`.
    fn audited(&self, action: AuditAction, session: [u8; 16]) -> Vec<(u32, u16)> {
        self.replay()
            .1
            .iter()
            .filter(|r| r.action == action as u8 && r.session_id == session)
            .map(|r| (r.principal_uid, r.outcome))
            .collect()
    }

    fn closed(&self, session: [u8; 16]) -> Vec<CloseReason> {
        let (events, _) = self.replay();
        events
            .iter()
            .filter_map(|e| match e {
                Event::SessionClosed { id, reason, .. } if *id == session => Some(*reason),
                _ => None,
            })
            .collect()
    }

    /// How many bind records the audit holds, refusals included.
    fn binds(&self) -> usize {
        self.replay()
            .1
            .iter()
            .filter(|r| r.action == AuditAction::SessionBind as u8)
            .count()
    }
}

/// The sessions `session keep` said it bound, in order.
fn bound(log: &str) -> Vec<[u8; 16]> {
    log.lines()
        .filter_map(|l| l.split_once("bound a 60-second session "))
        .map(|(_, rest)| unhex16(rest.split(' ').next().unwrap()))
        .collect()
}

/// The pids of the brokers `session keep` said it started, in order.
fn brokers(log: &str) -> Vec<i32> {
    log.lines()
        .filter(|l| l.contains("session keep: started "))
        .filter_map(|l| l.split_once("(pid "))
        .map(|(_, rest)| rest.split(')').next().unwrap().parse().unwrap())
        .collect()
}

// ---- a minimal workload client, with no password anywhere ------------------

fn login(socket: &Path) -> Result<String, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut buf = BytesMut::new();
    let mut next = |s: &mut UnixStream| -> Result<PgMessage, String> {
        loop {
            if let Some(m) = PgMessage::parse(&mut buf).map_err(|e| e.to_string())? {
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("connection closed".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    };
    let mut out = BytesMut::new();
    frontend::startup_message([("user", USER), ("database", "postgres")], &mut out).unwrap();
    s.write_all(&out).map_err(|e| e.to_string())?;
    loop {
        match next(&mut s)? {
            PgMessage::AuthenticationCleartextPassword
            | PgMessage::AuthenticationMd5Password(_)
            | PgMessage::AuthenticationSasl(_) => {
                return Err("the endpoint asked the workload for a password".into())
            }
            PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
            PgMessage::ReadyForQuery(_) => break,
            _ => {}
        }
    }
    let mut query = BytesMut::new();
    frontend::query("select current_user", &mut query).unwrap();
    s.write_all(&query).map_err(|e| e.to_string())?;
    let mut user = None;
    loop {
        match next(&mut s)? {
            PgMessage::DataRow(r) => {
                let ranges: Vec<_> = r.ranges().collect().unwrap();
                user = ranges[0]
                    .clone()
                    .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned());
            }
            PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
            PgMessage::ReadyForQuery(_) => return user.ok_or_else(|| "no row".into()),
            _ => {}
        }
    }
}

fn error_text(b: &postgres_protocol::message::backend::ErrorResponseBody) -> String {
    let mut fields = b.fields();
    let mut msg = String::new();
    while let Ok(Some(f)) = fields.next() {
        if f.type_() == b'M' {
            msg = String::from_utf8_lossy(f.value_bytes()).into_owned();
        }
    }
    msg
}

// ---- the tests ---------------------------------------------------------------

/// Criteria 1 and 2: after the documented new-host steps, a job that connects 90 seconds after the bind succeeds, and
/// the signed audit holds one record for every renewal that extended the session.
#[test]
fn a_job_that_connects_90_seconds_after_the_bind_succeeds_and_every_renewal_is_audited() {
    let host = Host::new();
    let bound_at = Instant::now();
    let keep = host.keep();
    let session = bound(&keep.log())[0];

    std::thread::sleep(Duration::from_secs(90).saturating_sub(bound_at.elapsed()));
    assert!(bound_at.elapsed() >= Duration::from_secs(90));
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", keep.log());

    // One session served the whole time, through one broker.
    assert_eq!(bound(&keep.log()), [session], "{}", keep.log());
    assert_eq!(brokers(&keep.log()).len(), 1, "{}", keep.log());
    assert_eq!(host.closed(session), []);
    // Each renewal moved the deadline before the one before it had passed.
    let renewals = host.renewals(session);
    assert!(renewals.len() >= 4, "{renewals:?}\n{}", keep.log());
    for pair in renewals.windows(2) {
        let ((expiry, _), (next, at)) = (pair[0], pair[1]);
        assert!(at < expiry && next > expiry, "{renewals:?}");
    }
    // Every renewal is audited, under the owner's UID, and nothing was refused.
    let audited = host.audited(AuditAction::SessionRenew, session);
    let allowed = audited.iter().filter(|(_, o)| *o == OUTCOME_ALLOWED);
    assert_eq!(allowed.count(), renewals.len(), "{audited:?} {renewals:?}");
    assert!(audited.iter().all(|(uid, _)| *uid == me()), "{audited:?}");
    assert!(verify_audit_trail(&host.journal()).unwrap() > 0);
}

/// Defeat run: the same steps with `session bind`, which nothing renews. The job that connects at 90 seconds is
/// refused as expired, and the audit holds no renewal.
#[test]
fn defeat_run_a_session_nothing_renews_refuses_the_job_that_connects_90_seconds_after_the_bind() {
    let host = Host::new();
    let bound_at = Instant::now();
    let (session, incarnation) = host.bind(&[]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-pg-broker"));
    cmd.args(host.broker_args())
        .args(["--session-id", &hex(&session)])
        .args(["--incarnation-id", &hex(&incarnation)]);
    let broker = Proc::spawn(cmd, "listening on");
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", broker.log());

    std::thread::sleep(Duration::from_secs(90).saturating_sub(bound_at.elapsed()));
    let refused = host.login().expect_err("the unrenewed session served");
    assert!(refused.contains("refusal 14"), "{refused}");
    assert_eq!(host.audited(AuditAction::SessionRenew, session), []);
}

/// A renewal never extends a session that expired or that a responder denied, and each refusal is audited.
#[test]
fn a_renewal_never_extends_an_expired_or_a_denied_session() {
    let host = Host::new();
    // Long enough that a loaded host binds it before it ends, which a 1 second window did not always.
    let expired = host.bind(&["--lifetime-secs", "5"]);
    std::thread::sleep(Duration::from_secs(7));
    let denied = host.bind(&[]);
    host.deny(denied.0);
    for _ in 0..2 {
        assert_eq!(host.renew(expired), Err(14));
        assert_eq!(host.renew(denied), Err(13));
    }
    for (session, outcome, why) in [
        (expired.0, OUTCOME_DENIED_BASE + 3, CloseReason::Expired),
        (denied.0, OUTCOME_DENIED_BASE + 2, CloseReason::Denied),
    ] {
        assert_eq!(host.renewals(session), []);
        assert_eq!(
            host.audited(AuditAction::SessionRenew, session),
            [(me(), outcome), (me(), outcome)]
        );
        assert_eq!(host.closed(session), [why]);
    }
    assert!(verify_audit_trail(&host.journal()).unwrap() > 0);
}

/// A denial ends the kept broker. The command binds nothing again, a restart of core included, and stays up.
#[test]
fn a_denied_kept_session_stops_the_broker_and_nothing_is_bound_again() {
    let mut host = Host::new();
    let mut keep = host.keep();
    let session = bound(&keep.log())[0];
    let broker = brokers(&keep.log())[0];
    let binds = host.binds();
    host.deny(session);
    wait_for(
        "ended the broker after the denial",
        40,
        || keep.log(),
        || keep.log().contains("CCSD denies session") && !running(broker),
    );
    assert!(host.login().is_err(), "a denied session still serves");
    let renewed = host.renewals(session);
    // Longer than the retry and the restart spacing, with a restart of core in between.
    host.crash_ccsd();
    host.start_ccsd_again();
    host.confirm_reconcile();
    std::thread::sleep(Duration::from_secs(25));
    assert!(keep.alive(), "{}", keep.log());
    assert_eq!(bound(&keep.log()), [session], "{}", keep.log());
    assert_eq!(brokers(&keep.log()), [broker], "{}", keep.log());
    assert_eq!(host.binds(), binds, "something was bound after the denial");
    assert_eq!(
        host.renewals(session),
        renewed,
        "a denied session was extended"
    );
    assert!(host.login().is_err());
    let audited = host.audited(AuditAction::SessionRenew, session);
    assert!(
        audited.contains(&(me(), OUTCOME_DENIED_BASE + 2)),
        "{audited:?}"
    );
    // The restart does not turn the denial into a session that is merely over.
    assert_eq!(host.renew((session, [0; 16])), Err(13));
}

/// A kept broker serves again after each way core restarts: a clean restart keeps the session, and a crash with a
/// confirmed reconcile gets a new one. A broker that dies is started again. Nothing here confirms the reconcile but
/// the responder.
#[test]
fn a_kept_session_survives_a_broker_death_a_clean_restart_and_a_crash_with_a_confirmed_reconcile() {
    let mut host = Host::new();
    let keep = host.keep();
    let log = || keep.log();
    let first = bound(&keep.log())[0];

    // The broker dies, later than a broker that never worked: it is started again on the same session.
    std::thread::sleep(Duration::from_secs(6));
    let broker = brokers(&keep.log())[0];
    // SAFETY: kill on the broker this test's command started and has not reaped, as it still runs.
    assert!(running(broker));
    unsafe { libc::kill(broker, libc::SIGKILL) };
    wait_for("started the broker again", 30, log, || {
        brokers(&keep.log()).len() == 2 && host.login().is_ok()
    });
    assert_eq!(bound(&keep.log()), [first], "{}", keep.log());

    // A clean restart: core still holds an old session, and the kept one is renewed on, through the same broker.
    let old = host.bind(&[]);
    host.stop_ccsd();
    host.start_ccsd_again();
    // Renewed or too early, and so alive.
    let answer = host.renew(old);
    assert!(matches!(answer, Ok(_) | Err(8)), "{answer:?}");
    let restarted = now();
    wait_for("renewed after the clean restart", 40, log, || {
        host.renewals(first).iter().any(|(_, at)| *at > restarted)
    });
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", keep.log());
    assert_eq!(bound(&keep.log()), [first], "{}", keep.log());
    assert_eq!(brokers(&keep.log()).len(), 2, "{}", keep.log());

    // A crash: core waits for a responder, and the command neither confirms nor binds meanwhile.
    let old = host.bind(&[]);
    host.crash_ccsd();
    host.start_ccsd_again();
    assert_eq!(host.renew(old), Err(2), "core must wait for a reconcile");
    wait_for("asked core while it waits", 40, log, || {
        keep.log().contains("refusal 2")
    });
    assert_eq!(bound(&keep.log()), [first], "{}", keep.log());
    let confirms = |host: &Host| {
        let (_, audit) = host.replay();
        audit
            .iter()
            .filter(|r| r.action == AuditAction::ReconcileConfirm as u8)
            .count()
    };
    assert_eq!(confirms(&host), 0);
    host.confirm_reconcile();
    assert_eq!(confirms(&host), 1);
    // Core answers that it holds no such session, which is not a denial.
    assert_eq!(host.renew(old), Err(12));
    wait_for("served on a new session", 40, log, || {
        bound(&keep.log()).len() == 2 && host.login() == Ok(USER.to_string())
    });
    let second = bound(&keep.log())[1];
    assert_eq!(host.closed(first), [CloseReason::Invalidated]);
    wait_for("renewed the new session", 40, log, || {
        !host.renewals(second).is_empty()
    });
    assert_eq!(
        host.audited(AuditAction::SessionRenew, second)
            .iter()
            .filter(|(_, o)| *o == OUTCOME_ALLOWED)
            .count(),
        host.renewals(second).len()
    );
}

/// Core is away for longer than the session lasts. The broker is stopped once the session's time is over and not
/// before, and a new session is bound when core returns and says the old one expired.
#[test]
fn a_core_away_past_the_session_window_stops_the_broker_and_the_command_binds_again_on_its_return()
{
    let mut host = Host::new();
    let keep = host.keep();
    let log = || keep.log();
    let first = bound(&keep.log())[0];
    let broker = brokers(&keep.log())[0];
    host.stop_ccsd();
    // The deadline core journaled for the session: its last renewal, or its bind.
    let (events, _) = host.replay();
    let expiry = events
        .iter()
        .filter_map(|e| match e {
            Event::SessionPrepared(r) if r.id == first => Some(r.expiry),
            Event::SessionRenewed { id, expiry, .. } if *id == first => Some(*expiry),
            _ => None,
        })
        .max()
        .expect("core journaled the session");
    wait_for("asked core while it is away", 40, log, || {
        keep.log().contains("cannot reach the ccsd")
    });
    assert!(running(broker), "a late renewal ended the broker");
    wait_for("stopped the broker", 80, log, || {
        keep.log().contains("the session's time is over") && !running(broker)
    });
    // Not before the session's time was over, give or take the second core rounds to, and soon after it.
    let stopped = now();
    assert!(
        stopped + 2 >= expiry && stopped <= expiry + 15,
        "stopped at {stopped}, expiry {expiry}"
    );
    host.start_ccsd_again();
    wait_for("served on a new session", 40, log, || {
        bound(&keep.log()).len() == 2 && host.login() == Ok(USER.to_string())
    });
    assert_eq!(host.closed(first), [CloseReason::Expired]);
}

/// Serves `socket` by passing each request to core and each reply back, except the reply of the first renewal core
/// takes, which is lost: core has extended the session and the caller never hears.
fn lose_the_first_renewal_reply(socket: &Path, core: PathBuf) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let mut lost = false;
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let Ok(request) = read_frame(&mut client) else {
                continue;
            };
            let Ok(mut upstream) = UnixStream::connect(&core) else {
                continue;
            };
            if write_frame(&mut upstream, &request).is_err() {
                continue;
            }
            let Ok(reply) = read_frame(&mut upstream) else {
                continue;
            };
            if !lost && matches!(reply.message, Message::SessionRenewed { .. }) {
                lost = true;
                continue;
            }
            let _ = write_frame(&mut client, &reply);
        }
    });
}

/// A renewal whose reply is lost has extended the session. The command asks again, hears that it is too early, and
/// renews a period after the lost one: it does not ask each second until then, does not bind again and keeps the
/// broker.
#[test]
fn a_lost_renewal_reply_neither_replaces_the_session_nor_makes_the_command_ask_each_second() {
    let host = Host::new();
    let proxy = host.sock_dir.path().join("lossy.sock");
    lose_the_first_renewal_reply(&proxy, host.socket());
    let bound_at = Instant::now();
    let keep = Proc::spawn(host.keep_command_on(&proxy), "ccsd-pg-broker: listening on");
    let session = bound(&keep.log())[0];
    wait_for(
        "renewed after the lost reply",
        70,
        || keep.log(),
        || host.renewals(session).len() >= 2,
    );
    assert!(keep.log().contains("sent no reply"), "{}", keep.log());
    std::thread::sleep(Duration::from_secs(65).saturating_sub(bound_at.elapsed()));
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", keep.log());
    assert_eq!(bound(&keep.log()), [session], "{}", keep.log());
    assert_eq!(brokers(&keep.log()).len(), 1, "{}", keep.log());
    let refused: Vec<u16> = host
        .audited(AuditAction::SessionRenew, session)
        .iter()
        .map(|(_, outcome)| *outcome)
        .filter(|outcome| *outcome != OUTCOME_ALLOWED)
        .collect();
    // Core's too-early outcome, once or twice, where one try each second would make about nineteen.
    assert!(
        (1..=2).contains(&refused.len()) && refused.iter().all(|o| *o == OUTCOME_DENIED_BASE + 9),
        "{refused:?}\n{}",
        keep.log()
    );
}

/// How many audit records of `action` core refused.
fn refusals(host: &Host, action: AuditAction) -> usize {
    host.replay()
        .1
        .iter()
        .filter(|r| r.action == action as u8 && r.outcome != OUTCOME_ALLOWED)
        .count()
}

/// A new policy ends the kept session and refuses a new one. The command asks less and less often, so the audit does
/// not grow each second, and it still stops the broker when the old session's time is over, in the middle of a pause.
#[test]
fn binds_core_refuses_are_tried_less_often_and_the_broker_stops_when_the_time_is_over() {
    let host = Host::new();
    let bound_at = Instant::now();
    let keep = host.keep();
    let session = bound(&keep.log())[0];
    let broker = brokers(&keep.log())[0];
    // A policy that no longer names the path: the session's epoch has passed, and no new one is allowed.
    host.apply_policy(2, "/melt/db/other");
    let (events, _) = host.replay();
    let expiry = events
        .iter()
        .filter_map(|e| match e {
            Event::SessionPrepared(r) if r.id == session => Some(r.expiry),
            _ => None,
        })
        .max()
        .expect("core journaled the session");
    wait_for(
        "asked for a new session",
        40,
        || keep.log(),
        || keep.log().contains("refused the session bind"),
    );
    assert!(running(broker), "a refused bind ended the broker early");
    wait_for("stopped the broker", 70, || keep.log(), || !running(broker));
    let stopped = now();
    assert!(
        stopped + 2 >= expiry && stopped <= expiry + 10,
        "stopped at {stopped}, expiry {expiry}: {}",
        keep.log()
    );
    std::thread::sleep(Duration::from_secs(75).saturating_sub(bound_at.elapsed()));
    // Waits of 1, 2, 4, 8 and 16 seconds from the first refusal at 20 seconds, then the end of the window: about
    // seven tries, where one each second would make over fifty.
    let (binds, renewals) = (
        refusals(&host, AuditAction::SessionPrepare),
        refusals(&host, AuditAction::SessionRenew),
    );
    assert!((3..=10).contains(&binds), "{binds} refused binds");
    assert!((3..=10).contains(&renewals), "{renewals} refused renewals");
    assert_eq!(bound(&keep.log()), [session], "{}", keep.log());
}

/// A broker that works once and then ends at every start is started less and less often.
#[test]
fn a_broker_that_keeps_ending_is_started_less_and_less_often() {
    let host = Host::new();
    let flag = host.store.path().join("worked-once");
    // The first run lasts long enough for the command to go on. Every later run ends at once.
    let script = r#"if [ -e "$0" ]; then exit 1; fi; /bin/sleep 6; : > "$0""#;
    let socket = host.socket();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"));
    cmd.arg("--socket")
        .arg(&socket)
        .args(["session", "keep"])
        .args(host.session_flags())
        .args(["--", "/bin/sh", "-c", script])
        .arg(&flag);
    let begun = Instant::now();
    let keep = Proc::spawn(cmd, "session keep: started ");
    std::thread::sleep(Duration::from_secs(42).saturating_sub(begun.elapsed()));
    // Starts at about 0, 6, 16 and 36 seconds, where one each 5 seconds would make nine.
    let starts = brokers(&keep.log()).len();
    assert!(
        (3..=5).contains(&starts),
        "{starts} starts:\n{}",
        keep.log()
    );
    let renewals = refusals(&host, AuditAction::SessionRenew);
    assert!(
        renewals <= 6,
        "{renewals} refused renewals:\n{}",
        keep.log()
    );
    assert_eq!(bound(&keep.log()).len(), 1, "{}", keep.log());
}

#[test]
fn session_keep_refuses_what_it_cannot_keep() {
    let host = Host::new();
    let run = |mut cmd: Command| {
        let o = cmd.env_clear().output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let socket = host.socket();
    let keep = |flags: Vec<String>, program: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"));
        cmd.arg("--socket")
            .arg(&socket)
            .args(["session", "keep"])
            .args(flags);
        if !program.is_empty() {
            cmd.arg("--").args(program);
        }
        cmd
    };
    let swapped = |flag: &str, value: &str| {
        let mut flags = host.session_flags();
        let at = flags.iter().position(|f| f == flag).unwrap();
        flags[at + 1] = value.to_string();
        flags
    };
    let binds = host.binds();
    let (code, err) = run(keep(swapped("--uid", &(me() + 1).to_string()), &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("only its owner may"), "{err}");
    let (code, err) = run(keep(host.session_flags(), &[]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("BROKER_COMMAND"), "{err}");
    let mut short = host.session_flags();
    short.extend(["--lifetime-secs".to_string(), "20".to_string()]);
    let (code, err) = run(keep(short, &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--lifetime-secs must be 30 to 60"), "{err}");
    let (code, err) = run(keep(host.session_flags(), &["x", "--session-id", "00"]));
    assert_eq!(code, Some(2), "{err}");
    assert_eq!(host.binds(), binds, "a refused command bound a session");
    // A broker that cannot start ends the command, with a reason.
    let (code, err) = run(keep(host.session_flags(), &["false"]));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("exited at its first start"), "{err}");
}
