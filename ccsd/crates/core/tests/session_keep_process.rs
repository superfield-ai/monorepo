//! `ccsd-ctl session keep` keeps a hand-bound broker session alive (feature
//! `ccsd-hand-bound-db-session-renewal`, ADR 0035, items 11 and 12).
//!
//! REAL: the shipped `ccsd`, `ccsd-ctl` and `ccsd-pg-broker` as processes, the system clock, and a Postgres from melt
//! testpg. The host is set up with the commands of melt `docs/design/deploy.md`, "Operator order for a new host":
//! `ccsd`, `vault import`, `policy apply`, then `session keep` with the broker command. The job is a passwordless
//! login through the broker's socket, and the audit is read from core's signed journal. The waits are real: a
//! session lasts 60 seconds.
//!
//! The scaffold guide's step 1 starts the seal service and core on it (feature
//! `melt-host-guide-uses-remote-operator-seal`), and its "Moving a host to the remote seal" moves a software-sealed
//! store. Both run here with the real service and a stand-in for `ssh` that links the forwarded socket path to the
//! service's socket on the same host.
//!
//! The guide names one program, `melt` (feature `melt-new-deploy-guide-uses-melt-cred`), which is not this crate's. So
//! `melt` is a stand-in here ([`melt_stand_in`]): `melt cred ctl` and `melt cred pg-broker` are this crate's programs
//! with the socket Melt fills in. What `melt init-host --cred-only` starts is read from the settings files `melt new`
//! writes, after the guide's own commands filled them ([`Settings`]). The real `melt` runs the guide's step 1 in
//! melt-cli's `tests/new_cred_settings.rs`.
//!
//! The settings start the audit sink and verifier, and core with `--audit-shipper` and `--receipt-issuer-key` (feature
//! `ccsd-journal-compacts-on-a-melt-deployed-host`). The guide tests run them with the audit crate's shipped (default
//! feature) programs. Under the small journal bound
//! of the feature `test-journal-bounds`, the three kept sessions of steps 4 and 7 make core compact its journal each
//! time it passes half the bound, across a restart of core, and the sink keeps every record core signed.
//!
//! NOT PROVEN (evidence tier: advisory, local): one UID is administrator, session owner, broker, workload and
//! responder, and runs the shipper, the sink and the verifier. A crash of core is simulated with SIGKILL. No host is
//! rebooted. No real ssh forward. The sink and the verifier on the control host, the guide's other choice, are not run.
//! The journal bound is 48 records, not 64 MiB, so the multi-day run is three compactions in minutes on the wall clock.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use ccsd_audit::sink::{AuditSink, LocalSink, StreamId};
use ccsd_audit::verifier::{EpochInfo, Verifier};
use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
use ccsd_core::journal::{CloseReason, Event};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_core::runtime::verify_audit_trail;
use ccsd_protocol::audit_wire::AuditEpochWire;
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
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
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
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(self.socket())
            .args(["--test-software-seal", "--store"])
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
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
        cmd.arg("--socket")
            .arg(socket)
            .args(["session", "keep"])
            .args(self.session_flags())
            .arg("--")
            .arg(
                &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                    .unwrap()
                    .leak(),
            )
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
        replay(&self.journal())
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

/// Every event and audit record of the journal at `path`, in order.
fn replay(path: &Path) -> (Vec<Event>, Vec<AuditRecord>) {
    let (mut events, mut audit) = (Vec::new(), Vec::new());
    ccsd_core::journal::replay_readonly(path, |e, a| {
        events.push(e.clone());
        if let Some(sa) = a {
            audit.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    (events, audit)
}

/// The sessions `session keep` said it bound, in order.
fn bound(log: &str) -> Vec<[u8; 16]> {
    log.lines()
        .filter_map(|l| l.split_once("session keep: bound a "))
        .filter_map(|(_, rest)| rest.split_once("-second session "))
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
    login_as(socket, USER, "postgres")
}

fn login_as(socket: &Path, role: &str, database: &str) -> Result<String, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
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
    frontend::startup_message([("user", role), ("database", database)], &mut out).unwrap();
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
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak(),
    );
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

/// A stand-in on `socket` that forwards each request to `core` and holds the reply to a bind for `delay`, as a core
/// whose disk stalls does.
fn delay_bind_replies(socket: &Path, core: PathBuf, delay: Duration) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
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
            if matches!(reply.message, Message::SessionPrepared { .. }) {
                std::thread::sleep(delay);
            }
            let _ = write_frame(&mut client, &reply);
        }
    });
}

/// A bind that core answers late, past the 5 seconds a renewal waits, is waited for, as every `ccsd-ctl` call is
/// (`docs/testing-design.md`, "Time bounds under disk stall"). The command binds once and its broker serves. With the
/// renewal's wait on the bind (defeat), the command ends at its first start with no broker.
#[test]
fn a_slow_bind_is_waited_for_and_binds_once() {
    let host = Host::new();
    let proxy = host.sock_dir.path().join("slow.sock");
    delay_bind_replies(&proxy, host.socket(), Duration::from_secs(8));
    let kept = Proc::spawn(host.keep_command_on(&proxy), "ccsd-pg-broker: listening on");
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", kept.log());
    assert_eq!(bound(&kept.log()).len(), 1, "{}", kept.log());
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
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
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

/// A broker that cannot be started again waits its turn, and the renewals go on meanwhile. With the shortest window the
/// command takes, 30 seconds, the session outlives the pauses between the starts, which grow to 30 seconds.
#[test]
fn a_broker_that_cannot_be_started_does_not_delay_the_renewals() {
    const WINDOW_SECS: u64 = 30;
    let host = Host::new();
    // The broker command is a script that runs the shipped broker, so the test can take it away and put it back.
    let script = host.store.path().join("broker.sh");
    let away = host.store.path().join("broker.away");
    program(
        &script,
        &format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak())
        ),
    );
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
    cmd.arg("--socket")
        .arg(host.socket())
        .args(["session", "keep"])
        .args(host.session_flags())
        .args(["--lifetime-secs", &WINDOW_SECS.to_string(), "--"])
        .arg(&script)
        .args(host.broker_args());
    let keep = Proc::spawn(cmd, "ccsd-pg-broker: listening on");
    // The command started the broker before it listened. The times below count from here and from the kill, not from
    // the spawn: on a loaded host the bind and the start took more than 6 seconds, the kill then fell inside the first
    // start's 5 seconds, and the command ended as it should for a broker that cannot start at all.
    let listening = Instant::now();
    assert_eq!(host.login(), Ok(USER.to_string()), "{}", keep.log());
    let session = bound(&keep.log())[0];

    // Past the first start's 5 seconds, the broker ends and cannot be started.
    std::thread::sleep(Duration::from_secs(6).saturating_sub(listening.elapsed()));
    std::fs::rename(&script, &away).unwrap();
    // SAFETY: kill on the pid the command printed for the broker it started.
    unsafe { libc::kill(brokers(&keep.log())[0], libc::SIGKILL) };
    let killed = Instant::now();

    // The starts fail at about 0, 10 and 30 seconds after the kill. The last pause is 30 seconds long.
    std::thread::sleep(Duration::from_secs(44).saturating_sub(killed.elapsed()));
    assert!(keep.log().contains("cannot start"), "{}", keep.log());
    assert_eq!(brokers(&keep.log()).len(), 1, "{}", keep.log());
    std::fs::rename(&away, &script).unwrap();
    wait_for(
        "started the broker again",
        45,
        || keep.log(),
        || host.login() == Ok(USER.to_string()),
    );

    // The same session all along, never renewed later than its window allows.
    assert_eq!(bound(&keep.log()), vec![session], "{}", keep.log());
    let renewals = host.renewals(session);
    assert!(renewals.len() >= 2, "{renewals:?}");
    for pair in renewals.windows(2) {
        let ((expiry, _), (_, next)) = (pair[0], pair[1]);
        assert!(next < expiry, "{renewals:?}");
    }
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
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
        cmd.arg("--socket")
            .arg(&socket)
            .args(["session", "keep"])
            .args(flags);
        if !program.is_empty() {
            cmd.arg("--").args(program);
        }
        cmd
    };
    let binds = host.binds();
    // A UID with no account cannot run a broker (ADR 0035, item 14: `--run-as` names the broker's own account).
    // Another UID with no `--run-as` would start the broker as the administrator: refused by name.
    let mut other = host.session_flags();
    let at = other.iter().position(|f| f == "--uid").unwrap();
    other[at + 1] = (me() + 1).to_string();
    let (code, err) = run(keep(other.clone(), &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("name it with --run-as"), "{err}");
    other.extend(["--run-as".to_string(), (me() + 1).to_string()]);
    let (code, err) = run(keep(other, &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(
        err.contains("name it with --run-as"),
        "the broker may not run as the workload: {err}"
    );
    let mut run_as = host.session_flags();
    run_as.extend(["--run-as".to_string(), "4000000001".to_string()]);
    let (code, err) = run(keep(run_as, &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("has no account on this host"), "{err}");
    let mut root = host.session_flags();
    root.extend(["--run-as".to_string(), "0".to_string()]);
    let (code, err) = run(keep(root, &["true"]));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("never runs as root"), "{err}");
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

// ---- the commands of the scaffold's deploy guide, as written -----------------

/// `docs/deploy.md` of an app `melt new` writes.
const GUIDE: &str = include_str!("../../../../melt/crates/melt-cli/templates/deploy-guide.md");
/// `deploy/cred.yaml` and `deploy/cred-seal.yaml` of that app.
const CRED: &str = include_str!("../../../../melt/crates/melt-cli/templates/cred.yaml");
const CRED_SEAL: &str = include_str!("../../../../melt/crates/melt-cli/templates/cred-seal.yaml");

/// Each broker the guide's steps start: its endpoint under `pg/`, and the role and database a login through it names.
/// `health`, `schema` and `server` are the endpoints of the scaffold's deploy specs.
const GUIDE_BROKERS: [(&str, &str, &str); 7] = [
    ("health", USER, "postgres"),
    ("init-postgres", USER, "postgres"),
    ("init-superfield_app", USER, "superfield_app"),
    ("init-superfield_analytics", USER, "superfield_analytics"),
    ("init-superfield_audit", USER, "superfield_audit"),
    ("schema", USER, "superfield_app"),
    ("server", "app_rw", "superfield_app"),
];

/// The databases the guide's brokers name, and the password of the role `app_rw`, which `melt init-host` would make.
fn app_databases() -> &'static str {
    static PASSWORD: OnceLock<String> = OnceLock::new();
    PASSWORD.get_or_init(|| {
        let mut raw = [0u8; 24];
        getrandom::fill(&mut raw).unwrap();
        let password = hex(&raw);
        for db in ["superfield_app", "superfield_analytics", "superfield_audit"] {
            pg().psql(&format!("create database {db}")).unwrap();
        }
        pg().psql(&format!(
            "create role app_rw login password '{password}'; \
             grant connect on database superfield_app to app_rw"
        ))
        .unwrap();
        password
    })
}

/// The `sh` blocks of step `n` of the guide's section `section`, as written, without the list item's indent, one
/// string for each block.
fn guide_section_step_blocks(section: &str, n: u32) -> Vec<String> {
    let (_, first) = GUIDE
        .split_once(&format!("\n## {section}\n"))
        .unwrap_or_else(|| panic!("no section {section:?}"));
    let first = first.split("\n## ").next().unwrap();
    let (_, from) = first
        .split_once(&format!("\n{n}. "))
        .unwrap_or_else(|| panic!("no step {n} in {section:?}"));
    let step = from.split(&format!("\n{}. ", n + 1)).next().unwrap();
    let mut inside = false;
    let mut blocks = Vec::new();
    for line in step.lines() {
        match line.trim() {
            "```sh" => {
                inside = true;
                blocks.push(String::new());
            }
            "```" => inside = false,
            _ if inside => {
                let script = blocks.last_mut().unwrap();
                script.push_str(line.strip_prefix("   ").unwrap_or(line));
                script.push('\n');
            }
            _ => {}
        }
    }
    blocks
}

/// The `sh` blocks of step `n` under "The first deploy", as written, without the list item's indent.
fn guide_step(n: u32) -> String {
    let script = guide_section_step_blocks("The first deploy", n).concat();
    assert!(!script.is_empty(), "step {n} has no command");
    script
}

/// The one `sh` block of step `n` of "Moving a host to the remote seal".
fn guide_move_step(n: u32) -> String {
    let blocks = guide_section_step_blocks("Moving a host to the remote seal", n);
    assert_eq!(blocks.len(), 1, "move step {n}: {blocks:?}");
    blocks.into_iter().next().unwrap()
}

/// A stand-in `ssh` for one host: it puts the forward's remote socket path at the local service socket, as a
/// symlink, and stays up as a live forward does. Core still checks the service's kernel UID and its pinned key
/// through the link. NOT real OpenSSH: that is ccsd's hand run `remote_seal_ssh_process.rs`.
const SSH_STAND_IN: &str = r#"#!/bin/bash
set -e
forward=
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-R" ]]; then forward=$2; shift; fi
  shift
done
[[ -n "$forward" ]] || { echo "ssh stand-in: no -R" >&2; exit 2; }
ln -sfn "${forward#*:}" "${forward%%:*}"
exec sleep 100000
"#;

/// A stand-in `melt` for the commands of the guide, whose core listens on `socket`. `melt cred ctl` and `melt cred
/// pg-broker` run `ctl` and this crate's broker with the socket in front, as Melt fills it from the settings.
/// `melt init-host --cred-only --settings FILE` starts the seal service of FILE and records its key. Nothing else is
/// answered.
fn melt_stand_in(socket: &Path, ctl: &Path) -> String {
    format!(
        r#"#!/bin/bash
set -e
case "$1 $2" in
"cred ctl") shift 2; exec '{ctl}' --socket '{socket}' "$@" ;;
"cred pg-broker") shift 2; exec '{broker}' --core-socket '{socket}' "$@" ;;
"init-host --cred-only") ;;
*) echo "melt stand-in: $*" >&2; exit 2 ;;
esac
[[ "$3" == "--settings" ]] || {{ echo "melt stand-in: $*" >&2; exit 2; }}
key() {{ sed -n "s/^ *$1: //p" "$file"; }}
file=$4
state=$(key state)
mkdir -p -m 700 "$state"
'{seal}' --dir "$(key dir)" --socket "$(key socket)" 2> "$state/seal-service.log" &
until grep -q 'listening on' "$state/seal-service.log"; do sleep 0.1; done
sed -n 's/^ccsd-seal-service: public key //p' "$state/seal-service.log" > "$state/seal-key"
"#,
        ctl = ctl.display(),
        socket = socket.display(),
        broker = &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak(),
        seal = &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
            .unwrap()
            .leak(),
    )
}

/// The settings file of the serving host after the guide's commands filled it. It reads the shape of the template and
/// no other YAML: one key on a line, and lists in brackets.
struct Settings(String);

impl Settings {
    fn read(app: &Path) -> Settings {
        let text = std::fs::read_to_string(app.join("deploy/cred.yaml")).unwrap();
        assert!(
            !text
                .lines()
                .any(|l| !l.starts_with('#') && l.contains("FILL-IN-")),
            "{text}"
        );
        Settings(text)
    }

    /// The value of the first line that starts with `key`, its indent included, without quotes and brackets.
    fn value(&self, key: &str) -> Option<&str> {
        let value = self
            .0
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))?;
        Some(value.trim_matches(['"', '[', ']']))
    }

    fn required(&self, key: &str) -> &str {
        self.value(key)
            .unwrap_or_else(|| panic!("no {key:?}: {}", self.0))
    }

    /// The `args` of `role` in the `start` list.
    fn args(&self, role: &str) -> Vec<String> {
        let (_, entry) = self
            .0
            .split_once(&format!("  - role: {role}\n    args: "))
            .unwrap_or_else(|| panic!("no {role}: {}", self.0));
        let end = entry.find(']').expect("a list");
        serde_json::from_str(&entry[..=end]).unwrap()
    }

    /// The start of core as `melt cred core` fills it: the flags of the keys, `--store-id` or `--create-store`, then
    /// `args`.
    fn core(&self, args: &[String]) -> String {
        let store = match self.value("store_id") {
            Some(id) => format!("--store-id {id}"),
            None => "--create-store".into(),
        };
        let broker = self.required("    - { uid");
        let (broker, provider) = broker
            .trim_end_matches(" }")
            .split_once(", provider: ")
            .expect("a broker");
        format!(
            "ccsd --socket {} --store {} {store} --allow-uid {} --admin {} --pg-broker {broker}={provider} \
             --seal-service {} --seal-service-uid {} --seal-service-key {} {}\n",
            self.required("socket"),
            self.required("store"),
            self.required("  allow"),
            self.required("  admin"),
            self.required("  socket"),
            self.required("  uid"),
            self.required("  key"),
            args.join(" ")
        )
    }
}

/// The app's settings files in `app/deploy`, as `melt new` writes them, with the guide's paths mapped by `fill`.
fn scaffold_settings(app: &Path, fill: &dyn Fn(String) -> String) {
    std::fs::create_dir(app.join("deploy")).unwrap();
    std::fs::write(app.join("deploy/cred.yaml"), fill(CRED.into())).unwrap();
    std::fs::write(app.join("deploy/cred-seal.yaml"), fill(CRED_SEAL.into())).unwrap();
}

/// The control host of step 1 of "The first deploy", run as written in `dir`, the app's directory: the seal service
/// and the forward loop with [`SSH_STAND_IN`] for `ssh`. `fill` maps the guide's paths. The shell, and the service's
/// public key, once the forwarded socket answers.
fn guide_control_host(
    dir: &Path,
    bin: &Path,
    path: &str,
    fill: &dyn Fn(String) -> String,
) -> (Shell, String) {
    program(&bin.join("ssh"), SSH_STAND_IN);
    let blocks = guide_section_step_blocks("The first deploy", 1);
    assert_eq!(
        blocks.len(),
        5,
        "step 1: the seal service, the forward, the settings, the verifier's key, then the roles: {blocks:?}"
    );
    assert!(blocks[0].contains("deploy/cred-seal.yaml") && blocks[1].contains("ssh -N"));
    let control = fill(blocks[..2].concat()).replace("SERVING_HOST", "serving-host");
    assert!(!control.contains("$HOME"), "{control}");
    let control = format!("cd {}\n{control}", dir.display());
    let shell = Shell::start(&control, path, dir.join("control.log"));
    let forwarded = dir.join("seal.sock");
    wait_for(
        "ran the guide's seal service and forward",
        60,
        || shell.log(),
        || UnixStream::connect(&forwarded).is_ok(),
    );
    // The guide's `cat` prints the key alone on its line.
    let log = shell.log();
    let key = log
        .lines()
        .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| panic!("no public key line: {log}"))
        .to_string();
    (shell, key)
}

/// A shell script in a process group of its own, its output in one file. Everything it started ends on drop.
struct Shell {
    child: Child,
    log: PathBuf,
}

impl Shell {
    fn start(script: &str, path: &str, log: PathBuf) -> Shell {
        let out = std::fs::File::create(&log).unwrap();
        let child = Command::new("/bin/bash")
            .arg("-c")
            .arg(format!("set -e\n{script}\nwait\n"))
            .env_clear()
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .process_group(0)
            .spawn()
            .expect("run bash");
        Shell { child, log }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// SIGTERM to every process the script started, then waits until none is left, as a host's supervisor stops a
    /// service. `ccsd` closes its store cleanly on SIGTERM.
    fn stop(&mut self) {
        let group = self.child.id() as i32;
        // SAFETY: the group of our own child, which this test started.
        unsafe { libc::kill(-group, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let _ = self.child.try_wait();
            // SAFETY: signal 0 only asks whether the group has a member.
            if unsafe { libc::kill(-group, 0) } != 0 {
                return;
            }
            assert!(Instant::now() < deadline, "a stopped script left a process");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let group = -(self.child.id() as i32);
        // SAFETY: the group of our own child, which this test started and has not reaped.
        unsafe { libc::kill(group, libc::SIGTERM) };
        std::thread::sleep(Duration::from_secs(2));
        // SAFETY: as above.
        unsafe { libc::kill(group, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

fn program(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `ccsd-ctl` with the renewal of `session keep` taken out: it binds as `session bind` does and runs the broker.
fn ctl_without_renewal() -> String {
    format!(
        r#"#!/bin/bash
set -e
real={}
if [[ "$3 $4" != "session keep" ]]; then exec "$real" "$@"; fi
socket=$2
shift 4
flags=()
while [[ "$1" != "--" ]]; do flags+=("$1"); shift; done
shift
ids=$("$real" --socket "$socket" session bind "${{flags[@]}}")
exec "$@" $ids
"#,
        (&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
    )
}

/// What a [`GuideHost`] runs besides the guide's commands as written.
#[derive(Clone, Copy)]
struct GuideRun<'a> {
    /// `session keep` renews. Off for the defeat run of the renewal.
    renewal: bool,
    /// The four admin brokers of step 6 run too. Without them the host keeps the three sessions of steps 4 and 7,
    /// as one does once `melt init-host` is done.
    init_brokers: bool,
    /// Core pins the verifier's key. Off for the defeat run of the receipts.
    pin_issuer: bool,
    /// Test-only flags put at the end of core's command.
    ccsd_extra: &'a str,
}

impl GuideRun<'static> {
    /// Steps 1 to 4, the broker loop of step 6 and step 7, as written.
    const ALL: GuideRun<'static> = GuideRun {
        renewal: true,
        init_brokers: true,
        pin_issuer: true,
        ccsd_extra: "",
    };
}

/// The brokers of steps 4 and 7.
const KEPT_BROKERS: [(&str, &str, &str); 3] =
    [GUIDE_BROKERS[0], GUIDE_BROKERS[5], GUIDE_BROKERS[6]];

/// The audit crate's programs as an operator installs them: its shipped build, with no test feature. Built once
/// for each test binary into a target directory of its own, `<target>/session-keep-audit`. Built into the shared one
/// it would replace the test-feature programs that the audit crate's own tests start. The guide's `PATH` lists this
/// directory before the test-feature `ccsd`, so it must hold no core program: `<target>/default-ccsd`, where
/// `software_seal_retired_process.rs` builds a featureless `ccsd`, would put that one first once it has run, and the
/// guide's `ccsd --test-journal-bounds` would be refused. The directory that holds them.
fn audit_bins() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        // `<target>/<profile>/deps/session_keep_process-<hash>`.
        let exe = std::env::current_exe().expect("this test binary");
        let target = exe.ancestors().nth(3).expect("a target directory");
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-q", "-p", "ccsd-audit"]);
        for bin in [
            "ccsd-audit-sink",
            "ccsd-audit-verifier",
            "ccsd-audit-shipper",
        ] {
            cmd.args(["--bin", bin]);
        }
        if exe
            .ancestors()
            .nth(2)
            .and_then(Path::file_name)
            .is_some_and(|n| n == "release")
        {
            cmd.arg("--release");
        }
        let out = cmd
            .args(["--message-format=json", "--target-dir"])
            .arg(target.join("session-keep-audit"))
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for the audit programs");
        assert!(out.status.success(), "cargo build -p ccsd-audit failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let shipper = stdout
            .lines()
            .filter_map(|line| line.split("\"executable\":\"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .find(|p| p.ends_with("/ccsd-audit-shipper"))
            .expect("cargo reported no ccsd-audit-shipper");
        let dir = Path::new(shipper).parent().unwrap().to_path_buf();
        // A core program here would shadow the test-feature one the guide's `PATH` lists after this directory.
        for core in [
            "ccsd",
            "ccsd-ctl",
            "ccsd-pg-broker",
            "ccsd-seal-service",
            "ccsd-proxy",
        ] {
            assert!(
                !dir.join(core).exists(),
                "{core} is in the audit programs' directory {}, ahead of the test-feature build",
                dir.display()
            );
        }
        dir
    })
}

/// One compaction core logged: the journal's records and bytes before and after.
#[derive(Debug, Clone, Copy)]
struct Compaction {
    records_before: u64,
    bytes_after: u64,
    records_after: u64,
}

/// The compactions `log` names, in order. Only whole lines count: core may be writing the log as it is read, and a
/// line cut short has no numbers to parse yet.
fn compactions(log: &str) -> Vec<Compaction> {
    log.split_inclusive('\n')
        .filter_map(|l| l.strip_suffix('\n'))
        .filter_map(|l| l.strip_prefix("ccsd: compacted the journal from "))
        .map(|rest| {
            let w: Vec<&str> = rest.split_whitespace().collect();
            let n = |i: usize| -> u64 { w[i].trim_end_matches(',').parse().unwrap() };
            // `B0 to B1 bytes and from R0 to R1 records, ...`
            Compaction {
                bytes_after: n(2),
                records_before: n(6),
                records_after: n(8),
            }
        })
        .collect()
}

fn info(e: &AuditEpochWire) -> (StreamId, EpochInfo) {
    (
        StreamId {
            store_id: e.store_id,
            incarnation: e.incarnation,
            epoch: e.epoch,
        },
        EpochInfo {
            audit_key: e.audit_key,
            prev_head: e.prev_head,
            records: e.records,
            head_hash: e.head_hash,
        },
    )
}

/// A new host after the commands of steps 1 to 4, the broker loop of step 6, and step 7 of the guide, run as written.
/// Placeholders are filled in as the guide says, the paths move under a temporary directory, and `127.0.0.1:5432` is
/// the test Postgres. Three things stand in. `melt` is [`melt_stand_in`], and this struct starts the roles of the
/// settings file. `openssl` prints that server's password, so step 2 imports it. `melt
/// init-host`, which is not this crate's program, is replaced by the import of the one role password the server's
/// broker reads, for the owner the guide gives it.
struct GuideHost {
    path: String,
    brokers: &'static [(&'static str, &'static str, &'static str)],
    store_id: String,
    /// Core's command, as run.
    serving: String,
    /// The commands of the audit sink and verifier, as run.
    audit_script: String,
    ccsd: Option<Shell>,
    /// The log of each `ccsd` started, in order.
    ccsd_logs: Vec<PathBuf>,
    audit: Vec<Shell>,
    steps: Shell,
    /// The seal service outlives the ccsd that asks it.
    _control: Shell,
    /// Removed last, once every process is gone.
    dir: tempfile::TempDir,
}

impl GuideHost {
    fn new(renewal: bool) -> GuideHost {
        GuideHost::start(GuideRun {
            renewal,
            ..GuideRun::ALL
        })
    }

    fn start(run: GuideRun) -> GuideHost {
        let password = app_databases();
        let audit_bins = audit_bins();
        let dir = private_dir();
        let root = dir.path().to_str().unwrap().to_string();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        program(
            &bin.join("openssl"),
            &format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", pg().password),
        );
        let ctl = if run.renewal {
            PathBuf::from(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        } else {
            program(&bin.join("ccsd-ctl"), &ctl_without_renewal());
            bin.join("ccsd-ctl")
        };
        let socket = dir.path().join("core.sock");
        program(&bin.join("melt"), &melt_stand_in(&socket, &ctl));
        let shipped = Path::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .parent()
            .unwrap();
        let path = format!(
            "{}:{}:{}:/usr/bin:/bin",
            bin.display(),
            audit_bins.display(),
            shipped.display()
        );
        let uid = me().to_string();
        let digest = format!("sha256:{}", hex(&DIGEST));
        let fill = |text: String| {
            text.replace("__HOST_DIR__/ccsd", &root)
                .replace("$HOME", &format!("{root}/control"))
                .replace("__NAME__", "guide")
                .replace("127.0.0.1:5432", &upstream())
                .replace("OPERATOR_UID", &uid)
                .replace("sha256:MIGRATE_DIGEST", &digest)
                .replace("sha256:SERVER_DIGEST", &digest)
        };

        // Step 1 as written: the control host's seal service and forward, then the commands that fill the settings,
        // pinned to the service's key and to the verifier's. The roles of those settings start in their order.
        scaffold_settings(dir.path(), &fill);
        let (control, key) = guide_control_host(dir.path(), &bin, &path, &fill);
        let blocks = guide_section_step_blocks("The first deploy", 1);
        let settings = fill(blocks[2..4].concat()).replace("SERVICE_KEY", &key);
        let (filled, text) = sh(&format!("cd {root}\n{settings}"), &path);
        assert!(filled, "the guide's settings: {text}");
        assert!(blocks[4].ends_with("\nmelt init-host --cred-only\n"));
        let settings = Settings::read(dir.path());
        let audit_script = format!(
            "ccsd-audit-sink {} &\nccsd-audit-verifier {} &\n",
            settings.args("audit-sink").join(" "),
            settings.args("audit-verifier").join(" ")
        );
        let audit = Shell::start(&audit_script, &path, dir.path().join("audit.log"));
        let sockets = [
            dir.path().join("audit/sink.sock"),
            dir.path().join("audit/verifier.sock"),
        ];
        wait_for(
            "ran the guide's audit sink and verifier",
            60,
            || audit.log(),
            || sockets.iter().all(|s| UnixStream::connect(s).is_ok()),
        );
        let mut args = settings.args("core");
        if !run.pin_issuer {
            let at = args.iter().position(|a| a == "--receipt-issuer-key");
            let at = at.expect("the settings pin the issuer key");
            args.drain(at..at + 2);
        }
        // Melt names the shipper's program.
        args.push("--audit-shipper-bin".into());
        args.push(audit_bins.join("ccsd-audit-shipper").display().to_string());
        let mut serving = settings.core(&args);
        if !run.ccsd_extra.is_empty() {
            serving = format!("{} {}\n", serving.trim_end(), run.ccsd_extra);
        }
        let log = dir.path().join("ccsd.log");
        let ccsd = Shell::start(&serving, &path, log.clone());
        wait_for(
            "ran the guide's ccsd",
            60,
            || ccsd.log(),
            || ccsd.log().contains("listening on"),
        );
        let log_text = ccsd.log();
        let created = log_text
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {log_text}"));
        let store_id = created.rsplit(' ').next().unwrap().to_string();

        let six = guide_step(6);
        let (init_brokers, init_host) = six
            .split_once("melt init-host ")
            .expect("step 6 runs init-host");
        let (_, owner) = init_host.split_once("--owner-uid ").expect("an owner");
        let owner = owner.split(" --").next().unwrap();
        let stand_in = format!(
            "printf '%s\\n' '{password}' | melt cred ctl vault import --path /melt/db/app_rw \
             --owner-uid {owner} --tier 1 --provider melt-pg\n"
        );
        let mut parts = vec![
            guide_step(2),
            guide_step(3).replace("STORE_ID", &store_id),
            guide_step(4),
        ];
        if run.init_brokers {
            parts.push(init_brokers.to_string());
        }
        parts.push(stand_in);
        parts.push(guide_step(7));
        let script: String = parts.into_iter().map(&fill).collect();
        for placeholder in ["__", "STORE_ID", "_UID", "_DIGEST"] {
            assert!(!script.contains(placeholder), "{placeholder}: {script}");
        }
        let steps = Shell::start(&script, &path, dir.path().join("steps.log"));
        // The vault step 2 made is sealed by the service: no key is in the store.
        assert!(
            !dir.path().join("store/kek").exists(),
            "a software KEK dir in the store"
        );
        GuideHost {
            path,
            brokers: if run.init_brokers {
                &GUIDE_BROKERS
            } else {
                &KEPT_BROKERS
            },
            store_id,
            serving,
            audit_script,
            ccsd: Some(ccsd),
            ccsd_logs: vec![log],
            audit: vec![audit],
            steps,
            _control: control,
            dir,
        }
    }

    fn socket_of(&self, broker: &str) -> PathBuf {
        self.dir.path().join(format!("pg/{broker}/.s.PGSQL.5432"))
    }

    fn core_socket(&self) -> PathBuf {
        self.dir.path().join("core.sock")
    }

    fn journal(&self) -> PathBuf {
        self.dir.path().join("store/journal.log")
    }

    /// Waits until every broker of the guide listens, and returns the time then: every session is bound by it.
    fn every_broker_listens(&self) -> Instant {
        wait_for(
            "started every broker of the guide",
            60,
            || self.steps.log(),
            || {
                self.brokers
                    .iter()
                    .all(|(b, _, _)| self.socket_of(b).exists())
            },
        );
        Instant::now()
    }

    /// The job's login through each broker, now.
    fn logins(&self) -> Vec<(&str, Result<String, String>)> {
        self.brokers
            .iter()
            .map(|(b, role, db)| (*b, login_as(&self.socket_of(b), role, db)))
            .collect()
    }

    /// The job's login through each broker, 90 seconds after `bound_at`.
    fn logins_90_seconds_after(&self, bound_at: Instant) -> Vec<(&str, Result<String, String>)> {
        std::thread::sleep(Duration::from_secs(90).saturating_sub(bound_at.elapsed()));
        assert!(bound_at.elapsed() >= Duration::from_secs(90));
        self.logins()
    }

    fn expected_logins(&self) -> Vec<(&str, Result<String, String>)> {
        self.brokers
            .iter()
            .map(|(b, role, _)| (*b, Ok(role.to_string())))
            .collect()
    }

    /// Every session core journaled a renewal of, with the new expiry of each.
    fn renewed(&self) -> std::collections::BTreeMap<[u8; 16], Vec<u64>> {
        let (events, _) = replay(&self.journal());
        let mut out = std::collections::BTreeMap::<[u8; 16], Vec<u64>>::new();
        for e in events {
            if let Event::SessionRenewed { id, expiry, .. } = e {
                out.entry(id).or_default().push(expiry);
            }
        }
        out
    }

    /// Every log of every `ccsd` started, in order.
    fn ccsd_log(&self) -> String {
        self.ccsd_logs
            .iter()
            .map(|l| std::fs::read_to_string(l).unwrap_or_default())
            .collect()
    }

    fn compactions(&self) -> Vec<Compaction> {
        compactions(&self.ccsd_log())
    }

    /// The records of the journal now.
    fn journal_records(&self) -> u64 {
        replay(&self.journal()).0.len() as u64
    }

    /// Core never wrote its journal fault marker, and no log names `JournalFault`.
    fn no_journal_fault(&self) {
        assert!(
            !self.dir.path().join("store/journal.fault").exists(),
            "core faulted its journal: {}",
            self.ccsd_log()
        );
        let logs = format!("{}{}", self.ccsd_log(), self.steps.log());
        assert!(!logs.contains("JournalFault"), "{logs}");
    }

    /// Stops `ccsd` as a supervisor would and starts it again as Melt does for a later start: with `--store-id` in
    /// place of `--create-store`, with the same seal and audit flags.
    fn restart_ccsd(&mut self) {
        self.ccsd.take().expect("ccsd runs").stop();
        // The socket file a stopped ccsd leaves.
        let _ = std::fs::remove_file(self.core_socket());
        let again = self
            .serving
            .replace("--create-store", &format!("--store-id {}", self.store_id));
        assert_ne!(again, self.serving);
        let log = self
            .dir
            .path()
            .join(format!("ccsd-{}.log", self.ccsd_logs.len() + 1));
        let ccsd = Shell::start(&again, &self.path, log.clone());
        wait_for(
            "restarted the guide's ccsd",
            60,
            || ccsd.log(),
            || ccsd.log().contains("listening on"),
        );
        self.ccsd = Some(ccsd);
        self.ccsd_logs.push(log);
    }

    /// The pid of the guide's verifier: a process whose command line names `ccsd-audit-verifier` and this host's
    /// directory.
    fn verifier_pid(&self) -> Option<i32> {
        let root = self.dir.path().to_str().unwrap();
        std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            let cmd = std::fs::read(e.path().join("cmdline")).ok()?;
            // The program itself, not the shell whose script names it.
            let mut args = cmd.split(|b| *b == 0).map(String::from_utf8_lossy);
            let program = args.next()?;
            (program.ends_with("ccsd-audit-verifier") && args.any(|a| a.contains(root)))
                .then_some(pid)
        })
    }

    /// SIGKILL to the verifier.
    fn kill_verifier(&self) {
        let pid = self.verifier_pid().expect("the verifier runs");
        // SAFETY: a process this test started, found by its command line under this test's directory.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_for("the verifier ended", 30, String::new, || !running(pid));
    }

    /// Starts the verifier again with its line of the audit script.
    fn start_verifier(&mut self) {
        let script: String = self
            .audit_script
            .lines()
            .filter(|l| !l.starts_with("ccsd-audit-sink "))
            .map(|l| format!("{l}\n"))
            .collect();
        let log = self
            .dir
            .path()
            .join(format!("audit-{}.log", self.audit.len() + 1));
        let shell = Shell::start(&script, &self.path, log);
        let socket = self.dir.path().join("audit/verifier.sock");
        wait_for(
            "restarted the guide's verifier",
            60,
            || shell.log(),
            || UnixStream::connect(&socket).is_ok(),
        );
        self.audit.push(shell);
    }

    /// The audit epochs core reports on its socket, asked as the verifier's UID.
    fn audit_epochs(&self) -> Vec<AuditEpochWire> {
        let mut s = UnixStream::connect(self.core_socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [7; 16],
                message: Message::AuditEpochsRequest,
            },
        )
        .unwrap();
        match read_frame(&mut s).unwrap().message {
            Message::AuditEpochs { epochs } => epochs,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    /// Every audit record core signed, in every epoch, is in the sink, and the sink's copy verifies as one chain:
    /// a fresh verifier told core's epochs signs a receipt for the head of each, which it does only after it read
    /// every record of that epoch and of each earlier one back from the sink (ADR 0032). Returns the records.
    fn sink_holds_every_record(&self, epochs: usize) -> Vec<AuditRecord> {
        let sink_dir = self.dir.path().join("audit/sink");
        let deadline = Instant::now() + Duration::from_secs(60);
        let list = loop {
            let list = self.audit_epochs();
            assert_eq!(list.len(), epochs, "{list:?}");
            let cur = list.last().unwrap();
            let mut v = Verifier::new(
                Box::new(LocalSink::open(&sink_dir).unwrap()),
                cur.audit_key,
                cur.prev_head,
                ReceiptIssuer::from_seed(&[1; 32], [1; 16]).unwrap(),
            );
            v.set_epochs(list.iter().map(info)).unwrap();
            let refused: Vec<String> = list
                .iter()
                .filter_map(|e| {
                    let (s, i) = info(e);
                    v.request_receipt(s, i.records, i.head_hash, now())
                        .err()
                        .map(|r| format!("epoch {}: {r:?}", e.epoch))
                })
                .collect();
            if refused.is_empty() {
                break list;
            }
            assert!(Instant::now() < deadline, "{refused:?}");
            std::thread::sleep(Duration::from_secs(1));
        };
        // One chain across the restarts: each epoch begins at the head of the one before.
        for w in list.windows(2) {
            assert_eq!(w[1].prev_head, w[0].head_hash, "{list:?}");
        }
        let sink = LocalSink::open(&sink_dir).unwrap();
        let mut records = Vec::new();
        for e in &list {
            let (stream, i) = info(e);
            assert!(sink.span(stream).unwrap().contiguous >= i.records, "{e:?}");
            for seq in 1..=i.records {
                let object = sink.read(stream, seq).unwrap();
                let rec = AuditRecord::decode(&object[..object.len() - 64]).unwrap();
                assert_eq!(rec.sequence, seq);
                records.push(rec);
            }
        }
        records
    }
}

/// The audit outcome of a renewal core refused as too early (`Refusal::RenewTooEarly`, runtime `refusal_code`).
const RENEW_TOO_EARLY: u16 = OUTCOME_DENIED_BASE + 9;

/// Criteria 1, 2 and 5 on the commands themselves: following the guide `melt new` writes, the schema job, the server and
/// every administrator broker accept a login 90 seconds after the bind, and the signed audit holds one record for every
/// renewal.
#[test]
fn following_the_scaffold_guide_the_seed_job_connects_90_seconds_after_the_bind() {
    let host = GuideHost::new(true);
    let bound_at = host.every_broker_listens();

    let logins = host.logins_90_seconds_after(bound_at);
    assert_eq!(logins, host.expected_logins(), "{}", host.steps.log());

    let renewed = host.renewed();
    assert_eq!(renewed.len(), GUIDE_BROKERS.len(), "{renewed:?}");
    let (_, audit) = replay(&host.dir.path().join("store/journal.log"));
    for (session, expiries) in &renewed {
        assert!(expiries.len() >= 3, "{expiries:?}");
        let records: Vec<(u32, u16)> = audit
            .iter()
            .filter(|r| r.action == AuditAction::SessionRenew as u8 && r.session_id == *session)
            .map(|r| (r.principal_uid, r.outcome))
            .collect();
        // Every renewal core made is audited as allowed, under the owner's UID. A renewal may land between the two
        // reads of the journal.
        let allowed = records.iter().filter(|r| r.1 == OUTCOME_ALLOWED).count();
        assert!(allowed >= expiries.len(), "{records:?}");
        // The only refusal is `RenewTooEarly`, which `session keep` asks again a second later. It counts its 20 s
        // from before its bind call, so when core stamps the bind or a renewal seconds later, as it does on a loaded
        // host, the next renewal can reach core before core's 20 s since the last extension.
        assert!(
            records
                .iter()
                .all(|r| r.0 == me() && (r.1 == OUTCOME_ALLOWED || r.1 == RENEW_TOO_EARLY)),
            "{records:?}"
        );
    }
    let log = host.steps.log();
    assert_eq!(bound(&log).len(), GUIDE_BROKERS.len(), "{log}");
}

/// Defeat run: the same commands with the renewal taken out of `session keep`. Every login, the schema job's included, is
/// refused as expired 90 seconds after the bind.
#[test]
fn defeat_run_following_the_scaffold_guide_with_no_renewal_the_seed_job_is_refused() {
    let host = GuideHost::new(false);
    let bound_at = host.every_broker_listens();

    for (broker, login) in host.logins_90_seconds_after(bound_at) {
        let refused = login.expect_err(broker);
        assert!(refused.contains("(refusal 14)"), "{broker}: {refused}");
    }
    assert!(host.renewed().is_empty(), "{:?}", host.renewed());
}

// ---- the guide's audit steps: core compacts its journal on a deployed host -----

/// The journal bound of the guide's compaction tests (ccsd-core feature `test-journal-bounds`): 48 records, with room
/// in bytes. The three kept sessions of steps 4 and 7 renew every 20 seconds, so they pass half of it about once a
/// minute, as they pass half of 64 MiB in days.
const SMALL_RECORDS: u64 = 48;
const SMALL_BYTES: u64 = 4 << 20;

fn small_bound() -> String {
    format!("--test-journal-bounds {SMALL_BYTES}:{SMALL_RECORDS}")
}

impl GuideHost {
    /// Waits until core has compacted its journal `n` times in all. Each compaction began past half the bound and
    /// left the journal under half of it, and right after each one every broker's login succeeds. Core never faults
    /// its journal meanwhile.
    fn compacts_until(&self, n: usize, checked: &mut usize) {
        let threshold = SMALL_RECORDS / 2;
        let deadline = Instant::now() + Duration::from_secs(180 * n as u64);
        loop {
            let seen = self.compactions();
            for c in &seen[*checked..] {
                assert!(c.records_before >= threshold, "{c:?}");
                assert!(
                    c.records_after < threshold && c.bytes_after < SMALL_BYTES / 2,
                    "a compaction left the journal over half its bound: {c:?}\n{}",
                    self.ccsd_log()
                );
                assert_eq!(self.logins(), self.expected_logins(), "{c:?}");
            }
            *checked = seen.len();
            self.no_journal_fault();
            if *checked >= n {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{checked} of {n} compactions: {}",
                self.ccsd_log()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Criteria 2, 3 and 4 on the commands themselves: following the guide's audit steps as written, with real `ccsd`,
/// `ccsd-audit-shipper`, `ccsd-audit-sink`, `ccsd-audit-verifier` and `ccsd-ctl session keep` on one host and one
/// UID, the three kept sessions of steps 4 and 7 drive the journal past half its bound again and again. After each
/// compaction the journal is under half the bound and every login succeeds. The journal core restarts on holds the
/// folded renewals. Afterwards every audit record core signed, in both epochs, is in the sink and verifies as one
/// chain, and every renewal core decided was allowed.
#[test]
fn following_the_guides_audit_steps_the_journal_compacts_each_time_it_passes_half_its_bound() {
    let extra = small_bound();
    let mut host = GuideHost::start(GuideRun {
        init_brokers: false,
        ccsd_extra: &extra,
        ..GuideRun::ALL
    });
    host.every_broker_listens();
    let mut checked = 0;
    host.compacts_until(2, &mut checked);
    // The real daemon restarts on a compacted journal that holds folded renewals.
    let (events, _) = replay(&host.journal());
    let folded = events
        .iter()
        .filter(|e| matches!(e, Event::SessionRenewalsFolded { .. }))
        .count();
    assert!(folded >= 1, "{events:?}");
    host.restart_ccsd();
    host.compacts_until(checked.max(2) + 1, &mut checked);
    host.compacts_until(3, &mut checked);
    let log = host.ccsd_log();
    let after_restart =
        compactions(&std::fs::read_to_string(host.ccsd_logs.last().unwrap()).unwrap());
    assert!(!after_restart.is_empty(), "{log}");

    let records = host.sink_holds_every_record(2);
    let renewals: Vec<u16> = records
        .iter()
        .filter(|r| r.action == AuditAction::SessionRenew as u8)
        .map(|r| r.outcome)
        .collect();
    // Each of the three kept sessions was renewed: the records the fold removed from the journal are in the sink.
    let allowed = renewals.iter().filter(|o| **o == OUTCOME_ALLOWED).count();
    assert!(allowed >= 3, "{renewals:?}");
    assert!(
        renewals
            .iter()
            .all(|o| *o == OUTCOME_ALLOWED || *o == RENEW_TOO_EARLY),
        "{renewals:?}"
    );
    assert!(records
        .iter()
        .any(|r| r.action == AuditAction::JournalCompacted as u8));
    host.no_journal_fault();
}

/// Defeat run of the receipts: the same steps with `--receipt-issuer-key` taken out of core's arguments, so core runs
/// on the development trust. The journal passes half its bound and stays past it: core never compacts.
#[test]
fn defeat_run_following_the_guide_without_the_pinned_issuer_key_the_journal_never_compacts() {
    let extra = small_bound();
    let host = GuideHost::start(GuideRun {
        init_brokers: false,
        pin_issuer: false,
        ccsd_extra: &extra,
        ..GuideRun::ALL
    });
    host.every_broker_listens();
    let threshold = SMALL_RECORDS / 2;
    wait_for(
        "the journal passed half its bound",
        300,
        || host.ccsd_log(),
        || host.journal_records() >= threshold,
    );
    std::thread::sleep(Duration::from_secs(30));
    assert!(host.journal_records() >= threshold);
    assert_eq!(host.compactions().len(), 0, "{}", host.ccsd_log());
}

/// Defeat run of the fold: the same steps with the test-only `--test-no-renewal-fold`. Core compacts, but every
/// renewal of the kept sessions stays, so a compaction leaves the journal over half its bound.
#[test]
fn defeat_run_with_the_renewal_fold_turned_off_a_compaction_leaves_the_journal_over_half_its_bound()
{
    let extra = format!("{} --test-no-renewal-fold", small_bound());
    let host = GuideHost::start(GuideRun {
        init_brokers: false,
        ccsd_extra: &extra,
        ..GuideRun::ALL
    });
    host.every_broker_listens();
    let threshold = SMALL_RECORDS / 2;
    wait_for(
        "a compaction left the journal over half its bound",
        600,
        || host.ccsd_log(),
        || {
            host.compactions()
                .iter()
                .any(|c| c.records_after >= threshold)
        },
    );
}

/// Criterion 5: in the guide's layout, a killed verifier makes core refuse a new grant with code 22 once 60 seconds
/// pass with no receipt, and the verifier started again with the settings' arguments lifts it. No audit record is lost:
/// the sink holds every one and it verifies.
#[test]
fn following_the_guide_a_killed_verifier_stops_new_grants_after_60_seconds_and_its_restart_lifts_that(
) {
    let mut host = GuideHost::start(GuideRun {
        init_brokers: false,
        ..GuideRun::ALL
    });
    host.every_broker_listens();
    wait_for(
        "every login succeeds",
        60,
        || host.steps.log(),
        || host.logins() == host.expected_logins(),
    );
    host.kill_verifier();
    let killed = Instant::now();
    // Inside the deadline a new grant still succeeds.
    assert_eq!(host.logins(), host.expected_logins());
    let (health, role, db) = KEPT_BROKERS[0];
    let refused =
        |r: &Result<String, String>| r.as_ref().is_err_and(|e| e.contains("(refusal 22)"));
    wait_for(
        "core refused a login with code 22",
        150,
        || host.ccsd_log(),
        || refused(&login_as(&host.socket_of(health), role, db)),
    );
    assert!(
        killed.elapsed() >= Duration::from_secs(55),
        "refused after {:?}",
        killed.elapsed()
    );
    host.start_verifier();
    wait_for(
        "every login succeeds again",
        120,
        || host.steps.log(),
        || host.logins() == host.expected_logins(),
    );
    host.sink_holds_every_record(1);
    host.no_journal_fault();
}

// ---- the guide's move of a software-sealed host to the remote seal ------------

/// A script run to its end with `bash`, with only `path` in its environment: whether it exited 0, and its output.
fn sh(script: &str, path: &str) -> (bool, String) {
    let out = Command::new("/bin/bash")
        .arg("-c")
        .arg(format!("set -e\n{script}"))
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::null())
        .output()
        .expect("run bash");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// The key bytes of a `software.kek` file: what follows its 16-byte header.
fn kek_bytes(file: &Path) -> Vec<u8> {
    let k = std::fs::read(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    assert_eq!(k.len(), 48, "{}", file.display());
    k[16..].to_vec()
}

/// Every file under `dir` whose bytes hold one of `keys`, or whose name starts with `software.kek`.
fn key_material_under(dir: &Path, keys: &[&[u8]]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let kind = e.file_type().unwrap();
            if kind.is_dir() {
                dirs.push(e.path());
            } else if kind.is_file() {
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                let named = e.file_name().to_string_lossy().starts_with("software.kek");
                if named || keys.iter().any(|k| bytes.windows(k.len()).any(|w| w == *k)) {
                    found.push(e.path());
                }
            }
        }
    }
    found
}

/// The commands of "Moving a host to the remote seal", read from the guide `melt new` writes and run as written,
/// against a real `ccsd` on a software-sealed store and a real `ccsd-seal-service` started by step 1 of "The first
/// deploy" (the forward is [`SSH_STAND_IN`]). Afterwards the Postgres administrator's password, stored before the
/// move, still logs in through a broker, and no file in the store holds key material.
#[test]
fn the_guides_move_takes_a_software_sealed_store_to_the_seal_service_and_leaves_no_key_in_it() {
    let mut host = Host::new();
    let store = host.store.path().join("s");
    let old_kek = kek_bytes(&store.join("kek/software.kek"));

    let control_dir = private_dir();
    let cd = control_dir.path();
    let bin = cd.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shipped = Path::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .parent()
        .unwrap();
    let path = format!("{}:{}:/usr/bin:/bin", bin.display(), shipped.display());
    let (socket, store_s, root) = (
        host.socket().display().to_string(),
        store.display().to_string(),
        cd.display().to_string(),
    );
    program(
        &bin.join("melt"),
        &melt_stand_in(
            &host.socket(),
            Path::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()),
        ),
    );
    let fill = |text: String| {
        text.replace("__HOST_DIR__/ccsd/core.sock", &socket)
            .replace("__HOST_DIR__/ccsd/store", &store_s)
            .replace("__HOST_DIR__/ccsd", &root)
            .replace("$HOME", &format!("{root}/control"))
            .replace("__NAME__", "guide")
    };
    // Step 1: the control host, then the settings. The audit roles are not started here.
    scaffold_settings(cd, &fill);
    let (control, key) = guide_control_host(cd, &bin, &path, &fill);
    let blocks = guide_section_step_blocks("The first deploy", 1);
    let settings = fill(blocks[2..4].concat()).replace("SERVICE_KEY", &key);
    let (filled, text) = sh(&format!("cd {root}\n{settings}"), &path);
    assert!(filled, "the guide's settings: {text}");
    let service_kek = kek_bytes(&cd.join("control/ccsd-seal/guide/key/software.kek"));

    // Step 2, with the old ccsd running.
    let (migrated, text) = sh(&fill(guide_move_step(2)), &path);
    assert!(migrated, "seal migrate: {text}");
    assert!(text.contains("migrated entries"), "{text}");

    // Step 3: stop the old ccsd and start core from the settings, without the audit flags.
    host.stop_ccsd();
    let _ = std::fs::remove_file(host.socket());
    let store_id = hex(&host.store_id);
    let third = fill(guide_move_step(3)).replace("STORE_ID", &store_id);
    let fills = third
        .strip_suffix("melt init-host --cred-only\n")
        .expect("step 3 ends with the start");
    let (filled, text) = sh(&format!("cd {root}\n{fills}"), &path);
    assert!(filled, "move step 3: {text}");
    let settings = Settings::read(cd);
    assert_eq!(settings.value("store_id"), Some(store_id.as_str()));
    let restart = settings.core(&["--responder".into(), me().to_string()]);
    let ccsd = Shell::start(&restart, &path, cd.join("ccsd.log"));
    wait_for(
        "restarted ccsd on the seal service",
        60,
        || ccsd.log(),
        || ccsd.log().contains("listening on"),
    );

    // Step 4.
    let (erased, text) = sh(&fill(guide_move_step(4)), &path);
    assert!(erased, "seal erase-retired: {text}");

    // The secret stored before the move releases: the administrator's broker logs in with it.
    let keep = host.keep();
    let held = key_material_under(&store, &[&old_kek, &service_kek]);
    assert_eq!(held, Vec::<PathBuf>::new(), "key material in the store");
    drop(keep);
    drop(ccsd);
    drop(control);
}
