//! The supervisor that keeps a `melt deploy` rotation broker's CCSD session alive (feature
//! `melt-deploy-pg-broker-session-renewal`, ccsd ADR 0013 step 8 and ADR 0014 section 4a, ADR 0035).
//!
//! A session lasts at most 60 seconds, and an unclean restart of core invalidates every one. CCSD renews only a
//! session its fastenv watcher bound, and a broker that `melt deploy` starts has no watcher. So `melt deploy` starts
//! one detached process per `pg_rotation:` declaration, `melt deploy pg-supervise <spec> <role>`, as the same UID
//! that deployed. It does four things:
//!
//! 1. Renews the broker's session every 20 seconds (`SessionRenew`, which the session's owner may send).
//! 2. When core says the session is over and nothing denies it (refusals 12, 14 and 16, as for a session an unclean
//!    restart closed or one that expired), binds a new session as the CCSD administrator and starts the broker again
//!    on it. The old broker is ended only after the bind succeeds. A broker that stopped is started again on a new
//!    session too, once core has answered for the old one.
//! 3. A renewal core did not decide (core unreachable, a late observation, a reconcile pending) is asked again every
//!    second. The broker is ended only once the session's time is over, and the failure is recorded. `melt deploy
//!    status` prints it by name. The supervisor keeps asking, so a core that comes back serves again with no manual
//!    step.
//! 4. A denial (refusal 13) ends the broker and records the failure. Nothing is bound or started again until a
//!    person deploys again. A resumed supervisor asks core for the same session and gets the same answer.
//!
//! The codes are read through `ccsd_protocol::renewal` (ccsd ADR 0035, item 11).
//!
//! The supervisor holds no secret. It sends the session id and the binding the deploy derived, and the broker
//! still gets every password from core.
//!
//! It starts a broker only under the deploy lock, and it reads the session record again once it holds the lock
//! (feature `ccsd-power-loss-recovery-completes`). A newer session whose broker runs is kept and renewed. A record
//! that is gone ends the supervisor.
//!
//! A host restart ends it with every other deploy process. `melt deploy resume <spec>` is melt's startup path
//! (feature `melt-pg-supervisor-survives-reboot`): for each declaration whose session record the deploy state still
//! holds, it starts the supervisor again, and the supervisor starts the broker on a new session when the old one
//! is gone. It provisions and deploys nothing. The status is `DEGRADED` while that restart is in progress, and
//! `FAILED` by name when the supervisor cannot start or has no serving broker within the session bound.
//! `melt deploy stop` removes the record, so a stopped broker stays stopped.
//!
//! Not built: something on the host that runs `melt deploy resume` at boot (melt installs no boot unit), and a
//! separate broker UID.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use melt_cred::ccsd::{judge_renewal, CcsdClient, CcsdError, RenewRefusal};

use super::pg_rotation::{
    binding_of, broker_pid, launch, lock_state, me, session_file, state_dir, PgRotationSpec,
    SESSION_SECS,
};
use super::Spec;

/// A renewal sooner than this after the last is refused by core (`RENEW_MIN_INTERVAL_SECS`).
pub(crate) const RENEW_EVERY: Duration = Duration::from_secs(20);
/// How often the supervisor wakes to check the broker, a due renewal, or a retry.
const TICK: Duration = Duration::from_secs(1);
/// The longest wait between two rebinds that fail one after the other.
const REBIND_PAUSE_MAX: Duration = Duration::from_secs(30);
/// A renewal call gives up after this long, so a hung core costs less than the session's 60 seconds.
pub(crate) const RENEW_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(15);
static SPEC_FILE: OnceLock<PathBuf> = OnceLock::new();

/// `melt deploy <spec>` records the spec's own path, so the supervisor it starts reads the same file.
pub(crate) fn remember_spec_file(file: Option<&String>) {
    if let Some(f) = file {
        if let Ok(p) = fs::canonicalize(f) {
            let _ = SPEC_FILE.set(p);
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn supervisor_pid_file(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.supervisor.pid", d.role))
}

fn supervisor_log(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.supervisor.log", d.role))
}

fn status_file(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.status", d.role))
}

/// The pid of a running supervisor for `d`, read from its pid file. After a reboot that pid may be any process, the
/// supervisor of another declaration or deployment included, so it counts only when its command line is
/// `pg-supervise <spec> <role>` and its standard error is this declaration's supervisor log.
fn supervisor_pid(spec: &Spec, d: &PgRotationSpec) -> Option<i32> {
    let pid = fs::read_to_string(supervisor_pid_file(spec, d))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .filter(|p| *p > 1)?;
    let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    // The command line ends with a NUL, so the last piece is empty.
    let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
    let [.., sub, _spec, role, _] = args.as_slice() else {
        return None;
    };
    if *sub != b"pg-supervise" || *role != d.role.as_bytes() {
        return None;
    }
    let log = fs::metadata(supervisor_log(spec, d)).ok()?;
    let stderr = fs::metadata(format!("/proc/{pid}/fd/2")).ok()?;
    ((log.dev(), log.ino()) == (stderr.dev(), stderr.ino())).then_some(pid)
}

/// The state last recorded: `ok`, `degraded` or `failed` by the supervisor, `restarting` or `restart_failed` by
/// `melt deploy resume`. Also when, the last renewal, and why.
#[derive(Debug, PartialEq, Eq)]
struct Recorded {
    state: String,
    at: u64,
    renewed: u64,
    detail: String,
}

fn parse_recorded(t: &str) -> Option<Recorded> {
    let get = |k: &str| {
        t.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(str::to_string)
    };
    Some(Recorded {
        state: get("state")?,
        at: get("at")?.parse().ok()?,
        renewed: get("renewed")?.parse().ok()?,
        detail: get("detail").unwrap_or_default(),
    })
}

fn read_recorded(spec: &Spec, d: &PgRotationSpec) -> Option<Recorded> {
    fs::read_to_string(status_file(spec, d))
        .ok()
        .and_then(|t| parse_recorded(&t))
}

fn write_status(spec: &Spec, d: &PgRotationSpec, state: &str, renewed: u64, detail: &str) {
    let file = status_file(spec, d);
    let tmp = file.with_extension("status.tmp");
    let text = format!(
        "state={state}\nat={}\nrenewed={renewed}\ndetail={}\n",
        now_unix(),
        detail.replace('\n', " ")
    );
    let wrote = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|_| fs::rename(&tmp, &file));
    if let Err(e) = wrote {
        eprintln!("pg_rotation {}: cannot record the status: {e}", d.role);
    }
}

/// A session id and its incarnation, as the session record holds them.
type Session = ([u8; 16], [u8; 16]);

fn read_session(spec: &Spec, d: &PgRotationSpec) -> Result<Session, String> {
    let f = session_file(spec, d);
    let t = fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
    let mut it = t.split_whitespace().map(unhex16);
    match (it.next(), it.next()) {
        (Some(Some(s)), Some(Some(i))) => Ok((s, i)),
        _ => Err(format!("{} is malformed", f.display())),
    }
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// What a renewal came to.
enum Renewal {
    Renewed,
    /// Core says the window is not due. The session is alive.
    TooEarly,
    /// Core could not be asked, or did not decide: a late observation, a reconcile pending, a journal fault. The
    /// session may still be live, so ask again.
    Later(String),
    /// The session is over and nothing denies it. Bind a new one.
    Over(String),
    /// A denial covers it. Bind nothing.
    Denied(String),
}

/// How a refusal code is read. [`judge_renewal`] outside the tests' defeat runs.
type Judge = fn(u16) -> RenewRefusal;

fn renew(d: &PgRotationSpec, session: [u8; 16], incarnation: [u8; 16], judge: Judge) -> Renewal {
    let (service_id, digest) = binding_of(d);
    let mut c = match CcsdClient::connect(&d.ccsd_socket, RENEW_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Renewal::Later(format!("cannot reach the CCSD daemon: {e}")),
    };
    // The deploying UID is CCSD's administrator. A session of another UID (separate accounts, ccsd ADR 0035, item
    // 14) is renewed for its owner as the administrator. The owner's own UID renews its own as before.
    let renewed = if d.owner_uid == me() {
        c.session_renew(session, incarnation, service_id, digest, now_unix())
    } else {
        c.operator_session_renew(
            d.owner_uid,
            session,
            incarnation,
            service_id,
            digest,
            now_unix(),
        )
    };
    match renewed {
        Ok(_) => Renewal::Renewed,
        Err(e @ CcsdError::RuntimeRefused { .. }) => {
            let why = format!("CCSD refused the session renewal: {e}");
            let CcsdError::RuntimeRefused { code, .. } = e else {
                return Renewal::Later(why);
            };
            match judge(code) {
                RenewRefusal::TooEarly => Renewal::TooEarly,
                RenewRefusal::Over => Renewal::Over(why),
                RenewRefusal::Denied => Renewal::Denied(why),
                RenewRefusal::Later => Renewal::Later(why),
            }
        }
        Err(e) => Renewal::Later(format!("the renewal call failed: {e}")),
    }
}

/// Debug builds only: the pause point of the test that runs `resume` and `stop` at once. With
/// `MELT_TEST_PG_RESUME_PAUSE=<path>` a supervisor that `resume` started, having read the session record and not yet
/// recorded its pid, creates `<path>.paused` and waits for `<path>`. `resume` waits for it all that time. The wait
/// ends before `resume` gives up on the supervisor. A release build has none of this.
#[cfg(debug_assertions)]
fn resume_test_pause() {
    let Some(go) = std::env::var_os("MELT_TEST_PG_RESUME_PAUSE").map(PathBuf::from) else {
        return;
    };
    let _ = fs::write(go.with_extension("paused"), "");
    let deadline = Instant::now() + READY_TIMEOUT - Duration::from_secs(5);
    while !go.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What [`rebind`] did once it held the deploy lock.
enum Rebound {
    /// A new session is bound and this process started the broker on it.
    Started(std::process::Child, Session),
    /// Another command recorded a newer session and its broker runs. It is kept, and renewed from now on.
    Adopted(Session),
    /// The record is gone, as `melt deploy stop` leaves it. Nothing was bound or started.
    Stopped,
    /// Core denies the session. Nothing was bound or started.
    Denied(String),
}

/// Bind a new session and start the broker again, under the deploy lock. The wait for that lock has no bound, so the
/// session record is read again once it is held: `held` is what the supervisor read before, and another command may
/// have changed the record since. A denial can arrive during that wait too, so core answers for the session again
/// under the lock, and for a recorded session that differs, and a new one is bound only when each answer is alive or
/// over. The lock lasts until the new broker and its record are in place, so a stop sees both or neither.
fn rebind(spec: &Spec, d: &PgRotationSpec, held: Session, judge: Judge) -> Result<Rebound, String> {
    let _lock = lock_state(spec)?;
    if matches!(session_file(spec, d).try_exists(), Ok(false)) {
        return Ok(Rebound::Stopped);
    }
    // A record that cannot be read is written again by the launch.
    let mut asked = vec![held];
    if let Ok(now) = read_session(spec, d) {
        if now != held {
            if broker_pid(spec, d).is_some() {
                return Ok(Rebound::Adopted(now));
            }
            asked.push(now);
        }
    }
    for (session, incarnation) in asked {
        match renew(d, session, incarnation, judge) {
            Renewal::Renewed | Renewal::TooEarly | Renewal::Over(_) => {}
            Renewal::Denied(e) => return Ok(Rebound::Denied(e)),
            Renewal::Later(e) => return Err(e),
        }
    }
    let child = launch(spec, d, true)?;
    Ok(Rebound::Started(child, read_session(spec, d)?))
}

fn ended_without_a_record(role: &str) {
    eprintln!(
        "pg_rotation {role}: the session record is gone, so the supervisor ends and starts nothing"
    );
}

/// The supervisor loop. Returns when its own state cannot be read, and when it finds the session record gone.
pub(super) fn supervise(spec: &Spec, role: &str) -> Result<(), String> {
    supervise_with(spec, role, judge_renewal)
}

fn supervise_with(spec: &Spec, role: &str, judge: Judge) -> Result<(), String> {
    let d = spec
        .pg_rotation
        .iter()
        .find(|d| d.role == role)
        .ok_or_else(|| format!("the spec declares no pg_rotation role {role}"))?;
    let (mut session, mut incarnation) = read_session(spec, d)?;
    // `melt deploy resume` records `restarting` before it starts this process.
    let before = read_recorded(spec, d).filter(|r| r.state == "restarting");
    let mut restarting = before.is_some();
    #[cfg(debug_assertions)]
    if restarting {
        resume_test_pause();
    }
    let pid = std::process::id();
    let _ = fs::write(supervisor_pid_file(spec, d), format!("{pid}\n"));
    // The deploy bound this session moments ago, so it has its whole bound left. A restart has the same bound to
    // get a serving broker before it counts as failed.
    let mut expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
    let mut last_renewed = before.map_or_else(now_unix, |r| r.renewed);
    let mut last_renew: Option<Instant> = None;
    // Core denies the session: nothing is renewed, bound or started again.
    let mut denied = false;
    // A rebind core refused is tried again later each time, because every try is written to core's audit.
    let mut pause = TICK;
    let mut not_before = Instant::now();
    let mut child: Option<std::process::Child> = None;
    if restarting {
        write_status(
            spec,
            d,
            "degraded",
            last_renewed,
            "restart in progress: the supervisor was started again from the deploy state and no session is confirmed yet",
        );
    } else {
        write_status(spec, d, "ok", last_renewed, "session bound by this deploy");
    }
    loop {
        if let Some(c) = child.as_mut() {
            if c.try_wait().is_ok_and(|s| s.is_some()) {
                child = None;
            }
        }
        if matches!(session_file(spec, d).try_exists(), Ok(false)) {
            ended_without_a_record(role);
            return Ok(());
        }
        let dead = !denied && broker_pid(spec, d).is_none();
        let due = !denied
            && Instant::now() >= not_before
            && (dead || last_renew.is_none_or(|t| t.elapsed() >= RENEW_EVERY));
        if due {
            let mut failure: Option<String> = None;
            // Why a new session is bound and the broker started on it.
            let mut over: Option<String> = None;
            // Core's words when it denies the session.
            let mut denial: Option<String> = None;
            match renew(d, session, incarnation, judge) {
                // Core holds the session, so no denial stops a new one. A broker that serves nothing moves no
                // time on, so a start that keeps failing is recorded as failed.
                Renewal::Renewed | Renewal::TooEarly if dead => {
                    over = Some("the broker is not running".into());
                }
                Renewal::Renewed | Renewal::TooEarly => {
                    last_renew = Some(Instant::now());
                    expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
                    last_renewed = now_unix();
                    restarting = false;
                    write_status(spec, d, "ok", last_renewed, "session renewed");
                }
                Renewal::Over(e) => over = Some(e),
                Renewal::Later(e) => failure = Some(e),
                Renewal::Denied(e) => denial = Some(e),
            }
            if let Some(reason) = over {
                match rebind(spec, d, (session, incarnation), judge) {
                    Ok(Rebound::Denied(e)) => denial = Some(e),
                    Ok(Rebound::Stopped) => {
                        ended_without_a_record(role);
                        return Ok(());
                    }
                    Ok(Rebound::Adopted(now)) => {
                        (session, incarnation) = now;
                        // Renewed on the next tick, which also confirms core knows it.
                        last_renew = None;
                        expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
                        write_status(
                            spec,
                            d,
                            "degraded",
                            last_renewed,
                            "another command recorded a newer session and its broker runs: it is kept and not renewed yet",
                        );
                    }
                    Ok(Rebound::Started(c, now)) => {
                        pause = TICK;
                        child = Some(c);
                        (session, incarnation) = now;
                        last_renew = Some(Instant::now());
                        expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
                        last_renewed = now_unix();
                        restarting = false;
                        write_status(
                            spec,
                            d,
                            "ok",
                            last_renewed,
                            &format!("rebound a new session and restarted the broker ({reason})"),
                        );
                    }
                    Err(e) => {
                        not_before = Instant::now() + pause;
                        pause = (pause * 2).min(REBIND_PAUSE_MAX);
                        failure = Some(format!("{reason}; the rebind failed: {e}"));
                    }
                }
            }
            if let Some(e) = denial {
                // A rebind would give back what the denial took away.
                super::pg_rotation::kill_broker(spec, d);
                denied = true;
                let failed = if restarting {
                    "the restart failed: "
                } else {
                    ""
                };
                let why = format!(
                    "{failed}CCSD denies the session, so the broker is stopped and no new session is bound: {e}. Check the denial, then run melt deploy <spec.yaml>"
                );
                eprintln!("pg_rotation {role}: {why}");
                write_status(spec, d, "failed", last_renewed, &why);
            }
            if let Some(f) = failure {
                let (failed, retrying) = if restarting {
                    ("the restart failed: ", "restart in progress: ")
                } else {
                    ("", "")
                };
                if Instant::now() >= expiry {
                    // The session is past its bound, so the broker cannot serve. End it, so it is not a listener
                    // that only refuses, and say so.
                    super::pg_rotation::kill_broker(spec, d);
                    write_status(
                        spec,
                        d,
                        "failed",
                        last_renewed,
                        &format!(
                            "{failed}the session could not be renewed or rebound and the broker is stopped: {f}"
                        ),
                    );
                } else {
                    write_status(
                        spec,
                        d,
                        "degraded",
                        last_renewed,
                        &format!("{retrying}the session is not renewed, retrying: {f}"),
                    );
                }
            }
        }
        std::thread::sleep(TICK);
    }
}

/// End a running supervisor and wait for it to go. `Some(pid)` when one ran.
pub(super) fn stop_supervisor(spec: &Spec, d: &PgRotationSpec) -> Option<i32> {
    let pid = supervisor_pid(spec, d)?;
    // The command line of this pid names `pg-supervise`, read just above.
    if super::pg_rotation::end_process(pid) {
        let _ = fs::remove_file(supervisor_pid_file(spec, d));
    }
    Some(pid)
}

/// Remove the supervisor's records, after `melt deploy stop`.
pub(super) fn forget(spec: &Spec, d: &PgRotationSpec) {
    for f in [
        supervisor_pid_file(spec, d),
        session_file(spec, d),
        status_file(spec, d),
    ] {
        let _ = fs::remove_file(f);
    }
}

/// `melt deploy resume` for `d`, under the caller's deploy lock: start the supervisor again from the deploy state.
/// A declaration with no session record was never started by a deploy, or was stopped, and stays as it is. A restart
/// that cannot happen is recorded, so `melt deploy status` names it.
pub(super) fn resume(spec: &Spec, d: &PgRotationSpec) -> Result<Vec<String>, String> {
    if !session_file(spec, d).exists() {
        return Ok(vec![format!(
            "pg_rotation {}: nothing to resume, the deploy state holds no session (never deployed, or stopped)",
            d.role
        )]);
    }
    ensure_supervisor(spec, d, true).inspect_err(|e| {
        let renewed = read_recorded(spec, d).map_or(0, |r| r.renewed);
        write_status(spec, d, "restart_failed", renewed, e);
    })
}

/// Start the supervisor for a broker this deploy started, unless one runs. The caller holds the deploy lock
/// ([`lock_state`]), so two commands never each start one. A broker with no recorded session was started by hand,
/// and is not this deploy's to renew: the line says so. `restart` is [`resume`]: the status says a restart is in
/// progress until the supervisor reports.
pub(super) fn ensure_supervisor(
    spec: &Spec,
    d: &PgRotationSpec,
    restart: bool,
) -> Result<Vec<String>, String> {
    if !session_file(spec, d).exists() {
        return Ok(vec![format!(
            "pg_rotation {}: the broker was not started by this deploy, so melt does not renew its session",
            d.role
        )]);
    }
    if let Some(pid) = supervisor_pid(spec, d) {
        return Ok(vec![format!(
            "pg_rotation {}: session supervisor already runs (pid {pid})",
            d.role
        )]);
    }
    let file = SPEC_FILE.get().ok_or_else(|| {
        format!(
            "pg_rotation {}: the spec's path is unknown, so no session supervisor can start",
            d.role
        )
    })?;
    let exe = std::env::current_exe()
        .map_err(|e| format!("pg_rotation {}: cannot find melt: {e}", d.role))?;
    if restart {
        let renewed = read_recorded(spec, d).map_or(0, |r| r.renewed);
        write_status(
            spec,
            d,
            "restarting",
            renewed,
            "restart in progress: starting the session supervisor from the deploy state",
        );
    } else {
        // An old report must not pass for the new supervisor's.
        let _ = fs::remove_file(status_file(spec, d));
    }
    let log = supervisor_log(spec, d);
    let stderr = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&log)
        .map_err(|e| format!("pg_rotation {}: {}: {e}", d.role, log.display()))?;
    let mut child = Command::new(exe)
        .args(["deploy", "pg-supervise"])
        .arg(file)
        .arg(&d.role)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        // Its own process group, so it outlives this deploy.
        .process_group(0)
        .spawn()
        .map_err(|e| {
            format!(
                "pg_rotation {}: cannot start the session supervisor: {e}",
                d.role
            )
        })?;
    let pid = child.id();
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "pg_rotation {}: the session supervisor exited ({status}): {}",
                d.role,
                fs::read_to_string(&log).unwrap_or_default().trim()
            ));
        }
        if supervisor_pid(spec, d) == Some(pid as i32)
            && read_recorded(spec, d).is_some_and(|r| r.state != "restarting")
        {
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "pg_rotation {}: the session supervisor did not start within {}s",
                d.role,
                READY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Detached: nothing here waits on it.
    drop(child);
    Ok(vec![format!(
        "pg_rotation {}: started the session supervisor (pid {pid}), which renews the broker's session and rebinds it after a core restart",
        d.role
    )])
}

/// The `melt deploy status` line for `d`. A failure is named, never silent.
pub(super) fn status_line(spec: &Spec, d: &PgRotationSpec) -> String {
    let role = &d.role;
    let Some(r) = read_recorded(spec, d) else {
        return if session_file(spec, d).exists() {
            format!("pg_rotation {role}: FAILED: no session status is recorded, so the broker's session is not known to be renewed")
        } else {
            format!("pg_rotation {role}: no session supervisor (the broker was not started by this deploy, or none runs)")
        };
    };
    let stale = now_unix().saturating_sub(r.at);
    let Some(pid) = supervisor_pid(spec, d) else {
        return match r.state.as_str() {
            // `melt deploy resume` is starting it now.
            "restarting" if stale <= READY_TIMEOUT.as_secs() => format!(
                "pg_rotation {role}: DEGRADED: {} (since unix {})",
                r.detail, r.at
            ),
            "restart_failed" => format!(
                "pg_rotation {role}: FAILED: the session supervisor restart failed at unix {}: {}",
                r.at, r.detail
            ),
            _ => format!(
                "pg_rotation {role}: FAILED: the session supervisor is not running (it last recorded {} at unix {}: {}). The broker's session is no longer renewed, so it stops serving within {SESSION_SECS}s of the last renewal (unix {}). Run melt deploy resume <spec.yaml>",
                r.state, r.at, r.detail, r.renewed
            ),
        };
    };
    match r.state.as_str() {
        "ok" | "degraded" if stale > SESSION_SECS => format!(
            "pg_rotation {role}: FAILED: the session supervisor (pid {pid}) has not reported for {stale}s, last at unix {}",
            r.at
        ),
        "ok" if !super::pg_rotation::listening(&d.broker.path()) => format!(
            "pg_rotation {role}: FAILED: the broker does not listen at {} (supervisor pid {pid} last renewed at unix {})",
            d.broker.path().display(),
            r.renewed
        ),
        "ok" => format!(
            "pg_rotation {role}: broker serving, session renewed at unix {} by supervisor pid {pid} ({})",
            r.renewed, r.detail
        ),
        "degraded" | "restarting" => format!(
            "pg_rotation {role}: DEGRADED: {} (supervisor pid {pid}, last renewed at unix {})",
            r.detail, r.renewed
        ),
        _ => format!(
            "pg_rotation {role}: FAILED: {} (supervisor pid {pid}, last renewed at unix {})",
            r.detail, r.renewed
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::pg_rotation::{hex, pid_file};
    use super::*;
    use ccsd_protocol::Message;
    use std::collections::VecDeque;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_recorded_status_round_trips_and_a_bad_one_is_none() {
        let t = "state=failed\nat=1700000000\nrenewed=1699999990\ndetail=core is down: x\n";
        assert_eq!(
            parse_recorded(t),
            Some(Recorded {
                state: "failed".into(),
                at: 1_700_000_000,
                renewed: 1_699_999_990,
                detail: "core is down: x".into()
            })
        );
        assert_eq!(parse_recorded("state=ok\n"), None);
        assert_eq!(parse_recorded("state=ok\nat=x\nrenewed=1\n"), None);
    }

    #[test]
    fn without_a_supervisor_a_fresh_restart_is_degraded_and_an_old_or_failed_one_is_failed() {
        let root = std::env::temp_dir().join(format!("pgrot-status-{}", std::process::id()));
        let spec = test_spec(&root);
        let d = &spec.pg_rotation[0];
        fs::create_dir_all(state_dir(&spec)).unwrap();
        // This test process is alive and is no supervisor, as a reused pid after a reboot is not.
        fs::write(
            supervisor_pid_file(&spec, d),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        assert_eq!(supervisor_pid(&spec, d), None);
        let line = |state: &str, at: u64| {
            fs::write(
                status_file(&spec, d),
                format!("state={state}\nat={at}\nrenewed=1\ndetail=why\n"),
            )
            .unwrap();
            status_line(&spec, d)
        };
        let l = line("restarting", now_unix());
        assert!(l.contains("DEGRADED: why"), "{l}");
        let l = line("restarting", now_unix() - READY_TIMEOUT.as_secs() - 5);
        assert!(
            l.contains("FAILED: the session supervisor is not running"),
            "{l}"
        );
        let l = line("restart_failed", now_unix());
        assert!(
            l.contains("FAILED: the session supervisor restart failed"),
            "{l}"
        );
        let l = line("ok", now_unix());
        assert!(
            l.contains("FAILED: the session supervisor is not running"),
            "{l}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// A spec whose only paths that exist are under `root`. No CCSD daemon listens at its socket.
    fn test_spec(root: &std::path::Path) -> Spec {
        let text = format!(
            "release: r1\nruntime: {{root: {root}, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{d}\n    database: {{role: app_rw, name: appdb, endpoint: /nonexistent/pgrot-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{d}\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: /nonexistent/pgrot-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: /nonexistent/pgrot-adm, socket: 6571}}\n    ccsd_socket: /nonexistent/pgrot-ccsd.sock\n    upstream: '127.0.0.1:6570'\n",
            root = root.display(),
            d = "0".repeat(64)
        );
        Spec::parse(&text).unwrap()
    }

    fn write_session(spec: &Spec, d: &PgRotationSpec, s: Session) {
        let text = format!("{} {}\n", hex(&s.0), hex(&s.1));
        fs::write(session_file(spec, d), text).unwrap();
    }

    /// A thread of this process waits for the `flock` on `file`: `/proc/locks` lists a blocked request with `->`.
    fn waits_for(file: &std::path::Path) -> bool {
        let inode = format!(":{} ", fs::metadata(file).unwrap().ino());
        let pid = std::process::id().to_string();
        fs::read_to_string("/proc/locks").unwrap().lines().any(|l| {
            l.contains("-> FLOCK") && l.contains(&inode) && l.split_whitespace().any(|w| w == pid)
        })
    }

    /// Holds the deploy lock, starts a rebind that read `held` before, waits until it blocks on the lock, applies
    /// `change`, releases the lock and returns what the rebind did.
    fn rebind_after(
        spec: &Spec,
        held: Session,
        change: impl FnOnce(&PgRotationSpec),
    ) -> Result<Rebound, String> {
        let d = &spec.pg_rotation[0];
        let lock = lock_state(spec).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| rebind(spec, d, held, judge_renewal));
            let file = spec.root.join("pg-rotation.lock");
            let deadline = Instant::now() + Duration::from_secs(30);
            while !waits_for(&file) {
                assert!(
                    !waiter.is_finished(),
                    "the rebind did not wait for the lock"
                );
                assert!(Instant::now() < deadline, "the rebind never blocked");
                std::thread::sleep(Duration::from_millis(5));
            }
            change(d);
            drop(lock);
            waiter.join().unwrap()
        })
    }

    /// A process that passes for the broker started on `session`: its first argument ends in `ccsd-pg-broker` and
    /// it names the session. It only sleeps. Killed and reaped on drop.
    struct StandIn(std::process::Child);

    impl StandIn {
        fn start(spec: &Spec, d: &PgRotationSpec, session: Session) -> StandIn {
            let child = Command::new("/bin/sh")
                .arg0("ccsd-pg-broker")
                // The second command keeps the shell from replacing itself with `sleep`.
                .args(["-c", "sleep 60; :", "stand-in", "--session-id"])
                .arg(hex(&session.0))
                .stdin(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            let pid = child.id();
            fs::write(pid_file(spec, d), format!("{pid}\n")).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while broker_pid(spec, d) != Some(pid as i32) {
                assert!(Instant::now() < deadline, "the stand-in never ran");
                std::thread::sleep(Duration::from_millis(5));
            }
            StandIn(child)
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            // SAFETY: kill on the process group this test started, whose leader is not reaped yet.
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_session_record_changed_while_waiting_for_the_lock_is_seen_after_it_is_taken() {
        let root = std::env::temp_dir().join(format!("pgrot-reread-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut spec = test_spec(&root);
        spec.pg_rotation[0].ccsd_socket = root.join("core.sock");
        let d = &spec.pg_rotation[0];
        fs::create_dir_all(state_dir(&spec)).unwrap();
        // A stand-in core that answers each session as over and refuses each bind, so a bind it is asked for is
        // seen and no broker starts.
        let core = FakeCore::start(&d.ccsd_socket, vec![], 14);
        let binds = || core.binds.load(Ordering::SeqCst);
        let old: Session = ([0x11; 16], [0x22; 16]);
        let new: Session = ([0x33; 16], [0x44; 16]);

        // Unchanged record: the rebind goes on to bind.
        write_session(&spec, d, old);
        let Err(e) = rebind_after(&spec, old, |_| {}) else {
            panic!("an unchanged record did not lead to a bind");
        };
        assert!(e.contains("the session bind"), "{e}");
        assert_eq!(binds(), 1);

        // Another command binds a new session and starts its broker while the rebind waits.
        let mut stand_in = None;
        let seen = rebind_after(&spec, old, |d| {
            write_session(&spec, d, new);
            stand_in = Some(StandIn::start(&spec, d, new));
        })
        .unwrap();
        assert!(matches!(seen, Rebound::Adopted(s) if s == new));
        assert!(broker_pid(&spec, d).is_some(), "the newer broker was ended");
        assert_eq!(binds(), 1);
        drop(stand_in);

        // A newer record with no broker running is no reason to keep it: the rebind binds.
        write_session(&spec, d, old);
        let changed = rebind_after(&spec, old, |d| write_session(&spec, d, new));
        assert!(changed.is_err_and(|e| e.contains("the session bind")));
        assert_eq!(binds(), 2);

        // `melt deploy stop` removes the record while the rebind waits: nothing is bound or started.
        write_session(&spec, d, old);
        let stopped = rebind_after(&spec, old, |d| forget(&spec, d)).unwrap();
        assert!(matches!(stopped, Rebound::Stopped));
        assert!(!session_file(&spec, d).exists());
        assert_eq!(binds(), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A stand-in for core's socket, on ccsd's wire. It answers each `SessionRenew` with the next reply of `script`
    /// and then with the refusal `then`, and it refuses every session bind. It counts both.
    #[derive(Clone)]
    struct FakeCore {
        script: Arc<Mutex<VecDeque<Message>>>,
        then: Arc<AtomicU16>,
        renews: Arc<AtomicUsize>,
        /// The renewals that were `OperatorSessionRenew`, which `renews` counts as well.
        operator_renews: Arc<AtomicUsize>,
        binds: Arc<AtomicUsize>,
    }

    fn refusal(code: u16) -> Message {
        Message::RuntimeRefused {
            code,
            reason: format!("scripted {code}"),
        }
    }

    impl FakeCore {
        fn start(socket: &std::path::Path, script: Vec<Message>, then: u16) -> FakeCore {
            let core = FakeCore {
                script: Arc::new(Mutex::new(script.into())),
                then: Arc::new(AtomicU16::new(then)),
                renews: Arc::default(),
                operator_renews: Arc::default(),
                binds: Arc::default(),
            };
            let listener = UnixListener::bind(socket).unwrap();
            let at = core.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    // The deploy's own status check connects and sends nothing.
                    let Ok(frame) = ccsd_protocol::read_frame(&mut stream) else {
                        continue;
                    };
                    let message = match frame.message {
                        m @ (Message::SessionRenew { .. }
                        | Message::OperatorSessionRenew { .. }) => {
                            if matches!(m, Message::OperatorSessionRenew { .. }) {
                                at.operator_renews.fetch_add(1, Ordering::SeqCst);
                            }
                            at.renews.fetch_add(1, Ordering::SeqCst);
                            let next = at.script.lock().unwrap().pop_front();
                            next.unwrap_or_else(|| refusal(at.then.load(Ordering::SeqCst)))
                        }
                        Message::OperatorSessionBind { .. } => {
                            at.binds.fetch_add(1, Ordering::SeqCst);
                            refusal(99)
                        }
                        other => panic!("the supervisor sent type {}", other.message_type()),
                    };
                    let reply = ccsd_protocol::Frame {
                        request_id: frame.request_id,
                        message,
                    };
                    let _ = ccsd_protocol::write_frame(&mut stream, &reply);
                }
            });
            core
        }
    }

    /// A deployed declaration on a stand-in core: a session record, a stand-in broker on it, and the supervisor in a
    /// thread of this process.
    struct Supervised {
        root: PathBuf,
        spec: &'static Spec,
        core: FakeCore,
        broker: StandIn,
        supervisor: std::thread::JoinHandle<Result<(), String>>,
    }

    impl Supervised {
        fn start(tag: &str, script: Vec<Message>, then: u16, judge: Judge) -> Supervised {
            Supervised::start_owned(tag, script, then, judge, me())
        }

        fn start_owned(
            tag: &str,
            script: Vec<Message>,
            then: u16,
            judge: Judge,
            owner_uid: u32,
        ) -> Supervised {
            Supervised::start_after(tag, script, then, judge, owner_uid, |_| ()).0
        }

        /// [`Supervised::start_owned`] with `before` run on the deploy state before the supervisor starts. What it
        /// returns is handed back.
        fn start_after<T>(
            tag: &str,
            script: Vec<Message>,
            then: u16,
            judge: Judge,
            owner_uid: u32,
            before: impl FnOnce(&Spec) -> T,
        ) -> (Supervised, T) {
            let root = std::env::temp_dir().join(format!("pgrot-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let mut spec = test_spec(&root);
            spec.pg_rotation[0].ccsd_socket = root.join("core.sock");
            spec.pg_rotation[0].owner_uid = owner_uid;
            let spec: &'static Spec = Box::leak(Box::new(spec));
            let d = &spec.pg_rotation[0];
            fs::create_dir_all(state_dir(spec)).unwrap();
            let core = FakeCore::start(&d.ccsd_socket, script, then);
            let held: Session = ([0x55; 16], [0x66; 16]);
            write_session(spec, d, held);
            let broker = StandIn::start(spec, d, held);
            let made = before(spec);
            let supervisor = std::thread::spawn(move || supervise_with(spec, "app_rw", judge));
            let supervised = Supervised {
                root,
                spec,
                core,
                broker,
                supervisor,
            };
            (supervised, made)
        }

        fn until(&self, what: &str, done: impl Fn(&Supervised) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(self) {
                let st = read_recorded(self.spec, &self.spec.pg_rotation[0]);
                assert!(Instant::now() < deadline, "never {what}: {st:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn state(&self) -> Option<Recorded> {
            read_recorded(self.spec, &self.spec.pg_rotation[0])
        }

        fn broker_is_the_first(&self) -> bool {
            broker_pid(self.spec, &self.spec.pg_rotation[0]) == Some(self.broker.0.id() as i32)
        }

        /// Removes the session record, as `melt deploy stop` does, so the supervisor ends.
        fn end(self) {
            self.core.then.store(14, Ordering::SeqCst);
            forget(self.spec, &self.spec.pg_rotation[0]);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !self.supervisor.is_finished() {
                assert!(Instant::now() < deadline, "the supervisor never ended");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(self.supervisor.join().unwrap(), Ok(()));
            drop(self.broker);
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    /// What core answers a renewal it did not decide: a late observation (17), a journal fault (25 and 99), a
    /// reconcile or a stopped store (2), a lost audit receipt (22), and an error frame.
    fn undecided() -> Vec<Message> {
        let mut v: Vec<Message> = [17, 25, 99, 2, 22].into_iter().map(refusal).collect();
        v.push(Message::Error(ccsd_protocol::ErrorCode::Unavailable));
        v
    }

    /// A late renewal is asked again within the session's time: no new session is bound and the broker is not
    /// restarted (feature `ccsd-hand-bound-db-session-renewal`).
    #[test]
    fn a_late_renewal_is_asked_again_and_the_broker_is_not_restarted() {
        let n = undecided().len();
        let s = Supervised::start("late", undecided(), 8, judge_renewal);
        s.until("renewed after the late answers", |s| {
            s.core.renews.load(Ordering::SeqCst) > n
                && s.state().is_some_and(|r| r.detail == "session renewed")
        });
        assert_eq!(s.core.binds.load(Ordering::SeqCst), 0, "{:?}", s.state());
        assert!(s.broker_is_the_first(), "the broker was restarted");
        s.end();
    }

    /// Separate accounts (ccsd ADR 0035, item 14): a session whose owner is another UID is renewed for it as the
    /// administrator, so no renewal waits for the owner and no session is bound again.
    #[test]
    fn a_session_of_another_uid_is_renewed_by_the_administrator_for_its_owner() {
        let renewed = |n: u64| Message::SessionRenewed {
            session_id: [0x55; 16],
            expires_at: n,
        };
        let s = Supervised::start_owned(
            "owner",
            vec![renewed(1), renewed(2)],
            8,
            judge_renewal,
            me() + 1,
        );
        s.until("renewed as the administrator", |s| {
            s.core.operator_renews.load(Ordering::SeqCst) >= 2
                && s.state().is_some_and(|r| r.detail == "session renewed")
        });
        // Every renewal was the administrator's, none was sent as the owner, and nothing was bound or restarted.
        assert_eq!(
            s.core.operator_renews.load(Ordering::SeqCst),
            s.core.renews.load(Ordering::SeqCst)
        );
        assert_eq!(s.core.binds.load(Ordering::SeqCst), 0, "{:?}", s.state());
        assert!(s.broker_is_the_first(), "the broker was restarted");
        s.end();
    }

    /// The control: the deploying UID's own session is renewed as its owner, so the test above can tell the models
    /// apart.
    #[test]
    fn defeat_run_a_session_of_the_deploying_uid_is_renewed_as_its_owner() {
        let s = Supervised::start("ownrenew", vec![], 8, judge_renewal);
        s.until("renewed twice", |s| {
            s.core.renews.load(Ordering::SeqCst) >= 2
        });
        assert_eq!(s.core.operator_renews.load(Ordering::SeqCst), 0);
        s.end();
    }

    /// The rebind waits for the deploy lock with no bound, so core answers for the session again under it. Here the
    /// test holds the lock, core calls the session over, and then denies it while the rebind waits: nothing is bound.
    #[test]
    fn a_denial_that_arrives_while_the_rebind_waits_for_the_lock_binds_nothing() {
        let (s, lock) =
            Supervised::start_after("lockwait", vec![], 14, judge_renewal, me(), |spec| {
                lock_state(spec).unwrap()
            });
        let file = s.spec.root.join("pg-rotation.lock");
        s.until("waiting for the lock", |s| {
            s.core.renews.load(Ordering::SeqCst) == 1 && waits_for(&file)
        });
        // Core is not asked a second time before the lock is taken.
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(s.core.renews.load(Ordering::SeqCst), 1);
        s.core.then.store(13, Ordering::SeqCst);
        drop(lock);
        s.until("recorded the denial", |s| {
            s.state().is_some_and(|r| r.state == "failed")
        });
        assert!(s.state().unwrap().detail.contains("scripted 13"));
        assert_eq!(s.core.renews.load(Ordering::SeqCst), 2);
        assert_eq!(s.core.binds.load(Ordering::SeqCst), 0);
        assert!(!running(s.broker.0.id()), "the broker still runs");
        s.end();
    }

    /// Binds core refuses are asked less and less often.
    #[test]
    fn a_refused_rebind_is_tried_again_less_and_less_often() {
        let s = Supervised::start("backoff", vec![], 14, judge_renewal);
        s.until("a new session asked for", |s| {
            s.core.binds.load(Ordering::SeqCst) > 0
        });
        std::thread::sleep(Duration::from_secs(8));
        // Waits of 1, 2 and 4 seconds, where one try each second would make nine.
        let binds = s.core.binds.load(Ordering::SeqCst);
        assert!((2..=5).contains(&binds), "{binds} binds");
        s.end();
    }

    /// An expired session, one core does not know and one of an older policy are each replaced.
    #[test]
    fn a_session_that_is_over_is_replaced() {
        for code in [12, 14, 16] {
            let s = Supervised::start(&format!("over{code}"), vec![], code, judge_renewal);
            s.until("a new session asked for", |s| {
                s.core.binds.load(Ordering::SeqCst) > 0
            });
            // The stand-in refuses the bind, so the broker that runs is left alone.
            assert!(s.broker_is_the_first(), "refusal {code}");
            s.end();
        }
    }

    /// A denial ends the broker, is recorded, and nothing is bound or asked again.
    #[test]
    fn a_denied_session_ends_the_broker_and_nothing_is_bound_again() {
        let s = Supervised::start("denied", vec![], 13, judge_renewal);
        s.until("recorded the denial", |s| {
            s.state().is_some_and(|r| r.state == "failed")
        });
        let st = s.state().unwrap();
        assert!(st.detail.contains("no new session is bound"), "{st:?}");
        // Many ticks of a supervisor that would try again.
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(s.core.binds.load(Ordering::SeqCst), 0);
        assert_eq!(s.core.renews.load(Ordering::SeqCst), 1);
        assert!(!running(s.broker.0.id()), "the broker still runs");
        assert_eq!(s.state().unwrap().state, "failed");
        s.end();
    }

    /// Defeat run: read every refusal but "too early" as a session that is over, as the supervisor did before. A late
    /// renewal and a denial then each ask for a new session, so the two tests above would fail.
    #[test]
    fn defeat_run_reading_every_refusal_as_over_binds_after_a_late_renewal_and_after_a_denial() {
        fn old(code: u16) -> RenewRefusal {
            match judge_renewal(code) {
                RenewRefusal::TooEarly => RenewRefusal::TooEarly,
                _ => RenewRefusal::Over,
            }
        }
        for (tag, code) in [("old-late", 17), ("old-denied", 13)] {
            let s = Supervised::start(tag, vec![refusal(code)], 8, old);
            s.until("a new session asked for", |s| {
                s.core.binds.load(Ordering::SeqCst) > 0
            });
            s.end();
        }
    }

    fn running(pid: u32) -> bool {
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
    }

    #[test]
    fn a_session_id_must_be_32_hex_digits() {
        assert_eq!(unhex16(&"ab".repeat(16)), Some([0xab; 16]));
        assert_eq!(unhex16("abc"), None);
        assert_eq!(unhex16(&"zz".repeat(16)), None);
    }
}
